mod common;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    out: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(token: Option<&str>) -> Mcp {
        Mcp::start_env(token, &[])
    }

    fn start_env(token: Option<&str>, env: &[(&str, &str)]) -> Mcp {
        let mut c = Command::new(env!("CARGO_BIN_EXE_valet"));
        c.arg("mcp")
            .env("VALET_HOME", common::test_home())
            .env("VALET_DISPLAY", "headless")
            .env_remove("VALET_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in env {
            c.env(k, v);
        }
        if let Some(t) = token {
            c.env("VALET_TOKEN", t);
        }
        let mut child = c.spawn().unwrap();
        let stdin = child.stdin.take();
        let out = BufReader::new(child.stdout.take().unwrap());
        Mcp { child, stdin, out, next: 1 }
    }

    fn send(&mut self, v: Value) {
        let w = self.stdin.as_mut().unwrap();
        writeln!(w, "{v}").unwrap();
        w.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        assert!(self.out.read_line(&mut line).unwrap() > 0, "server closed stdout");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("stdout not JSON ({e}): {line}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let r = self.recv();
        assert_eq!(r["id"], json!(id));
        r
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        self.request("tools/call", json!({"name": name, "arguments": args}))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

fn valet(token: Option<&str>, args: &[&str]) -> std::process::Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_valet"));
    c.args(args)
        .env("VALET_HOME", common::test_home())
        .env("VALET_DISPLAY", "headless")
        .env_remove("VALET_TOKEN");
    if let Some(t) = token {
        c.env("VALET_TOKEN", t);
    }
    c.output().unwrap()
}

/// Stops the auto-started daemon even when an assertion fails.
struct StopGuard(String);
impl Drop for StopGuard {
    fn drop(&mut self) {
        let _ = valet(Some(&self.0), &["stop"]);
    }
}

/// The tests share one VALET_HOME and so one daemon; run the daemon tests one at a time.
static DAEMON: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn new_token() -> String {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = format!("mcp{}", N.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    let o = valet(None, &["client", "add", &name]);
    assert!(o.status.success());
    String::from_utf8_lossy(&o.stdout).trim().to_owned()
}

fn text(r: &Value) -> String {
    r["result"]["content"][0]["text"].as_str().unwrap_or("").to_owned()
}

#[test]
fn initialize_and_list() {
    let mut m = Mcp::start(None);
    let r = m.request("initialize", json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}));
    assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(r["result"]["serverInfo"]["name"], "valet");
    assert!(r["result"]["capabilities"]["tools"].is_object());
    assert!(r["result"]["instructions"].as_str().unwrap().contains("snapshot"));
    // Notification gets no reply; the next response is for the ping.
    m.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    let r = m.request("ping", json!({}));
    assert_eq!(r["result"], json!({}));
    let r = m.request("tools/list", json!({}));
    let tools = r["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["act", "close", "login", "navigate", "open", "screenshot", "snapshot", "tabs", "wait_human"]);
    assert_eq!(names.len(), 9, "op_check and op_reset are CLI only");
    let wh = tools.iter().find(|t| t["name"] == "wait_human").unwrap();
    assert_eq!(
        wh["description"],
        "Ask the owner to do something in this tab you can't (2FA, passkey, CAPTCHA, a decision). Shows them the tab and waits until they're done. The page is reloaded when it is shown and again when it comes back: sign-ins and ordinary field values are kept, but not passwords, attached files or the step of a multi-step form. Check the form afterwards. Say why in reason."
    );
    assert_eq!(wh["inputSchema"]["required"], json!(["tab", "reason"]));
    let login = tools.iter().find(|t| t["name"] == "login").unwrap();
    assert_eq!(login["inputSchema"]["required"], json!(["tab"]));
    assert!(login["description"].as_str().unwrap().contains("needs_human (call wait_human with the reason)"), "{login}");
    assert!(login["inputSchema"]["properties"]["item"].is_object());
    let act = tools.iter().find(|t| t["name"] == "act").unwrap();
    assert_eq!(act["inputSchema"]["properties"]["action"]["enum"].as_array().unwrap().len(), 5);
    // Without a token, calls are tool errors.
    let r = m.call("tabs", json!({}));
    assert_eq!(r["result"]["isError"], true);
    assert_eq!(text(&r), "set VALET_TOKEN (valet client add <name>)");
}

#[test]
fn protocol_edge_cases() {
    let mut m = Mcp::start(Some(""));
    // Empty token counts as missing.
    let r = m.call("tabs", json!({}));
    assert_eq!(text(&r), "set VALET_TOKEN (valet client add <name>)");
    // String ids are echoed as strings.
    m.send(json!({"jsonrpc":"2.0","id":"abc","method":"ping"}));
    let r = m.recv();
    assert_eq!(r["id"], "abc");
    // Invalid JSON.
    let w = m.stdin.as_mut().unwrap();
    writeln!(w, "{{not json").unwrap();
    let r = m.recv();
    assert_eq!(r["error"]["code"], -32700);
    assert!(r["id"].is_null());
    // Batch arrays are not supported.
    m.send(json!([{"jsonrpc":"2.0","id":1,"method":"ping"}]));
    let r = m.recv();
    assert_eq!(r["error"]["code"], -32600);
    assert!(r["id"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnects_after_daemon_restart() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    let _serial = DAEMON.lock().await;
    let token = new_token();
    let _guard = StopGuard(token.clone());
    let mut m = Mcp::start(Some(&token));
    assert!(m.call("tabs", json!({}))["result"]["isError"].is_null());
    assert!(valet(Some(&token), &["stop"]).status.success());
    let r = m.call("tabs", json!({}));
    assert!(r["result"]["isError"].is_null(), "{r}");
}

#[test]
fn unknown_method() {
    let mut m = Mcp::start(None);
    m.send(json!({"jsonrpc":"2.0","id":5,"method":"nope"}));
    let r = m.recv();
    assert_eq!(r["id"], 5);
    assert_eq!(r["error"]["code"], -32601);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_open_and_snapshot() {
    let _serial = DAEMON.lock().await;
    if common::chrome_or_skip().is_none() {
        return;
    }
    let base = common::serve_html(vec![("/", "<html><head><title>M</title></head><body><h1>Hello</h1></body></html>".to_owned())]).await;
    let token = new_token();
    let _guard = StopGuard(token.clone());
    let mut m = Mcp::start(Some(&token));
    let r = m.call("open", json!({"profile":"test","url":format!("{base}/")}));
    assert!(text(&r).contains("t1"), "{r}");
    let r = m.call("snapshot", json!({"tab":"t1"}));
    assert!(text(&r).contains("heading"), "{r}");
    let r = m.call("screenshot", json!({"tab":"t1"}));
    assert_eq!(r["result"]["content"][0]["type"], "image");
    assert_eq!(r["result"]["content"][0]["mimeType"], "image/png");
    let r = m.call("tabs", json!({}));
    assert!(text(&r).contains("t1"), "{r}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_error_is_result() {
    let _serial = DAEMON.lock().await;
    if common::chrome_or_skip().is_none() {
        return;
    }
    let token = new_token();
    let _guard = StopGuard(token.clone());
    let mut m = Mcp::start(Some(&token));
    let r = m.call("close", json!({"tab":"t9"}));
    assert!(r["error"].is_null(), "{r}");
    assert_eq!(r["result"]["isError"], true);
    assert!(text(&r).starts_with("unknown_tab:"), "{r}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_human_over_mcp() {
    let _serial = DAEMON.lock().await;
    if common::chrome_or_skip().is_none() {
        return;
    }
    let base = common::serve_html(vec![("/", "<html><head><title>Handoff</title></head><body><h1>Hi</h1></body></html>".to_owned())]).await;
    let notify = tempfile::tempdir().unwrap();
    let bin = notify.path().join("fake-notify");
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-notify"), &bin).unwrap();
    std::fs::write(notify.path().join("reply"), "done").unwrap();
    let token = new_token();
    let _guard = StopGuard(token.clone());
    let mut m = Mcp::start_env(
        Some(&token),
        &[("VALET_NOTIFY", bin.to_str().unwrap()), ("VALET_HANDOFF_DISPLAY", "headless")],
    );
    let r = m.call("wait_human", json!({"tab":"t9","reason":"x"}));
    assert_eq!(r["result"]["isError"], true);
    assert!(text(&r).starts_with("unknown_tab:"), "{r}");
    let r = m.call("open", json!({"profile":"mcp-handoff","url":format!("{base}/")}));
    assert!(text(&r).contains("t1"), "{r}");
    let r = m.call("wait_human", json!({"tab":"t1","reason":"Solve the CAPTCHA","timeout_s":30}));
    assert!(r["result"]["isError"].is_null(), "{r}");
    let t = text(&r);
    assert!(t.starts_with("done\n"), "{t}");
    assert!(t.contains("Handoff"), "{t}");
    let log = std::fs::read_to_string(notify.path().join("log")).unwrap();
    assert!(log.contains("Solve the CAPTCHA"), "{log}");
    let r = m.call("snapshot", json!({"tab":"t1"}));
    assert!(text(&r).contains("heading"), "{r}");
}
