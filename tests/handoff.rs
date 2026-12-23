mod common;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use valet::chrome::Display;
use valet::handoff::wait_human;
use valet::notify::Notifier;
use valet::pool::BrowserPool;

struct Rig {
    dir: tempfile::TempDir,
    bin: PathBuf,
}

impl Rig {
    fn new(reply: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake-notify");
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-notify"), &bin).unwrap();
        std::fs::write(dir.path().join("reply"), reply).unwrap();
        Rig { dir, bin }
    }
    fn notifier(&self) -> Notifier {
        Notifier::with_binary(self.bin.clone())
    }
    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
    }
}

struct KillGroup(Option<u32>);
impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(p) = self.0 {
            let _ = std::process::Command::new("kill").args(["-9", &p.to_string()]).status();
        }
    }
}

fn pool() -> Arc<BrowserPool> {
    Arc::new(BrowserPool::new(Display::Headless).with_handoff_display(Display::Headless))
}

const PAGE: &str = "<html><head><title>Page A</title></head><body><h1>Page A</h1></body></html>";

#[tokio::test]
async fn done_action_returns_done_and_hides() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let rig = Rig::new("done");
    let p = "ho-done";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let res = wait_human(&pool, &rig.notifier(), "t1", "Approve the passkey", Duration::from_secs(20)).await?;
        assert_eq!(res.outcome, "done");
        assert!(res.notified);
        assert!(res.warning.is_none());
        assert_eq!(res.url, format!("{base}/a"));
        assert_eq!(res.title, "Page A");
        assert!(!pool.shown(p), "hidden again");
        let log = rig.log();
        assert!(log.contains("Valet needs you"), "{log}");
        assert!(log.contains("Approve the passkey"), "{log}");
        assert!(log.contains("127.0.0.1: Page A"), "{log}");
        assert!(log.contains("-A done=Done"), "{log}");
        assert!(pool.snapshot("t1").await?.text.contains("Page A"));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn closing_window_counts_as_done() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let rig = Rig::new("sleep:60");
    let p = "ho-closed";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.open(p, "about:blank").await?;
        let n = rig.notifier();
        let (pl, nn) = (pool.clone(), n.clone());
        let task = tokio::spawn(async move { wait_human(&pl, &nn, "t1", "2FA", Duration::from_secs(60)).await });
        let end = Instant::now() + Duration::from_secs(15);
        while !pool.shown(p) && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(pool.shown(p), "never shown");
        let pid = pool.browser_pid(p).expect("pid");
        let _cleanup = KillGroup(Some(pid));
        std::process::Command::new("kill").args(["-9", &pid.to_string()]).status()?;
        let res = tokio::time::timeout(Duration::from_secs(30), task).await???;
        assert_eq!(res.outcome, "closed");
        assert!(!pool.shown(p));
        let ids: Vec<String> = pool.tabs().await?.into_iter().map(|t| t.tab).collect();
        assert_eq!(ids, ["t1", "t2"], "tab ids intact");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn times_out_and_hides() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let rig = Rig::new("sleep:60");
    let p = "ho-timeout";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let t = Instant::now();
        let res = wait_human(&pool, &rig.notifier(), "t1", "decide", Duration::from_secs(2)).await?;
        assert_eq!(res.outcome, "timeout");
        assert!(t.elapsed() >= Duration::from_secs(2));
        assert!(!pool.shown(p));
        assert!(pool.snapshot("t1").await?.text.contains("Page A"));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn no_notifier_still_waits_for_the_window() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let p = "ho-nonotify";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let t = Instant::now();
        let res = wait_human(&pool, &Notifier::disabled(), "t1", "x", Duration::from_secs(2)).await?;
        assert_eq!(res.outcome, "timeout");
        assert!(!res.notified, "no notification could be shown");
        assert!(t.elapsed() >= Duration::from_secs(2), "waited, not returned at once");
        assert!(!pool.shown(p));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn unknown_tab_is_an_error() {
    common::test_home();
    let pool = pool();
    let e = wait_human(&pool, &Notifier::disabled(), "t9", "x", Duration::from_secs(1)).await.unwrap_err();
    assert!(e.to_string().starts_with("unknown_tab:"), "{e}");
}

