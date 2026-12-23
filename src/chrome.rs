//! Launching Chromium for a profile in one of three display modes.

use anyhow::{Context, Result, bail};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::cdp::Cdp;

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
    /// Set once the child has been waited for; its pid may be reused after.
    reaped: bool,
}

/// The Chromium binary: $VALET_CHROME, else the newest Playwright Chromium.
pub fn chrome_binary() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("VALET_CHROME") {
        return Ok(PathBuf::from(p));
    }
    if let Some(p) = crate::setup::installed_chrome() {
        return Ok(p);
    }
    // Fallback for development machines: a Playwright-downloaded Chromium.
    let base = crate::paths::home().join(".cache/ms-playwright");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&base)
        .with_context(|| "no browser installed: run `valet setup`".to_string())?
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
    found.pop().context("no browser installed: run `valet setup`")
}

/// A pipe as (read end, write end), both close-on-exec.
fn cloexec_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes two fds into the array we own.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error()).context("creating the debugging pipe");
    }
    // SAFETY: both fds were just created and are owned by nobody else.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// What the private display runs on.
const PRIVATE_TOOLS: &[&str] = &["dbus-run-session", "kwin_wayland"];

/// The tools in `tools` that no directory of `path` has as an executable.
fn missing_tools<'a>(path: &str, tools: &[&'a str]) -> Vec<&'a str> {
    use std::os::unix::fs::PermissionsExt;
    tools
        .iter()
        .copied()
        .filter(|t| {
            !std::env::split_paths(path).any(|d| {
                std::fs::metadata(d.join(t)).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        })
        .collect()
}

/// A KWin socket name unique to this launch: two profiles (or a relaunch
/// racing the old KWin's exit) never share a display.
fn kwin_socket_name(profile: &Path) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name: String = profile
        .file_name()
        .map(|f| f.to_string_lossy().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(32).collect())
        .unwrap_or_default();
    format!("valet-{}-{name}-{n}", std::process::id())
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into our buffer.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// True if `pid` is a live (non-zombie) process that looks like Chromium.
fn chromium_alive(pid: i32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
    let state = stat.rfind(')').and_then(|i| stat[i + 1..].split_whitespace().next()).unwrap_or("");
    if state == "Z" || state == "X" {
        return false;
    }
    match std::fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(c) => String::from_utf8_lossy(&c).to_lowercase().contains("chrom"),
        // Can't tell what it is: assume the lock is held.
        Err(_) => true,
    }
}

/// Fail if another Chromium has the profile open; remove a stale lock.
/// Chromium's `SingletonLock` is a symlink to `<hostname>-<pid>`.
/// Forget the tabs the profile had open last time, so a launch starts with
/// only its start page. Old pages would otherwise load again, signed in,
/// before anyone asked for them. Site data (cookies, storage) is untouched.
pub fn clear_last_session(profile: &Path) -> Result<()> {
    let default = profile.join("Default");
    match std::fs::remove_dir_all(default.join("Sessions")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).context("clearing the profile's last session");
        }
        _ => {}
    }
    for old in ["Current Session", "Current Tabs", "Last Session", "Last Tabs"] {
        match std::fs::remove_file(default.join(old)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).context("clearing the profile's last session");
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn check_profile_lock(profile: &Path) -> Result<()> {
    let lock = profile.join("SingletonLock");
    let Ok(target) = std::fs::read_link(&lock) else { return Ok(()) };
    let target = target.to_string_lossy().into_owned();
    let Some((host, pid)) = target.rsplit_once('-') else { return Ok(()) };
    let Ok(pid) = pid.parse::<i32>() else { return Ok(()) };
    if host != hostname() {
        bail!("profile_in_use: pid {pid} on host {host} (close it or run valet stop there)");
    }
    if chromium_alive(pid) {
        bail!("profile_in_use: pid {pid} (close it or run valet stop)");
    }
    std::fs::remove_file(&lock).with_context(|| format!("removing stale {}", lock.display()))?;
    Ok(())
}

/// The 1Password native-messaging manifest a visible browser needs so the
/// 1Password extension can reach the desktop app.
pub const ONEPASSWORD_MANIFEST: &str = "com.1password.1password.json";

/// Where the owner's desktop Chrome and Chromium keep native-messaging
/// manifests, in the order they are tried.
pub fn native_messaging_sources() -> Vec<PathBuf> {
    let config = crate::paths::home().join(".config");
    vec![config.join("google-chrome/NativeMessagingHosts"), config.join("chromium/NativeMessagingHosts")]
}

/// Copy the 1Password manifest from the first of `sources` that has it into
/// `<profile>/NativeMessagingHosts/` (mode 0644). False, touching nothing,
/// when no source has one. `sources` is a parameter so tests never read the
/// owner's real config.
#[doc(hidden)]
pub fn copy_native_messaging_manifest(sources: &[PathBuf], profile: &Path) -> Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    let Some(src) = sources.iter().map(|d| d.join(ONEPASSWORD_MANIFEST)).find(|f| f.is_file()) else {
        return Ok(false);
    };
    let dir = profile.join("NativeMessagingHosts");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let dest = dir.join(ONEPASSWORD_MANIFEST);
    std::fs::copy(&src, &dest).with_context(|| format!("copying {}", src.display()))?;
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644))?;
    Ok(true)
}

