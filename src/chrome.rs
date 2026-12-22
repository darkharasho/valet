//! Launching Chromium for a profile in one of three display modes.

use anyhow::{Context, Result, bail};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    /// A normal window on the user's desktop (sign-in / handoff only).
    Visible,
    /// Headful, on a private virtual KWin display with its own D-Bus.
    Private,
    /// Chromium's built-in headless mode.
    Headless,
}

impl Display {
    pub fn name(self) -> &'static str {
        match self {
            Display::Visible => "visible",
            Display::Private => "private-display",
            Display::Headless => "headless",
        }
    }
}

pub struct Browser {
    child: Child,
    pub port: u16,
}

/// The Chromium binary: $VALET_CHROME, else the newest Playwright Chromium.
pub fn chrome_binary() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("VALET_CHROME") {
        return Ok(PathBuf::from(p));
    }
    let base = home().join(".cache/ms-playwright");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&base)
        .with_context(|| format!("no {} (set VALET_CHROME)", base.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("chromium-"))
        })
        .map(|p| p.join("chrome-linux64/chrome"))
        .filter(|p| p.exists())
        .collect();
    found.sort();
    found.pop().context("no Chromium found; set VALET_CHROME")
}

pub fn profile_dir(name: &str) -> Result<PathBuf> {
    let dir = home().join(".local/share/valet/profiles").join(name);
    std::fs::create_dir_all(&dir)?;
    // Cookies use the "basic" store, so the folder itself must be private.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
}

fn free_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

impl Browser {
    pub async fn launch(profile: &Path, display: Display, url: &str) -> Result<Self> {
        let chrome = chrome_binary()?;
        let port = free_port()?;
        let mut args: Vec<String> = vec![
            format!("--user-data-dir={}", profile.display()),
            format!("--remote-debugging-port={port}"),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            // Same cookie key in every mode, whatever keyring the session has.
            "--password-store=basic".into(),
        ];
        match display {
            Display::Headless => args.push("--headless=new".into()),
            Display::Private => args.push("--ozone-platform=wayland".into()),
            Display::Visible => {}
        }
        args.push(url.into());

        let mut cmd = match display {
            Display::Private => {
                // Private D-Bus + virtual KWin; Chromium runs inside it and
                // KWin goes away with it.
                let sock = format!("valet-{}", std::process::id());
                let quoted: Vec<String> = std::iter::once(chrome.display().to_string())
                    .chain(args)
                    .map(|a| format!("'{}'", a.replace('\'', r"'\''")))
                    .collect();
                let script = format!(
                    "kwin_wayland --virtual --no-lockscreen --socket {sock} --width 1280 --height 900 >/dev/null 2>&1 & K=$!; \
                     trap 'kill $K 2>/dev/null' EXIT; trap 'exit 143' TERM INT; \
                     for i in $(seq 100); do [ -S \"$XDG_RUNTIME_DIR/{sock}\" ] && break; sleep 0.1; done; \
                     WAYLAND_DISPLAY={sock} {}",
                    quoted.join(" ")
                );
                let mut c = Command::new("dbus-run-session");
                c.args(["--", "sh", "-c", &script]).env_remove("DISPLAY");
                c
            }
            _ => {
                let mut c = Command::new(&chrome);
                c.args(&args);
                c
            }
        };
        cmd.stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
        let child = cmd.spawn().context("starting Chromium")?;
        let browser = Browser { child, port };

        // Wait for the debugging endpoint.
        let start = Instant::now();
        while crate::cdp::browser_ws_url(port).await.is_err() {
            if start.elapsed() > Duration::from_secs(30) {
                bail!("Chromium ({}) didn't open its debugging port", display.name());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(browser)
    }

    pub fn exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    /// Wait up to `wait` for a clean exit (after Browser.close), then kill
    /// the whole process group.
    pub async fn shutdown(mut self, wait: Duration) {
        let start = Instant::now();
        while !self.exited() && start.elapsed() < wait {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        // Clear out what is left of the group (KWin, Chromium helpers).
        let pgid = self.child.id();
        let _ = Command::new("kill")
            .args(["-TERM", &format!("-{pgid}")])
            .stderr(Stdio::null())
            .status();
        let _ = self.child.wait();
    }
}
