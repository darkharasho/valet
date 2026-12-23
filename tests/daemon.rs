mod common;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;
use valet::auth::{Clients, clients_path};
use valet::chrome::Display;
use valet::rpc::Client;

/// Shared test home, with `config.json` written exactly once (atomically)
/// before any daemon in this binary can read it.
fn home() -> &'static Path {
    static CFG: std::sync::Once = std::sync::Once::new();
    let h = common::test_home();
    CFG.call_once(|| {
        let cfg = valet::config::config_path();
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        let tmp = cfg.with_extension("json.tmp");
        std::fs::write(&tmp, r#"{"onepassword":{"mode":"service_account","vault":"Agent Browser","insecure_loopback_http":true}}"#).unwrap();
        std::fs::rename(&tmp, &cfg).unwrap();
    });
    h
}

/// A fresh client name + token registered in the shared test home.
fn new_client(name: &str) -> String {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    home();
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = clients_path();
    let mut c = Clients::load(&path).unwrap();
    let t = c.add(name).unwrap();
    c.save(&path).unwrap();
    t
}

fn audit_text() -> String {
    std::fs::read_to_string(valet::paths::state_dir().join("audit.jsonl")).unwrap_or_default()
}

struct Daemon {
    sock: PathBuf,
    task: JoinHandle<anyhow::Result<()>>,
    _dir: tempfile::TempDir,
}

async fn wait_for_socket(sock: &Path) {
    for _ in 0..100 {
        if UnixStream::connect(sock).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("daemon did not start");
}

async fn start() -> Daemon {
    home();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("run").join("valet.sock");
    let s = sock.clone();
    let task = tokio::spawn(async move { valet::daemon::serve(Display::Headless, &s).await });
    wait_for_socket(&sock).await;
    Daemon { sock, task, _dir: dir }
}

const OP_TOKEN: &str = "ops_daemonfixturetoken";
const OP_USER: &str = "daemon-fixture@example.com";
const OP_PW: &str = "daemon-fixture-pw-9d2";

/// A fake `op` in its own temp dir with the given (id, title, website) items.
struct OpRig {
    dir: tempfile::TempDir,
}

impl OpRig {
    fn new(items: &[(&str, &str, String)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-op"), p.join("fake-op")).unwrap();
        std::fs::write(p.join("token"), OP_TOKEN).unwrap();
        let list: Vec<_> = items
            .iter()
            .map(|(id, title, url)| json!({ "id": id, "title": title, "urls": [{ "href": url, "primary": true }] }))
            .collect();
        std::fs::write(p.join("items.json"), serde_json::to_string(&list).unwrap()).unwrap();
        for (id, title, url) in items {
            let item = json!({ "id": id, "title": title, "urls": [{ "href": url }], "fields": [
                { "id": "username", "type": "STRING", "purpose": "USERNAME", "value": OP_USER },
                { "id": "password", "type": "CONCEALED", "purpose": "PASSWORD", "value": OP_PW },
            ]});
            std::fs::write(p.join(format!("item-{id}.json")), item.to_string()).unwrap();
            std::fs::write(p.join(format!("otp-{id}")), "735190\n").unwrap();
        }
        OpRig { dir }
    }
}

/// Daemon wired to a fake `op`; loopback http matching is enabled in config.
async fn start_with_rig(rig: &OpRig) -> Daemon {
    home();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("run").join("valet.sock");
    let s = sock.clone();
    let bin = rig.dir.path().join("fake-op");
    let env = vec![
        ("FAKE_OP_DIR".to_string(), rig.dir.path().to_str().unwrap().to_string()),
        ("FAKE_OP_LOG".to_string(), rig.dir.path().join("log").to_str().unwrap().to_string()),
    ];
    let task = tokio::spawn(async move { valet::daemon::serve_with_op(Display::Headless, &s, Some(bin), env).await });
    wait_for_socket(&sock).await;
    Daemon { sock, task, _dir: dir }
}

const ONE: &str = "<html><body><h1>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email>\
<input type=password name=pw aria-label=Password><button type=submit>Sign in</button></form>\
<script>f.onsubmit=e=>{e.preventDefault();location.href='/home'}</script></body></html>";
const HOME: &str = "<html><body><h1>Welcome</h1><p>You are signed in.</p></body></html>";

#[tokio::test]
async fn login_over_socket() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    let token = new_client("login-client");
    let base = common::serve_html(vec![("/one", ONE.into()), ("/home", HOME.into())]).await;
    let rig = OpRig::new(&[("i1", "Daemon site", base.clone())]);
    let d = start_with_rig(&rig).await;
    let r: anyhow::Result<()> = async {
        let mut c = Client::connect(&d.sock, token.clone()).await?;
        let info = c.call("open", json!({"profile": "daemon-login", "url": format!("{base}/one")})).await?;
        let tab = info["tab"].as_str().unwrap().to_string();
        let res = c.call("login", json!({"tab": tab})).await?;
        assert_eq!(res["status"], "logged_in", "{res}");
        assert_eq!(res["item"], "Daemon site");
        assert_eq!(res["steps"], json!(["username", "password"]));
        let snap = c.call("snapshot", json!({"tab": tab})).await?;
        assert!(snap["text"].as_str().unwrap().contains("Welcome"));
        c.call("close", json!({"tab": tab})).await?;
        Ok(())
    }
    .await;
    d.stop(&token).await;
    r.unwrap();
}

#[tokio::test]
async fn audit_has_login_without_secrets() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    let token = new_client("login-audit-client");
    let base = common::serve_html(vec![("/one", ONE.into()), ("/home", HOME.into())]).await;
    let rig = OpRig::new(&[("i1", "Audit site", base.clone())]);
    let d = start_with_rig(&rig).await;
    let r: anyhow::Result<()> = async {
        let mut c = Client::connect(&d.sock, token.clone()).await?;
        let info = c.call("open", json!({"profile": "daemon-login-audit", "url": format!("{base}/one")})).await?;
        let tab = info["tab"].as_str().unwrap().to_string();
        let res = c.call("login", json!({"tab": tab})).await?;
        assert_eq!(res["status"], "logged_in", "{res}");
        // A page on another host than the item's: no match.
        let port = base.rsplit(':').next().unwrap();
        c.call("navigate", json!({"tab": tab, "url": format!("http://localhost:{port}/one")})).await?;
        let nm = c.call("login", json!({"tab": tab})).await?;
        assert_eq!(nm["status"], "no_match", "{nm}");
        // An error path: unknown tab.
        let e = c.call("login", json!({"tab": "nope"})).await.unwrap_err();
        assert!(e.to_string().starts_with("unknown_tab:"), "{e}");
        c.call("close", json!({"tab": tab})).await?;
        Ok(())
    }
    .await;
    d.stop(&token).await;
    r.unwrap();
    let audit = audit_text();
    let lines: Vec<Value> = audit
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|v: &Value| v["method"] == "login")
        .collect();
    let ok = lines.iter().find(|v| v["ok"] == true && v["item"] == "Audit site").expect("login audit line");
    assert_eq!(ok["status"], "logged_in");
    assert_eq!(ok["steps"], json!(["username", "password"]));
    assert_eq!(ok["profile"], "daemon-login-audit");
    assert!(ok["url"].as_str().unwrap().ends_with("/home"), "{ok}");
    assert!(ok["tab"].is_string());
    assert!(lines.iter().any(|v| v["status"] == "no_match" && v["ok"] == true), "{lines:?}");
    assert!(lines.iter().any(|v| v["ok"] == false && v["error"].as_str().is_some_and(|e| e.starts_with("unknown_tab"))));
    let log = std::fs::read_to_string(valet::paths::state_dir().join("daemon.log")).unwrap_or_default();
    for secret in [OP_TOKEN, OP_USER, OP_PW, "735190"] {
        assert!(!audit.contains(secret), "audit leaked {secret}");
        assert!(!log.contains(secret), "daemon.log leaked {secret}");
    }
}

