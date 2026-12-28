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
        let wd = h
            .cdp
            .call(Some(&h.session), "Runtime.evaluate", json!({"expression": "navigator.webdriver", "returnByValue": true}))
            .await?;
        assert_eq!(wd["result"]["value"], json!(false), "automation must be hidden");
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

#[tokio::test]
async fn watchers_do_not_leak() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-watch", &format!("{base}/a")).await?;
        for i in 2..=5 {
            let t = pool.open("pool-watch", &format!("{base}/a")).await?;
            assert_eq!(t.tab, format!("t{i}"));
            pool.close(&t.tab).await?;
        }
        let end = std::time::Instant::now() + Duration::from_secs(3);
        while pool.watcher_count() != 1 && std::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(pool.watcher_count(), 1);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn concurrent_opens_and_tabs() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = std::sync::Arc::new(BrowserPool::new(Display::Headless));
    let mut jobs = vec![];
    for _ in 0..4 {
        let (p, u) = (pool.clone(), format!("{base}/a"));
        jobs.push(tokio::spawn(async move { p.open("pool-conc", &u).await.map(|i| i.tab) }));
    }
    let mut lists = vec![];
    for _ in 0..4 {
        let p = pool.clone();
        lists.push(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            p.tabs().await
        }));
    }
    let r: anyhow::Result<()> = async {
        let mut ids = vec![];
        for j in jobs {
            ids.push(j.await??);
        }
        for l in lists {
            l.await??;
        }
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 4, "{ids:?}");
        let mut targets = vec![];
        for id in &ids {
            targets.push(pool.tab_handle(id).await?.target);
        }
        targets.sort();
        targets.dedup();
        assert_eq!(targets.len(), 4, "{targets:?}");
        assert_eq!(pool.tabs().await?.len(), 4);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn launch_on_one_profile_does_not_block_another() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = std::sync::Arc::new(BrowserPool::new(Display::Headless));
    let r: anyhow::Result<()> = async {
        pool.open("pool-lock-a", &format!("{base}/a")).await?;
        let (p, u) = (pool.clone(), format!("{base}/a"));
        let b = tokio::spawn(async move { p.open("pool-lock-b", &u).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        pool.open("pool-lock-a", &format!("{base}/a")).await?;
        assert!(!b.is_finished(), "profile A waited for profile B's launch");
        b.await??;
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn bad_url_is_navigation_failed() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-badurl", &format!("{base}/a")).await?;
        let e = pool.navigate("t1", "http://127.0.0.1:1/").await.unwrap_err();
        assert!(e.to_string().starts_with("navigation_failed:"), "{e}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn push_state_clears_refs() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-push", &format!("{base}/a")).await?;
        let snap = pool.snapshot("t1").await?;
        let r = snap.refs.keys().next().expect("a ref").clone();
        assert!(pool.lookup_ref("t1", &r).is_ok());
        let h = pool.tab_handle("t1").await?;
        h.cdp
            .call(Some(&h.session), "Runtime.evaluate", json!({"expression": "history.pushState({}, '', '/pushed')"}))
            .await?;
        let end = std::time::Instant::now() + Duration::from_secs(3);
        let err = loop {
            match pool.lookup_ref("t1", &r) {
                Err(e) => break e,
                Ok(_) if std::time::Instant::now() > end => panic!("ref never went stale"),
                Ok(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        };
        assert!(err.to_string().starts_with("stale_ref:"), "{err}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn refs_stable_across_snapshots() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-stable", &format!("{base}/a")).await?;
        let s1 = pool.snapshot("t1").await?;
        let s2 = pool.snapshot("t1").await?;
        assert_eq!(s1.text, s2.text);
        assert_eq!(s1.refs, s2.refs);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn refs_not_reused_across_documents() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A")), ("/b", page("Page B"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-noreuse", &format!("{base}/a")).await?;
        let a = pool.snapshot("t1").await?;
        let b = pool.navigate("t1", &format!("{base}/b")).await?;
        assert!(!a.refs.is_empty() && !b.refs.is_empty());
        for r in a.refs.keys() {
            assert!(!b.refs.contains_key(r), "{r} reused");
            assert!(pool.lookup_ref("t1", r).unwrap_err().to_string().starts_with("stale_ref:"));
        }
        for r in b.refs.keys() {
            assert!(pool.lookup_ref("t1", r).is_ok());
        }
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn same_url_reload_invalidates_refs() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-reload", &format!("{base}/a")).await?;
        let a = pool.snapshot("t1").await?;
        let h = pool.tab_handle("t1").await?;
        h.cdp
            .call(Some(&h.session), "Runtime.evaluate", json!({"expression": "location.reload()"}))
            .await?;
        tokio::time::sleep(Duration::from_millis(800)).await;
        for r in a.refs.keys() {
            let e = pool.lookup_ref("t1", r).unwrap_err();
            assert!(e.to_string().starts_with("stale_ref:"), "{e}");
        }
        let b = pool.snapshot("t1").await?;
        assert!(!b.refs.is_empty());
        for r in b.refs.keys() {
            assert!(!a.refs.contains_key(r), "{r} reused");
        }
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| !matches!(s[s.rfind(')').unwrap() + 2..].chars().next(), Some('Z' | 'X')))
        .unwrap_or(false)
}

/// Kills a process group on drop (cleanup when an assertion fails).
struct KillGroup(Option<u32>);
impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(p) = self.0 {
            let _ = std::process::Command::new("kill").args(["-KILL", &format!("-{p}")]).status();
        }
    }
}