#[tokio::test]
async fn concurrent_waits_serialize() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let rig = Rig::new("done");
    let p = "ho-serial";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.open(p, &format!("{base}/a")).await?;
        let n = rig.notifier();
        let go = |tab: &'static str| {
            let (pl, nn) = (pool.clone(), n.clone());
            tokio::spawn(async move { wait_human(&pl, &nn, tab, "go", Duration::from_secs(30)).await })
        };
        let (a, b) = (go("t1"), go("t2"));
        let (a, b) = (a.await??, b.await??);
        assert_eq!((a.outcome.as_str(), b.outcome.as_str()), ("done", "done"));
        let asked = rig.log().lines().count();
        assert_eq!(asked, 1, "the second waiter reuses the first's answer: {}", rig.log());
        assert!(!pool.shown(p));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn sequential_waits_each_ask_and_show() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let rig = Rig::new("done");
    let p = "ho-sequential";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let first = wait_human(&pool, &rig.notifier(), "t1", "Enter the 2FA code", Duration::from_secs(20)).await?;
        let pid1 = pool.browser_pid(p);
        let second = wait_human(&pool, &rig.notifier(), "t1", "Approve the passkey", Duration::from_secs(20)).await?;
        assert_eq!((first.outcome.as_str(), second.outcome.as_str()), ("done", "done"));
        let log = rig.log();
        assert_eq!(log.lines().count(), 2, "{log}");
        assert!(log.contains("Approve the passkey"), "{log}");
        assert_ne!(pool.browser_pid(p), pid1, "second call showed the window again");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn waited_tab_is_brought_to_front() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned()), ("/b", PAGE.replace("Page A", "Page B"))]).await;
    let pool = pool();
    let rig = Rig::new("sleep:60");
    let p = "ho-front";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.open(p, &format!("{base}/b")).await?;
        let (pl, n) = (pool.clone(), rig.notifier());
        let task = tokio::spawn(async move { wait_human(&pl, &n, "t2", "look", Duration::from_secs(60)).await });
        let end = Instant::now() + Duration::from_secs(20);
        while !pool.shown(p) && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(pool.shown(p), "never shown");
        // The owner must see the tab the agent asked about, not the first
        // one. (Headless pages all report "visible", so this reads which
        // target Valet last brought to front.)
        let end = Instant::now() + Duration::from_secs(5);
        while pool.front_tab(p).as_deref() != Some("t2") && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(pool.front_tab(p).as_deref(), Some("t2"), "t2 brought to front");
        task.abort();
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

async fn eval(pool: &BrowserPool, tab: &str, expr: &str) -> anyhow::Result<serde_json::Value> {
    let h = pool.tab_handle(tab).await?;
    let v = h
        .cdp
        .call(Some(&h.session), "Runtime.evaluate", serde_json::json!({"expression": expr, "returnByValue": true}))
        .await?;
    Ok(v["result"]["value"].clone())
}

#[tokio::test]
async fn session_cookie_survives_closing_the_window() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    // As on the desktop: a relaunched Chrome starts without session cookies.
    pool.drop_session_cookies_at_launch(true);
    let rig = Rig::new("sleep:60");
    let p = "ho-closed-cookie";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let (pl, n) = (pool.clone(), rig.notifier());
        let task = tokio::spawn(async move { wait_human(&pl, &n, "t1", "2FA", Duration::from_secs(60)).await });
        let end = Instant::now() + Duration::from_secs(15);
        while !pool.shown(p) && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(pool.shown(p), "never shown");
        // The owner signs in (a session cookie), then closes the window.
        eval(&pool, "t1", "document.cookie = 'auth=ok; path=/'").await?;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let pid = pool.browser_pid(p).expect("pid");
        let _cleanup = KillGroup(Some(pid));
        std::process::Command::new("kill").args(["-9", &pid.to_string()]).status()?;
        let res = tokio::time::timeout(Duration::from_secs(30), task).await???;
        assert_eq!(res.outcome, "closed");
        assert_eq!(eval(&pool, "t1", "document.cookie").await?, "auth=ok", "signed in after the window closed");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

async fn wait_shown(pool: &BrowserPool, p: &str) {
    let end = Instant::now() + Duration::from_secs(20);
    while !pool.shown(p) && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(pool.shown(p), "never shown");
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.contains(") Z "))
}