const PW_PAGE: &str = "<html><body><h1>Enter your password</h1><form id=f>\
<input type=password name=pw aria-label=Password><button type=submit>Next</button></form>\
<script>f.onsubmit=e=>{e.preventDefault();location.href='/code'}</script></body></html>";
const CODE_PAGE: &str = "<html><body><h1>2-Step Verification</h1><form id=f>\
<input name=code autocomplete=one-time-code inputmode=numeric aria-label=Code><button type=submit>Verify</button></form>\
</body></html>";

#[tokio::test]
async fn audit_keeps_steps_when_op_fails_after_typing() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    let token = new_client("login-opfail-client");
    let base = common::serve_html(vec![("/pw", PW_PAGE.into()), ("/code", CODE_PAGE.into())]).await;
    let rig = OpRig::new(&[("i1", "Opfail site", base.clone())]);
    std::fs::write(rig.dir.path().join("otp_err"), "[ERROR] connection reset by peer").unwrap();
    let d = start_with_rig(&rig).await;
    let r: anyhow::Result<()> = async {
        let mut c = Client::connect(&d.sock, token.clone()).await?;
        let info = c.call("open", json!({"profile": "daemon-login-opfail", "url": format!("{base}/pw")})).await?;
        let tab = info["tab"].as_str().unwrap().to_string();
        let res = c.call("login", json!({"tab": tab})).await?;
        assert_eq!(res["status"], "needs_human", "{res}");
        assert_eq!(res["steps"], json!(["password"]), "{res}");
        c.call("close", json!({"tab": tab})).await?;
        Ok(())
    }
    .await;
    d.stop(&token).await;
    r.unwrap();
    let audit = audit_text();
    let line = audit
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["method"] == "login" && v["item"] == "Opfail site")
        .expect("login audit line");
    assert_eq!(line["ok"], true, "{line}");
    assert_eq!(line["status"], "needs_human", "{line}");
    assert_eq!(line["steps"], json!(["password"]), "{line}");
    assert!(!audit.contains(OP_PW), "audit leaked the password");
}