#[tokio::test]
async fn dropped_pool_kills_chromium() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let pool = BrowserPool::new(Display::Headless);
    pool.open("pool-drop", "about:blank").await.unwrap();
    let pid = pool.browser_pid("pool-drop").expect("pid");
    let _cleanup = KillGroup(Some(pid));
    drop(pool);
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while alive(pid) && std::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!alive(pid), "Chromium {pid} outlived its pool");
}

#[tokio::test]
async fn profile_in_use_is_reported() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let first = BrowserPool::new(Display::Headless);
    let second = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        first.open("pool-inuse", "about:blank").await?;
        let pid = first.browser_pid("pool-inuse").expect("pid");
        let started = std::time::Instant::now();
        let e = second.open("pool-inuse", "about:blank").await.unwrap_err().to_string();
        assert!(started.elapsed() < Duration::from_secs(10), "slow: {e}");
        assert_eq!(e, format!("profile_in_use: pid {pid} (close it or run valet stop)"));
        Ok(())
    }
    .await;
    second.shutdown().await;
    first.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn stale_profile_lock_is_removed() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let dir = valet::paths::profile_dir("pool-stale-lock").unwrap();
    let mut dead = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    std::os::unix::fs::symlink(format!("{}-{dead_pid}", host.trim()), dir.join("SingletonLock")).unwrap();
    let pool = BrowserPool::new(Display::Headless);
    let r = pool.open("pool-stale-lock", "about:blank").await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn only_http_urls_allowed() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        let secret = tempfile::NamedTempFile::new()?;
        let file_url = format!("file://{}", secret.path().display());
        for bad in [file_url.as_str(), "chrome://password-manager/passwords", "javascript:alert(1)", " file:///etc/passwd", "about:settings", "not a url"] {
            let e = pool.open("pool-scheme", bad).await.unwrap_err().to_string();
            assert_eq!(e, "bad_request: only http(s) URLs are allowed", "open {bad}");
        }
        assert!(pool.browser_pid("pool-scheme").is_none(), "a rejected open must not launch a browser");
        pool.open("pool-scheme", "about:blank").await?;
        pool.navigate("t1", &format!("{base}/a")).await?;
        for bad in [file_url.as_str(), "chrome://password-manager/passwords", "CHROME://settings", "view-source:http://x/"] {
            let e = pool.navigate("t1", bad).await.unwrap_err().to_string();
            assert_eq!(e, "bad_request: only http(s) URLs are allowed", "navigate {bad}");
        }
        let info = pool.open("pool-scheme", &format!("{base}/a")).await?;
        assert_eq!(info.title, "Page A");
        assert!(pool.snapshot("t1").await?.text.contains("Page A"), "t1 stayed on its page");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn failed_open_leaves_no_tab() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-failopen", &format!("{base}/a")).await?;
        let e = pool.open("pool-failopen", "http://127.0.0.1:1/").await.unwrap_err();
        assert!(e.to_string().starts_with("navigation_failed:"), "{e}");
        let started = std::time::Instant::now();
        let tabs = pool.tabs().await?;
        assert!(started.elapsed() < Duration::from_secs(4), "tabs() took {:?}", started.elapsed());
        assert_eq!(tabs.iter().map(|t| t.tab.as_str()).collect::<Vec<_>>(), ["t1"], "{tabs:?}");
        let e = pool.snapshot("t2").await.unwrap_err();
        assert!(e.to_string().starts_with("unknown_tab:"), "{e}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn relaunched_profile_starts_with_one_tab() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A")), ("/b", page("Page B"))]).await;
    let first = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        first.open("pool-clean", &format!("{base}/a")).await?;
        first.open("pool-clean", &format!("{base}/b")).await?;
        Ok(())
    }
    .await;
    first.shutdown().await;
    r.unwrap();

    let second = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        let t = second.open("pool-clean", "about:blank").await?;
        let tabs: Vec<_> = second.tabs().await?.into_iter().filter(|t| t.profile == "pool-clean").collect();
        assert_eq!(tabs.len(), 1, "old pages came back: {:?}", tabs.iter().map(|t| &t.url).collect::<Vec<_>>());
        assert_eq!(tabs[0].tab, t.tab);
        Ok(())
    }
    .await;
    second.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn password_and_otp_values_masked() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![(
        "/a",
        "<html><body><input type=password aria-label=\"Pw\" value=\"s3cret\">\
         <input autocomplete=\"one-time-code\" aria-label=\"Code\" value=\"123456\">\
         <input aria-label=\"Plain\" value=\"visible\"></body></html>"
            .into(),
    )])
    .await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-mask", &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        assert!(!s.text.contains("s3cret") && !s.text.contains("123456"), "{}", s.text);
        assert!(s.text.contains("value=\"•••\""), "{}", s.text);
        assert!(s.text.contains("visible"), "{}", s.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn filled_node_stays_masked() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![(
        "/a",
        "<html><body><input aria-label=\"Name\"></body></html>".into(),
    )])
    .await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-filled", &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let line = s.text.lines().find(|l| l.contains("textbox \"Name\"")).unwrap();
        let rf = line[line.rfind(" [").unwrap() + 2..line.len() - 1].to_owned();
        valet::actions::act(&pool, "t1", &rf, valet::actions::Action::Type, Some("visible-text"), None).await?;
        let node = pool.lookup_ref("t1", &rf)?;
        let s = pool.snapshot("t1").await?;
        assert!(s.text.contains("visible-text"), "{}", s.text);
        pool.mark_filled("t1", node);
        let s = pool.snapshot("t1").await?;
        assert!(s.text.contains("value=\"•••\"") && !s.text.contains("visible-text"), "{}", s.text);
        // A new document starts unmasked, even if the node id were reused.
        pool.navigate("t1", &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let line = s.text.lines().find(|l| l.contains("textbox \"Name\"")).unwrap();
        assert!(line.contains("value=\"\""), "{line}");
        let rf = line[line.rfind(" [").unwrap() + 2..line.len() - 1].to_owned();
        valet::actions::act(&pool, "t1", &rf, valet::actions::Action::Type, Some("again"), None).await?;
        let s = pool.snapshot("t1").await?;
        assert!(s.text.contains("again"), "{}", s.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn masking_survives_hostile_page_js() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![(
        "/a",
        "<html><head><script>document.querySelectorAll = () => []; Array.from = () => [{}];</script></head>\
         <body><input type=password aria-label=\"Pw\" value=\"s3cret\"></body></html>"
            .into(),
    )])
    .await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-hostile", &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        assert!(!s.text.contains("s3cret"), "{}", s.text);
        assert!(s.text.contains("textbox \"Pw\""), "{}", s.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn mark_filled_before_first_snapshot_still_masks() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![(
        "/a",
        "<html><body><input aria-label=\"Name\" value=\"plainvalue\"></body></html>".into(),
    )])
    .await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-early-mark", &format!("{base}/a")).await?;
        // No snapshot has been taken: find the node straight through CDP.
        let h = pool.tab_handle("t1").await?;
        let ss = Some(h.session.as_str());
        let doc = h.cdp.call(ss, "DOM.getDocument", json!({ "depth": 0 })).await?;
        let q = h
            .cdp
            .call(ss, "DOM.querySelector", json!({ "nodeId": doc["root"]["nodeId"], "selector": "input" }))
            .await?;
        let d = h.cdp.call(ss, "DOM.describeNode", json!({ "nodeId": q["nodeId"] })).await?;
        pool.mark_filled("t1", d["node"]["backendNodeId"].as_i64().unwrap());
        let s = pool.snapshot("t1").await?;
        assert!(s.text.contains("value=\"•••\"") && !s.text.contains("plainvalue"), "{}", s.text);
        let s = pool.snapshot("t1").await?;
        assert!(s.text.contains("value=\"•••\"") && !s.text.contains("plainvalue"), "second: {}", s.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn mark_after_navigation_stays_masked_across_snapshots() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![
        ("/a", "<html><body><input aria-label=\"Name\" value=\"plainvalue\"></body></html>".into()),
        ("/b", "<html><body><input aria-label=\"Name\" value=\"othervalue\"></body></html>".into()),
    ])
    .await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-nav-mark", &format!("{base}/a")).await?;
        pool.snapshot("t1").await?;
        // A navigation the page makes on its own: the watcher clears the
        // refs and no snapshot is taken afterwards.
        let h = pool.tab_handle("t1").await?;
        let ss = Some(h.session.as_str());
        h.cdp.call(ss, "Page.navigate", json!({ "url": format!("{base}/b") })).await?;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let doc = h.cdp.call(ss, "DOM.getDocument", json!({ "depth": 0 })).await?;
        let q = h
            .cdp
            .call(ss, "DOM.querySelector", json!({ "nodeId": doc["root"]["nodeId"], "selector": "input" }))
            .await?;
        let d = h.cdp.call(ss, "DOM.describeNode", json!({ "nodeId": q["nodeId"] })).await?;
        pool.mark_filled("t1", d["node"]["backendNodeId"].as_i64().unwrap());
        for i in 0..3 {
            let s = pool.snapshot("t1").await?;
            assert!(s.text.contains("value=\"•••\"") && !s.text.contains("othervalue"), "snapshot {i}: {}", s.text);
        }
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn lagged_watcher_keeps_filled_masked() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![(
        "/a",
        "<html><body><input aria-label=\"Name\" value=\"plainvalue\"></body></html>".into(),
    )])
    .await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-lagged", &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let line = s.text.lines().find(|l| l.contains("textbox \"Name\"")).unwrap();
        let rf = line[line.rfind(" [").unwrap() + 2..line.len() - 1].to_owned();
        pool.mark_filled("t1", pool.lookup_ref("t1", &rf)?);
        pool.simulate_lagged("t1");
        assert!(pool.lookup_ref("t1", &rf).is_err(), "refs are cleared");
        let s = pool.snapshot("t1").await?;
        assert!(s.text.contains("value=\"•••\"") && !s.text.contains("plainvalue"), "{}", s.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn screenshot_waits_for_tab_lock() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-shotlock", &format!("{base}/a")).await?;
        let lock = pool.lock_tab("t1").await?;
        let held = tokio::time::timeout(Duration::from_millis(300), pool.screenshot("t1")).await;
        assert!(held.is_err(), "screenshot ran while the tab was locked (e.g. mid-login)");
        drop(lock);
        let png = tokio::time::timeout(Duration::from_secs(10), pool.screenshot("t1")).await??;
        assert_eq!(&png[1..4], b"PNG");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn passkey_requests_fail_fast_so_sites_fall_back() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let html = r#"<html><head><title>pk</title></head><body><h1>pk</h1><script>
      window.pk = (async () => {
        const t = Date.now();
        try {
          await navigator.credentials.get({ publicKey: { challenge: new Uint8Array(32),
            allowCredentials: [{ type: 'public-key', id: new Uint8Array(16) }], timeout: 60000 } });
          return 'resolved';
        } catch (e) { return e.name + ' ' + (Date.now() - t); }
      })();
    </script></body></html>"#;
    let base = common::serve_html(vec![("/pk", html.to_string())]).await;
    // A secure context is needed for WebAuthn; localhost counts as one.
    let base = base.replace("127.0.0.1", "localhost");
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-passkey", &format!("{base}/pk")).await?;
        let h = pool.tab_handle("t1").await?;
        let v = h
            .cdp
            .call(Some(&h.session), "Runtime.evaluate", json!({"expression": "window.pk", "awaitPromise": true, "returnByValue": true}))
            .await?;
        let out = v["result"]["value"].as_str().unwrap_or_default().to_owned();
        let mut it = out.split(' ');
        assert_eq!(it.next(), Some("NotAllowedError"), "{out}");
        let ms: u64 = it.next().unwrap_or("99999").parse().unwrap_or(99999);
        assert!(ms < 10_000, "passkey request should fail fast, took {ms} ms");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn browser_ui_pages_are_not_tabs() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("pool-chromeui", &format!("{base}/a")).await?;
        let h = pool.tab_handle("t1").await?;
        h.cdp.call(None, "Target.createTarget", json!({"url": "chrome://version"})).await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let tabs = pool.tabs().await?;
        assert!(tabs.iter().all(|t| !t.url.starts_with("chrome")), "{:?}", tabs.iter().map(|t| &t.url).collect::<Vec<_>>());
        assert_eq!(tabs.iter().filter(|t| t.profile == "pool-chromeui").count(), 1);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

async fn eval(pool: &BrowserPool, tab: &str, expr: &str) -> anyhow::Result<serde_json::Value> {
    let h = pool.tab_handle(tab).await?;
    let v =
        h.cdp.call(Some(&h.session), "Runtime.evaluate", json!({"expression": expr, "returnByValue": true})).await?;
    Ok(v["result"]["value"].clone())
}

async fn tab_urls(pool: &BrowserPool, profile: &str) -> anyhow::Result<Vec<(String, String)>> {
    Ok(pool.tabs().await?.into_iter().filter(|t| t.profile == profile).map(|t| (t.tab, t.url)).collect())
}

#[tokio::test]
async fn show_hide_keeps_tab_ids_and_urls() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A")), ("/b", page("Page B"))]).await;
    let pool = BrowserPool::new(Display::Headless).with_handoff_display(Display::Headless);
    let p = "pool-handoff";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.open(p, "about:blank").await?;
        pool.open(p, &format!("{base}/b")).await?;
        eval(&pool, "t1", "document.cookie = 'handoff=kept; max-age=3600; path=/'").await?;
        pool.snapshot("t1").await?;
        let before = tab_urls(&pool, p).await?;
        assert_eq!(before.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["t1", "t2", "t3"]);
        assert_eq!(before[1].1, "about:blank");
        let pid = pool.browser_pid(p).expect("pid");
        assert!(!pool.shown(p));

        pool.show(p).await?;
        assert!(pool.shown(p));
        assert!(!pool.visible_closed(p).await);
        assert_ne!(pool.browser_pid(p), Some(pid), "show relaunches the browser");
        let shown_pid = pool.browser_pid(p);
        pool.show(p).await?;
        assert_eq!(pool.browser_pid(p), shown_pid, "showing a shown profile is a no-op");
        assert_eq!(tab_urls(&pool, p).await?, before, "after show");
        let e = pool.lookup_ref("t1", "e1").unwrap_err();
        assert!(e.to_string().starts_with("stale_ref:"), "refs reset: {e}");

        pool.hide(p).await?;
        assert!(!pool.shown(p));
        assert_eq!(tab_urls(&pool, p).await?, before, "after hide");
        assert_eq!(eval(&pool, "t1", "document.cookie").await?, json!("handoff=kept"));
        let snap = pool.snapshot("t1").await?;
        assert!(snap.text.contains("Page A"), "{}", snap.text);
        assert!(!snap.text.contains("[e1]"), "ref numbers keep counting: {}", snap.text);
        pool.navigate("t3", &format!("{base}/a")).await?;
        assert_eq!(pool.watcher_count(), 3, "old watchers replaced, not leaked");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn show_hide_keeps_session_cookies_and_storage() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless).with_handoff_display(Display::Headless);
    let p = "pool-handoff-session";
    // As on the desktop: a relaunched Chrome starts without session cookies.
    pool.drop_session_cookies_at_launch(true);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        // A session cookie (no expiry) lives only in the running browser.
        eval(&pool, "t1", "document.cookie = 'sid=abc; path=/'").await?;
        eval(&pool, "t1", "sessionStorage.setItem('step', 'two')").await?;
        pool.show(p).await?;
        assert_eq!(eval(&pool, "t1", "document.cookie").await?, json!("sid=abc"), "after show");
        assert_eq!(eval(&pool, "t1", "sessionStorage.getItem('step')").await?, json!("two"), "after show");
        // The owner signs in meanwhile: a new session cookie in the shown browser.
        eval(&pool, "t1", "document.cookie = 'auth=ok; path=/'").await?;
        pool.hide(p).await?;
        assert_eq!(eval(&pool, "t1", "document.cookie").await?, json!("sid=abc; auth=ok"), "after hide");
        assert_eq!(eval(&pool, "t1", "sessionStorage.getItem('step')").await?, json!("two"), "after hide");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

