//! Thin client commands: each one is a single call to the daemon.

use anyhow::{Context, Result};
use base64::Engine;
use clap::Subcommand;
use serde_json::{Value, json};
use std::path::PathBuf;
use valet::format;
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
    /// Sign a tab in with the matching 1Password login.
    Login {
        tab: String,
        /// Item title, when more than one item matches.
        #[arg(long)]
        item: Option<String>,
    },
    /// Ask the owner to do something in a tab, and wait until they are done.
    WaitHuman {
        tab: String,
        reason: String,
        /// Seconds to wait (default 600, max 1800).
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// 1Password checks (no secrets are printed).
    Op {
        #[command(subcommand)]
        cmd: OpCmd,
    },
    /// Close a tab.
    Close { tab: String },
    /// List open tabs.
    Tabs,
    /// Stop the daemon.
    Stop,
}

#[derive(Subcommand)]
pub enum OpCmd {
    /// List the vault's items and the hosts each may sign in on; prompts for approval once.
    Check,
    /// Clear an item's cooldown after a rejected password, once the owner has fixed it.
    Reset { title: String },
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
                // The daemon runs elsewhere; send it an absolute path.
                if action == "upload" {
                    let abs = std::path::absolute(v).with_context(|| format!("resolving {v}"))?;
                    p["value"] = json!(abs.to_string_lossy());
                }
            }
            ("act", p)
        }
        Remote::Screenshot { tab, .. } => ("screenshot", json!({"tab": tab})),
        Remote::Login { tab, item } => {
            let mut p = json!({"tab": tab});
            if let Some(i) = item {
                p["item"] = json!(i);
            }
            ("login", p)
        }
        Remote::WaitHuman { tab, reason, timeout } => {
            let mut p = json!({"tab": tab, "reason": reason});
            if let Some(t) = timeout {
                p["timeout_s"] = json!(t);
            }
            ("wait_human", p)
        }
        Remote::Op { cmd: OpCmd::Check } => ("op_check", json!({})),
        Remote::Op { cmd: OpCmd::Reset { title } } => ("op_reset", json!({"title": title})),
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

fn print_plain(cmd: &Remote, r: &Value) {
    match cmd {
        Remote::Open { .. } => format::open_lines(r).iter().for_each(|l| println!("{l}")),
        Remote::Tabs => format::tabs_lines(r).iter().for_each(|l| println!("{l}")),
        Remote::Snapshot { .. } | Remote::Navigate { .. } => {
            println!("{}", format::snapshot_text(r));
            if r["truncated"].as_bool() == Some(true) {
                eprintln!("(snapshot truncated)");
            }
        }
        Remote::Act { .. } => format::act_lines(r).iter().for_each(|l| println!("{l}")),
        Remote::Login { .. } => format::login_lines(r).iter().for_each(|l| println!("{l}")),
        Remote::WaitHuman { .. } => format::wait_lines(r).iter().for_each(|l| println!("{l}")),
        Remote::Op { cmd: OpCmd::Check } => format::op_check_lines(r).iter().for_each(|l| println!("{l}")),
        Remote::Op { cmd: OpCmd::Reset { title } } => {
            let done = r["reset"].as_bool() == Some(true);
            println!("{}: {title}", if done { "reset" } else { "not cooling down" });
        }
        Remote::Screenshot { out, .. } => println!("{}", out.display()),
        Remote::Close { .. } | Remote::Stop => {}
    }
}