#[tokio::test]
async fn op_check_lists_items_and_warns() {
    let token = new_client("opcheck-client");
    let rig = OpRig::new(&[
        ("i1", "Deep site", "https://accounts.example.org/login".into()),
        ("i2", "Bare google", "https://google.com".into()),
    ]);
    let d = start_with_rig(&rig).await;
    let r: anyhow::Result<()> = async {
        let mut c = Client::connect(&d.sock, token.clone()).await?;
        let res = c.call("op_check", json!({})).await?;
        assert_eq!(res["vault"], "Agent Browser");
        let items = res["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "{res}");
        let deep = items.iter().find(|i| i["title"] == "Deep site").unwrap();
        assert_eq!(deep["hosts"], json!(["accounts.example.org"]));
        assert!(deep.get("warning").is_none(), "{deep}");
        let g = items.iter().find(|i| i["title"] == "Bare google").unwrap();
        assert_eq!(g["hosts"], json!(["google.com"]));
        assert!(g["warning"].as_str().is_some_and(|w| !w.is_empty()), "{g}");
        Ok(())
    }
    .await;
    d.stop(&token).await;
    r.unwrap();
}

#[tokio::test]
async fn op_reset_clears_cooldown() {
    let token = new_client("opreset-client");
    let rig = OpRig::new(&[("i1", "Some site", "https://example.org".into())]);
    let d = start_with_rig(&rig).await;
    let r: anyhow::Result<()> = async {
        let mut c = Client::connect(&d.sock, token.clone()).await?;
        // Nothing is cooling down.
        assert_eq!(c.call("op_reset", json!({"title": "Some site"})).await?, json!({"reset": false}));
        let e = c.call("op_reset", json!({})).await.unwrap_err();
        assert!(e.to_string().starts_with("bad_request:"), "{e}");
        Ok(())
    }
    .await;
    d.stop(&token).await;
    r.unwrap();
}

#[tokio::test]
async fn op_unavailable_error_code() {
    let token = new_client("opdown-client");
    let dir = tempfile::tempdir().unwrap();
    home();
    let sock = dir.path().join("run").join("valet.sock");
    let s = sock.clone();
    let task = tokio::spawn(async move {
        valet::daemon::serve_with_op(Display::Headless, &s, Some("/nonexistent/op".into()), vec![]).await
    });
    wait_for_socket(&sock).await;
    let d = Daemon { sock, task, _dir: dir };
    let mut c = Client::connect(&d.sock, token.clone()).await.unwrap();
    let e = c.call("op_check", json!({})).await.unwrap_err();
    assert!(e.to_string().starts_with("onepassword_unavailable:"), "{e}");
    drop(c);
    d.stop(&token).await;
}

impl Daemon {
    async fn stop(self, token: &str) {
        let mut c = Client::connect(&self.sock, token.to_string()).await.unwrap();
        c.call("shutdown", json!({})).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), self.task).await.unwrap().unwrap().unwrap();
        assert!(!self.sock.exists(), "socket removed on shutdown");
    }
}

/// One raw request/response over a fresh connection.
async fn raw(sock: &Path, line: &str) -> Value {
    let s = UnixStream::connect(sock).await.unwrap();
    let (r, mut w) = s.into_split();
    w.write_all(line.as_bytes()).await.unwrap();
    w.write_all(b"\n").await.unwrap();
    let mut l = String::new();
    BufReader::new(r).read_line(&mut l).await.unwrap();
    serde_json::from_str(&l).unwrap()
}

fn find_ref(snap: &str, needle: &str) -> String {
    let line = snap.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no '{needle}' in:\n{snap}"));
    let i = line.rfind(" [").unwrap();
    line[i + 2..line.len() - 1].to_owned()
}

const PAGE: &str = "<html><head><title>Daemon</title></head><body><h1>Daemon</h1><input aria-label=\"Name\"></body></html>";