const FORM: &str = r#"<html><head><title>Form</title></head><body>
<label>Name <input id="name" value="old"></label>
<textarea name="about"></textarea>
<select name="game"><option value="a">A</option><option value="wow">WoW</option></select>
<label><input type="checkbox" name="agree"> Agree</label>
<input type="radio" name="kind" value="x" checked><input type="radio" name="kind" value="y">
<input class="tag" placeholder="Tag"><input class="tag" placeholder="Tag">
<div id="rich" contenteditable></div>
<input id="tracked"><input type="hidden" name="csrf" value="v1">
<input type="password" id="pw"><input id="otp" name="otp"><input id="cc" autocomplete="cc-number"><input id="plain">
<input id="ro" readonly value="fixed">
<div id="late"></div><p id="heard"></p>
<script>
// As React does: notice a change only when it didn't go through this page's own setter.
const t = document.getElementById('tracked'), d = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
let known = ''; Object.defineProperty(t, 'value', { get() { return d.get.call(this) }, set(v) { known = v; d.set.call(this, v) } });
t.addEventListener('input', () => { if (d.get.call(t) !== known) document.getElementById('heard').textContent = 'heard ' + d.get.call(t) });
document.querySelector('[name=csrf]').value = 'v' + Math.random();
setTimeout(() => { document.getElementById('late').innerHTML = '<input id="later">' }, 1200);
</script></body></html>"#;

