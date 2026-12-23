use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use valet::config::{OpConfig, OpMode};
use valet::notify::Notifier;
use valet::onepassword::Op;
use std::sync::Arc;

const TOKEN: &str = "ops_abc+def/ghi=";

struct Rig {
    dir: TempDir,
    bin: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        // Copy the fake into the temp dir so its path identifies the process.
        let bin = p.join("fake-op");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-op"),
            &bin,
        )
        .unwrap();
        std::fs::write(p.join("token"), TOKEN).unwrap();
        std::fs::write(p.join("items.json"),
            r#"[{"id":"g1","title":"Google dev","urls":[{"href":"https://accounts.google.com","primary":true}]}]"#).unwrap();
        std::fs::write(p.join("item-g1.json"), r#"{"id":"g1","title":"Google dev","fields":[
            {"id":"username","type":"STRING","purpose":"USERNAME","label":"username","value":"dev@example.com"},
            {"id":"password","type":"CONCEALED","purpose":"PASSWORD","label":"password","value":"hunter2-fixture"},
            {"id":"notes","type":"STRING","purpose":"NOTES","label":"notes","value":"not a credential"}],
            "urls":[{"href":"https://accounts.google.com","primary":true}]}"#).unwrap();
        std::fs::write(p.join("otp-g1"), "123456\n").unwrap();
        std::fs::write(
            p.join("item-n1.json"),
            r#"{"id":"n1","title":"No otp","fields":[],"urls":[]}"#,
        )
        .unwrap();
        Rig { dir, bin }
    }
    fn path(&self, f: &str) -> PathBuf {
        self.dir.path().join(f)
    }
    fn op(&self) -> Op {
        // Env for the child is set per Op, not process-wide.
        self.with_env(Op::new_with_binary(sa_cfg(), self.bin.clone()))
    }
    fn desktop_op(&self, cfg: OpConfig) -> Op {
        std::fs::write(self.path("desktop"), "").unwrap();
        self.with_env(Op::new_with_binary(cfg, self.bin.clone()))
    }
    fn with_env(&self, op: Op) -> Op {
        op.with_env("FAKE_OP_DIR", self.dir.path().to_str().unwrap())
            .with_env("FAKE_OP_LOG", self.path("log").to_str().unwrap())
    }
    fn log(&self) -> String {
        std::fs::read_to_string(self.path("log")).unwrap_or_default()
    }
}

/// The service-account setup these tests were written for.
fn sa_cfg() -> OpConfig {
    OpConfig { mode: OpMode::ServiceAccount, vault: "Agent Browser".into(), ..OpConfig::default() }
}

#[tokio::test]
async fn desktop_mode_reads_no_token_and_searches_all_vaults() {
    let r = Rig::new();
    let op = r.desktop_op(OpConfig::default());
    let items = op.items().await.unwrap();
    assert!(!items.is_empty());
    let c = op.credentials("g1").await.unwrap();
    assert_eq!(c.password.as_ref().unwrap().expose(), "hunter2-fixture");
    assert_eq!(op.otp("g1").await.unwrap().unwrap().expose(), "123456");
    let log = r.log();
    assert!(!log.lines().any(|l| l.starts_with("read ")), "no token read in desktop mode:\n{log}");
    assert!(log.lines().all(|l| l.ends_with("| no")), "no token env in desktop mode:\n{log}");
    assert!(!log.contains("--vault"), "all vaults by default:\n{log}");
    assert!(log.lines().next().unwrap().contains("--categories Login"), "{log}");
}

#[tokio::test]
async fn desktop_mode_passes_vault_and_account_when_set() {
    let r = Rig::new();
    let cfg = OpConfig { vault: "Personal".into(), account: "my.1password.com".into(), ..OpConfig::default() };
    let op = r.desktop_op(cfg);
    op.items().await.unwrap();
    op.credentials("g1").await.unwrap();
    let log = r.log();
    for l in log.lines() {
        assert!(l.contains("--vault Personal") && l.contains("--account my.1password.com"), "{l}");
    }
}

#[tokio::test]
async fn desktop_mode_locked_app_is_unavailable() {
    let r = Rig::new();
    std::fs::write(r.path("desktop_err"), "authorization prompt dismissed, please try again").unwrap();
    let op = r.desktop_op(OpConfig::default());
    let e = op.items().await.unwrap_err().to_string();
    assert!(e.starts_with("onepassword_unavailable:"), "{e}");
    assert!(e.contains("authorization prompt dismissed"), "{e}");
}

