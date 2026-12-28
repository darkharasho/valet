mod common;
use valet::actions::{Action, Confirm, act};
use valet::chrome::Display;
use valet::notify::Notifier;
use valet::pool::BrowserPool;

fn find_ref(snap: &str, needle: &str) -> String {
    let line = snap.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no '{needle}' in:\n{snap}"));
    let i = line.rfind(" [").unwrap();
    line[i + 2..line.len() - 1].to_owned()
}

macro_rules! setup {
    ($profile:expr, $pages:expr) => {{
        if common::chrome_or_skip().is_none() {
            return;
        }
        common::test_home();
        let base = common::serve_html($pages).await;
        let pool = BrowserPool::new(Display::Headless);
        (base, pool, $profile)
    }};
}

#[tokio::test]
async fn click_link_navigates() {
    let (base, pool, p) = setup!(
        "act-click",
        vec![
            ("/a", "<html><body><h1>Page A</h1><a href=\"/b\">Docs</a></body></html>".into()),
            ("/b", "<html><body><h1>Page B</h1></body></html>".into()),
        ]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let res = act(&pool, "t1", &find_ref(&s.text, "link \"Docs\""), Action::Click, None, None).await?;
        assert!(res.url.ends_with("/b"), "{}", res.url);
        assert!(res.diff.contains("+ - heading \"Page B\""), "{}", res.diff);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn type_and_select() {
    let (base, pool, p) = setup!(
        "act-type",
        vec![(
            "/a",
            "<html><body><input aria-label=\"Name\" value=\"old\"><select aria-label=\"Country\"><option>USA</option><option>Canada</option></select></body></html>".into()
        )]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let t = find_ref(&s.text, "textbox \"Name\"");
        let c = find_ref(&s.text, "combobox \"Country\"");
        let res = act(&pool, "t1", &t, Action::Type, Some("hello"), None).await?;
        assert!(res.diff.contains("value=\"hello\""), "{}", res.diff);
        let res = act(&pool, "t1", &c, Action::Select, Some("Canada"), None).await?;
        assert!(res.diff.contains("value=\"Canada\""), "{}", res.diff);
        let e = act(&pool, "t1", &c, Action::Select, Some("Mars"), None).await.unwrap_err();
        assert!(e.to_string().starts_with("bad_request: no option \"Mars\""), "{e}");
        let e = act(&pool, "t1", &t, Action::Type, None, None).await.unwrap_err();
        assert!(e.to_string().starts_with("bad_request:"), "{e}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn alert_is_dismissed() {
    let (base, pool, p) = setup!(
        "act-alert",
        vec![("/a", "<html><body><button onclick=\"alert('hi')\">Go</button></body></html>".into())]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let res = act(&pool, "t1", &find_ref(&s.text, "button \"Go\""), Action::Click, None, None).await?;
        let d = res.dialog.expect("dialog");
        assert_eq!((d.kind.as_str(), d.message.as_str(), d.accepted), ("alert", "hi", true));
        tokio::time::timeout(std::time::Duration::from_secs(5), pool.snapshot("t1")).await??;
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn confirm_is_cancelled() {
    let (base, pool, p) = setup!(
        "act-confirm",
        vec![(
            "/a",
            "<html><body><h1 id=\"r\">none</h1><button onclick=\"document.getElementById('r').textContent=String(confirm('sure?'))\">Go</button></body></html>".into()
        )]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let res = act(&pool, "t1", &find_ref(&s.text, "button \"Go\""), Action::Click, None, None).await?;
        let d = res.dialog.expect("dialog");
        assert_eq!((d.kind.as_str(), d.accepted), ("confirm", false));
        assert!(res.diff.contains("heading \"false\""), "{}", res.diff);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn stale_and_unknown_ref() {
    let (base, pool, p) = setup!(
        "act-stale",
        vec![
            ("/a", "<html><body><h1>Page A</h1><a href=\"/b\">Docs</a></body></html>".into()),
            ("/b", "<html><body><h1>Page B</h1><a href=\"/a\">Back</a></body></html>".into()),
        ]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let link = find_ref(&s.text, "link \"Docs\"");
        pool.navigate("t1", &format!("{base}/b")).await?;
        let e = act(&pool, "t1", &link, Action::Click, None, None).await.unwrap_err();
        assert!(e.to_string().starts_with("stale_ref:"), "{e}");
        let e = act(&pool, "t1", "e999", Action::Click, None, None).await.unwrap_err();
        assert!(e.to_string().starts_with("stale_ref:"), "{e}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn target_blank_opens_tab() {
    let (base, pool, p) = setup!(
        "act-blank",
        vec![
            ("/a", "<html><body><a href=\"/b\" target=\"_blank\">New</a></body></html>".into()),
            ("/b", "<html><body><h1>Page B</h1></body></html>".into()),
        ]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let res = act(&pool, "t1", &find_ref(&s.text, "link \"New\""), Action::Click, None, None).await?;
        assert_eq!(res.opened_tabs, vec!["t2".to_string()]);
        assert!(pool.tabs().await?.iter().any(|t| t.tab == "t2"));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn upload_and_scroll() {
    let (base, pool, p) = setup!(
        "act-upload",
        vec![(
            "/a",
            "<html><body><input type=\"file\" id=\"f\"><div style=\"height:3000px\"></div><button>Bottom</button></body></html>".into()
        )]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let f = s.text.lines().find(|l| l.contains("[e") && !l.contains("Bottom")).map(|l| l[l.rfind(" [").unwrap() + 2..l.len() - 1].to_owned());
        let f = f.expect("file input ref");
        let e = act(&pool, "t1", &f, Action::Upload, Some("/nonexistent"), None).await.unwrap_err();
        assert!(e.to_string().starts_with("bad_request:"), "{e}");
        // Relative paths would resolve against the daemon's cwd: refused,
        // even when such a file exists there.
        assert!(std::path::Path::new("Cargo.toml").is_file());
        let e = act(&pool, "t1", &f, Action::Upload, Some("Cargo.toml"), None).await.unwrap_err();
        assert_eq!(e.to_string(), "bad_request: upload path must be absolute");
        let tmp = tempfile::NamedTempFile::new()?;
        act(&pool, "t1", &f, Action::Upload, Some(tmp.path().to_str().unwrap()), None).await?;
        let b = find_ref(&s.text, "button \"Bottom\"");
        act(&pool, "t1", &b, Action::Scroll, None, None).await?;
        act(&pool, "t1", &b, Action::Scroll, Some("down"), None).await?;
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn upload_through_a_button() {
    let (base, pool, p) = setup!(
        "act-upload-button",
        vec![(
            "/a",
            "<html><body><h1 id=\"r\">none</h1><input type=\"file\" id=\"f\" style=\"display:none\">\
             <button onclick=\"document.getElementById('f').click()\">Choose File</button>\
             <button id=\"d\">Detached</button><button>Nothing</button><script>\
             const show = i => document.getElementById('r').textContent = i.files[0].name;\
             document.getElementById('f').onchange = e => show(e.target);\
             document.getElementById('d').onclick = () => setTimeout(() => { const i = document.createElement('input');\
             i.type = 'file'; i.onchange = () => show(i); i.click(); }, 200);</script></body></html>".into()
        )]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let dir = tempfile::tempdir()?;
        for (button, name) in [("Choose File", "one.zip"), ("Detached", "two.zip")] {
            let file = dir.path().join(name);
            std::fs::write(&file, "x")?;
            let b = find_ref(&s.text, &format!("button \"{button}\""));
            let res = act(&pool, "t1", &b, Action::Upload, file.to_str(), None).await?;
            assert!(res.diff.contains(name), "{button}: {}", res.diff);
        }
        let b = find_ref(&s.text, "button \"Nothing\"");
        let file = dir.path().join("one.zip");
        let e = act(&pool, "t1", &b, Action::Upload, file.to_str(), None).await.unwrap_err();
        assert!(e.to_string().starts_with("bad_request: clicking this didn't open a file picker"), "{e}");
        // The click still asks first when the button looks risky.
        let confirm = Confirm::new(std::sync::Arc::new(Notifier::disabled()), &["choose file".to_owned()]);
        let b = find_ref(&s.text, "button \"Choose File\"");
        let e = act(&pool, "t1", &b, Action::Upload, file.to_str(), Some(&confirm)).await.unwrap_err();
        assert!(e.to_string().starts_with("declined:"), "{e}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn covered_click_fails() {
    let (base, pool, p) = setup!(
        "act-covered",
        vec![(
            "/a",
            "<html><body><h1 id=\"r\">none</h1><button onclick=\"document.getElementById('r').textContent='clicked'\">Go</button>\
             <div id=\"ov\" class=\"shade\" style=\"position:fixed;inset:0;background:#0001\"></div></body></html>".into()
        )]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let e = act(&pool, "t1", &find_ref(&s.text, "button \"Go\""), Action::Click, None, None).await.unwrap_err();
        assert!(e.to_string().starts_with("bad_request: element is covered by div#ov"), "{e}");
        let s2 = pool.snapshot("t1").await?;
        assert!(s2.text.contains("heading \"none\""), "{}", s2.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn type_replaces_contenteditable() {
    let (base, pool, p) = setup!(
        "act-editable",
        vec![("/a", "<html><body><div id=\"c\" contenteditable=\"true\" role=\"textbox\" aria-label=\"Ed\">old</div></body></html>".into())]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        act(&pool, "t1", &find_ref(&s.text, "textbox \"Ed\""), Action::Type, Some("new"), None).await?;
        let h = pool.tab_handle("t1").await?;
        let v = h
            .cdp
            .call(Some(&h.session), "Runtime.evaluate", serde_json::json!({"expression":"document.getElementById('c').textContent","returnByValue":true}))
            .await?;
        assert_eq!(v["result"]["value"], "new");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn act_after_js_navigation_is_stale() {
    let (base, pool, p) = setup!(
        "act-jsnav",
        vec![
            ("/a", "<html><body><a href=\"/b\">Docs</a></body></html>".into()),
            ("/b", "<html><body><a href=\"/a\">Back</a></body></html>".into()),
        ]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let link = find_ref(&s.text, "link \"Docs\"");
        // A late watcher: refs stay in the map after the page navigates.
        pool.pause_watcher("t1", true);
        let h = pool.tab_handle("t1").await?;
        let ev = |e: &str| serde_json::json!({"expression": e, "returnByValue": true});
        h.cdp.call(Some(&h.session), "Runtime.evaluate", ev("setTimeout(()=>location.href='/b',0)")).await?;
        for _ in 0..50 {
            let v = h.cdp.call(Some(&h.session), "Runtime.evaluate", ev("location.pathname")).await?;
            if v["result"]["value"] == "/b" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        // The map still resolves the ref; only the loaderId check can stop it.
        assert!(pool.lookup_ref("t1", &link).is_ok());
        let e = act(&pool, "t1", &link, Action::Click, None, None).await.unwrap_err();
        assert!(e.to_string().starts_with("stale_ref:"), "{e}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn click_inside_shadow_root() {
    let (base, pool, p) = setup!(
        "act-shadow",
        vec![(
            "/a",
            "<html><body><h1 id=\"r\">none</h1><div id=\"host\"></div><script>\
             const s = document.getElementById('host').attachShadow({mode:'open'});\
             s.innerHTML = '<button id=\"b\">Shadow</button>';\
             s.getElementById('b').addEventListener('click', () => { document.getElementById('r').textContent = 'shadow-clicked'; });\
             </script></body></html>".into()
        )]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let res = act(&pool, "t1", &find_ref(&s.text, "button \"Shadow\""), Action::Click, None, None).await?;
        assert!(res.diff.contains("shadow-clicked"), "{}", res.diff);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn dialogs_on_load_are_dismissed_and_reported() {
    let (base, pool, p) = setup!(
        "act-load-alert",
        vec![
            ("/a", "<html><body><h1>A</h1><script>alert('loaded')</script></body></html>".into()),
            ("/b", "<html><body><h1>B</h1><script>confirm('sure?')</script></body></html>".into()),
            ("/c", "<html><body><h1>C</h1><script>setTimeout(() => alert('later'), 1500)</script></body></html>".into()),
        ]
    );
    let r: anyhow::Result<()> = async {
        let quick = std::time::Duration::from_secs(10);
        let info = tokio::time::timeout(quick, pool.open(p, &format!("{base}/a"))).await??;
        assert_eq!(info.dialogs.len(), 1, "{info:?}");
        assert_eq!((info.dialogs[0].kind.as_str(), info.dialogs[0].message.as_str(), info.dialogs[0].accepted), ("alert", "loaded", true));
        let snap = tokio::time::timeout(quick, pool.navigate("t1", &format!("{base}/b"))).await??;
        let lines: Vec<&str> = snap.text.lines().collect();
        assert!(lines[0].starts_with("# Page content from"), "{}", snap.text);
        assert_eq!(lines[1], "# Dialog dismissed: confirm \"sure?\"", "{}", snap.text);
        assert!(snap.text.contains("heading \"B\""), "{}", snap.text);
        // Reported once.
        let again = tokio::time::timeout(quick, pool.snapshot("t1")).await??;
        assert!(!again.text.contains("# Dialog"), "{}", again.text);
        // A timer alert between calls shows up in the next snapshot.
        let snap = tokio::time::timeout(quick, pool.navigate("t1", &format!("{base}/c"))).await??;
        assert!(!snap.text.contains("# Dialog"), "{}", snap.text);
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        assert!(tokio::time::timeout(quick, pool.tabs()).await??.iter().any(|t| t.tab == "t1"));
        let snap = tokio::time::timeout(quick, pool.snapshot("t1")).await??;
        assert!(snap.text.contains("# Dialog dismissed: alert \"later\""), "{}", snap.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn beforeunload_does_not_block_navigation() {
    let (base, pool, p) = setup!(
        "act-beforeunload",
        vec![
            (
                "/a",
                "<html><body><input aria-label=\"Draft\"><script>addEventListener('beforeunload', e => { e.preventDefault(); e.returnValue = ''; })</script></body></html>".into()
            ),
            ("/b", "<html><body><h1>Left</h1></body></html>".into()),
        ]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        // Clicking and typing give the page the user activation that
        // beforeunload prompts need.
        let draft = find_ref(&s.text, "textbox \"Draft\"");
        act(&pool, "t1", &draft, Action::Click, None, None).await?;
        act(&pool, "t1", &draft, Action::Type, Some("unsaved"), None).await?;
        let started = std::time::Instant::now();
        let snap = tokio::time::timeout(std::time::Duration::from_secs(15), pool.navigate("t1", &format!("{base}/b"))).await??;
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "slow: {:?}", started.elapsed());
        assert!(snap.text.contains("heading \"Left\""), "{}", snap.text);
        assert!(snap.text.contains("# Dialog dismissed: beforeunload"), "{}", snap.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn busy_tab_does_not_stall_tabs() {
    let (base, pool, p) = setup!(
        "act-busy",
        vec![
            ("/a", "<html><head><title>Fine</title></head><body>ok</body></html>".into()),
            ("/busy", "<html><head><title>Busy</title></head><body><script>setTimeout(() => { for (;;) {} }, 2000)</script></body></html>".into()),
        ]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        pool.open(p, &format!("{base}/busy")).await?;
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        let started = std::time::Instant::now();
        let tabs = pool.tabs().await?;
        assert!(started.elapsed() < std::time::Duration::from_secs(8), "tabs() took {:?}", started.elapsed());
        assert_eq!(tabs.len(), 2, "{tabs:?}");
        assert_eq!(tabs[0].title, "Fine");
        assert!(tabs[1].url.ends_with("/busy"), "{tabs:?}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn tab_lock_serializes() {
    let (base, pool, p) = setup!(
        "act-lock",
        vec![("/a", "<html><body><button>Go</button></body></html>".into())]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let b = find_ref(&s.text, "button \"Go\"");
        let guard = pool.lock_tab("t1").await?;
        let mut fut = Box::pin(act(&pool, "t1", &b, Action::Click, None, None));
        let early = tokio::time::timeout(std::time::Duration::from_millis(300), &mut fut).await;
        assert!(early.is_err(), "act ran while the tab was locked");
        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(20), fut).await??;
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn act_type_tolerates_wrapper_focus() {
    let (base, pool, p) = setup!(
        "act-wrapper",
        vec![(
            "/a",
            "<html><body><div role=\"combobox\" tabindex=\"0\" aria-label=\"Box\" \
             onfocus=\"this.querySelector('input').focus()\"><input aria-label=\"Inner\" value=\"old\"></div></body></html>"
                .into()
        )]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let w = find_ref(&s.text, "combobox \"Box\"");
        act(&pool, "t1", &w, Action::Type, Some("hello"), None).await?;
        let s = pool.snapshot("t1").await?;
        assert!(s.text.contains("value=\"hello\""), "{}", s.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn secret_type_masks_before_typing_even_if_it_fails() {
    let (base, pool, p) = setup!(
        "act-secret-order",
        vec![("/a", "<html><body><input aria-label=\"Locked\" value=\"seekrit\" disabled></body></html>".into())]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        assert!(s.text.contains("seekrit"), "{}", s.text);
        let rf = find_ref(&s.text, "textbox \"Locked\"");
        let node = pool.lookup_ref("t1", &rf)?;
        let h = pool.tab_handle("t1").await?;
        let _lock = pool.lock_tab("t1").await?;
        let e = valet::actions::type_text(&pool, "t1", &h, node, "x", true, true).await;
        assert!(e.is_err(), "typing into a disabled field should fail");
        let s = pool.snapshot("t1").await?;
        assert!(!s.text.contains("seekrit") && s.text.contains("value=\"•••\""), "{}", s.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn act_type_does_not_blur_the_field() {
    let (base, pool, p) = setup!(
        "act-noblur",
        vec![(
            "/a",
            "<html><body><h1 id=\"c\">blur 0</h1>\
             <input aria-label=\"A\" onblur=\"window.n=(window.n||0)+1; c.textContent='blur '+window.n\">\
             <input aria-label=\"B\"></body></html>"
                .into()
        )]
    );
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/a")).await?;
        let s = pool.snapshot("t1").await?;
        let a = find_ref(&s.text, "textbox \"A\"");
        let b = find_ref(&s.text, "textbox \"B\"");
        act(&pool, "t1", &a, Action::Type, Some("one"), None).await?;
        let s = pool.snapshot("t1").await?;
        assert!(s.text.contains("blur 0") && s.text.contains("value=\"one\""), "{}", s.text);
        act(&pool, "t1", &b, Action::Type, Some("two"), None).await?;
        let s = pool.snapshot("t1").await?;
        assert!(s.text.contains("value=\"two\""), "{}", s.text);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

mod approval {
    use super::*;
    use std::time::Duration;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use valet::actions::Confirm;
    use valet::notify::Notifier;

    struct Rig {
        dir: tempfile::TempDir,
    }
    impl Rig {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-notify"),
                dir.path().join("fake-notify"),
            )
            .unwrap();
            Rig { dir }
        }
        fn path(&self, f: &str) -> PathBuf {
            self.dir.path().join(f)
        }
        fn confirm(&self) -> Confirm {
            let words: Vec<String> = valet::config::DEFAULT_RISKY_WORDS.iter().map(|s| s.to_string()).collect();
            Confirm::new(Arc::new(Notifier::with_binary(self.path("fake-notify"))), &words)
        }
        fn log(&self) -> String {
            std::fs::read_to_string(self.path("log")).unwrap_or_default()
        }
    }

    const PAGE: &str = "<html><body><h1>Before</h1><button aria-label=\"Publish app\" onclick=\"document.querySelector('h1').textContent='Published'\">Publish app</button><button onclick=\"document.querySelector('h1').textContent='Next page'\">Next</button></body></html>";

    #[tokio::test]
    async fn risky_click_needs_approval() {
        let (base, pool, p) = setup!("act-risky", vec![("/a", PAGE.into())]);
        let rig = Rig::new();
        let confirm = rig.confirm();
        let r: anyhow::Result<()> = async {
            pool.open(p, &format!("{base}/a")).await?;
            let s = pool.snapshot("t1").await?;
            let b = find_ref(&s.text, "button \"Publish app\"");

            std::fs::write(rig.path("reply"), "deny").unwrap();
            let e = act(&pool, "t1", &b, Action::Click, None, Some(&confirm)).await.unwrap_err();
            assert!(e.to_string().starts_with("declined: the owner didn't approve \"Publish app\""), "{e}");
            let s = pool.snapshot("t1").await?;
            assert!(s.text.contains("Before"), "page changed after a denial:\n{}", s.text);

            std::fs::write(rig.path("reply"), "approve").unwrap();
            let res = act(&pool, "t1", &b, Action::Click, None, Some(&confirm)).await?;
            assert!(res.diff.contains("Published"), "{}", res.diff);
            let log = rig.log();
            assert!(log.contains("Approve this action?") && log.contains("Publish app on 127.0.0.1"), "{log}");
            Ok(())
        }
        .await;
        pool.shutdown().await;
        r.unwrap();
    }

    #[tokio::test]
    async fn unavailable_notifier_refuses_risky_click() {
        let (base, pool, p) = setup!("act-risky-unavail", vec![("/a", PAGE.into())]);
        let words: Vec<String> = valet::config::DEFAULT_RISKY_WORDS.iter().map(|s| s.to_string()).collect();
        let confirm = Confirm::new(Arc::new(Notifier::disabled()), &words);
        let r: anyhow::Result<()> = async {
            pool.open(p, &format!("{base}/a")).await?;
            let s = pool.snapshot("t1").await?;
            let b = find_ref(&s.text, "button \"Publish app\"");
            let e = act(&pool, "t1", &b, Action::Click, None, Some(&confirm)).await.unwrap_err();
            assert!(e.to_string().starts_with("declined: "), "{e}");
            assert!(e.to_string().contains("notifications unavailable"), "{e}");
            assert!(pool.snapshot("t1").await?.text.contains("Before"));
            Ok(())
        }
        .await;
        pool.shutdown().await;
        r.unwrap();
    }

    #[tokio::test]
    async fn harmless_click_not_asked() {
        let (base, pool, p) = setup!("act-harmless", vec![("/a", PAGE.into())]);
        let rig = Rig::new();
        let confirm = rig.confirm();
        std::fs::write(rig.path("reply"), "deny").unwrap();
        let r: anyhow::Result<()> = async {
            pool.open(p, &format!("{base}/a")).await?;
            let s = pool.snapshot("t1").await?;
            let b = find_ref(&s.text, "button \"Next\"");
            let res = act(&pool, "t1", &b, Action::Click, None, Some(&confirm)).await?;
            assert!(res.diff.contains("Next page"), "{}", res.diff);
            assert_eq!(rig.log(), "", "no notification for a harmless click");
            Ok(())
        }
        .await;
        pool.shutdown().await;
        r.unwrap();
    }

    const H1: &str = "document.querySelector('h1').textContent='Fired'";

    /// Click `needle` with a denying fake; assert it asks, declines, and the page is unchanged.
    async fn denied(profile: &'static str, page: String, needle: &str, pause: u64, asked: &str) {
        let (base, pool, p) = setup!(profile, vec![("/a", page)]);
        let rig = Rig::new();
        let confirm = rig.confirm();
        std::fs::write(rig.path("reply"), "deny").unwrap();
        let r: anyhow::Result<()> = async {
            pool.open(p, &format!("{base}/a")).await?;
            let s = pool.snapshot("t1").await?;
            let b = find_ref(&s.text, needle);
            tokio::time::sleep(Duration::from_millis(pause)).await;
            let e = act(&pool, "t1", &b, Action::Click, None, Some(&confirm)).await.unwrap_err();
            assert!(e.to_string().starts_with("declined: "), "{e}");
            assert!(rig.log().contains(asked), "no ask for {asked}: {}", rig.log());
            assert!(pool.snapshot("t1").await?.text.contains("Before"), "click went through");
            Ok(())
        }
        .await;
        pool.shutdown().await;
        r.unwrap();
    }

    #[tokio::test]
    async fn wrapper_around_risky_button_asks() {
        let page = format!(
            "<html><body><h1>Before</h1><div role=\"group\" tabindex=\"0\" aria-label=\"Actions\"><button onclick=\"{H1}\">Publish</button></div></body></html>"
        );
        denied("act-wrap", page, "group \"Actions\"", 0, "Publish on").await;
    }

    #[tokio::test]
    async fn misleading_aria_label_asks() {
        let page = format!("<html><body><h1>Before</h1><button aria-label=\"Next\" onclick=\"{H1}\">Publish</button></body></html>");
        denied("act-misleading", page, "button \"Next\"", 0, "Publish on").await;
    }

    #[tokio::test]
    async fn relabelled_after_snapshot_asks() {
        let page = format!(
            "<html><body><h1>Before</h1><button aria-label=\"Next\" onclick=\"{H1}\">Go</button><script>setTimeout(()=>document.querySelector('button').setAttribute('aria-label','Send for review'),2500)</script></body></html>"
        );
        denied("act-relabel", page, "button \"Next\"", 3500, "Send for review on").await;
    }

    #[tokio::test]
    async fn for_review_phrase_asks() {
        let page = format!("<html><body><h1>Before</h1><button onclick=\"{H1}\">Send 3 changes for review</button></body></html>");
        denied("act-forreview", page, "button \"Send 3 changes for review\"", 0, "Send 3 changes for review on").await;
    }

    #[tokio::test]
    async fn dismissed_and_timeout_decline() {
        let (base, pool, p) = setup!("act-dismiss", vec![("/a", PAGE.into())]);
        let rig = Rig::new();
        let confirm = rig.confirm().with_timeout(Duration::from_millis(1500));
        let r: anyhow::Result<()> = async {
            pool.open(p, &format!("{base}/a")).await?;
            let s = pool.snapshot("t1").await?;
            let b = find_ref(&s.text, "button \"Publish app\"");
            // No reply file: the fake exits with no choice (dismissed).
            let e = act(&pool, "t1", &b, Action::Click, None, Some(&confirm)).await.unwrap_err();
            assert!(e.to_string().starts_with("declined: the owner didn't approve"), "{e}");
            std::fs::write(rig.path("reply"), "sleep:30").unwrap();
            let e = act(&pool, "t1", &b, Action::Click, None, Some(&confirm)).await.unwrap_err();
            assert!(e.to_string().starts_with("declined: the owner didn't approve"), "{e}");
            assert!(pool.snapshot("t1").await?.text.contains("Before"));
            Ok(())
        }
        .await;
        pool.shutdown().await;
        r.unwrap();
    }

    #[tokio::test]
    async fn pseudo_element_over_button_asks() {
        let page = format!(
            "<html><head><style>button.p::before{{content:'';position:absolute;left:0;top:0;width:100%;height:100%}} button.p{{position:relative;width:200px;height:60px}}</style></head><body><h1>Before</h1><div role=\"group\" tabindex=\"0\" aria-label=\"Actions\" style=\"display:inline-block\"><button class=\"p\" onclick=\"{H1}\">Publish</button></div></body></html>"
        );
        denied("act-pseudo", page, "group \"Actions\"", 0, "Publish on").await;
    }

    #[tokio::test]
    async fn cross_site_iframe_asks() {
        if common::chrome_or_skip().is_none() {
            return;
        }
        common::test_home();
        let frames = common::serve_html(vec![("/f", "<html><body><button>Harmless</button></body></html>".into())]).await;
        let src = format!("{}/f", frames.replace("127.0.0.1", "localhost"));
        let page = format!(
            "<html><body><h1>Before</h1><div role=\"group\" tabindex=\"0\" aria-label=\"Actions\" style=\"display:inline-block\"><iframe src=\"{src}\" width=\"300\" height=\"100\"></iframe></div></body></html>"
        );
        denied("act-iframe", page, "group \"Actions\"", 500, "an embedded page from localhost").await;
    }

    #[tokio::test]
    async fn hover_swap_asks() {
        let page = format!(
            "<html><body><script>function fire(){{{H1}}}</script><h1>Before</h1><div role=\"group\" tabindex=\"0\" aria-label=\"Row\" style=\"display:inline-block\" onmouseover=\"if(!this.d){{this.d=1;document.getElementById('b').outerHTML='<button style=&quot;width:200px;height:40px&quot; onclick=&quot;fire()&quot;>Delete</button>'}}\"><button id=\"b\" style=\"width:200px;height:40px\">Next</button></div></body></html>"
        );
        denied("act-hover", page, "group \"Row\"", 0, "Delete on").await;
    }

    #[tokio::test]
    async fn hover_makes_other_element_cover_target_asks() {
        let page = format!(
            "<html><head><style>a.x.on::after{{content:'';position:fixed;left:0;top:0;width:100%;height:100%}}</style></head><body><script>function fire(){{{H1}}}</script><h1>Before</h1><button onmouseover=\"document.getElementById('d').classList.add('on')\">Next</button> <a id=\"d\" class=\"x\" href=\"#\" onclick=\"fire()\">Delete</a></body></html>"
        );
        denied("act-cover", page, "button \"Next\"", 0, "Delete on").await;
    }

    #[tokio::test]
    async fn focusable_span_inside_risky_link_asks() {
        let page = format!(
            "<html><body><h1>Before</h1><a href=\"/x\" aria-label=\"Delete project\" onclick=\"event.preventDefault();{H1}\"><span tabindex=\"0\">Open</span></a></body></html>"
        );
        denied("act-span-link", page, "Open", 0, "Delete project on").await;
    }

    #[tokio::test]
    async fn risky_button_far_above_the_hit_asks() {
        let page = format!(
            "<html><body><h1>Before</h1><div role=\"button\" aria-label=\"Publish\" onclick=\"{H1}\"><div><div><div><div><div><span tabindex=\"0\" aria-label=\"Go\">Go</span></div></div></div></div></div></div></body></html>"
        );
        denied("act-far", page, "\"Go\"", 0, "Publish on").await;
    }

    #[tokio::test]
    async fn label_for_risky_button_asks() {
        // Clicking a harmless-looking label presses the control it labels.
        let page = format!(
            "<html><body><h1>Before</h1><label for=\"pub\" tabindex=\"0\">Show details</label> <button id=\"pub\" onclick=\"{H1}\">Publish app</button></body></html>"
        );
        denied("act-label-for", page, "Show details", 0, "Publish app on").await;
    }

    #[tokio::test]
    async fn click_landing_on_label_for_risky_button_asks() {
        // The agent clicks a harmless wrapper; the click lands on a label
        // whose `for` presses a Publish button elsewhere on the page.
        let page = format!(
            "<html><body><h1>Before</h1><div tabindex=\"0\" aria-label=\"More\"><label for=\"pub\" style=\"display:block\">Show details</label></div><p>...</p><button id=\"pub\" aria-label=\"Go\" onclick=\"{H1}\">Publish app</button></body></html>"
        );
        denied("act-label-hit", page, "\"More\"", 0, "Publish app on").await;
    }

    #[tokio::test]
    async fn label_wrapping_risky_control_asks() {
        let page = format!(
            "<html><body><h1>Before</h1><label tabindex=\"0\">Details <input type=\"submit\" value=\"Delete account\" onclick=\"event.preventDefault();{H1}\" style=\"opacity:0;width:1px;height:1px\"></label></body></html>"
        );
        denied("act-label-wrap", page, "button \"Details", 0, "Delete account on").await;
    }

    #[tokio::test]
    async fn cancel_in_risky_dialog_not_asked() {
        let page = format!(
            "<html><body><h1>Before</h1><div role=\"dialog\" aria-label=\"Delete this?\"><h2>Delete this?</h2><p>This removes the project.</p><button onclick=\"{H1}\">Cancel</button></div></body></html>"
        );
        let (base, pool, p) = setup!("act-cancel", vec![("/a", page)]);
        let rig = Rig::new();
        let confirm = rig.confirm();
        std::fs::write(rig.path("reply"), "deny").unwrap();
        let r: anyhow::Result<()> = async {
            pool.open(p, &format!("{base}/a")).await?;
            let s = pool.snapshot("t1").await?;
            let b = find_ref(&s.text, "button \"Cancel\"");
            let res = act(&pool, "t1", &b, Action::Click, None, Some(&confirm)).await?;
            assert!(res.diff.contains("Fired"), "{}", res.diff);
            assert_eq!(rig.log(), "", "Cancel is not a risky click");
            Ok(())
        }
        .await;
        pool.shutdown().await;
        r.unwrap();
    }

    #[tokio::test]
    async fn too_deep_to_read_is_declined() {
        let page = format!(
            "<html><body><h1>Before</h1>{}<span tabindex=\"0\" aria-label=\"Deep\" onmousedown=\"{H1}\">Deep</span>{}</body></html>",
            "<div>".repeat(70),
            "</div>".repeat(70)
        );
        let (base, pool, p) = setup!("act-deep", vec![("/a", page)]);
        let rig = Rig::new();
        let confirm = rig.confirm();
        std::fs::write(rig.path("reply"), "approve").unwrap();
        let r: anyhow::Result<()> = async {
            pool.open(p, &format!("{base}/a")).await?;
            let s = pool.snapshot("t1").await?;
            let b = find_ref(&s.text, "\"Deep\"");
            let e = act(&pool, "t1", &b, Action::Click, None, Some(&confirm)).await.unwrap_err();
            assert!(e.to_string().contains("couldn't read what the click would hit"), "{e}");
            assert!(pool.snapshot("t1").await?.text.contains("Before"), "click went through");
            Ok(())
        }
        .await;
        pool.shutdown().await;
        r.unwrap();
    }

    #[tokio::test]
    async fn deep_harmless_click_goes_through() {
        // Deeper than a JSON parser's nesting limit for a whole-tree read.
        let page = format!(
            "<html><body><h1>Before</h1>{}<span tabindex=\"0\" aria-label=\"Deep\" onmousedown=\"{H1}\">Deep</span>{}</body></html>",
            "<div>".repeat(60),
            "</div>".repeat(60)
        );
        let (base, pool, p) = setup!("act-deep-ok", vec![("/a", page)]);
        let rig = Rig::new();
        let confirm = rig.confirm();
        std::fs::write(rig.path("reply"), "deny").unwrap();
        let r: anyhow::Result<()> = async {
            pool.open(p, &format!("{base}/a")).await?;
            let s = pool.snapshot("t1").await?;
            let b = find_ref(&s.text, "\"Deep\"");
            let t = std::time::Instant::now();
            let res = act(&pool, "t1", &b, Action::Click, None, Some(&confirm)).await?;
            assert!(res.diff.contains("Fired"), "{}", res.diff);
            assert!(t.elapsed() < Duration::from_secs(15), "took {:?}", t.elapsed());
            assert_eq!(rig.log(), "", "harmless click not asked");
            Ok(())
        }
        .await;
        pool.shutdown().await;
        r.unwrap();
    }

    #[tokio::test]
    async fn input_buttons_are_read() {
        // The text of an <input type=submit> lives in its user-agent shadow tree.
        let page = format!(
            "<html><body><h1>Before</h1><input type=\"submit\" value=\"Next\" style=\"width:200px;height:40px\" onclick=\"{H1}\"><input type=\"button\" value=\"Publish\" style=\"width:200px;height:40px\" onclick=\"{H1}\"></body></html>"
        );
        let (base, pool, p) = setup!("act-input-btn", vec![("/a", page)]);
        let rig = Rig::new();
        let confirm = rig.confirm();
        std::fs::write(rig.path("reply"), "deny").unwrap();
        let r: anyhow::Result<()> = async {
            pool.open(p, &format!("{base}/a")).await?;
            let s = pool.snapshot("t1").await?;
            let e = act(&pool, "t1", &find_ref(&s.text, "button \"Publish\""), Action::Click, None, Some(&confirm)).await.unwrap_err();
            assert!(e.to_string().starts_with("declined: the owner didn't approve \"Publish\""), "{e}");
            let res = act(&pool, "t1", &find_ref(&s.text, "button \"Next\""), Action::Click, None, Some(&confirm)).await?;
            assert!(res.diff.contains("Fired"), "{}", res.diff);
            assert_eq!(rig.log().lines().count(), 1, "only Publish asked: {}", rig.log());
            Ok(())
        }
        .await;
        pool.shutdown().await;
        r.unwrap();
    }

    #[tokio::test]
    async fn risky_button_in_shadow_root_asks() {
        let page = format!(
            "<html><body><h1>Before</h1><div id=\"host\"></div><script>function fire(){{{H1}}}\
             const s = document.getElementById('host').attachShadow({{mode:'open'}});\
             s.innerHTML = '<span role=\"group\" tabindex=\"0\" aria-label=\"Row\" style=\"display:inline-block\"><button onclick=\"fire()\"><b>Delete</b></button></span>';\
             </script></body></html>"
        );
        denied("act-shadow-risky", page, "group \"Row\"", 0, "Delete on").await;
    }
}
