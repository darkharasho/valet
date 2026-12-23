//! Pure 1Password pieces: item list parsing, exact-host matching, cooldowns.
//!
//! Matching is security-critical: it decides where a credential may be typed.
//! Exact host only, `https` only; anything unparsable fails closed.

use crate::config::{OpConfig, OpMode};
use crate::notify::Notifier;
use anyhow::{Result, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpItem {
    pub id: String,
    pub title: String,
    pub urls: Vec<String>,
}

impl OpItem {
    /// The item's distinct website hosts, normalized, in order.
    pub fn hosts(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for h in self.urls.iter().filter_map(|u| item_host(u)) {
            if !out.contains(&h) {
                out.push(h);
            }
        }
        out
    }
}

/// Normalized host (the URL parser lowercases and punycodes it), without a
/// trailing dot. `None` when there is no usable host.
fn host_of(u: &Url) -> Option<String> {
    let h = u.host_str()?;
    let h = h.strip_suffix('.').unwrap_or(h).to_ascii_lowercase();
    if h.is_empty() { None } else { Some(h) }
}

/// Host of an item website. 1Password often stores them without a scheme
/// (`google.com`, `accounts.google.com:443`), so assume https when there is
/// no `://`. Never used for page URLs.
fn item_host(href: &str) -> Option<String> {
    let href = href.trim();
    let u = if href.contains("://") {
        Url::parse(href).ok()?
    } else {
        Url::parse(&format!("https://{href}")).ok()?
    };
    host_of(&u)
}

fn is_loopback_host(h: &str) -> bool {
    h == "127.0.0.1" || h == "localhost"
}

/// True when `page_url` may receive the credential of an item saved with
/// `item_urls`: https page whose host equals an item URL's host. The only
/// exception is `loopback_http` for `http://127.0.0.1` / `http://localhost`.
pub fn page_matches(page_url: &str, item_urls: &[String], loopback_http: bool) -> bool {
    let Ok(page) = Url::parse(page_url) else {
        return false;
    };
    let Some(page_host) = host_of(&page) else {
        return false;
    };
    match page.scheme() {
        "https" => {}
        "http" if loopback_http && is_loopback_host(&page_host) => {}
        _ => return false,
    }
    item_urls
        .iter()
        .any(|iu| item_host(iu).is_some_and(|h| h == page_host))
}

pub fn matching_items<'a>(
    items: &'a [OpItem],
    page_url: &str,
    loopback_http: bool,
) -> Vec<&'a OpItem> {
    items
        .iter()
        .filter(|i| page_matches(page_url, &i.urls, loopback_http))
        .collect()
}

#[derive(Deserialize)]
struct RawUrl {
    href: Option<String>,
}

#[derive(Deserialize)]
struct RawItem {
    id: String,
    title: String,
    #[serde(default)]
    urls: Vec<RawUrl>,
}

/// Parse `op item list --format json`.
pub fn parse_item_list(json: &str) -> Result<Vec<OpItem>> {
    let raw: Vec<RawItem> = match serde_json::from_str(json) {
        Ok(r) => r,
        Err(_) => bail!("unexpected `op item list` output"),
    };
    Ok(raw
        .into_iter()
        .map(|r| OpItem {
            id: r.id,
            title: r.title,
            urls: r.urls.into_iter().filter_map(|u| u.href).collect(),
        })
        .collect())
}

/// Rejected items stay blocked for `dur`. Keyed by item id (titles need
/// not be unique); reset by title, which clears every item with it.
pub struct Cooldowns {
    dur: Duration,
    /// id -> (title, when, when as wall-clock time)
    rejected: HashMap<String, (String, Instant, SystemTime)>,
}

impl Cooldowns {
    pub fn new(dur: Duration) -> Self {
        Self {
            dur,
            rejected: HashMap::new(),
        }
    }
    pub fn reject(&mut self, id: &str, title: &str) {
        self.rejected.insert(
            id.to_string(),
            (title.to_string(), Instant::now(), SystemTime::now()),
        );
    }
    /// When the item was rejected, if still within the cooldown.
    pub fn blocked(&self, id: &str) -> Option<SystemTime> {
        self.rejected
            .get(id)
            .filter(|(_, i, _)| i.elapsed() < self.dur)
            .map(|(_, _, t)| *t)
    }
    /// Clear every item with this title. True if any was cooling down.
    pub fn reset(&mut self, title: &str) -> bool {
        let before = self.rejected.len();
        self.rejected.retain(|_, (t, _, _)| t != title);
        self.rejected.len() != before
    }
}

