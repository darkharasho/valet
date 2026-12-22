//! Thin client commands: each one is a single call to the daemon.

use anyhow::{Context, Result};
use base64::Engine;
use clap::Subcommand;
use serde_json::{Value, json};
use std::path::PathBuf;
use valet::rpc::Client;

#[derive(Subcommand)]
pub enum Remote {
    /// Open a URL in a new tab of a profile.
    Open { profile: String, url: String },
    /// Print the page snapshot of a tab.
    Snapshot { tab: String },
    /// Navigate a tab and print its snapshot.
    Navigate { tab: String, url: String },
    /// Act on an element ref.
    Act {
        tab: String,
        #[arg(name = "ref")]
        element: String,
        /// click, type, select, scroll or upload
        action: String,
        value: Option<String>,
    },
    /// Save a PNG screenshot of a tab.
    Screenshot { tab: String, out: PathBuf },
    /// Close a tab.
    Close { tab: String },
    /// List open tabs.
    Tabs,
    /// Stop the daemon.
    Stop,
}

/// Run one command; returns the process exit code.
pub async fn run(cmd: Remote, json_out: bool) -> i32 {
    let Ok(token) = std::env::var("VALET_TOKEN") else {
        eprintln!("set VALET_TOKEN (valet client add <name>)");
        return 2;
    };
    match go(cmd, json_out, token).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

async fn go(cmd: Remote, json_out: bool, token: String) -> Result<()> {
    let mut client = Client::connect_or_start(token).await?;
    let (method, params) = match &cmd {
        Remote::Open { profile, url } => ("open", json!({"profile": profile, "url": url})),
        Remote::Snapshot { tab } => ("snapshot", json!({"tab": tab})),
        Remote::Navigate { tab, url } => ("navigate", json!({"tab": tab, "url": url})),
        Remote::Act { tab, element, action, value } => {
            let mut p = json!({"tab": tab, "ref": element, "action": action});
            if let Some(v) = value {
                p["value"] = json!(v);
            }
            ("act", p)
        }
        Remote::Screenshot { tab, .. } => ("screenshot", json!({"tab": tab})),
        Remote::Close { tab } => ("close", json!({"tab": tab})),
        Remote::Tabs => ("tabs", json!({})),
        Remote::Stop => ("shutdown", json!({})),
    };
    let result = client.call(method, params).await?;
    if let Remote::Screenshot { out, .. } = &cmd {
        let b64 = result["png_base64"].as_str().context("daemon sent no screenshot")?;
        let png = base64::engine::general_purpose::STANDARD.decode(b64)?;
        std::fs::write(out, png).with_context(|| format!("write {}", out.display()))?;
    }
    if matches!(cmd, Remote::Stop) {
        // The daemon replies first, then exits and removes its socket.
        let sock = valet::paths::socket_path();
        for _ in 0..400 {
            if !sock.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    if json_out {
        println!("{result}");
    } else {
        print_plain(&cmd, &result);
    }
    Ok(())
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn tab_line(t: &Value) -> String {
    format!("{}  {}  {}", s(&t["tab"]), s(&t["url"]), s(&t["title"]))
}

fn print_plain(cmd: &Remote, r: &Value) {
    match cmd {
        Remote::Open { .. } => println!("{}", tab_line(r)),
        Remote::Tabs => r.as_array().into_iter().flatten().for_each(|t| println!("{}", tab_line(t))),
        Remote::Snapshot { .. } | Remote::Navigate { .. } => {
            println!("{}", s(&r["text"]));
            if r["truncated"].as_bool() == Some(true) {
                eprintln!("(snapshot truncated)");
            }
        }
        Remote::Act { .. } => {
            println!("{}", s(&r["diff"]));
            if let Some(d) = r["dialog"].as_object() {
                let msg = d.get("message").map(s).unwrap_or("");
                let kind = d.get("kind").map(s).unwrap_or("");
                let verdict = if d.get("accepted").and_then(Value::as_bool) == Some(true) { "accepted" } else { "dismissed" };
                println!("dialog: {kind} \"{msg}\" ({verdict})");
            }
            for t in r["opened_tabs"].as_array().into_iter().flatten() {
                println!("opened: {}", t.as_str().map(str::to_owned).unwrap_or_else(|| s(&t["tab"]).to_owned()));
            }
        }
        Remote::Screenshot { out, .. } => println!("{}", out.display()),
        Remote::Close { .. } | Remote::Stop => {}
    }
}
