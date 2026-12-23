//! `valet setup`: install the pinned browser, check what Valet's features
//! need, and optionally register Valet with Claude Code.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Chrome for Testing build Valet is tested against. Bump on purpose, with
/// a release, after the test suite passes on the new build.
pub const CHROME_VERSION: &str = "159.0.8154.112";

const CHROME_URL: &str = "https://storage.googleapis.com/chrome-for-testing-public";

/// Where `valet setup` keeps the pinned browser.
pub fn chrome_root() -> PathBuf {
    crate::paths::data_dir().join("chrome")
}

/// The pinned browser, if `valet setup` installed it.
pub fn installed_chrome() -> Option<PathBuf> {
    let p = chrome_root().join(CHROME_VERSION).join("chrome-linux64/chrome");
    p.is_file().then_some(p)
}

/// Download, unpack and check the pinned Chrome for Testing. Does nothing
/// when it is already there (unless `force`). `base` overrides the download
/// site (tests).
pub fn install_chrome(force: bool, base: Option<&str>) -> Result<PathBuf> {
    let root = chrome_root();
    let dest = root.join(CHROME_VERSION);
    let bin = dest.join("chrome-linux64/chrome");
    if bin.is_file() && !force {
        return Ok(bin);
    }
    std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    let url = format!("{}/{CHROME_VERSION}/linux64/chrome-linux64.zip", base.unwrap_or(CHROME_URL));
    let work = root.join(format!(".install-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;
    let result = (|| -> Result<()> {
        let zip_path = work.join("chrome.zip");
        let status = Command::new("curl")
            .args(["-fL", "--proto", "=https,http", "--retry", "2", "-o"])
            .arg(&zip_path)
            .arg(&url)
            .status()
            .context("running curl (is it installed?)")?;
        if !status.success() {
            bail!("downloading {url} failed");
        }
        let file = std::fs::File::open(&zip_path)?;
        let mut archive = zip::ZipArchive::new(file).context("the download isn't a zip archive")?;
        let out = work.join("out");
        archive.extract(&out).context("unpacking the browser")?;
        let got = out.join("chrome-linux64/chrome");
        let version = browser_version(&got)?;
        if !version.contains(CHROME_VERSION) {
            bail!("the download is {version:?}, not Chrome for Testing {CHROME_VERSION}");
        }
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::rename(&out, &dest).with_context(|| format!("moving the browser into {}", dest.display()))?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&work);
    result?;
    Ok(bin)
}

/// `chrome --version`, e.g. "Google Chrome for Testing 159.0.8154.112".
pub fn browser_version(bin: &Path) -> Result<String> {
    let out = Command::new(bin).arg("--version").output().with_context(|| format!("running {}", bin.display()))?;
    if !out.status.success() {
        bail!("{} --version failed (missing system libraries?)", bin.display());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// One line of the readiness report.
#[derive(Debug, PartialEq, Eq)]
pub struct Check {
    pub ok: bool,
    pub what: &'static str,
    pub detail: String,
}

fn on_path(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
        .unwrap_or(false)
}

/// What each optional feature needs, and whether it is there.
pub fn checks() -> Vec<Check> {
    let tool = |cmd: &str, what: &'static str, missing: &str| Check {
        ok: on_path(cmd),
        what,
        detail: if on_path(cmd) { format!("{cmd} found") } else { missing.to_owned() },
    };
    let desktop = std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some();
    vec![
        tool(
            "kwin_wayland",
            "Out-of-sight browser on a private display (default mode)",
            "kwin_wayland not found: use VALET_DISPLAY=headless, or install KDE's kwin",
        ),
        tool("dbus-run-session", "Private display session", "dbus-run-session not found (part of dbus)"),
        tool("op", "1Password logins", "op (1Password CLI) not found: login() is unavailable"),
        tool("notify-send", "Notifications and approvals", "notify-send not found: risky clicks will be refused"),
        Check {
            ok: desktop,
            what: "Showing you a tab (handoff)",
            detail: if desktop {
                "desktop session found".to_owned()
            } else {
                "no WAYLAND_DISPLAY or DISPLAY: run valet from your desktop session".to_owned()
            },
        },
    ]
}

/// The path to register: the `valet` on PATH when it is this same binary
/// (Homebrew's `bin/valet` link survives upgrades; the versioned Cellar path
/// this process runs from doesn't), else this binary's own path.
pub fn stable_exe(current: &Path) -> PathBuf {
    let real = std::fs::canonicalize(current).unwrap_or_else(|_| current.to_path_buf());
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("valet"))
                .find(|c| std::fs::canonicalize(c).is_ok_and(|c| c == real))
        })
        .unwrap_or_else(|| current.to_path_buf())
}

/// Add a client and register Valet's MCP server with Claude Code. The token
/// goes straight from Valet to `claude mcp add`; it is never printed.
pub fn register_claude(client: &str) -> Result<()> {
    if !on_path("claude") {
        bail!("the claude CLI isn't on PATH; install Claude Code first");
    }
    let path = crate::auth::clients_path();
    let token = crate::auth::Clients::update(&path, |c| c.add(client)).with_context(|| {
        format!("couldn't add client {client:?} (if it exists: valet client remove {client}, then run this again)")
    })?;
    let exe = stable_exe(&std::env::current_exe().context("finding the valet binary")?);
    let status = Command::new("claude")
        .args(["mcp", "add", "valet", "--scope", "user", "-e"])
        .arg(format!("VALET_TOKEN={token}"))
        .arg("--")
        .arg(&exe)
        .arg("mcp")
        .status()
        .context("running claude mcp add")?;
    if !status.success() {
        // Don't leave an unused token behind.
        let _ = crate::auth::Clients::update(&path, |c| c.remove(client));
        bail!("claude mcp add failed (already registered? try: claude mcp remove valet --scope user)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_exe_prefers_the_path_link() {
        let d = tempfile::tempdir().unwrap();
        let cellar = d.path().join("Cellar/valet/1.0/bin");
        let bin = d.path().join("bin");
        std::fs::create_dir_all(&cellar).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let real = cellar.join("valet");
        std::fs::write(&real, "").unwrap();
        std::os::unix::fs::symlink(&real, bin.join("valet")).unwrap();
        let other = d.path().join("elsewhere/valet");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "").unwrap();
        // Changes PATH briefly and restores it; no other lib test depends on PATH.
        let old = std::env::var_os("PATH");
        unsafe { std::env::set_var("PATH", &bin) };
        let got = stable_exe(&real);
        let not_ours = stable_exe(&other);
        unsafe {
            match old {
                Some(o) => std::env::set_var("PATH", o),
                None => std::env::remove_var("PATH"),
            }
        }
        assert_eq!(got, bin.join("valet"));
        assert_eq!(not_ours, other, "a different valet on PATH is not used");
    }

    #[test]
    fn checks_cover_every_feature() {
        let c = checks();
        let what: Vec<_> = c.iter().map(|c| c.what).collect();
        assert_eq!(c.len(), 5, "{what:?}");
        assert!(what.iter().any(|w| w.contains("1Password")));
        assert!(what.iter().any(|w| w.contains("handoff")));
        for c in &c {
            assert!(!c.detail.is_empty());
        }
    }
}
