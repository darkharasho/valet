mod common;
use std::time::Duration;
use valet::cdp::Cdp;
use valet::chrome::{Browser, Display};

#[tokio::test]
async fn page_load_event_arrives() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/", "<html><body>hi</body></html>".to_string())]).await;
    let profile = valet::paths::profile_dir("cdp-events").unwrap();
    let browser = Browser::launch(&profile, Display::Headless, "about:blank").await.unwrap();
    let result = run(browser.port, &base).await;
    browser.shutdown(Duration::from_secs(5)).await;
    result.unwrap();
}

async fn run(port: u16, base: &str) -> anyhow::Result<()> {
    let cdp = Cdp::connect(port).await?;
    assert!(!cdp.closed());
    let (target, _) = cdp.pages().await?.into_iter().next().expect("a page");
    let session = cdp.attach(&target).await?;
    cdp.call(Some(&session), "Page.enable", serde_json::json!({})).await?;
    let mut ev = cdp.events();
    cdp.call(Some(&session), "Page.navigate", serde_json::json!({ "url": format!("{base}/") })).await?;
    let found = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match ev.recv().await {
                Ok(e) if e.method == "Page.loadEventFired" && e.session.as_deref() == Some(&session) => return true,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return false,
            }
        }
    })
    .await?;
    assert!(found, "event channel closed");
    Ok(())
}
