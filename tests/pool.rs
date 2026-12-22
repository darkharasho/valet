mod common;
use serde_json::json;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use valet::chrome::Display;
use valet::pool::BrowserPool;

fn page(title: &str) -> String {
    format!("<html><head><title>{title}</title></head><body><h1>{title}</h1><a href=\"/b\">Go to B</a></body></html>")
}

#[tokio::test]
async fn open_snapshot_close() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        let info = pool.open("pool-basic", &format!("{base}/a")).await?;
        assert_eq!(info.tab, "t1");
        assert_eq!(info.title, "Page A");
        assert_eq!(info.profile, "pool-basic");
        let snap = pool.snapshot("t1").await?;
        assert!(snap.text.contains("heading \"Page A\""), "{}", snap.text);
        assert!(snap.text.contains("link \"Go to B\""), "{}", snap.text);
        assert!(!snap.refs.is_empty());
        assert_eq!(pool.tabs().await?.len(), 1);
        let png = pool.screenshot("t1").await?;
        assert_eq!(&png[1..4], b"PNG");
        pool.close("t1").await?;
        let e = pool.snapshot("t1").await.unwrap_err();
        assert!(e.to_string().starts_with("unknown_tab:"), "{e}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn navigate_other_origin() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let a = common::serve_html(vec![("/a", page("Page A"))]).await;
    let b = common::serve_html(vec![("/b", page("Page B"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-nav", &format!("{a}/a")).await?;
        let snap = pool.navigate("t1", &format!("{b}/b")).await?;
        let first = snap.text.lines().next().unwrap();
        assert!(first.contains(&b), "{first}");
        assert!(snap.text.contains("heading \"Page B\""));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn ua_not_headless() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-ua", &format!("{base}/a")).await?;
        let h = pool.tab_handle("t1").await?;
        let v = h
            .cdp
            .call(Some(&h.session), "Runtime.evaluate", json!({"expression": "navigator.userAgent", "returnByValue": true}))
            .await?;
        let ua = v["result"]["value"].as_str().unwrap().to_owned();
        assert!(!ua.contains("HeadlessChrome"), "{ua}");
        assert!(ua.contains("Chrome/"), "{ua}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn relaunch_after_crash() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-crash", &format!("{base}/a")).await?;
        let pid = pool.browser_pid("pool-crash").expect("pid");
        std::process::Command::new("kill").args(["-9", &pid.to_string()]).status()?;
        let started = std::time::Instant::now();
        let e = pool.snapshot("t1").await.unwrap_err();
        assert!(e.to_string().starts_with("browser_exited:"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(15), "slow failure");
        let info = pool.open("pool-crash", &format!("{base}/a")).await?;
        assert_eq!(info.tab, "t2");
        assert!(pool.snapshot("t2").await?.text.contains("Page A"));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn invalid_profile() {
    let pool = BrowserPool::new(Display::Headless);
    let e = pool.open("../x", "about:blank").await.unwrap_err();
    assert!(e.to_string().starts_with("invalid_profile:"), "{e}");
}

#[tokio::test]
async fn slow_page_times_out() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    // An image server that accepts connections and never answers.
    let hang = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hang_port = hang.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = hang.accept().await else { break };
            tokio::spawn(async move {
                let mut b = [0u8; 1024];
                while s.read(&mut b).await.map(|n| n > 0).unwrap_or(false) {}
            });
        }
    });
    let slow = format!("<html><body><h1>Slow</h1><img src=\"http://127.0.0.1:{hang_port}/x.png\"></body></html>");
    let base = common::serve_html(vec![("/a", page("Page A")), ("/slow", slow)]).await;
    let mut pool = BrowserPool::new(Display::Headless);
    pool.settle_max = Duration::from_secs(2);
    let r: anyhow::Result<()> = async {
        pool.open("pool-slow", &format!("{base}/a")).await?;
        let snap = pool.navigate("t1", &format!("{base}/slow")).await?;
        assert!(snap.text.contains("# Page still loading"), "{}", snap.text);
        assert!(snap.text.contains("heading \"Slow\""), "{}", snap.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}
