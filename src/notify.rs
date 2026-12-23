//! Desktop notifications through `notify-send` (or `$VALET_NOTIFY`).
//!
//! Callers must pass only safe text (no secrets, typed values or page
//! content); this module additionally strips control characters and caps the
//! length so a hostile tab title cannot spoof or flood the notification.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

const TITLE_MAX: usize = 80;
const BODY_MAX: usize = 200;
/// A detached `tell` child is killed after this long so it cannot linger.
const TELL_REAP_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// The owner clicked the action with this name.
    Chose(String),
    /// The notification was closed without choosing an action.
    Dismissed,
    TimedOut,
    /// No notifier, or it failed to run.
    Unavailable,
}

#[derive(Debug, Clone)]
pub struct Notifier {
    bin: Option<PathBuf>,
}

fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Strip control characters and cap at `max` chars.
fn sanitize(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !is_spoofing(*c))
        .take(max)
        .collect()
}

/// Invisible / bidi-reordering characters that could hide or reorder text.
fn is_spoofing(c: char) -> bool {
    matches!(c,
        '\u{200B}'..='\u{200F}'
        | '\u{2028}'..='\u{202E}'
        | '\u{2060}'..='\u{2069}'
        | '\u{FEFF}')
}

/// Sanitize a body and escape markup (notify-send bodies accept it).
fn sanitize_body(s: &str) -> String {
    sanitize(s, BODY_MAX)
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

impl Notifier {
    /// `$VALET_NOTIFY`, else `notify-send` if on PATH, else none.
    pub fn from_env() -> Self {
        let bin = match std::env::var_os("VALET_NOTIFY") {
            Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
            _ => on_path("notify-send"),
        };
        Notifier { bin }
    }

    #[doc(hidden)]
    pub fn with_binary(p: PathBuf) -> Self {
        Notifier { bin: Some(p) }
    }

    pub fn disabled() -> Self {
        Notifier { bin: None }
    }

    pub fn available(&self) -> bool {
        self.bin.is_some()
    }

    fn command(&self, bin: &PathBuf, title: &str, body: &str) -> Command {
        let mut c = Command::new(bin);
        c.arg("-a").arg("Valet");
        c.stdin(Stdio::null());
        c.arg("--")
            .arg(sanitize(title, TITLE_MAX))
            .arg(sanitize_body(body));
        c
    }

    /// Fire and forget. Never blocks; failures are only logged to stderr.
    pub async fn tell(&self, title: &str, body: &str) {
        let Some(bin) = &self.bin else { return };
        let mut cmd = self.command(bin, title, body);
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        match cmd.spawn() {
            Ok(mut child) => {
                // Reap in the background so no zombie is left behind.
                tokio::spawn(async move {
                    if tokio::time::timeout(TELL_REAP_AFTER, child.wait())
                        .await
                        .is_err()
                    {
                        let _ = child.kill().await;
                    }
                });
            }
            Err(e) => eprintln!("valet: notify failed to start: {e}"),
        }
    }

    /// Show a critical notification with action buttons and wait for the
    /// owner's choice, up to `timeout`.
    pub async fn ask(
        &self,
        title: &str,
        body: &str,
        actions: &[(&str, &str)],
        timeout: Duration,
    ) -> Ask {
        let Some(bin) = &self.bin else {
            return Ask::Unavailable;
        };
        let mut cmd = Command::new(bin);
        cmd.arg("-a").arg("Valet").arg("-u").arg("critical");
        for (name, text) in actions {
            let name = sanitize(name, 40).replace(['=', ' '], "");
            if name.is_empty() {
                continue;
            }
            cmd.arg("-A").arg(format!("{name}={}", sanitize(text, 40)));
        }
        cmd.arg("-t")
            .arg(timeout.as_millis().to_string())
            .arg("-w")
            .arg("--")
            .arg(sanitize(title, TITLE_MAX))
            .arg(sanitize_body(body));
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("valet: notify failed to start: {e}");
                return Ask::Unavailable;
            }
        };
        let mut stdout = child.stdout.take().expect("piped stdout");
        let run = async {
            let mut out = String::new();
            let _ = stdout.read_to_string(&mut out).await;
            let status = child.wait().await;
            (out, status)
        };
        match tokio::time::timeout(timeout, run).await {
            Err(_) => {
                let _ = child.kill().await;
                Ask::TimedOut
            }
            Ok((_, Err(_))) => Ask::Unavailable,
            Ok((out, Ok(status))) => {
                let chosen = out.lines().next().unwrap_or("").trim();
                if !status.success() {
                    Ask::Unavailable
                } else if chosen.is_empty() {
                    Ask::Dismissed
                } else {
                    Ask::Chose(chosen.to_string())
                }
            }
        }
    }
}
