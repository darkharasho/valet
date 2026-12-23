//! Append-only JSONL audit log. Typed text and secrets are never recorded.

use anyhow::Result;
use serde::Serialize;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Audit {
    file: Mutex<File>,
}

#[derive(Serialize, Debug, Clone)]
pub struct AuditEntry {
    pub ts: String,
    pub client: String,
    pub method: String,
    pub profile: Option<String>,
    pub tab: Option<String>,
    pub url: Option<String>,
    pub r#ref: Option<String>,
    pub action: Option<String>,
    pub value_len: Option<usize>,
    /// Tabs an `act` opened (popups, target=_blank).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened_tabs: Option<Vec<String>>,
    /// `login`: the 1Password item's title (never a credential).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// `login`: field kinds typed (`username`, `password`, `otp`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<String>>,
    /// `login`: the result status. `wait_human`: the outcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// `wait_human`: why the owner was asked (at most 120 characters).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub ok: bool,
    pub error: Option<String>,
}

impl AuditEntry {
    /// Entry for an `act` call. Only the value's length is kept, never the value.
    pub fn for_act(client: &str, tab: &str, r: &str, action: &str, value: Option<&str>) -> Self {
        AuditEntry {
            ts: now_rfc3339(),
            client: client.to_string(),
            method: "act".to_string(),
            profile: None,
            tab: Some(tab.to_string()),
            url: None,
            r#ref: Some(r.to_string()),
            action: Some(action.to_string()),
            value_len: value.map(|v| v.chars().count()),
            opened_tabs: None,
            item: None,
            steps: None,
            status: None,
            reason: None,
            ok: true,
            error: None,
        }
    }
}

impl Audit {
    pub fn open(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(Audit { file: Mutex::new(file) })
    }

    pub fn record(&self, e: &AuditEntry) -> Result<()> {
        let mut line = serde_json::to_vec(e)?;
        line.push(b'\n');
        let mut f = self.file.lock().unwrap_or_else(|p| p.into_inner());
        f.write_all(&line)?;
        f.flush()?;
        Ok(())
    }
}

pub fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_rfc3339(secs)
}

pub(crate) fn format_rfc3339(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Civil-from-days (Howard Hinnant).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(method: &str) -> AuditEntry {
        let mut e = AuditEntry::for_act("c", "t1", "e3", "click", None);
        e.method = method.to_string();
        e
    }

    #[test]
    fn appends_lines() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("audit.jsonl");
        let a = Audit::open(&p).unwrap();
        a.record(&entry("snapshot")).unwrap();
        a.record(&entry("navigate")).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        let methods: Vec<String> = text
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["method"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(methods, ["snapshot", "navigate"]);
    }

    #[test]
    fn file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("audit.jsonl");
        std::fs::write(&p, "").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        Audit::open(&p).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        let p2 = dir.path().join("new.jsonl");
        Audit::open(&p2).unwrap();
        assert_eq!(std::fs::metadata(&p2).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn typed_text_not_logged() {
        let e = AuditEntry::for_act("c", "t1", "e3", "type", Some("hunter2"));
        let s = serde_json::to_string(&e).unwrap();
        assert!(!s.contains("hunter2"));
        assert!(s.contains("\"value_len\":7"));
    }

    #[test]
    fn rfc3339_formatting() {
        assert_eq!(format_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_rfc3339(951782400), "2000-02-29T00:00:00Z");
        assert_eq!(format_rfc3339(1782147845), "2026-06-22T17:04:05Z");
        let n = now_rfc3339();
        assert_eq!(n.len(), 20);
        assert!(n.ends_with('Z'));
    }
}