#[tokio::test]
async fn roundtrip_open_snapshot_close() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    let token = new_client("rt-client");
    let base = common::serve_html(vec![("/a", PAGE.into())]).await;
    let d = start().await;
    let r: anyhow::Result<()> = async {
        let mut c = Client::connect(&d.sock, token.clone()).await?;
        let pong = c.call("ping", json!({})).await?;
        assert_eq!(pong["version"], env!("CARGO_PKG_VERSION"));
        let info = c.call("open", json!({"profile": "daemon-rt", "url": format!("{base}/a")})).await?;
        let tab = info["tab"].as_str().unwrap().to_string();
        assert_eq!(info["title"], "Daemon");
        let snap = c.call("snapshot", json!({"tab": tab})).await?;
        assert!(snap["text"].as_str().unwrap().contains("heading \"Daemon\""));
        assert_eq!(snap["truncated"], false);
        let shot = c.call("screenshot", json!({"tab": tab})).await?;
        assert!(shot["png_base64"].as_str().unwrap().starts_with("iVBOR"));
        assert_eq!(c.call("tabs", json!({})).await?.as_array().unwrap().len(), 1);
        c.call("close", json!({"tab": tab})).await?;
        let e = c.call("snapshot", json!({"tab": tab})).await.unwrap_err();
        assert!(e.to_string().starts_with("unknown_tab:"), "{e}");
        let e = c.call("bogus", json!({})).await.unwrap_err();
        assert!(e.to_string().starts_with("bad_request:"), "{e}");
        Ok(())
    }
    .await;
    d.stop(&token).await;
    r.unwrap();
}