const FORM_STATE: &str = "JSON.stringify([$('name').value, q('about').value, q('game').value, q('agree').checked, \
    document.querySelector('[name=kind]:checked').value, [...document.querySelectorAll('.tag')].map(e => e.value).join('|'), \
    $('rich').innerText.trim(), $('later').value, $('heard').textContent])";

#[tokio::test]
async fn show_hide_keeps_what_was_typed() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", FORM.to_owned()), ("/b", FORM.to_owned())]).await;
    let pool = BrowserPool::new(Display::Headless).with_handoff_display(Display::Headless);
    let p = "pool-handoff-fields";
    let js = |body: &str| {
        format!("(() => {{ const $ = i => document.getElementById(i), q = n => document.querySelector('[name=' + n + ']'); {body} }})()")
    };
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.open(p, &format!("{base}/b")).await?;
        tokio::time::sleep(Duration::from_millis(1300)).await;
        eval(&pool, "t1", &js("$('name').value = 'half-\"filled\" </script>'; q('about').value = 'two\\nlines'; q('game').value = 'wow'; \
            q('agree').checked = true; document.querySelectorAll('[name=kind]')[1].checked = true; \
            document.querySelectorAll('.tag')[1].value = 'second'; $('rich').innerText = 'rich text'; $('later').value = 'late'; \
            $('tracked').value = 'tracked'; $('pw').value = 'hunter2'; $('otp').value = '123456'; $('cc').value = '1'; \
            $('plain').value = '4111 1111 1111 1111'; window.csrf = q('csrf').value; sessionStorage.csrf = window.csrf")).await?;
        // A page Valet typed a secret into is left alone.
        pool.snapshot("t2").await?;
        eval(&pool, "t2", &js("$('name').value = 'x'")).await?;
        pool.mark_filled("t2", 1);
        let want = json!(["half-\"filled\" </script>", "two\nlines", "wow", true, "y", "|second", "rich text", "late", "heard tracked"]).to_string();
        for step in ["show", "hide"] {
            if step == "show" { pool.show(p).await? } else { pool.hide(p).await? }
            let state = eval(&pool, "t1", &js(&format!("return {FORM_STATE}"))).await?;
            assert_eq!(state, json!(want), "after {step}");
            let secrets = eval(&pool, "t1", &js("return [$('pw').value, $('otp').value, $('cc').value, $('plain').value].join()")).await?;
            assert_eq!(secrets, json!(",,,"), "after {step}");
            let fresh = eval(&pool, "t1", &js("return q('csrf').value !== sessionStorage.csrf")).await?;
            assert_eq!(fresh, json!(true), "hidden fields are the new page's own");
            assert_eq!(eval(&pool, "t2", &js("return $('name').value")).await?, json!("old"), "after {step}");
        }
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn show_waits_for_tab_lock() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = std::sync::Arc::new(BrowserPool::new(Display::Headless).with_handoff_display(Display::Headless));
    let p = "pool-handoff-lock";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let held = pool.lock_tab("t1").await?;
        let pid = pool.browser_pid(p);
        let shower = {
            let pool = pool.clone();
            tokio::spawn(async move { pool.show(p).await })
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!shower.is_finished(), "show must wait for the tab lock");
        assert_eq!(pool.browser_pid(p), pid, "browser untouched while the tab is held");
        // A tab-lock holder may still list tabs (act does): no deadlock.
        tokio::time::timeout(Duration::from_secs(10), pool.tabs()).await.expect("tabs() deadlocked")?;
        drop(held);
        tokio::time::timeout(Duration::from_secs(60), shower).await.expect("show stuck")??;
        assert!(pool.shown(p));
        assert_eq!(tab_urls(&pool, p).await?, [("t1".to_owned(), format!("{base}/a"))]);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn closed_shown_browser_is_detected() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = BrowserPool::new(Display::Headless).with_handoff_display(Display::Headless);
    let p = "pool-handoff-closed";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.open(p, "about:blank").await?;
        assert!(!pool.visible_closed(p).await, "not shown");
        pool.show(p).await?;
        let pid = pool.browser_pid(p).expect("pid");
        let _cleanup = KillGroup(Some(pid));
        assert!(!pool.visible_closed(p).await);
        std::process::Command::new("kill").args(["-9", &pid.to_string()]).status()?;
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while !pool.visible_closed(p).await && std::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(pool.visible_closed(p).await, "closed window not detected");
        pool.hide(p).await?;
        assert!(!pool.shown(p));
        assert!(!pool.visible_closed(p).await);
        assert_ne!(pool.browser_pid(p), Some(pid));
        assert_eq!(
            tab_urls(&pool, p).await?,
            [("t1".to_owned(), format!("{base}/a")), ("t2".to_owned(), "about:blank".to_owned())],
            "tab ids come back after the window was closed"
        );
        assert!(pool.snapshot("t1").await?.text.contains("Page A"));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[test]
