//! Regenerates tests/fixtures/ax_simple.json. Run: cargo test --test capture_ax -- --ignored
mod common;
use std::time::Duration;
use valet::cdp::Cdp;
use valet::chrome::{Browser, Display};

const HTML: &str = r#"<html><head><title>t</title></head><body><div id="wrap"><h1>Welcome</h1><a href="/docs">Docs</a>
<label for="q">Search</label><input id="q" type="text">
<label for="r">Remember me</label><input id="r" type="checkbox">
<label for="c">Country</label><select id="c"><option>USA</option><option selected>Canada</option></select></div></body></html>"#;

#[tokio::test]
#[ignore]
async fn capture_ax_simple() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/", HTML.to_string())]).await;
    let profile = valet::paths::profile_dir("capture-ax").unwrap();
    let browser = Browser::launch(&profile, Display::Headless, "about:blank")
        .await
        .unwrap();
    let r = run(browser.port, &base).await;
    browser.shutdown(Duration::from_secs(5)).await;
    r.unwrap();
}

async fn run(port: u16, base: &str) -> anyhow::Result<()> {
    let cdp = Cdp::connect(port).await?;
    let (target, _) = cdp.pages().await?.into_iter().next().expect("a page");
    let s = cdp.attach(&target).await?;
    cdp.call(Some(&s), "Page.enable", serde_json::json!({}))
        .await?;
    let mut ev = cdp.events();
    cdp.call(
        Some(&s),
        "Page.navigate",
        serde_json::json!({ "url": format!("{base}/") }),
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(e) = ev.recv().await {
            if e.method == "Page.loadEventFired" {
                break;
            }
        }
    })
    .await?;
    cdp.call(Some(&s), "Accessibility.enable", serde_json::json!({}))
        .await?;
    let r = cdp
        .call(
            Some(&s),
            "Accessibility.getFullAXTree",
            serde_json::json!({}),
        )
        .await?;
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/ax_simple.json");
    std::fs::write(path, serde_json::to_string_pretty(&r["nodes"])?)?;
    Ok(())
}
