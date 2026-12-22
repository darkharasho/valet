//! Pure 1Password pieces: item list parsing, exact-host matching, cooldowns.
//!
//! Matching is security-critical: it decides where a credential may be typed.
//! Exact host only, `https` only; anything unparsable fails closed.

use anyhow::{Result, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpItem {
    pub id: String,
    pub title: String,
    pub urls: Vec<String>,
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
    let Ok(page) = Url::parse(page_url) else { return false };
    let Some(page_host) = host_of(&page) else { return false };
    match page.scheme() {
        "https" => {}
        "http" if loopback_http && is_loopback_host(&page_host) => {}
        _ => return false,
    }
    item_urls.iter().any(|iu| {
        item_host(iu).is_some_and(|h| h == page_host)
    })
}

pub fn matching_items<'a>(items: &'a [OpItem], page_url: &str, loopback_http: bool) -> Vec<&'a OpItem> {
    items.iter().filter(|i| page_matches(page_url, &i.urls, loopback_http)).collect()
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

/// Rejected items stay blocked for `dur`.
pub struct Cooldowns {
    dur: Duration,
    rejected: HashMap<String, (Instant, SystemTime)>,
}

impl Cooldowns {
    pub fn new(dur: Duration) -> Self {
        Self { dur, rejected: HashMap::new() }
    }
    pub fn reject(&mut self, title: &str) {
        self.rejected.insert(title.to_string(), (Instant::now(), SystemTime::now()));
    }
    /// When the item was rejected, if still within the cooldown.
    pub fn blocked(&self, title: &str) -> Option<SystemTime> {
        self.rejected.get(title).filter(|(i, _)| i.elapsed() < self.dur).map(|(_, t)| *t)
    }
    pub fn reset(&mut self, title: &str) -> bool {
        self.rejected.remove(title).is_some()
    }
}

/// Warn when every website on the item is a bare two-label domain.
pub fn bare_parent_warning(item: &OpItem) -> Option<String> {
    let hosts: Vec<String> =
        item.urls.iter().filter_map(|u| item_host(u)).collect();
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
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test] fn exact_host_only() {
        let u = vec!["https://accounts.google.com".to_string()];
        assert!(page_matches("https://accounts.google.com/v3/signin?x=1", &u, false));
        assert!(page_matches("https://ACCOUNTS.google.com.:443/", &u, false));
        for bad in ["https://google.com/", "https://sites.google.com/", "https://accounts.google.com.evil.com/",
                    "http://accounts.google.com/", "https://evilaccounts.google.com/", "file:///x", "about:blank",
                    "https://\u{430}ccounts.google.com/", "", "not a url", "https://accounts.google.com@evil.com/"] {
            assert!(!page_matches(bad, &u, false), "{bad}");
        }
        assert!(!page_matches("https://accounts.google.com/", &["garbage".to_string()], false));
    }
    #[test] fn schemeless_item_urls() {
        let g = "https://accounts.google.com/";
        assert!(page_matches(g, &["accounts.google.com".to_string()], false));
        assert!(page_matches(g, &["accounts.google.com:443".to_string()], false));
        assert!(page_matches(g, &["https://ACCOUNTS.Google.com.".to_string()], false));
        assert!(!page_matches(g, &["google.com".to_string()], false));
        let u = vec!["accounts.google.com".to_string()];
        assert!(!page_matches("accounts.google.com", &u, false));
        assert!(!page_matches("accounts.google.com:443", &u, false));
        let u = vec!["https://accounts.google.com".to_string()];
        for bad in ["data:text/html,x", "javascript:alert(1)", "blob:https://accounts.google.com/x"] {
            assert!(!page_matches(bad, &u, false), "{bad}");
        }
    }
    #[test] fn mixed_scheme_item() {
        let u = vec!["http://example.com".to_string(), "https://example.com/login".to_string()];
        assert!(page_matches("https://example.com/", &u, false));
        assert!(!page_matches("http://example.com/", &u, false));
    }
    #[test] fn loopback_http_only_when_enabled() {
        let u = vec!["http://127.0.0.1:8080".to_string()];
        assert!(!page_matches("http://127.0.0.1:9/a", &u, false));
        assert!(page_matches("http://127.0.0.1:9/a", &u, true));
        assert!(!page_matches("http://10.0.0.1/a", &["http://10.0.0.1".into()], true));
        assert!(!page_matches("http://localhost/a", &u, true));
        assert!(page_matches("http://localhost/a", &["http://localhost".into()], true));
    }
    const LIST: &str = r#"[
      {"id":"1","title":"Google dev","urls":[{"href":"https://accounts.google.com","primary":true}]},
      {"id":"2","title":"GitHub","urls":[{"href":"https://github.com/login"},{"label":"x"}]},
      {"id":"3","title":"Note-ish","category":"LOGIN"}
    ]"#;
    #[test] fn parses_item_list_and_matches() {
        let items = parse_item_list(LIST).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[1].urls, vec!["https://github.com/login"]);
        assert!(items[2].urls.is_empty());
        let m = matching_items(&items, "https://accounts.google.com/signin", false);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].title, "Google dev");
        assert!(parse_item_list("{}").is_err());
    }
    #[test] fn cooldown_expires_and_resets() {
        let mut c = Cooldowns::new(Duration::from_millis(50));
        c.reject("a");
        assert!(c.blocked("a").is_some());
        assert!(c.blocked("b").is_none());
        std::thread::sleep(Duration::from_millis(60));
        assert!(c.blocked("a").is_none());
        c.reject("a");
        assert!(c.reset("a"));
        assert!(c.blocked("a").is_none());
        assert!(!c.reset("a"));
    }
    #[test] fn bare_parent_warned() {
        let mk = |u: &[&str]| OpItem { id: "1".into(), title: "G".into(), urls: u.iter().map(|s| s.to_string()).collect() };
        assert_eq!(bare_parent_warning(&mk(&["https://google.com"])).unwrap(),
            "G: only lists google.com; add the sign-in host (e.g. accounts.google.com)");
        assert!(bare_parent_warning(&mk(&["https://google.com", "https://accounts.google.com"])).is_none());
        assert!(bare_parent_warning(&mk(&[])).is_none());
        assert!(bare_parent_warning(&mk(&["google.com"])).is_some());
        assert!(bare_parent_warning(&mk(&["accounts.google.com:443"])).is_none());
    }
}