/// Warn when every website on the item is a bare two-label domain.
pub fn bare_parent_warning(item: &OpItem) -> Option<String> {
    let hosts: Vec<String> = item.urls.iter().filter_map(|u| item_host(u)).collect();
    let first = hosts.first()?;
    if hosts.iter().all(|h| h.split('.').count() == 2) {
        Some(format!(
            "{}: only lists {first}; add the sign-in host (e.g. accounts.{first})",
            item.title
        ))
    } else {
        None
    }
}
// ---- `op` CLI client ----

/// A secret value. No `Serialize`; `Debug`/`Display` print `***`.
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}
impl std::fmt::Display for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}
impl Drop for Secret {
    fn drop(&mut self) {
        // Best-effort wipe of the buffer (zeros are valid UTF-8).
        unsafe {
            for b in self.0.as_bytes_mut() {
                std::ptr::write_volatile(b, 0);
            }
        }
    }
}

#[derive(Debug)]
pub struct Credentials {
    pub username: Option<Secret>,
    pub password: Option<Secret>,
}

const LIST_TTL: Duration = Duration::from_secs(60);
/// How long an `op` call waits for the desktop app before the owner is nudged.
const NUDGE_AFTER: Duration = Duration::from_secs(2);
const TOKEN_ENV: &str = "OP_SERVICE_ACCOUNT_TOKEN";

pub struct Op {
    cfg: OpConfig,
    binary: PathBuf,
    extra_env: Vec<(String, String)>,
    read_timeout: Duration,
    other_timeout: Duration,
    notifier: Option<Arc<Notifier>>,
    nudge_after: Duration,
    token: tokio::sync::Mutex<Option<Secret>>,
    list: tokio::sync::Mutex<Option<(Instant, Vec<OpItem>)>>,
}

struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// Replace the literal cached token first (it may contain `+/=`), then any
/// `ops_…` token-looking run, with `***`; cap length.
fn scrub(s: &str, token: Option<&str>) -> String {
    let mut text = s.to_string();
    if let Some(t) = token.filter(|t| !t.is_empty()) {
        text = text.replace(t, "***");
    }
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(i) = rest.find("ops_") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 4..];
        let n = tail
            .find(|c: char| {
                !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '='))
            })
            .unwrap_or(tail.len());
        out.push_str(if n == 0 { "ops_" } else { "***" });
        rest = &tail[n..];
    }
    out.push_str(rest);
    out.trim().chars().take(300).collect()
}

/// `op` stderr that reads like the service-account token was refused.
fn auth_failure(stderr: &str) -> bool {
    let low = stderr.to_ascii_lowercase();
    ["authenticat", "unauthorized", "invalid token", "expired", "revoked"].iter().any(|w| low.contains(w))
}

fn unavailable(msg: &str) -> anyhow::Error {
    anyhow::anyhow!("onepassword_unavailable: {msg}")
}

impl Op {
    pub fn new(cfg: OpConfig) -> Self {
        let bin = std::env::var_os("VALET_OP")
            .map(PathBuf::from)
            .unwrap_or_else(|| "op".into());
        Self::new_with_binary(cfg, bin)
    }

    #[doc(hidden)]
    pub fn new_with_binary(cfg: OpConfig, binary: PathBuf) -> Self {
        Self {
            cfg,
            binary,
            extra_env: Vec::new(),
            read_timeout: Duration::from_secs(60),
            other_timeout: Duration::from_secs(20),
            notifier: None,
            nudge_after: NUDGE_AFTER,
            token: tokio::sync::Mutex::new(None),
            list: tokio::sync::Mutex::new(None),
        }
    }

    #[doc(hidden)]
    pub fn with_timeouts(mut self, read: Duration, other: Duration) -> Self {
        self.read_timeout = read;
        self.other_timeout = other;
        self
    }

    /// Nudge the owner with a desktop notification when a call that needs
    /// their approval in the 1Password app has waited 2 s.
    pub fn with_notifier(mut self, n: Arc<Notifier>) -> Self {
        self.notifier = Some(n);
        self
    }

