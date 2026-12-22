//! Optional `config.json` in the config dir.

use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct OpConfig {
    pub token_ref: String,
    pub vault: String,
    /// Tests only: let `http://127.0.0.1` / `http://localhost` pages match.
    pub insecure_loopback_http: bool,
}

impl Default for OpConfig {
    fn default() -> Self {
        Self {
            token_ref: "op://Private/Valet service account/credential".into(),
            vault: "Agent Browser".into(),
            insecure_loopback_http: false,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub onepassword: OpConfig,
}

pub fn config_path() -> PathBuf {
    crate::paths::config_dir().join("config.json")
}

/// Missing file gives defaults; unknown keys are ignored.
pub fn load(path: &Path) -> anyhow::Result<Config> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(serde_json::from_str(&s)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_overrides() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("config.json");
        let c = load(&p).unwrap();
        assert_eq!(c.onepassword.vault, "Agent Browser");
        assert_eq!(c.onepassword.token_ref, "op://Private/Valet service account/credential");
        assert!(!c.onepassword.insecure_loopback_http);

        std::fs::write(&p, r#"{"onepassword":{"vault":"X"},"other":1}"#).unwrap();
        let c = load(&p).unwrap();
        assert_eq!(c.onepassword.vault, "X");
        assert_eq!(c.onepassword.token_ref, OpConfig::default().token_ref);

        std::fs::write(&p, "not json").unwrap();
        assert!(load(&p).is_err());
    }
}
