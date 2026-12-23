//! Per-client tokens. Each agent client gets its own token; only the SHA-256
//! of the token is stored, in `config_dir()/clients.json` (mode 0600).

use crate::{audit::now_rfc3339, paths};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Client {
    name: String,
    sha256: String,
    created: String,
}

#[derive(Default, Debug)]
pub struct Clients(Vec<Client>);

fn hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Clients {
    pub fn load(path: &Path) -> Result<Clients> {
        match std::fs::read(path) {
            Ok(b) => Ok(Clients(
                serde_json::from_slice(&b).with_context(|| format!("parsing {}", path.display()))?,
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Clients::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn add(&mut self, name: &str) -> Result<String> {
        if !paths::valid_profile_name(name) {
            bail!("invalid client name '{name}' (use a-z, 0-9, '-'; max 32; no leading '-')");
        }
        if self.0.iter().any(|c| c.name == name) {
            bail!("client '{name}' already exists");
        }
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("random bytes: {e}"))?;
        let token = format!("valet_{}", hex(&raw));
        self.0.push(Client {
            name: name.into(),
            sha256: hex(&hash(&token)),
            created: now_rfc3339(),
        });
        Ok(token)
    }

    pub fn remove(&mut self, name: &str) -> Result<()> {
        let before = self.0.len();
        self.0.retain(|c| c.name != name);
        if self.0.len() == before {
            bail!("no such client '{name}'");
        }
        Ok(())
    }

    pub fn names(&self) -> Vec<String> {
        self.0.iter().map(|c| c.name.clone()).collect()
    }

    /// Atomic save: write a 0600 temp file in the same dir, then rename.
    /// Load, change and save under an exclusive lock, so concurrent
    /// updates (two `valet client add`s, say) never lose each other's
    /// change.
    pub fn update<T>(path: &Path, f: impl FnOnce(&mut Clients) -> Result<T>) -> Result<T> {
        use std::os::fd::AsRawFd;
        let dir = path.parent().context("clients path has no parent")?;
        paths::private_dir(dir)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join(".clients.lock"))
            .context("opening the clients lock")?;
        // Released when `lock` is dropped (closing the file).
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error()).context("locking the clients file");
        }
        let mut clients = Clients::load(path)?;
        let out = f(&mut clients)?;
        clients.save(path)?;
        drop(lock);
        Ok(out)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let dir = path.parent().context("clients path has no parent")?;
        paths::private_dir(dir)?;
        // Unique per save: two saves in one process (or a stale file from a
        // crash) never share a temp file.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).context("random temp name")?;
        let tmp = dir.join(format!(
            ".clients.json.{}.{}.{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            u64::from_le_bytes(rnd)
        ));
        let result = (|| -> Result<()> {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(&self.0)?)?;
            f.sync_all()?;
            std::fs::rename(&tmp, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// Client name for a valid token. Compares against every stored hash
    /// without early exit on differing bytes.
    pub fn verify(&self, token: &str) -> Option<String> {
        let h = hash(token);
        let mut found = None;
        for c in &self.0 {
            let mut stored = [0u8; 32];
            let ok_len = c.sha256.len() == 64;
            let mut diff = u8::from(!ok_len);
            if ok_len {
                for (i, slot) in stored.iter_mut().enumerate() {
                    match u8::from_str_radix(&c.sha256[i * 2..i * 2 + 2], 16) {
                        Ok(v) => *slot = v,
                        Err(_) => diff |= 1,
                    }
                }
            }
            for (a, b) in h.iter().zip(stored.iter()) {
                diff |= a ^ b;
            }
            if diff == 0 {
                found = Some(c.name.clone());
            }
        }
        found
    }
}

pub fn clients_path() -> std::path::PathBuf {
    paths::config_dir().join("clients.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn add_verify_remove() {
        let mut c = Clients::default();
        let t = c.add("claude-code").unwrap();
        assert!(t.starts_with("valet_") && t.len() == 6 + 64);
        assert_eq!(c.verify(&t).as_deref(), Some("claude-code"));
        c.remove("claude-code").unwrap();
        assert_eq!(c.verify(&t), None);
        assert!(c.remove("claude-code").is_err());
    }

    #[test]
    fn duplicate_name_rejected() {
        let mut c = Clients::default();
        c.add("a").unwrap();
        assert!(c.add("a").is_err());
        assert!(c.add("Bad Name").is_err());
    }

    #[test]
    fn tokens_not_stored_plain() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config").join("clients.json");
        let mut c = Clients::default();
        let t = c.add("a").unwrap();
        c.save(&p).unwrap();
        let s = std::fs::read_to_string(&p).unwrap();
        assert!(!s.contains(&t));
        assert!(!s.contains(t.trim_start_matches("valet_")));
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        let back = Clients::load(&p).unwrap();
        assert_eq!(back.verify(&t).as_deref(), Some("a"));
        assert_eq!(back.names(), vec!["a".to_string()]);
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn wrong_token_rejected() {
        let mut c = Clients::default();
        let t = c.add("a").unwrap();
        assert_eq!(c.verify("valet_nope"), None);
        assert_eq!(c.verify(""), None);
        assert_eq!(c.verify(&format!("{t}0")), None);
    }

    #[test]
    fn missing_file_is_empty() {
        let d = tempfile::tempdir().unwrap();
        assert!(Clients::load(&d.path().join("none.json")).unwrap().names().is_empty());
    }

    #[test]
    fn concurrent_updates_all_land() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("clients.json");
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let p = p.clone();
                std::thread::spawn(move || {
                    Clients::update(&p, |c| c.add(&format!("c{i}")).map(|_| ())).unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let mut names = Clients::load(&p).unwrap().names();
        names.sort();
        assert_eq!(names.len(), 16, "{names:?}");
        let leftovers: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

}