    #[doc(hidden)]
    pub fn with_nudge_after(mut self, d: Duration) -> Self {
        self.nudge_after = d;
        self
    }

    /// Tests: extra env for the child, so no process-wide env is needed.
    #[doc(hidden)]
    pub fn with_env(mut self, k: &str, v: &str) -> Self {
        self.extra_env.push((k.into(), v.into()));
        self
    }

    async fn run(&self, args: &[&str], token: Option<&Secret>, timeout: Duration) -> Result<Out> {
        let mut cmd = tokio::process::Command::new(&self.binary);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        for k in ["VALET_TOKEN", "OP_CONNECT_HOST", "OP_CONNECT_TOKEN"] {
            cmd.env_remove(k);
        }
        if token.is_none() {
            for (k, _) in std::env::vars_os() {
                if k.to_string_lossy().starts_with("OP_SESSION_") {
                    cmd.env_remove(k);
                }
            }
        }
        match token {
            Some(t) => {
                cmd.env(TOKEN_ENV, t.expose());
            }
            None => {
                cmd.env_remove(TOKEN_ENV);
            }
        }
        let child = cmd
            .spawn()
            .map_err(|e| unavailable(&format!("cannot run op ({})", e.kind())))?;
        // Dropping the future on timeout drops the child, which kills it.
        // A call without a token goes through the desktop app, which may be
        // waiting on the owner; nudge them once if it takes a while.
        let nudge = token.is_none().then_some(self.notifier.as_ref()).flatten();
        let wait = async {
            let mut fut = Box::pin(child.wait_with_output());
            if let Some(n) = nudge {
                tokio::select! {
                    r = &mut fut => return r,
                    _ = tokio::time::sleep(self.nudge_after) => {}
                }
                n.tell(
                    "1Password approval needed",
                    "Valet is waiting for you to approve 1Password (up to 60 s).",
                )
                .await;
            }
            fut.await
        };
        match tokio::time::timeout(timeout, wait).await {
            Err(_) => Err(unavailable("op timed out")),
            Ok(Err(e)) => Err(unavailable(&format!("op failed ({})", e.kind()))),
            Ok(Ok(o)) => Ok(Out {
                ok: o.status.success(),
                stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            }),
        }
    }