#[tokio::test]
async fn bad_token_unauthorized() {
    let token = new_client("bt-client");
    let d = start().await;
    let mut c = Client::connect(&d.sock, "valet_nope".into()).await.unwrap();
    let e = c.call("tabs", json!({})).await.unwrap_err();
    assert!(e.to_string().starts_with("unauthorized:"), "{e}");
    let e = Client::connect(&d.sock, String::new())
        .await
        .unwrap()
        .call("open", json!({"profile": "unauth-marker", "url": "http://unauth-marker.invalid/"}))
        .await
        .unwrap_err();
    assert!(e.to_string().starts_with("unauthorized:"), "{e}");
    // Also with an unknown method: auth is checked first.
    let v = raw(&d.sock, r#"{"id":5,"token":"x","method":"bogus","params":{}}"#).await;
    assert_eq!(v["error"]["code"], "unauthorized");
    assert_eq!(v["id"], 5);
    assert!(!audit_text().contains("unauth-marker"), "unauthorized requests are not audited");
    d.stop(&token).await;
}

#[tokio::test]
async fn second_daemon_refused() {
    let token = new_client("sd-client");
    let d = start().await;
    let e = valet::daemon::serve(Display::Headless, &d.sock).await.unwrap_err();
    assert!(e.to_string().contains("another valet daemon is running"), "{e}");
    // The first daemon still answers.
    let mut c = Client::connect(&d.sock, token.clone()).await.unwrap();
    c.call("ping", json!({})).await.unwrap();
    d.stop(&token).await;
}

#[tokio::test]
async fn stale_socket_replaced() {
    let token = new_client("ss-client");
    home();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("valet.sock");
    std::fs::write(&sock, "stale").unwrap();
    let s = sock.clone();
    let task = tokio::spawn(async move { valet::daemon::serve(Display::Headless, &s).await });
    wait_for_socket(&sock).await;
    let mut c = Client::connect(&sock, token.clone()).await.unwrap();
    c.call("ping", json!({})).await.unwrap();
    c.call("shutdown", json!({})).await.unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn socket_is_private() {
    let token = new_client("sp-client");
    let d = start().await;
    let mode = std::fs::metadata(&d.sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dmode = std::fs::metadata(d.sock.parent().unwrap()).unwrap().permissions().mode() & 0o777;
    assert_eq!(dmode, 0o700);
    d.stop(&token).await;
}

#[tokio::test]
async fn loose_socket_dir_is_tightened() {
    let token = new_client("ld-client");
    home();
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let sock = dir.path().join("valet.sock");
    let s = sock.clone();
    let task = tokio::spawn(async move { valet::daemon::serve(Display::Headless, &s).await });
    wait_for_socket(&sock).await;
    assert_eq!(std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777, 0o700);
    let mut c = Client::connect(&sock, token).await.unwrap();
    c.call("shutdown", json!({})).await.unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn audit_records_calls() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    let token = new_client("test");
    let base = common::serve_html(vec![("/a", PAGE.into())]).await;
    let d = start().await;
    let r: anyhow::Result<()> = async {
        let mut c = Client::connect(&d.sock, token.clone()).await?;
        c.call("ping", json!({})).await?;
        let info = c.call("open", json!({"profile": "daemon-audit", "url": format!("{base}/a")})).await?;
        let tab = info["tab"].as_str().unwrap().to_string();
        let snap = c.call("snapshot", json!({"tab": tab})).await?;
        let r = find_ref(snap["text"].as_str().unwrap(), "textbox \"Name\"");
        c.call("act", json!({"tab": tab, "ref": r, "action": "type", "value": "zq-secret-9"})).await?;
        let e = c.call("act", json!({"tab": tab, "ref": "e999", "action": "type", "value": "zq-secret-9"})).await.unwrap_err();
        assert!(e.to_string().starts_with("stale_ref:"), "{e}");
        Ok(())
    }
    .await;
    d.stop(&token).await;
    r.unwrap();
    let text = audit_text();
    assert!(!text.contains("zq-secret-9"), "typed text leaked");
    let mine: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["client"] == "test")
        .collect();
    let open = mine.iter().find(|v| v["method"] == "open").expect("open audited");
    assert_eq!(open["profile"], "daemon-audit");
    assert_eq!(open["ok"], true);
    let tab = open["tab"].as_str().expect("open records the new tab id");
    let snap = mine.iter().find(|v| v["method"] == "snapshot").expect("snapshot audited");
    assert_eq!((snap["profile"].as_str(), snap["tab"].as_str()), (Some("daemon-audit"), Some(tab)), "{snap}");
    let act = mine.iter().find(|v| v["method"] == "act" && v["ok"] == true).expect("act audited");
    assert_eq!(act["action"], "type");
    assert_eq!(act["value_len"], 11);
    assert_eq!((act["profile"].as_str(), act["tab"].as_str()), (Some("daemon-audit"), Some(tab)), "{act}");
    assert!(act["url"].as_str().is_some_and(|u| u.ends_with("/a")), "{act}");
    assert_eq!(act["opened_tabs"], json!([]), "{act}");
    let bad = mine.iter().find(|v| v["method"] == "act" && v["ok"] == false).expect("failed act audited");
    assert!(bad["error"].as_str().unwrap().starts_with("stale_ref"));
    assert_eq!(bad["profile"], "daemon-audit", "{bad}");
    assert!(mine.iter().filter(|v| v["method"] != "act").all(|v| v.get("opened_tabs").is_none()), "opened_tabs only on act");
    assert!(mine.iter().all(|v| v["method"] != "ping"), "ping not audited");
}

#[tokio::test]
async fn clients_reload_without_restart() {
    let first = new_client("rl-first");
    let d = start().await;
    let mut c = Client::connect(&d.sock, first.clone()).await.unwrap();
    c.call("tabs", json!({})).await.unwrap();
    let second = new_client("rl-second");
    let mut c2 = Client::connect(&d.sock, second).await.unwrap();
    c2.call("tabs", json!({})).await.unwrap();
    // Removing a client takes effect too.
    let path = clients_path();
    let mut all = Clients::load(&path).unwrap();
    all.remove("rl-second").unwrap();
    all.save(&path).unwrap();
    let e = c2.call("tabs", json!({})).await.unwrap_err();
    assert!(e.to_string().starts_with("unauthorized:"), "{e}");
    d.stop(&first).await;
}

#[tokio::test]
async fn oversized_line_rejected() {
    let token = new_client("ov-client");
    let d = start().await;
    let s = UnixStream::connect(&d.sock).await.unwrap();
    let (r, mut w) = s.into_split();
    let big = vec![b'a'; 1024 * 1024 + 10];
    // The daemon may close before we finish writing.
    let _ = w.write_all(&big).await;
    let _ = w.write_all(b"\n").await;
    let mut rd = BufReader::new(r);
    let mut l = String::new();
    rd.read_line(&mut l).await.unwrap();
    let v: Value = serde_json::from_str(&l).unwrap();
    assert_eq!(v["error"]["code"], "bad_request");
    assert_eq!(v["id"], 0);
    let mut rest = String::new();
    assert_eq!(rd.read_line(&mut rest).await.unwrap_or(0), 0, "connection closed");
    // A malformed line is answered but doesn't kill the daemon.
    let v = raw(&d.sock, "not json").await;
    assert_eq!(v["error"]["code"], "bad_request");
    d.stop(&token).await;
}

/// Sends `shutdown` to whatever daemon answers on the socket, on drop.
struct ShutdownOnDrop(PathBuf, String);
impl Drop for ShutdownOnDrop {
    fn drop(&mut self) {
        use std::io::{BufRead, Write};
        if let Ok(mut s) = std::os::unix::net::UnixStream::connect(&self.0) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
            let line = json!({"id": 1, "token": self.1, "method": "shutdown", "params": {}});
            let _ = writeln!(s, "{line}");
            let _ = std::io::BufReader::new(s).read_line(&mut String::new());
        }
    }
}

#[tokio::test]
async fn connect_or_start_spawns_daemon() {
    let token = new_client("cs-client");
    let sock = valet::paths::socket_path();
    assert!(UnixStream::connect(&sock).await.is_err());
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_valet"));
    // Stops the spawned daemon even if an assertion below fails.
    let _guard = ShutdownOnDrop(sock.clone(), token.clone());
    let mut c = Client::connect_or_start_with(&exe, token.clone()).await.unwrap();
    assert_eq!(c.call("ping", json!({})).await.unwrap()["version"], env!("CARGO_PKG_VERSION"));
    // A second connect reuses the running daemon.
    let mut c2 = Client::connect_or_start_with(&exe, token).await.unwrap();
    c2.call("tabs", json!({})).await.unwrap();
    c2.call("shutdown", json!({})).await.unwrap();
    for _ in 0..100 {
        if !sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!sock.exists());
}

#[tokio::test]
async fn concurrent_daemons_on_stale_socket_exactly_one_wins() {
    let token = new_client("cd-client");
    home();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("valet.sock");
    // A dead socket: bind, then drop the listener but keep the file.
    drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
    assert!(sock.exists());
    let spawn = |s: PathBuf| tokio::spawn(async move { valet::daemon::serve(Display::Headless, &s).await });
    let (mut a, mut b) = (spawn(sock.clone()), spawn(sock.clone()));
    // The loser returns promptly with the error.
    let (loser_res, winner) = tokio::select! {
        r = &mut a => (r.unwrap(), b),
        r = &mut b => (r.unwrap(), a),
    };
    let e = loser_res.unwrap_err();
    assert!(e.to_string().contains("another valet daemon is running"), "{e}");
    wait_for_socket(&sock).await;
    let mut c = Client::connect(&sock, token).await.unwrap();
    c.call("ping", json!({})).await.unwrap();
    c.call("shutdown", json!({})).await.unwrap();
    winner.await.unwrap().unwrap();
    assert!(!sock.exists());
}

#[tokio::test]
async fn symlinked_socket_dir_refused() {
    home();
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let e = valet::daemon::serve(Display::Headless, &link.join("valet.sock")).await.unwrap_err();
    assert!(e.to_string().contains("symlink"), "{e}");
    assert!(!real.join("valet.sock").exists());
}

#[tokio::test]
async fn shutdown_leaves_a_newer_daemons_socket() {
    let token = new_client("ns-client");
    home();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("valet.sock");
    let s = sock.clone();
    let task = tokio::spawn(async move { valet::daemon::serve(Display::Headless, &s).await });
    wait_for_socket(&sock).await;
    let mut c = Client::connect(&sock, token).await.unwrap();
    // Someone replaces the socket file behind the daemon's back.
    std::fs::remove_file(&sock).unwrap();
    let _other = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let ino = std::fs::metadata(&sock).unwrap();
    c.call("shutdown", json!({})).await.unwrap();
    task.await.unwrap().unwrap();
    assert!(sock.exists(), "a socket that is not ours must survive shutdown");
    assert_eq!(std::fs::metadata(&sock).unwrap().len(), ino.len());
}

/// Processes whose command line mentions `needle` (skipping ourselves).
fn pids_mentioning(needle: &str) -> Vec<u32> {
    let me = std::process::id();
    let mut out = vec![];
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        if pid == me {
            continue;
        }
        if let Ok(c) = std::fs::read(format!("/proc/{pid}/cmdline"))
            && String::from_utf8_lossy(&c).contains(needle)
        {
            out.push(pid);
        }
    }
    out
}

