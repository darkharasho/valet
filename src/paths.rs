//! Where Valet keeps profiles, state, config and its socket.
//!
//! `$VALET_HOME`, when set, roots data/state/config/runtime under one
//! directory (used by tests); otherwise the XDG variables apply.

use anyhow::{Result, bail};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
}

fn env_dir(var: &str) -> Option<PathBuf> {
    // Relative values are invalid (XDG) and would differ between a client
    // and the daemon, which runs from /.
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute())
}

fn valet_home() -> Option<PathBuf> {
    env_dir("VALET_HOME")
}

pub fn data_dir() -> PathBuf {
    if let Some(h) = valet_home() {
        return h.join("data");
    }
    env_dir("XDG_DATA_HOME").unwrap_or_else(|| home().join(".local/share")).join("valet")
}

pub fn state_dir() -> PathBuf {
    if let Some(h) = valet_home() {
        return h.join("state");
    }
    env_dir("XDG_STATE_HOME").unwrap_or_else(|| home().join(".local/state")).join("valet")
}

pub fn config_dir() -> PathBuf {
    if let Some(h) = valet_home() {
        return h.join("config");
    }
    env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config")).join("valet")
}

fn runtime_dir() -> PathBuf {
    if let Some(h) = valet_home() {
        return h.join("runtime");
    }
    match env_dir("XDG_RUNTIME_DIR") {
        Some(r) => r.join("valet"),
        None => std::env::temp_dir().join(format!("valet-{}", uid())),
    }
}

/// Fallback uid for the runtime dir when XDG_RUNTIME_DIR is unset.
fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("valet.sock")
}

/// Profile names: `^[a-z0-9][a-z0-9-]{0,31}$`.
pub fn valid_profile_name(name: &str) -> bool {
    let b = name.as_bytes();
    (1..=32).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Create `p` (and parents) and make it owner-only.
pub fn private_dir(p: &Path) -> Result<()> {
    std::fs::create_dir_all(p)?;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// The profile's user-data dir, created `0700`. Cookies use the "basic"
/// store, so the folder itself must be private.
pub fn profile_dir(name: &str) -> Result<PathBuf> {
    if !valid_profile_name(name) {
        bail!("invalid profile name '{name}' (use a-z, 0-9, '-'; max 32; no leading '-')");
    }
    let dir = data_dir().join("profiles").join(name);
    private_dir(&dir)?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    static ENV: Mutex<()> = Mutex::new(());

    #[test]
    fn names() {
        assert!(valid_profile_name("google-dev"));
        assert!(valid_profile_name("a"));
        for bad in ["", "-x", "Google", "a/b", "..", &"a".repeat(33)] {
            assert!(!valid_profile_name(bad), "{bad}");
        }
    }

    #[test]
    fn profile_dir_is_private() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("VALET_HOME", t.path()) };
        let d = profile_dir("x").unwrap();
        assert!(d.starts_with(t.path()));
        assert_eq!(std::fs::metadata(&d).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(profile_dir("../etc").is_err());
    }

    #[test]
    fn valet_home_roots_everything() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("VALET_HOME", t.path()) };
        assert!(socket_path().starts_with(t.path()));
        assert!(state_dir().starts_with(t.path()));
        assert!(config_dir().starts_with(t.path()));
        assert!(socket_path().ends_with("valet/valet.sock") || socket_path().ends_with("valet.sock"));
    }
}
