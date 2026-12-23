mod common;
use std::process::{Command, Output};

fn valet(token: Option<&str>, args: &[&str]) -> Output {
    valet_in(None, token, args)
}

fn valet_in(cwd: Option<&std::path::Path>, token: Option<&str>, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_valet"));
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    c.args(args)
        .env("VALET_HOME", common::test_home())
        .env("VALET_DISPLAY", "headless")
        .env_remove("VALET_TOKEN");
    if let Some(t) = token {
        c.env("VALET_TOKEN", t);
    }
    c.output().unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Stops the auto-started daemon even when an assertion fails.
struct StopGuard(String);
impl Drop for StopGuard {
    fn drop(&mut self) {
        let _ = valet(Some(&self.0), &["stop"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_end_to_end() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    let home = common::test_home();
    let base = common::serve_html(vec![(
        "/",
        "<html><head><title>CLI Page</title></head><body><a href=\"/\">Go</a><input type=\"file\" aria-label=\"Doc\"></body></html>".to_owned(),
    )])
    .await;
    let url = format!("{base}/");

    // Missing token is a usage error.
    let o = valet(None, &["tabs"]);
    assert_eq!(o.status.code(), Some(2), "{}", err(&o));
    assert!(err(&o).contains("set VALET_TOKEN (valet client add <name>)"), "{}", err(&o));

    let o = valet(None, &["wait-human", "t1", "why"]);
    assert_eq!(o.status.code(), Some(2), "{}", err(&o));

    let o = valet(None, &["client", "add", "t"]);
    assert!(o.status.success(), "{}", err(&o));
    let token = out(&o).trim().to_owned();
    let _guard = StopGuard(token.clone());
    let t = Some(token.as_str());

    let o = valet(t, &["open", "test", &url]);
    assert!(o.status.success(), "{}", err(&o));
    let line = out(&o);
    assert!(line.starts_with("t1"), "{line}");
    assert!(line.contains("CLI Page"), "{line}");

    let o = valet(t, &["snapshot", "t1"]);
    assert!(o.status.success(), "{}", err(&o));
    let snap = out(&o);
    let l = snap.lines().find(|l| l.contains("Go")).unwrap_or_else(|| panic!("no link:\n{snap}"));
    let r = &l[l.rfind(" [").unwrap() + 2..l.len() - 1];

    // A relative upload path is resolved in the caller's directory.
    let l = snap.lines().find(|l| l.contains("Doc")).unwrap_or_else(|| panic!("no file input:\n{snap}"));
    let doc = &l[l.rfind(" [").unwrap() + 2..l.len() - 1];
    let updir = tempfile::tempdir().unwrap();
    std::fs::write(updir.path().join("up.txt"), "hi").unwrap();
    let o = valet_in(Some(updir.path()), t, &["act", "t1", doc, "upload", "up.txt"]);
    assert!(o.status.success(), "{}", err(&o));

    let o = valet(t, &["act", "t1", r, "click"]);
    assert!(o.status.success(), "{}", err(&o));

    let o = valet(t, &["--json", "tabs"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).trim_start().starts_with('['), "{}", out(&o));

    let png = home.join("shot.png");
    let o = valet(t, &["screenshot", "t1", png.to_str().unwrap()]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(std::fs::read(&png).unwrap().starts_with(b"\x89PNG"));

    let o = valet(t, &["close", "t9"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).starts_with("unknown_tab:"), "{}", err(&o));

    let o = valet(t, &["login", "t9"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).starts_with("unknown_tab:"), "{}", err(&o));

    let o = valet(t, &["wait-human", "t9", "Solve the CAPTCHA", "--timeout", "5"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).starts_with("unknown_tab:"), "{}", err(&o));

    let o = valet(t, &["stop"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(!valet::paths::socket_path().exists(), "socket removed");
}