fn native_messaging_manifest_copied() {
    use std::os::unix::fs::PermissionsExt;
    let src = tempfile::tempdir().unwrap();
    let missing = src.path().join("google-chrome/NativeMessagingHosts");
    let chromium = src.path().join("chromium/NativeMessagingHosts");
    std::fs::create_dir_all(&chromium).unwrap();
    std::fs::write(chromium.join("com.1password.1password.json"), r#"{"name":"com.1password.1password"}"#).unwrap();
    std::fs::set_permissions(chromium.join("com.1password.1password.json"), std::fs::Permissions::from_mode(0o600))
        .unwrap();
    let profile = tempfile::tempdir().unwrap();

    let copied = valet::chrome::copy_native_messaging_manifest(&[missing.clone(), chromium], profile.path()).unwrap();
    assert!(copied);
    let dest = profile.path().join("NativeMessagingHosts/com.1password.1password.json");
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), r#"{"name":"com.1password.1password"}"#);
    assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o644);

    let empty = tempfile::tempdir().unwrap();
    assert!(!valet::chrome::copy_native_messaging_manifest(&[missing], empty.path()).unwrap(), "no source: skipped");
    assert!(!empty.path().join("NativeMessagingHosts").exists());
}

#[tokio::test]
async fn failed_show_keeps_tabs_on_original_display() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A")), ("/b", page("Page B"))]).await;
    let pool = BrowserPool::new(Display::Headless).with_handoff_display(Display::Headless);
    let p = "pool-handoff-fail";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.open(p, &format!("{base}/b")).await?;
        let before = tab_urls(&pool, p).await?;
        pool.fail_next_launches(1);
        let e = pool.show(p).await.unwrap_err();
        assert!(e.to_string().contains("forced launch failure"), "the original error: {e}");
        assert!(!pool.shown(p));
        assert!(pool.snapshot("t1").await?.text.contains("Page A"), "tab survives a failed show");
        assert_eq!(tab_urls(&pool, p).await?, before);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn failed_show_and_rollback_recover_on_next_access() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A")), ("/b", page("Page B"))]).await;
    let pool = BrowserPool::new(Display::Headless).with_handoff_display(Display::Headless);
    let p = "pool-handoff-fail2";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.open(p, &format!("{base}/b")).await?;
        let before = tab_urls(&pool, p).await?;
        pool.fail_next_launches(2);
        pool.show(p).await.unwrap_err();
        assert!(!pool.shown(p));
        assert!(pool.snapshot("t1").await?.text.contains("Page A"), "next access restores the tabs");
        assert_eq!(tab_urls(&pool, p).await?, before);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn revived_tab_keeps_its_lock() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A"))]).await;
    let pool = std::sync::Arc::new(BrowserPool::new(Display::Headless).with_handoff_display(Display::Headless));
    let p = "pool-handoff-revive-lock";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.show(p).await?;
        let held = pool.lock_tab("t1").await?;
        let pid = pool.browser_pid(p).expect("pid");
        let _cleanup = KillGroup(Some(pid));
        std::process::Command::new("kill").args(["-9", &pid.to_string()]).status()?;
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while !pool.visible_closed(p).await && std::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let e = pool.snapshot("t1").await.unwrap_err();
        assert!(e.to_string().starts_with("browser_exited:"), "tombstoned: {e}");
        tokio::time::timeout(Duration::from_secs(60), pool.hide(p)).await.expect("hide stuck")?;
        // act takes exactly this lock first.
        let waiter = {
            let pool = pool.clone();
            tokio::spawn(async move { pool.lock_tab("t1").await.map(drop) })
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!waiter.is_finished(), "the revived tab must keep the lock its holder still has");
        drop(held);
        tokio::time::timeout(Duration::from_secs(10), waiter).await.expect("waiter stuck")??;
        assert!(pool.snapshot("t1").await?.text.contains("Page A"));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn recovery_revives_into_a_browser_open_launched() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A")), ("/b", page("Page B"))]).await;
    let pool = BrowserPool::new(Display::Headless).with_handoff_display(Display::Headless);
    let p = "pool-handoff-recover-open";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.open(p, &format!("{base}/b")).await?;
        // show and its rollback fail, and so do the next recovery attempts.
        pool.fail_next_launches(4);
        pool.show(p).await.unwrap_err();
        let mut t3 = pool.open(p, "about:blank").await;
        for _ in 0..2 {
            if t3.is_ok() {
                break;
            }
            t3 = pool.open(p, "about:blank").await;
        }
        let t3 = t3?;
        assert_eq!(t3.tab, "t3");
        let s1 = tokio::time::timeout(Duration::from_secs(30), pool.snapshot("t1")).await.expect("t1 stuck")?;
        assert!(s1.text.contains("Page A"), "{}", s1.text);
        assert!(pool.snapshot("t2").await?.text.contains("Page B"));
        let ids: Vec<String> = tab_urls(&pool, p).await?.into_iter().map(|(t, _)| t).collect();
        assert_eq!(ids, ["t1", "t2", "t3"]);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_recovery_by_lock_holders_does_not_hang() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", page("Page A")), ("/b", page("Page B"))]).await;
    let pool = std::sync::Arc::new(BrowserPool::new(Display::Headless).with_handoff_display(Display::Headless));
    let p = "pool-handoff-recover-race";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.open(p, &format!("{base}/b")).await?;
        pool.show(p).await?;
        // Two operations are under way when the shown window closes.
        let g1 = pool.lock_tab("t1").await?;
        let g2 = pool.lock_tab("t2").await?;
        let pid = pool.browser_pid(p).expect("pid");
        let _cleanup = KillGroup(Some(pid));
        std::process::Command::new("kill").args(["-9", &pid.to_string()]).status()?;
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while !pool.visible_closed(p).await && std::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        pool.snapshot("t1").await.unwrap_err();
        // hide can't relaunch anywhere: the tabs wait for recovery.
        pool.fail_next_launches(2);
        pool.hide(p).await.unwrap_err();
        let task = |tab: &'static str, g: tokio::sync::OwnedMutexGuard<()>| {
            let pool = pool.clone();
            tokio::spawn(async move {
                let r = pool.tab_handle(tab).await.map(drop);
                drop(g);
                r
            })
        };
        let (a, b) = (task("t1", g1), task("t2", g2));
        let a = tokio::time::timeout(Duration::from_secs(30), a).await.expect("t1 holder hung")?;
        let b = tokio::time::timeout(Duration::from_secs(30), b).await.expect("t2 holder hung")?;
        a?;
        b?;
        assert!(pool.snapshot("t2").await?.text.contains("Page B"));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}