#[tokio::test]
async fn token_only_in_env() {
    let r = Rig::new();
    let op = r.op();
    op.items().await.unwrap();
    op.credentials("g1").await.unwrap();
    let log = r.log();
    assert!(
        log.lines()
            .any(|l| l.starts_with("read ") && l.ends_with("| no")),
        "{log}"
    );
    let item_lines: Vec<_> = log.lines().filter(|l| l.starts_with("item ")).collect();
    assert_eq!(item_lines.len(), 2);
    assert!(item_lines.iter().all(|l| l.ends_with("| yes")), "{log}");
    assert!(!log.contains(TOKEN));
}

#[tokio::test]
async fn reads_username_password_and_otp() {
    let r = Rig::new();
    let op = r.op();
    let c = op.credentials("g1").await.unwrap();
    assert_eq!(c.username.as_ref().unwrap().expose(), "dev@example.com");
    assert_eq!(c.password.as_ref().unwrap().expose(), "hunter2-fixture");
    let dbg = format!("{c:?}");
    assert!(
        !dbg.contains("hunter2") && !dbg.contains("dev@example.com"),
        "{dbg}"
    );
    let otp = op.otp("g1").await.unwrap().unwrap();
    assert_eq!(otp.expose(), "123456");
    assert_eq!(format!("{otp:?}"), "***");
    assert_eq!(format!("{otp}"), "***");
}

#[tokio::test]
async fn token_read_once() {
    let r = Rig::new();
    let op = r.op();
    op.items().await.unwrap();
    op.credentials("g1").await.unwrap();
    op.otp("g1").await.unwrap();
    assert_eq!(
        r.log().lines().filter(|l| l.starts_with("read ")).count(),
        1
    );
}

#[tokio::test]
async fn token_fetch_single_flight() {
    let r = Rig::new();
    std::fs::write(r.path("read_delay"), "0.5").unwrap();
    let op = r.op();
    let (a, b) = tokio::join!(op.items(), op.credentials("g1"));
    a.unwrap();
    b.unwrap();
    assert_eq!(
        r.log().lines().filter(|l| l.starts_with("read ")).count(),
        1
    );
}

#[tokio::test]
async fn garbage_list_is_unavailable() {
    let r = Rig::new();
    std::fs::write(r.path("items.json"), "garbage").unwrap();
    let e = r.op().items().await.unwrap_err().to_string();
    assert!(e.starts_with("onepassword_unavailable:"), "{e}");
}

#[tokio::test]
async fn token_with_base64_chars_fully_scrubbed() {
    let r = Rig::new();
    std::fs::write(r.path("item_err"), format!("auth failed for {TOKEN} sorry")).unwrap();
    let op = r.op();
    let e = op.items().await.unwrap_err().to_string();
    assert!(e.starts_with("onepassword_unavailable:"), "{e}");
    for bad in ["abc", "def", "ghi="] {
        assert!(!e.contains(bad), "{e}");
    }
    assert!(e.contains("***"));
}