/// SIGKILLs the listed pids on drop, so a failed assertion leaves nothing behind.
struct KillOnDrop(Vec<u32>, String);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let mut pids = self.0.clone();
        pids.extend(pids_mentioning(&self.1));
        for p in pids {
            // SAFETY: plain kill(2).
            unsafe { libc::kill(p as i32, libc::SIGKILL) };
        }
    }
}

#[tokio::test]
async fn killed_daemon_leaves_no_chromium() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let home_s = home.path().to_str().unwrap().to_owned();
    let exe = env!("CARGO_BIN_EXE_valet");
    let run = |args: &[&str], token: Option<&str>| {
        let mut c = std::process::Command::new(exe);
        c.args(args).env("VALET_HOME", &home_s).env("VALET_DISPLAY", "headless").env_remove("VALET_TOKEN");
        if let Some(t) = token {
            c.env("VALET_TOKEN", t);
        }
        c.output().unwrap()
    };
    let token = String::from_utf8(run(&["client", "add", "kill-test"], None).stdout).unwrap().trim().to_owned();
    let mut daemon = std::process::Command::new(exe)
        .arg("serve")
        .env("VALET_HOME", &home_s)
        .env("VALET_DISPLAY", "headless")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut guard = KillOnDrop(vec![daemon.id()], home_s.clone());
    let sock = home.path().join("runtime/valet.sock");
    for _ in 0..100 {
        if UnixStream::connect(&sock).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let o = run(&["open", "kill-test", "about:blank"], Some(&token));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let chromes = pids_mentioning(&home_s).into_iter().filter(|p| *p != daemon.id()).collect::<Vec<_>>();
    assert!(!chromes.is_empty(), "no Chromium running for the profile");
    guard.0.extend(&chromes);
    // SAFETY: plain kill(2) on our child.
    unsafe { libc::kill(daemon.id() as i32, libc::SIGKILL) };
    daemon.wait().unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(5);
    let mut left = pids_mentioning(&home_s);
    while !left.is_empty() && std::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(100)).await;
        left = pids_mentioning(&home_s);
    }
    assert!(left.is_empty(), "Chromium outlived the killed daemon: {left:?}");
}