/// Chromium's command line (after the binary).
fn chrome_args(profile: &Path, display: Display, url: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![
        format!("--user-data-dir={}", profile.display()),
        "--remote-debugging-pipe".into(),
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
    // Present as an ordinary browser: no navigator.webdriver in any mode
    // (the debugging pipe would otherwise turn it on). Owner's decision.
    args.push("--disable-blink-features=AutomationControlled".into());
    args.push(url.into());
    args
}

impl Browser {
    /// Start Chromium on `profile` and connect to it over its debugging pipe.
    /// No TCP port is opened: CDP runs over fds 3 and 4 of the Chromium
    /// process, which only Valet holds the other ends of.
    pub async fn launch(profile: &Path, display: Display, url: &str) -> Result<(Self, Cdp)> {
        let chrome = chrome_binary()?;
        check_profile_lock(profile)?;
        clear_last_session(profile)?;
        if display == Display::Visible
            && let Err(e) = copy_native_messaging_manifest(&native_messaging_sources(), profile)
        {
            // 1Password in that window just won't reach the desktop app.
            eprintln!("valet: 1Password native-messaging manifest not copied: {e:#}");
        }
        let args = chrome_args(profile, display, url);

        let mut cmd = match display {
            Display::Private => {
                // Private D-Bus + virtual KWin; Chromium runs inside it and
                // KWin goes away with it. dbus-run-session and sh pass fds
                // 3 and 4 through to Chromium; KWin gets neither. Their
                // stderr goes to ours (the daemon log).
                let missing = missing_tools(&std::env::var("PATH").unwrap_or_default(), PRIVATE_TOOLS);
                if !missing.is_empty() {
                    bail!(
                        "the private display needs {} on PATH (missing: {}); install it or set VALET_DISPLAY=headless",
                        PRIVATE_TOOLS.join(" and "),
                        missing.join(", ")
                    );
                }
                let sock = kwin_socket_name(profile);
                let quoted: Vec<String> = std::iter::once(chrome.display().to_string())
                    .chain(args)
                    .map(|a| format!("'{}'", a.replace('\'', r"'\''")))
                    .collect();
                let script = format!(
                    "kwin_wayland --virtual --no-lockscreen --socket {sock} --width 1280 --height 900 >/dev/null 3<&- 4>&- & K=$!; \
                     trap 'kill $K 2>/dev/null' EXIT; trap 'exit 143' TERM INT; \
                     for i in $(seq 100); do [ -S \"$XDG_RUNTIME_DIR/{sock}\" ] && break; sleep 0.1; done; \
                     [ -S \"$XDG_RUNTIME_DIR/{sock}\" ] || {{ echo 'valet: kwin_wayland did not start' >&2; exit 1; }}; \
                     WAYLAND_DISPLAY={sock} {}",
                    quoted.join(" ")
                );
                let mut c = Command::new("dbus-run-session");
                c.args(["--", "sh", "-c", &script]).env_remove("DISPLAY").stderr(Stdio::inherit());
                c
            }
            _ => {
                let mut c = Command::new(&chrome);
                c.args(&args).stderr(Stdio::null());
                c
            }
        };
        // Chromium reads commands from fd 3 and writes replies to fd 4.
        let (cmd_read, cmd_write) = cloexec_pipe()?;
        let (resp_read, resp_write) = cloexec_pipe()?;
        let (child_in, child_out) = (cmd_read.as_raw_fd(), resp_write.as_raw_fd());
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).process_group(0);
        // SAFETY: only async-signal-safe calls (fcntl, dup2) between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                // Copy both ends above 4 first so neither dup2 clobbers the
                // other; dup2 onto 3 and 4 clears close-on-exec there.
                let a = libc::fcntl(child_in, libc::F_DUPFD_CLOEXEC, 10);
                let b = libc::fcntl(child_out, libc::F_DUPFD_CLOEXEC, 10);
                if a < 0 || b < 0 || libc::dup2(a, 3) < 0 || libc::dup2(b, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().context("starting Chromium")?;
        // Only Chromium may hold its ends, so closing ours means EOF for it.
        drop(cmd_read);
        drop(resp_write);
        let browser = Browser { child, reaped: false };
        let cdp = Cdp::from_pipe(cmd_write, resp_read)?;

        // Ready once it answers on the pipe.
        let ready =
            tokio::time::timeout(Duration::from_secs(30), cdp.call(None, "Browser.getVersion", serde_json::json!({})))
                .await;
        match ready {
            Ok(Ok(_)) => {
                // The pipe answers before the first page exists; callers
                // expect the start page to be there.
                let end = Instant::now() + Duration::from_secs(5);
                while Instant::now() < end && cdp.pages().await.is_ok_and(|p| p.is_empty()) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Ok((browser, cdp))
            }
            Ok(Err(e)) => {
                // The pipe closed: Chromium (or its wrapper) is exiting.
                let end = Instant::now() + Duration::from_secs(2);
                let mut status = browser.exit_status();
                while status.is_none() && Instant::now() < end {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    status = browser.exit_status();
                }
                browser.shutdown(Duration::ZERO).await;
                match status {
                    Some(0) => bail!(
                        "Chromium ({}) exited during launch without an error (is the profile open in another Chromium?)",
                        display.name()
                    ),
                    Some(code) => bail!("Chromium ({}) exited during launch with status {code}", display.name()),
                    None => bail!("Chromium ({}) closed its debugging pipe during launch: {e}", display.name()),
                }
            }
            Err(_) => {
                browser.shutdown(Duration::ZERO).await;
                bail!("Chromium ({}) didn't answer on its debugging pipe", display.name())
            }
        }
    }

    /// The child's pid (the `dbus-run-session` wrapper in Private mode).
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The child's exit code (128+signal if killed) once it has exited.
    /// Doesn't reap it, so its pid (and process group id) stays reserved
    /// until `shutdown` or drop has signalled the group.
    fn exit_status(&self) -> Option<i32> {
        if self.reaped {
            return Some(0);
        }
        // SAFETY: waitid on our own child with WNOWAIT only reads its state.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let r = unsafe {
            libc::waitid(libc::P_PID, self.child.id(), &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
        };
        // SAFETY: si_pid/si_status are valid for SIGCHLD-style info.
        if r != 0 || unsafe { info.si_pid() } == 0 {
            return None;
        }
        let status = unsafe { info.si_status() };
        Some(if info.si_code == libc::CLD_EXITED { status } else { 128 + status })
    }

    pub fn exited(&mut self) -> bool {
        self.exit_status().is_some()
    }

    fn signal_group(&self, sig: i32) {
        if !self.reaped {
            // SAFETY: plain kill(2); the leader is unreaped, so the group id
            // can't have been reused.
            unsafe { libc::kill(-(self.child.id() as i32), sig) };
        }
    }

    /// Wait up to `wait` for a clean exit (after Browser.close), then end
    /// the whole process group (KWin, Chromium helpers) and reap it.
    pub async fn shutdown(mut self, wait: Duration) {
        let start = Instant::now();
        while !self.exited() && start.elapsed() < wait {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.signal_group(libc::SIGTERM);
        let start = Instant::now();
        while !self.exited() && start.elapsed() < Duration::from_secs(2) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.signal_group(libc::SIGKILL);
        let _ = self.child.wait();
        self.reaped = true;
    }
}

impl Drop for Browser {
    /// A pool dropped without `shutdown` (panic, early return) must not
    /// leave Chromium running with the profile locked.
    fn drop(&mut self) {
        if !self.reaped {
            self.signal_group(libc::SIGKILL);
            let _ = self.child.wait();
            self.reaped = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_use_the_pipe_never_a_port() {
        for d in [Display::Headless, Display::Private, Display::Visible] {
            let a = chrome_args(Path::new("/p/x"), d, "about:blank");
            assert!(a.iter().any(|x| x == "--remote-debugging-pipe"), "{a:?}");
            assert!(!a.iter().any(|x| x.starts_with("--remote-debugging-port")), "{a:?}");
            assert_eq!(a.last().unwrap(), "about:blank");
        }
    }

    #[test]
    fn automation_hidden_in_every_mode() {
        for d in [Display::Headless, Display::Private, Display::Visible] {
            let a = chrome_args(Path::new("/p/x"), d, "about:blank");
            assert!(a.contains(&"--disable-blink-features=AutomationControlled".to_string()), "{d:?}: {a:?}");
        }
    }

    #[test]
    fn last_session_is_cleared_site_data_kept() {
        let t = tempfile::tempdir().unwrap();
        let default = t.path().join("Default");
        std::fs::create_dir_all(default.join("Sessions")).unwrap();
        std::fs::write(default.join("Sessions/Session_1"), "x").unwrap();
        std::fs::write(default.join("Sessions/Tabs_1"), "x").unwrap();
        std::fs::create_dir_all(default.join("Session Storage")).unwrap();
        std::fs::write(default.join("Session Storage/000003.log"), "x").unwrap();
        for old in ["Current Session", "Current Tabs", "Last Session", "Last Tabs"] {
            std::fs::write(default.join(old), "x").unwrap();
        }
        clear_last_session(t.path()).unwrap();
        assert!(!default.join("Sessions").exists());
        for old in ["Current Session", "Current Tabs", "Last Session", "Last Tabs"] {
            assert!(!default.join(old).exists(), "{old}");
        }
        assert!(default.join("Session Storage/000003.log").exists(), "site data must stay");
        clear_last_session(Path::new("/nonexistent/profile")).unwrap();
    }

    #[test]
    fn kwin_socket_unique_per_launch() {
        let a = kwin_socket_name(Path::new("/p/google-dev"));
        let b = kwin_socket_name(Path::new("/p/google-dev"));
        let c = kwin_socket_name(Path::new("/p/apple-dev"));
        assert_ne!(a, b);
        assert!(a.starts_with(&format!("valet-{}-google-dev-", std::process::id())), "{a}");
        assert!(c.contains("-apple-dev-"), "{c}");
        assert!(a.len() < 64);
    }

    #[test]
    fn missing_tools_found_on_path() {
        let d = tempfile::tempdir().unwrap();
        let tool = d.path().join("kwin_wayland");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let path = format!("/nonexistent:{}", d.path().display());
        assert_eq!(missing_tools(&path, PRIVATE_TOOLS), ["dbus-run-session"]);
        assert_eq!(missing_tools("", PRIVATE_TOOLS), PRIVATE_TOOLS);
    }
}