#[tokio::test]
async fn missing_op_is_unavailable() {
    let r = Rig::new();
    let op = r.with_env(Op::new_with_binary(
        sa_cfg(),
        "/nonexistent/op".into(),
    ));
    let t = Instant::now();
    let e = op.items().await.unwrap_err().to_string();
    assert!(e.starts_with("onepassword_unavailable:"), "{e}");
    assert!(t.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn read_timeout_kills_op() {
    let r = Rig::new();
    std::fs::write(r.path("read_sleep"), "30").unwrap();
    let op = r
        .op()
        .with_timeouts(Duration::from_secs(1), Duration::from_secs(20));
    let t = Instant::now();
    let e = op.items().await.unwrap_err().to_string();
    assert!(e.starts_with("onepassword_unavailable:"), "{e}");
    assert!(t.elapsed() < Duration::from_secs(3));
    let pid: u32 = std::fs::read_to_string(r.path("read_pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let proc = format!("/proc/{pid}");
    for _ in 0..20 {
        if !Path::new(&proc).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !Path::new(&proc).exists(),
        "fake op (pid {pid}) still running"
    );
}

#[tokio::test]
async fn stderr_is_scrubbed() {
    let r = Rig::new();
    std::fs::write(r.path("read_err"), "bad token ops_abcDEF123 for you").unwrap();
    let e = r.op().items().await.unwrap_err().to_string();
    assert!(e.starts_with("onepassword_unavailable:"), "{e}");
    assert!(e.contains("***") && !e.contains("ops_abc"), "{e}");
}

#[tokio::test]
async fn no_otp_is_none() {
    let r = Rig::new();
    assert!(r.op().otp("n1").await.unwrap().is_none());
}

fn reads(r: &Rig) -> usize {
    r.log().lines().filter(|l| l.starts_with("read ")).count()
}

#[tokio::test]
async fn auth_error_drops_cached_token() {
    let r = Rig::new();
    let op = r.op();
    op.credentials("g1").await.unwrap();
    std::fs::write(r.path("item_err"), "[ERROR] 2026/12/22 401: Unauthorized: Invalid token").unwrap();
    assert!(op.items().await.is_err());
    std::fs::remove_file(r.path("item_err")).unwrap();
    op.items().await.unwrap();
    assert_eq!(reads(&r), 2, "{}", r.log());
}

#[tokio::test]
async fn other_item_error_keeps_token() {
    let r = Rig::new();
    let op = r.op();
    op.credentials("g1").await.unwrap();
    std::fs::write(r.path("item_err"), "[ERROR] connection reset by peer").unwrap();
    assert!(op.items().await.is_err());
    std::fs::remove_file(r.path("item_err")).unwrap();
    op.items().await.unwrap();
    assert_eq!(reads(&r), 1, "{}", r.log());
}

#[tokio::test]
async fn op_check_rereads_token() {
    let r = Rig::new();
    let login = valet::login::Login::new(r.op(), false);
    login.check().await.unwrap();
    login.check().await.unwrap();
    assert_eq!(reads(&r), 2, "{}", r.log());
    assert_eq!(r.log().lines().filter(|l| l.starts_with("item list")).count(), 2, "{}", r.log());
}

const NUDGE_LINE: &str = "1Password approval needed";

/// A fake notifier next to its log, in its own temp dir.
fn fake_notifier() -> (TempDir, Arc<Notifier>) {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("fake-notify");
    std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-notify"), &bin).unwrap();
    (d, Arc::new(Notifier::with_binary(bin)))
}

async fn nudges(d: &TempDir) -> usize {
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::read_to_string(d.path().join("log")).unwrap_or_default().matches(NUDGE_LINE).count()
}

#[tokio::test]
async fn slow_desktop_call_nudges_exactly_once() {
    let r = Rig::new();
    std::fs::write(r.path("item_delay"), "1.5").unwrap();
    let (nd, n) = fake_notifier();
    let op = r.desktop_op(OpConfig::default()).with_notifier(n).with_nudge_after(Duration::from_millis(500));
    assert!(!op.items().await.unwrap().is_empty());
    assert_eq!(nudges(&nd).await, 1);
    let log = std::fs::read_to_string(nd.path().join("log")).unwrap();
    assert!(log.contains("Valet is waiting for you to approve 1Password (up to 60 s)."), "{log}");
}

#[tokio::test]
async fn fast_desktop_call_does_not_nudge() {
    let r = Rig::new();
    let (nd, n) = fake_notifier();
    let op = r.desktop_op(OpConfig::default()).with_notifier(n);
    assert!(!op.items().await.unwrap().is_empty());
    assert_eq!(nudges(&nd).await, 0);
}

#[tokio::test]
async fn service_account_nudges_only_for_the_token_read() {
    let r = Rig::new();
    std::fs::write(r.path("read_delay"), "1.5").unwrap();
    let (nd, n) = fake_notifier();
    let op = r.op().with_notifier(n).with_nudge_after(Duration::from_millis(500));
    op.items().await.unwrap();
    assert_eq!(nudges(&nd).await, 1);

    // A slow item command with the token in hand does not nudge.
    std::fs::remove_file(r.path("read_delay")).unwrap();
    std::fs::write(r.path("item_delay"), "1.5").unwrap();
    let (nd2, n2) = fake_notifier();
    let op = r.op().with_notifier(n2).with_nudge_after(Duration::from_millis(500));
    op.items().await.unwrap();
    assert_eq!(nudges(&nd2).await, 0);
}