#[tokio::test]
async fn wait_human_is_audited_with_reason_and_outcome() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    home();
    let token = new_client("wait-audit-client");
    let base = common::serve_html(vec![("/", "<html><head><title>W</title></head><body><h1>W</h1></body></html>".into())]).await;
    let notify = tempfile::tempdir().unwrap();
    let bin = notify.path().join("fake-notify");
    std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-notify"), &bin).unwrap();
    std::fs::write(notify.path().join("reply"), "done").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("run").join("valet.sock");
    let s = sock.clone();
    let n = std::sync::Arc::new(valet::notify::Notifier::with_binary(bin));
    let task = tokio::spawn(async move {
        valet::daemon::serve_full(Display::Headless, Some(Display::Headless), &s, None, vec![], n).await
    });
    wait_for_socket(&sock).await;
    let d = Daemon { sock, task, _dir: dir };
    let long = "r".repeat(300);
    let r: anyhow::Result<()> = async {
        let mut c = Client::connect(&d.sock, token.clone()).await?;
        c.call("open", json!({"profile": "daemon-wait", "url": format!("{base}/")})).await?;
        let res = c.call("wait_human", json!({"tab": "t1", "reason": long, "timeout_s": 30})).await?;
        assert_eq!(res["outcome"], "done", "{res}");
        assert_eq!(res["title"], "W");
        Ok(())
    }
    .await;
    d.stop(&token).await;
    r.unwrap();
    let line: Value = audit_text()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["method"] == "wait_human" && v["profile"] == "daemon-wait")
        .expect("wait_human audit line");
    assert_eq!(line["status"], "done");
    assert_eq!(line["reason"].as_str().unwrap().len(), 120);
    assert_eq!(line["ok"], true);
}

/// A daemon with a fake notifier (files in the returned dir) and a headless
/// handoff display.
async fn start_with_notifier(reply: &str) -> (Daemon, tempfile::TempDir) {
    home();
    let notify = tempfile::tempdir().unwrap();
    let bin = notify.path().join("fake-notify");
    std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-notify"), &bin).unwrap();
    std::fs::write(notify.path().join("reply"), reply).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("run").join("valet.sock");
    let s = sock.clone();
    let n = std::sync::Arc::new(valet::notify::Notifier::with_binary(bin));
    let task = tokio::spawn(async move {
        valet::daemon::serve_full(Display::Headless, Some(Display::Headless), &s, None, vec![], n).await
    });
    wait_for_socket(&sock).await;
    (Daemon { sock, task, _dir: dir }, notify)
}

/// Wait (bounded) until `f` holds.
async fn eventually(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < end {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    f()
}

fn proc_alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.contains(") Z "))
}

/// Chromium processes of a profile.
fn profile_pids(profile: &str) -> Vec<u32> {
    let dir = valet::paths::profile_dir(profile).unwrap();
    pids_mentioning(&format!("--user-data-dir={}", dir.display()))
}

/// Send one request on a raw connection and leave it open.
async fn send_raw(sock: &Path, token: &str, method: &str, params: Value) -> UnixStream {
    let mut s = UnixStream::connect(sock).await.unwrap();
    let line = json!({"id": 1, "token": token, "method": method, "params": params}).to_string();
    s.write_all(format!("{line}\n").as_bytes()).await.unwrap();
    s
}

const WAIT_PAGE: &str = "<html><head><title>W</title></head><body><h1>W</h1></body></html>";

#[tokio::test]
async fn client_hanging_up_ends_wait_human() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    let token = new_client("hangup-wait-client");
    let base = common::serve_html(vec![("/", WAIT_PAGE.into())]).await;
    let (d, notify) = start_with_notifier("sleep:120").await;
    let p = "daemon-hangup";
    let r: anyhow::Result<()> = async {
        let mut c = Client::connect(&d.sock, token.clone()).await?;
        c.call("open", json!({"profile": p, "url": format!("{base}/")})).await?;
        let conn = send_raw(&d.sock, &token, "wait_human", json!({"tab": "t1", "reason": "2FA", "timeout_s": 300})).await;
        let log = notify.path().join("log");
        assert!(eventually(30, || log.exists()).await, "never asked");
        let shown = profile_pids(p);
        assert!(!shown.is_empty());
        // The agent gives up: the window must go away now, not in 5 minutes.
        drop(conn);
        assert!(eventually(20, || shown.iter().all(|p| !proc_alive(*p))).await, "shown browser still up");
        // The dropped request still leaves an audit line.
        let cancelled = |l: &serde_json::Value| {
            l["client"] == "hangup-wait-client" && l["method"] == "wait_human" && l["ok"] == false && l["error"] == "cancelled"
        };
        assert!(
            eventually(10, || audit_text().lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).any(|l| cancelled(&l))).await,
            "no audit line for the cancelled wait_human"
        );
        assert!(eventually(20, || !profile_pids(p).is_empty()).await, "browser not back out of sight");
        // Another client's handoff on the profile isn't blocked.
        std::fs::write(notify.path().join("reply"), "done")?;
        let res = tokio::time::timeout(
            Duration::from_secs(40),
            c.call("wait_human", json!({"tab": "t1", "reason": "again", "timeout_s": 30})),
        )
        .await??;
        assert_eq!(res["outcome"], "done", "{res}");
        assert_eq!(res["notified"], true, "{res}");
        Ok(())
    }
    .await;
    d.stop(&token).await;
    r.unwrap();
}

