//! Milestone 1 spike: can a Valet-controlled Chromium sign in to Google once
//! by hand, and stay signed in after a restart in private and headless modes?

use crate::cdp::Cdp;
use crate::chrome::{Browser, Display};
use crate::paths::profile_dir;
use anyhow::{Context, Result};
use base64::Engine;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const SIGNIN_URL: &str =
    "https://accounts.google.com/ServiceLogin?continue=https%3A%2F%2Fmyaccount.google.com%2F";
const CHECK_URL: &str = "https://myaccount.google.com/";

/// Open a visible window for the user to sign in. The DevTools port is open
/// the whole time, as it would be in Valet, but no page domains are enabled.
pub async fn signin(profile: &str) -> Result<()> {
    let dir = profile_dir(profile)?;
    println!("Opening a window on profile '{profile}' ({}).", dir.display());
    println!("Sign in to Google there. The window closes itself once you reach your Google Account page.");
    let mut browser = Browser::launch(&dir, Display::Visible, SIGNIN_URL).await?;
    let cdp = Cdp::connect(browser.port).await?;

    let start = Instant::now();
    let outcome = loop {
        if browser.exited() {
            break "window closed before reaching the Google Account page";
        }
        if start.elapsed() > Duration::from_secs(15 * 60) {
            break "timed out after 15 minutes";
        }
        if let Ok(pages) = cdp.pages().await
            && pages.iter().any(|(_, u)| u.starts_with(CHECK_URL))
        {
            tokio::time::sleep(Duration::from_secs(3)).await; // let cookies settle
            break "signed in";
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    let _ = cdp.call(None, "Browser.close", json!({})).await;
    browser.shutdown(Duration::from_secs(10)).await;
    println!("signin: {outcome}");
    Ok(())
}

/// Restart the profile in each mode and see whether Google still knows us.
pub async fn check(profile: &str, modes: &[Display]) -> Result<bool> {
    let dir = profile_dir(profile)?;
    let out = std::path::PathBuf::from("/tmp/valet-spike");
    std::fs::create_dir_all(&out)?;
    let mut all_ok = true;
    for &mode in modes {
        let r = check_one(&dir, mode, &out).await;
        match r {
            Ok(v) => {
                let ok = v["signed_in"] == true;
                all_ok &= ok;
                println!("{:<16} {}", mode.name(), if ok { "SIGNED IN" } else { "NOT SIGNED IN" });
                println!("{}", serde_json::to_string_pretty(&v)?);
            }
            Err(e) => {
                all_ok = false;
                println!("{:<16} ERROR: {e:#}", mode.name());
            }
        }
    }
    Ok(all_ok)
}

async fn check_one(dir: &std::path::Path, mode: Display, out: &std::path::Path) -> Result<Value> {
    let browser = Browser::launch(dir, mode, "about:blank").await?;
    let result = async {
        eprintln!("[{}] launched, port {}", mode.name(), browser.port);
        let cdp = Cdp::connect(browser.port).await?;
        eprintln!("[{}] connected", mode.name());
        let (target, _) = cdp.pages().await?.into_iter().next().context("no page target")?;
        let s = cdp.attach(&target).await?;
        cdp.call(Some(&s), "Page.enable", json!({})).await?;
        cdp.call(Some(&s), "Page.navigate", json!({ "url": CHECK_URL })).await?;
        eprintln!("[{}] navigating", mode.name());

        // Wait until the page has loaded and its URL has held still for 2 s
        // (Google may bounce through accounts.google.com).
        let eval = |expr: &'static str| {
            let cdp = &cdp;
            let s = s.clone();
            async move {
                cdp.call(Some(&s), "Runtime.evaluate", json!({ "expression": expr, "returnByValue": true }))
                    .await
                    .map(|r| r["result"]["value"].clone())
            }
        };
        let start = Instant::now();
        let mut last = String::new();
        let mut stable_since = Instant::now();
        loop {
            let href = eval("location.href").await?.as_str().unwrap_or_default().to_owned();
            let ready = eval("document.readyState").await? == "complete";
            eprintln!("[{}] {href} ready={ready}", mode.name());
            if href != last {
                last = href;
                stable_since = Instant::now();
            } else if ready && stable_since.elapsed() > Duration::from_secs(2) {
                break;
            }
            if start.elapsed() > Duration::from_secs(45) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        let title = eval("document.title").await?;
        let webdriver = eval("navigator.webdriver").await?;
        let ua = eval("navigator.userAgent").await?;
        let signed_in = last.starts_with(CHECK_URL) && !last.contains("signin");

        let shot = cdp.call(Some(&s), "Page.captureScreenshot", json!({ "format": "png" })).await?;
        let png = base64::engine::general_purpose::STANDARD
            .decode(shot["data"].as_str().unwrap_or_default())?;
        let shot_path = out.join(format!("{}.png", mode.name()));
        std::fs::write(&shot_path, png)?;

        let _ = cdp.call(None, "Browser.close", json!({})).await;
        Ok(json!({
            "final_url": last,
            "title": title,
            "navigator_webdriver": webdriver,
            "user_agent": ua,
            "signed_in": signed_in,
            "screenshot": shot_path,
        }))
    }
    .await;
    browser.shutdown(Duration::from_secs(10)).await;
    result
}