    /// The service-account token, read once through the desktop app and cached.
    async fn ensure_token(&self) -> Result<tokio::sync::MutexGuard<'_, Option<Secret>>> {
        let mut g = self.token.lock().await;
        if g.is_none() {
            let out = self
                .run(
                    &["read", "--no-newline", &self.cfg.token_ref],
                    None,
                    self.read_timeout,
                )
                .await?;
            if !out.ok {
                return Err(unavailable(&scrub(&out.stderr, None)));
            }
            let t = out.stdout.trim().to_string();
            if t.is_empty() {
                return Err(unavailable("op returned an empty token"));
            }
            *g = Some(Secret(t));
        }
        Ok(g)
    }

    /// Forget the cached token and item list; the next call reads the
    /// token again through the desktop app (`valet op check`).
    pub async fn forget_token(&self) {
        *self.token.lock().await = None;
        *self.list.lock().await = None;
    }

    /// `args` plus `--vault`/`--account` when configured.
    fn scoped<'a>(&'a self, args: &[&'a str]) -> Vec<&'a str> {
        let mut v = args.to_vec();
        if !self.cfg.vault.is_empty() {
            v.extend(["--vault", self.cfg.vault.as_str()]);
        }
        if !self.cfg.account.is_empty() {
            v.extend(["--account", self.cfg.account.as_str()]);
        }
        v
    }

    /// Run an item command; errors are scrubbed. Desktop mode goes through
    /// the owner's 1Password app (which may ask them to approve, so it gets
    /// the long timeout). Service-account mode puts the token in env; an
    /// error that looks like the token failed drops it for a re-read.
    async fn item_cmd(&self, args: &[&str]) -> Result<Out> {
        let args = self.scoped(args);
        if self.cfg.mode == OpMode::Desktop {
            let out = self.run(&args, None, self.read_timeout).await?;
            if !out.ok {
                return Ok(Out { ok: false, stdout: String::new(), stderr: scrub(&out.stderr, None) });
            }
            return Ok(out);
        }
        let mut g = self.ensure_token().await?;
        let tok = g.as_ref();
        let out = self.run(&args, tok, self.other_timeout).await?;
        if !out.ok {
            // Caller decides whether a failure is meaningful; scrub stderr now.
            let stderr = scrub(&out.stderr, tok.map(|t| t.expose()));
            if auth_failure(&stderr) {
                *g = None;
            }
            return Ok(Out {
                ok: false,
                stdout: String::new(),
                stderr,
            });
        }
        Ok(out)
    }

    pub async fn items(&self) -> Result<Vec<OpItem>> {
        let mut c = self.list.lock().await;
        if let Some((at, v)) = c.as_ref()
            && at.elapsed() < LIST_TTL
        {
            return Ok(v.clone());
        }
        let out = self
            .item_cmd(&["item", "list", "--categories", "Login", "--format", "json"])
            .await?;
        if !out.ok {
            return Err(unavailable(&out.stderr));
        }
        let v = parse_item_list(&out.stdout).map_err(|e| unavailable(&e.to_string()))?;
        *c = Some((Instant::now(), v.clone()));
        Ok(v)
    }

    pub async fn credentials(&self, id: &str) -> Result<Credentials> {
        let out = self
            .item_cmd(&["item", "get", id, "--reveal", "--format", "json"])
            .await?;
        if !out.ok {
            return Err(unavailable(&out.stderr));
        }
        #[derive(Deserialize)]
        struct Field {
            purpose: Option<String>,
            value: Option<String>,
        }
        #[derive(Deserialize)]
        struct Item {
            #[serde(default)]
            fields: Vec<Field>,
        }
        // Fixed message: serde errors can quote input, which holds secrets.
        let item: Item = serde_json::from_str(&out.stdout)
            .map_err(|_| unavailable("unexpected `op item get` output"))?;
        let mut c = Credentials {
            username: None,
            password: None,
        };
        for f in item.fields {
            let (Some(p), Some(v)) = (f.purpose, f.value) else {
                continue;
            };
            let slot = match p.as_str() {
                "USERNAME" => &mut c.username,
                "PASSWORD" => &mut c.password,
                _ => continue,
            };
            if slot.is_none() && !v.is_empty() {
                *slot = Some(Secret(v));
            }
        }
        Ok(c)
    }

    /// Current one-time code; `None` when the item has none.
    pub async fn otp(&self, id: &str) -> Result<Option<Secret>> {
        let out = self
            .item_cmd(&["item", "get", id, "--otp"])
            .await?;
        if out.ok {
            let code = out.stdout.trim().to_string();
            return Ok(if code.is_empty() {
                None
            } else {
                Some(Secret(code))
            });
        }
        let low = out.stderr.to_ascii_lowercase();
        if low.contains("otp") || low.contains("one-time") {
            Ok(None)
        } else {
            Err(unavailable(&out.stderr))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn exact_host_only() {
        let u = vec!["https://accounts.google.com".to_string()];
        assert!(page_matches(
            "https://accounts.google.com/v3/signin?x=1",
            &u,
            false
        ));
        assert!(page_matches("https://ACCOUNTS.google.com.:443/", &u, false));
        for bad in [
            "https://google.com/",
            "https://sites.google.com/",
            "https://accounts.google.com.evil.com/",
            "http://accounts.google.com/",
            "https://evilaccounts.google.com/",
            "file:///x",
            "about:blank",
            "https://\u{430}ccounts.google.com/",
            "",
            "not a url",
            "https://accounts.google.com@evil.com/",
        ] {
            assert!(!page_matches(bad, &u, false), "{bad}");
        }
        assert!(!page_matches(
            "https://accounts.google.com/",
            &["garbage".to_string()],
            false
        ));
    }
    #[test]
    fn schemeless_item_urls() {
        let g = "https://accounts.google.com/";
        assert!(page_matches(g, &["accounts.google.com".to_string()], false));
        assert!(page_matches(
            g,
            &["accounts.google.com:443".to_string()],
            false
        ));
        assert!(page_matches(
            g,
            &["https://ACCOUNTS.Google.com.".to_string()],
            false
        ));
        assert!(!page_matches(g, &["google.com".to_string()], false));
        let u = vec!["accounts.google.com".to_string()];
        assert!(!page_matches("accounts.google.com", &u, false));
        assert!(!page_matches("accounts.google.com:443", &u, false));
        let u = vec!["https://accounts.google.com".to_string()];
        for bad in [
            "data:text/html,x",
            "javascript:alert(1)",
            "blob:https://accounts.google.com/x",
        ] {
            assert!(!page_matches(bad, &u, false), "{bad}");
        }
    }
    #[test]
    fn mixed_scheme_item() {
        let u = vec![
            "http://example.com".to_string(),
            "https://example.com/login".to_string(),
        ];
        assert!(page_matches("https://example.com/", &u, false));
        assert!(!page_matches("http://example.com/", &u, false));
    }
    #[test]
    fn loopback_http_only_when_enabled() {
        let u = vec!["http://127.0.0.1:8080".to_string()];
        assert!(!page_matches("http://127.0.0.1:9/a", &u, false));
        assert!(page_matches("http://127.0.0.1:9/a", &u, true));
        assert!(!page_matches(
            "http://10.0.0.1/a",
            &["http://10.0.0.1".into()],
            true
        ));
        assert!(!page_matches("http://localhost/a", &u, true));
        assert!(page_matches(
            "http://localhost/a",
            &["http://localhost".into()],
            true
        ));
    }
    const LIST: &str = r#"[
      {"id":"1","title":"Google dev","urls":[{"href":"https://accounts.google.com","primary":true}]},
      {"id":"2","title":"GitHub","urls":[{"href":"https://github.com/login"},{"label":"x"}]},
      {"id":"3","title":"Note-ish","category":"LOGIN"}
    ]"#;
    #[test]
    fn parses_item_list_and_matches() {
        let items = parse_item_list(LIST).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[1].urls, vec!["https://github.com/login"]);
        assert!(items[2].urls.is_empty());
        let m = matching_items(&items, "https://accounts.google.com/signin", false);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].title, "Google dev");
        assert!(parse_item_list("{}").is_err());
    }
    #[test]
    fn auth_failures() {
        assert!(auth_failure("[ERROR] 401: Unauthorized"));
        assert!(auth_failure("authentication required"));
        assert!(auth_failure("Invalid token"));
        assert!(auth_failure("service account token expired"));
        assert!(auth_failure("token was revoked"));
        assert!(!auth_failure("connection reset by peer"));
        assert!(!auth_failure("item not found"));
    }

    #[test]
    fn cooldown_expires_and_resets() {
        let mut c = Cooldowns::new(Duration::from_millis(50));
        c.reject("1", "a");
        assert!(c.blocked("1").is_some());
        assert!(c.blocked("2").is_none());
        std::thread::sleep(Duration::from_millis(60));
        assert!(c.blocked("1").is_none());
        c.reject("1", "a");
        assert!(c.reset("a"));
        assert!(c.blocked("1").is_none());
        assert!(!c.reset("a"));
    }
    #[test]
    fn cooldown_keyed_by_id_reset_by_title() {
        let mut c = Cooldowns::new(Duration::from_secs(60));
        // Two items share a title: rejecting one doesn't block the other.
        c.reject("1", "Twin");
        assert!(c.blocked("1").is_some());
        assert!(c.blocked("2").is_none());
        c.reject("2", "Twin");
        c.reject("3", "Other");
        // Reset by title clears both twins, not the other item.
        assert!(c.reset("Twin"));
        assert!(c.blocked("1").is_none() && c.blocked("2").is_none());
        assert!(c.blocked("3").is_some());
    }
    #[test]
    fn bare_parent_warned() {
        let mk = |u: &[&str]| OpItem {
            id: "1".into(),
            title: "G".into(),
            urls: u.iter().map(|s| s.to_string()).collect(),
        };
        assert_eq!(
            bare_parent_warning(&mk(&["https://google.com"])).unwrap(),
            "G: only lists google.com; add the sign-in host (e.g. accounts.google.com)"
        );
        assert!(
            bare_parent_warning(&mk(&["https://google.com", "https://accounts.google.com"]))
                .is_none()
        );
        assert!(bare_parent_warning(&mk(&[])).is_none());
        assert!(bare_parent_warning(&mk(&["google.com"])).is_some());
        assert!(bare_parent_warning(&mk(&["accounts.google.com:443"])).is_none());
    }
}