#[tokio::test]
async fn client_hanging_up_withdraws_the_approval_request() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    let token = new_client("hangup-act-client");
    let page = "<html><body><h1>Before</h1><button onclick=\"document.querySelector('h1').textContent='Fired'\">Publish</button></body></html>";
    let base = common::serve_html(vec![("/", page.into())]).await;
    let (d, notify) = start_with_notifier("sleep:120").await;
    let r: anyhow::Result<()> = async {
        let mut c = Client::connect(&d.sock, token.clone()).await?;
        c.call("open", json!({"profile": "daemon-hangup-act", "url": format!("{base}/")})).await?;
        let snap = c.call("snapshot", json!({"tab": "t1"})).await?;
        let b = find_ref(snap["text"].as_str().unwrap(), "button \"Publish\"");
        let conn = send_raw(&d.sock, &token, "act", json!({"tab": "t1", "ref": b, "action": "click"})).await;
        let pid_file = notify.path().join("pid");
        assert!(eventually(30, || pid_file.exists()).await, "never asked");
        let pid: u32 = std::fs::read_to_string(&pid_file)?.trim().parse()?;
        drop(conn);
        assert!(eventually(10, || !proc_alive(pid)).await, "approval request still showing");
        let snap = c.call("snapshot", json!({"tab": "t1"})).await?;
        assert!(snap["text"].as_str().unwrap().contains("Before"), "clicked anyway");
        Ok(())
    }
    .await;
    d.stop(&token).await;
    r.unwrap();
}

#[tokio::test]
async fn mcp_cancel_ends_wait_human() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    let token = new_client("mcp-cancel-client");
    let base = common::serve_html(vec![("/", WAIT_PAGE.into())]).await;
    let (d, notify) = start_with_notifier("sleep:120").await;
    let p = "daemon-mcp-cancel";
    let r: anyhow::Result<()> = async {
        let mut c = Client::connect(&d.sock, token.clone()).await?;
        c.call("open", json!({"profile": p, "url": format!("{base}/")})).await?;
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let (sr, sw) = tokio::io::split(theirs);
        let server = valet::mcp::Server::with_socket(Some(token.clone()), d.sock.clone());
        let mcp = tokio::spawn(valet::mcp::serve_io(server, sr, sw));
        let (or, mut ow) = tokio::io::split(ours);
        let mut lines = BufReader::new(or).lines();
        let call = json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
            "params":{"name":"wait_human","arguments":{"tab":"t1","reason":"2FA","timeout_s":300}}});
        ow.write_all(format!("{call}\n").as_bytes()).await?;
        let log = notify.path().join("log");
        assert!(eventually(30, || log.exists()).await, "never asked");
        let shown = profile_pids(p);
        let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7,"reason":"user"}});
        ow.write_all(format!("{cancel}\n").as_bytes()).await?;
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await??.expect("a reply");
        let v: Value = serde_json::from_str(&line)?;
        assert_eq!(v["id"], 7, "{v}");
        assert_eq!(v["result"]["isError"], true, "{v}");
        assert!(v["result"]["content"][0]["text"].as_str().unwrap().starts_with("cancelled:"), "{v}");
        assert!(eventually(20, || shown.iter().all(|p| !proc_alive(*p))).await, "shown browser still up");
        // The server keeps working (it reconnects).
        let tabs = json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"tabs","arguments":{}}});
        ow.write_all(format!("{tabs}\n").as_bytes()).await?;
        let line = tokio::time::timeout(Duration::from_secs(20), lines.next_line()).await??.expect("a reply");
        let v: Value = serde_json::from_str(&line)?;
        assert_eq!(v["id"], 8, "{v}");
        assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("t1"), "{v}");
        // Input closed: the server ends.
        drop((ow, lines));
        tokio::time::timeout(Duration::from_secs(10), mcp).await???;
        Ok(())
    }
    .await;
    d.stop(&token).await;
    r.unwrap();
}
