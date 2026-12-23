use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use valet::notify::{Ask, Notifier};

struct Rig {
    dir: TempDir,
    bin: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake-notify");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-notify"),
            &bin,
        )
        .unwrap();
        Rig { dir, bin }
    }
    fn path(&self, f: &str) -> PathBuf {
        self.dir.path().join(f)
    }
    fn notifier(&self) -> Notifier {
        Notifier::with_binary(self.bin.clone())
    }
    fn reply(&self, s: &str) {
        std::fs::write(self.path("reply"), s).unwrap();
    }
    fn log(&self) -> String {
        std::fs::read_to_string(self.path("log")).unwrap_or_default()
    }
}

fn pid_alive(pid: i32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
        && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|s| s.contains(") Z "))
            .unwrap_or(true)
}

const ACTIONS: &[(&str, &str)] = &[("allow", "Allow"), ("deny", "Deny")];

#[tokio::test]
async fn ask_returns_chosen_action() {
    let r = Rig::new();
    r.reply("allow");
    let got = r
        .notifier()
        .ask("Title", "Body", ACTIONS, Duration::from_secs(5))
        .await;
    assert_eq!(got, Ask::Chose("allow".into()));
    let log = r.log();
    assert!(log.contains("-a Valet"), "{log}");
    assert!(log.contains("-u critical"), "{log}");
    assert!(log.contains("-A allow=Allow"), "{log}");
    assert!(log.contains("-A deny=Deny"), "{log}");
    assert!(log.contains("-w"), "{log}");
}

#[tokio::test]
async fn ask_times_out_and_kills() {
    let r = Rig::new();
    r.reply("sleep:30");
    let t = Instant::now();
    let got = r
        .notifier()
        .ask("T", "B", ACTIONS, Duration::from_millis(500))
        .await;
    assert_eq!(got, Ask::TimedOut);
    assert!(t.elapsed() < Duration::from_secs(3));
    let pid: i32 = std::fs::read_to_string(r.path("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    for _ in 0..50 {
        if !pid_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("child {pid} still alive after timeout");
}

#[tokio::test]
async fn dismissed_without_action() {
    let r = Rig::new();
    let got = r
        .notifier()
        .ask("T", "B", ACTIONS, Duration::from_secs(5))
        .await;
    assert_eq!(got, Ask::Dismissed);
}

#[tokio::test]
async fn missing_binary_is_unavailable() {
    let n = Notifier::with_binary(PathBuf::from("/nonexistent/notify-send"));
    let t = Instant::now();
    let got = n.ask("T", "B", ACTIONS, Duration::from_secs(5)).await;
    assert_eq!(got, Ask::Unavailable);
    assert!(t.elapsed() < Duration::from_secs(1));
    assert_eq!(
        Notifier::disabled()
            .ask("T", "B", ACTIONS, Duration::from_secs(5))
            .await,
        Ask::Unavailable
    );
    assert!(!Notifier::disabled().available());
}

#[tokio::test]
async fn tell_does_not_block() {
    let r = Rig::new();
    r.reply("sleep:5");
    let n = r.notifier();
    let t = Instant::now();
    n.tell("T", "B").await;
    assert!(
        t.elapsed() < Duration::from_millis(200),
        "{:?}",
        t.elapsed()
    );
    // The detached child really was started.
    for _ in 0..40 {
        if r.path("pid").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pid: i32 = std::fs::read_to_string(r.path("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    unsafe { libc::kill(pid, libc::SIGKILL) };
    assert!(r.log().contains("-a Valet"));
}

#[tokio::test]
async fn text_is_sanitized() {
    let r = Rig::new();
    let title = format!("Line1\nLine2\x1b[31mred{}", "t".repeat(200));
    let body = format!("a\r\nb\x07c{}", "b".repeat(500));
    r.notifier()
        .ask(&title, &body, &[], Duration::from_secs(5))
        .await;
    let log = r.log();
    assert_eq!(log.lines().count(), 1, "{log:?}");
    assert!(!log.contains('\x1b') && !log.contains('\x07') && !log.contains('\r'));
    assert!(log.contains("Line1Line2[31mred"), "{log}");
    // Fixed args plus capped title (80) and body (200).
    let t_count = log.matches('t').count();
    let b_count = log.matches('b').count();
    assert!(t_count <= 80 + 6, "{t_count}");
    assert!(b_count <= 200 + 4, "{b_count}");
    assert!(log.len() < 80 + 200 + 80, "{}", log.len());
}

#[tokio::test]
async fn body_markup_and_bidi_neutralized() {
    let r = Rig::new();
    r.notifier()
        .ask(
            "T",
            "pay \u{202E}evil <a href=x> & \u{200B}ok",
            ACTIONS,
            Duration::from_secs(5),
        )
        .await;
    let log = r.log();
    assert!(
        !log.contains('\u{202E}') && !log.contains('\u{200B}'),
        "{log}"
    );
    assert!(log.contains("&lt;a href=x&gt; &amp; ok"), "{log}");
}

#[tokio::test]
async fn option_like_title_stays_after_separator_and_timeout_passed() {
    let r = Rig::new();
    r.notifier()
        .ask(
            "-u low",
            "B",
            &[("", "Nameless"), ("ok", "OK")],
            Duration::from_millis(4000),
        )
        .await;
    let log = r.log();
    assert!(log.contains("-- -u low"), "{log}");
    assert!(log.contains("-t 4000"), "{log}");
    assert!(!log.contains("Nameless"), "{log}");
    assert!(log.contains("-A ok=OK"), "{log}");
}