#[tokio::test]
async fn dismissed_notification_is_reported() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let rig = Rig::new("");
    // No reply file: the fake exits without a choice (dismissed).
    std::fs::remove_file(rig.dir.path().join("reply")).unwrap();
    let p = "ho-dismissed";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let res = wait_human(&pool, &rig.notifier(), "t1", "x", Duration::from_secs(2)).await?;
        assert_eq!(res.outcome, "timeout");
        assert!(!res.notified, "dismissed: no Done button left");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn dropped_wait_hides_and_stops_asking() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let rig = Rig::new("sleep:60");
    let p = "ho-dropped";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let (pl, n) = (pool.clone(), rig.notifier());
        let task = tokio::spawn(async move { wait_human(&pl, &n, "t1", "2FA", Duration::from_secs(60)).await });
        wait_shown(&pool, p).await;
        let pid_file = rig.dir.path().join("pid");
        let end = Instant::now() + Duration::from_secs(10);
        while !pid_file.exists() && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let notify_pid: u32 = std::fs::read_to_string(&pid_file)?.trim().parse()?;
        // The caller gives up (an agent cancelled the call).
        task.abort();
        let end = Instant::now() + Duration::from_secs(20);
        while pool.shown(p) && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!pool.shown(p), "hidden again after the caller gave up");
        assert!(!alive(notify_pid), "the notification went away too");
        assert!(pool.snapshot("t1").await?.text.contains("Page A"));
        // The next handoff isn't blocked by the abandoned one.
        std::fs::write(rig.dir.path().join("reply"), "done")?;
        let res = tokio::time::timeout(
            Duration::from_secs(30),
            wait_human(&pool, &rig.notifier(), "t1", "again", Duration::from_secs(20)),
        )
        .await??;
        assert_eq!(res.outcome, "done");
        assert!(!pool.shown(p));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn wait_dropped_while_showing_still_hides() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let rig = Rig::new("sleep:60");
    let p = "ho-dropped-early";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let (pl, n) = (pool.clone(), rig.notifier());
        let task = tokio::spawn(async move { wait_human(&pl, &n, "t1", "2FA", Duration::from_secs(60)).await });
        // Mid-relaunch, before the window is up.
        tokio::time::sleep(Duration::from_millis(150)).await;
        task.abort();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let end = Instant::now() + Duration::from_secs(30);
        while pool.shown(p) && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!pool.shown(p), "not left shown");
        let ids: Vec<String> = pool.tabs().await?.into_iter().map(|t| t.tab).collect();
        assert_eq!(ids, ["t1"]);
        assert!(pool.snapshot("t1").await?.text.contains("Page A"));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn failed_hide_still_returns_the_outcome() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let rig = Rig::new("sleep:60");
    let p = "ho-hide-fails";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let (pl, n) = (pool.clone(), rig.notifier());
        let task = tokio::spawn(async move { wait_human(&pl, &n, "t1", "x", Duration::from_secs(3)).await });
        wait_shown(&pool, p).await;
        // The hide's launch and its fallback both fail.
        pool.fail_next_launches(2);
        let res = tokio::time::timeout(Duration::from_secs(30), task).await???;
        assert_eq!(res.outcome, "timeout");
        let w = res.warning.expect("warning");
        assert!(w.contains("couldn't be put back out of sight"), "{w}");
        // The tab comes back on the next access.
        assert!(pool.snapshot("t1").await?.text.contains("Page A"));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

/// Click near the bottom-right corner of t1 the way a person would (a
/// trusted input event), where the Done bar sits.
async fn click_corner(pool: &BrowserPool) -> anyhow::Result<()> {
    let h = pool.tab_handle("t1").await?;
    let v = h
        .cdp
        .call(Some(&h.session), "Runtime.evaluate", serde_json::json!({"expression": "[innerWidth, innerHeight]", "returnByValue": true}))
        .await?;
    let (w, ht) = (v["result"]["value"][0].as_f64().unwrap_or(0.0), v["result"]["value"][1].as_f64().unwrap_or(0.0));
    let (x, y) = (w - 60.0, ht - 34.0);
    for kind in ["mouseMoved", "mousePressed", "mouseReleased"] {
        let mut p = serde_json::json!({"type": kind, "x": x, "y": y});
        if kind != "mouseMoved" {
            p["button"] = "left".into();
            p["clickCount"] = 1.into();
        }
        h.cdp.call(Some(&h.session), "Input.dispatchMouseEvent", p).await?;
    }
    Ok(())
}

#[tokio::test]
async fn done_bar_click_finishes_handoff() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let rig = Rig::new("sleep:60"); // the notification is never answered
    let p = "ho-bar";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let n = Arc::new(rig.notifier());
        let w = {
            let (pool, n) = (pool.clone(), n.clone());
            tokio::spawn(async move { wait_human(&pool, &n, "t1", "Check the bar", Duration::from_secs(40)).await })
        };
        let start = Instant::now();
        while !w.is_finished() && start.elapsed() < Duration::from_secs(25) {
            if pool.shown(p) {
                let _ = click_corner(&pool).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let res = tokio::time::timeout(Duration::from_secs(10), w).await???;
        assert_eq!(res.outcome, "done", "the Done bar should end the handoff");
        assert!(!pool.shown(p));
        let log = rig.log();
        assert!(log.contains("Done"), "{log}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn page_script_cannot_press_done_bar() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let base = common::serve_html(vec![("/a", PAGE.to_owned())]).await;
    let pool = pool();
    let rig = Rig::new("sleep:60");
    let p = "ho-bar-forge";
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let n = Arc::new(rig.notifier());
        let w = {
            let (pool, n) = (pool.clone(), n.clone());
            tokio::spawn(async move { wait_human(&pool, &n, "t1", "Forge test", Duration::from_secs(8)).await })
        };
        let start = Instant::now();
        while !pool.shown(p) && start.elapsed() < Duration::from_secs(20) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        // The page tries every way it can to press Done for the owner.
        let h = pool.tab_handle("t1").await?;
        let forge = "setInterval(() => { for (const e of document.querySelectorAll('*')) { e.click && e.click(); \
            e.dispatchEvent(new MouseEvent('click', {bubbles: true, composed: true})); \
            if (e.shadowRoot) for (const b of e.shadowRoot.querySelectorAll('button')) b.click(); } \
            globalThis.__valetDone = true; }, 100); 1";
        h.cdp.call(Some(&h.session), "Runtime.evaluate", serde_json::json!({"expression": forge})).await?;
        let res = tokio::time::timeout(Duration::from_secs(30), w).await???;
        assert_eq!(res.outcome, "timeout", "page script must not be able to press Done");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}
