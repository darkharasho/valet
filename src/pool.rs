//! One Chromium per profile and a registry of tabs with Valet ids (t1, t2, ...).
//!
//! Errors are `anyhow` errors whose message starts with a stable code:
//! `unknown_tab:`, `invalid_profile:`, `browser_exited:`, `stale_ref:`,
//! `navigation_failed:`.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::cdp::Cdp;
use crate::chrome::{Browser, Display};
use crate::snapshot::{self, Snapshot};

#[derive(Debug, Clone, Serialize)]
pub struct TabInfo {
    pub tab: String,
    pub profile: String,
    pub url: String,
    pub title: String,
    /// Dialogs dismissed while opening the tab (`open` only).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dialogs: Vec<DialogInfo>,
}

/// A JavaScript dialog Valet answered: alerts and `beforeunload` are
/// accepted, confirms and prompts cancelled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DialogInfo {
    pub kind: String,
    pub message: String,
    pub accepted: bool,
}

/// Most dialogs kept per tab between reports; the rest are only counted.
const MAX_DIALOGS: usize = 20;
/// Longest dialog message kept, in characters.
const MAX_DIALOG_CHARS: usize = 300;

/// Dialogs a tab dismissed since they were last reported. Bounded, so a
/// page firing endless alerts can't grow the daemon or flood the agent.
#[derive(Default)]
struct DialogLog {
    kept: Vec<DialogInfo>,
    dropped: usize,
}

impl DialogLog {
    fn push(&mut self, kind: String, message: &str, accepted: bool) {
        if self.kept.len() >= MAX_DIALOGS {
            self.dropped += 1;
            return;
        }
        let mut kept: String = message.chars().take(MAX_DIALOG_CHARS).collect();
        if kept.len() < message.len() {
            kept.push('…');
        }
        self.kept.push(DialogInfo { kind, message: kept, accepted });
    }

    /// Everything since the last take, with a final `more` entry counting
    /// the dialogs that weren't kept.
    fn take(&mut self) -> Vec<DialogInfo> {
        let mut out = std::mem::take(&mut self.kept);
        if self.dropped > 0 {
            out.push(DialogInfo {
                kind: "more".into(),
                message: format!("{} more dialogs dismissed", self.dropped),
                accepted: true,
            });
            self.dropped = 0;
        }
        out
    }
}

/// `# Dialog dismissed: <kind> "<message>"` lines, one per dialog.
fn dialog_lines(dialogs: &[DialogInfo]) -> String {
    dialogs
        .iter()
        .map(|d| format!("# Dialog dismissed: {} {:?}\n", d.kind, d.message))
        .collect()
}

/// Insert dialog lines right after the snapshot's first (header) line.
fn with_dialogs(text: &str, dialogs: &[DialogInfo]) -> String {
    if dialogs.is_empty() {
        return text.to_owned();
    }
    let (head, rest) = match text.find('\n') {
        Some(i) => text.split_at(i + 1),
        None => (text, ""),
    };
    format!("{head}{}{rest}", dialog_lines(dialogs))
}

/// What a command needs to talk to one tab.
#[doc(hidden)]
#[derive(Clone)]
pub struct TabHandle {
    pub cdp: Arc<Cdp>,
    pub session: String,
    pub target: String,
    pub profile: String,
}

struct Entry {
    cdp: Arc<Cdp>,
    browser: Mutex<Option<Browser>>,
    /// User agent to present (headless mode only).
    ua: Option<String>,
    /// Answer passkey requests with an empty virtual authenticator (out of
    /// sight nobody can complete one; sites then offer other sign-ins).
    stub_passkeys: bool,
    /// Launched by `show` (on the handoff display).
    handoff: bool,
    display: Display,
}

impl Entry {
    fn alive(&self) -> bool {
        if self.cdp.closed() {
            return false;
        }
        match self.browser.lock().unwrap().as_mut() {
            Some(b) => !b.exited(),
            None => false,
        }
    }
}

struct Tab {
    profile: String,
    target: String,
    session: String,
    cdp: Arc<Cdp>,
    refs: HashMap<String, i64>,
    refs_url: String,
    /// Never reset for the tab's lifetime, so a ref is never reused.
    next_ref: u64,
    /// Test hook: ignore navigation events (simulates a late watcher).
    watcher_paused: bool,
    /// loaderId of the main-frame document the current refs belong to.
    doc_loader: String,
    /// backendDOMNodeId -> stable ref, for the current document only.
    doc_refs: HashMap<i64, String>,
    /// Text of the tab's latest snapshot (what the agent last saw).
    last_text: String,
    /// Dialogs dismissed since they were last reported.
    dialogs: DialogLog,
    /// Serializes the top-level operations on this tab (`act`, `navigate`,
    /// `close`, later `login`). See `BrowserPool::lock_tab`.
    op_lock: Arc<tokio::sync::Mutex<()>>,
    /// Nodes (backend ids) filled with a secret: masked in snapshots until
    /// the document changes.
    filled: HashSet<i64>,
    /// loaderId of the document `filled` belongs to (empty: not yet known).
    filled_loader: String,
    /// Ref-map watcher; aborted when the tab is forgotten.
    watcher: tokio::task::JoinHandle<()>,
    /// Main-frame URL as the watcher last saw it (kept so a tab can be
    /// reopened after its browser is gone; see `show`).
    url: String,
}

impl Tab {
    /// Forget every ref; the counter is kept so names are never reissued.
    /// A new document: nothing filled carries over.
    fn reset_filled(&mut self) {
        self.filled.clear();
        self.filled_loader.clear();
    }

    fn invalidate(&mut self) {
        self.refs.clear();
        self.refs_url.clear();
        self.doc_refs.clear();
        self.doc_loader.clear();
    }
}

/// A tab as `show`/`hide` reopen it.
#[derive(Clone)]
struct Saved {
    id: String,
    url: String,
    next_ref: u64,
    /// The tab's lock, kept so a tab that comes back is still held by
    /// whoever held (or waited for) it before.
    op_lock: Arc<tokio::sync::Mutex<()>>,
    /// The page's sessionStorage as (origin, JSON entries), carried into
    /// the reopened page when it loads the same origin.
    storage: Option<(String, String)>,
    /// What was typed into the page, put back after it has loaded.
    fields: Option<crate::fields::Fields>,
}

/// A page `reopen_into` opened for a tab, before it loads.
struct Reopened {
    session: String,
    url: String,
    target: String,
    storage: Option<(String, String)>,
    fields: Option<crate::fields::Fields>,
}

/// Marks a profile as being relaunched by `show`/`hide` until dropped.
struct Swapping<'a>(&'a Mutex<HashSet<String>>, String);

impl Drop for Swapping<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

/// Counts live watcher tasks (decrements when the task ends or is aborted).
struct WatcherGuard(Arc<AtomicUsize>);

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Inner {
    tabs: HashMap<String, Tab>,
    /// Tabs whose browser died (id -> profile), so they keep answering
    /// `browser_exited:`.
    dead: HashMap<String, String>,
}

#[derive(Default)]
struct State {
    inner: Mutex<Inner>,
    counter: AtomicU64,
    watchers: Arc<AtomicUsize>,
}

pub struct BrowserPool {
    display: Display,
    /// How long `navigate`/`open` wait for a page to settle.
    pub settle_max: Duration,
    browsers: Mutex<HashMap<String, Arc<Entry>>>,
    /// One lock per profile: serializes launch and tab creation/registration.
    profile_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    state: Arc<State>,
    /// Where `show` puts a profile's browser.
    handoff_display: Display,
    /// Shown profiles -> their tabs as last known, so `hide` can bring them
    /// back even after the owner closed the window.
    shown: Mutex<HashMap<String, Vec<Saved>>>,
    /// Profiles `show`/`hide` are relaunching right now: their tabs point
    /// at a browser that is going away, and must not be tombstoned.
    swapping: Mutex<HashSet<String>>,
    /// Profiles whose `show`/`hide` failed and whose browser couldn't be
    /// brought back either -> the tabs to reopen on the next access.
    recovery: Mutex<HashMap<String, Vec<Saved>>>,
    /// Test hook: this many coming launches fail.
    fail_launches: AtomicUsize,
    /// One handoff lock per profile (`wait_human`).
    handoff_locks: Mutex<HashMap<String, HandoffSlot>>,
    /// Profile -> target Valet last brought to front (tests read it: a
    /// headless page reports "visible" whether in front or not).
    front: Mutex<HashMap<String, String>>,
    /// Shown profiles -> their session cookies as last polled, for a
    /// shown browser the owner closed (see `remember_session_cookies`).
    saved_cookies: Mutex<HashMap<String, Vec<Value>>>,
    /// Test hook: drop session cookies at launch, as a desktop Chrome does.
    drop_session_cookies: AtomicBool,
}

/// A profile's handoff lock; the value is the outcome of the handoff that
/// just finished and whether the owner was notified (cleared when the next
/// one starts).
pub type HandoffSlot = Arc<tokio::sync::Mutex<Option<(String, bool)>>>;

fn origin_of(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            format!("{scheme}://{host}")
        }
        None => url.to_owned(),
    }
}

/// Rewrite a fresh snapshot (refs numbered e1..eN for this snapshot only) to
/// the tab's stable refs: a backend node keeps its ref for the whole document,
/// new nodes get the next never-used number.
fn stabilize(t: &mut Tab, snap: &mut Snapshot) {
    let mut olds: Vec<(String, i64)> = snap.refs.iter().map(|(k, v)| (k.clone(), *v)).collect();
    olds.sort_by_key(|(k, _)| k.trim_start_matches('e').parse::<u64>().unwrap_or(u64::MAX));
    let mut rename: HashMap<String, String> = HashMap::new();
    let mut refs = HashMap::new();
    for (old, node) in olds {
        let new = match t.doc_refs.get(&node) {
            Some(r) => r.clone(),
            None => {
                t.next_ref += 1;
                let r = format!("e{}", t.next_ref);
                t.doc_refs.insert(node, r.clone());
                r
            }
        };
        refs.insert(new.clone(), node);
        rename.insert(old, new);
    }
    let mut text = String::with_capacity(snap.text.len());
    for line in snap.text.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let nl = &line[body.len()..];
        if let Some(i) = body.rfind(" [e")
            && let Some(num) = body[i + 3..].strip_suffix(']')
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && let Some(new) = rename.get(&format!("e{num}"))
        {
            text.push_str(&body[..i]);
            text.push_str(&format!(" [{new}]"));
        } else {
            text.push_str(body);
        }
        text.push_str(nl);
    }
    snap.text = text;
    snap.refs = refs;
}

/// Chrome's own pages (sign-in intercepts, settings, devtools) are part of
/// the browser, not tabs an agent works with.
fn browser_ui(url: &str) -> bool {
    ["chrome:", "chrome-untrusted:", "devtools:", "chrome-extension:", "chrome-search:"]
        .iter()
        .any(|p| url.starts_with(p))
}

/// Agents may only send tabs to http(s) pages or exactly `about:blank`:
/// `file:` would read local files and `chrome:` pages expose saved
/// passwords and settings. (Navigations a page starts itself are the
/// browser's business.)
pub fn check_url(url: &str) -> Result<()> {
    if url == "about:blank" {
        return Ok(());
    }
    let scheme = url.split_once("://").map(|(s, _)| s.to_ascii_lowercase());
    match scheme.as_deref() {
        Some("http" | "https") => Ok(()),
        _ => bail!("bad_request: only http(s) URLs are allowed"),
    }
}

/// Wait (briefly) for a closed target to disappear, so `tabs` doesn't
/// adopt it as a popup while it is still shutting down.
async fn wait_target_gone(cdp: &Cdp, target: &str) {
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end && cdp.pages().await.is_ok_and(|p| p.iter().any(|(t, _)| t == target)) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Longest a command waits for a `show`/`hide` relaunch to finish.
const SWAP_WAIT: Duration = Duration::from_secs(90);
/// How long `show`/`hide` wait for the reopened pages to settle, in all.
const REOPEN_SETTLE: Duration = Duration::from_secs(15);

/// How long `tabs` waits for one tab to report its URL and title.
const TAB_INFO_WAIT: Duration = Duration::from_secs(2);

/// Every cookie of the browser, or None if it didn't answer.
async fn read_cookies(cdp: &Cdp) -> Option<Vec<Value>> {
    let r = tokio::time::timeout(Duration::from_secs(3), cdp.call(None, "Storage.getCookies", json!({}))).await;
    match r {
        Ok(Ok(v)) => Some(v["cookies"].as_array().cloned().unwrap_or_default()),
        _ => None,
    }
}

/// A cookie from `Storage.getCookies` as `Storage.setCookies` takes it.
fn cookie_param(c: &Value, expires: bool) -> Value {
    let mut p = serde_json::Map::new();
    for k in
        ["name", "value", "domain", "path", "secure", "httpOnly", "sameSite", "priority", "sourceScheme", "sourcePort", "partitionKey"]
    {
        if !c[k].is_null() {
            p.insert(k.to_owned(), c[k].clone());
        }
    }
    if expires {
        p.insert("expires".to_owned(), c["expires"].clone());
    }
    Value::Object(p)
}

/// A session cookie (no expiry), ready to set again.
fn session_cookie_param(c: &Value) -> Option<Value> {
    (c["session"].as_bool() == Some(true)).then(|| cookie_param(c, false))
}

/// A cookie with an expiry, ready to set again (test hook only).
fn persistent_cookie_param(c: &Value) -> Option<Value> {
    (c["session"].as_bool() == Some(false)).then(|| cookie_param(c, true))
}

/// The browser's session cookies, ready to set again (empty on failure).
async fn session_cookies(cdp: &Cdp) -> Vec<Value> {
    read_cookies(cdp).await.unwrap_or_default().iter().filter_map(session_cookie_param).collect()
}

/// sessionStorage of a tab's page as (origin, JSON entries), read in an
/// isolated world (the page's own JS can't interfere). Best effort.
async fn session_storage(cdp: &Cdp, session: &str) -> Option<(String, String)> {
    let read = async {
        let tree = cdp.call(Some(session), "Page.getFrameTree", json!({})).await.ok()?;
        let frame = tree["frameTree"]["frame"]["id"].as_str()?.to_owned();
        let w = cdp
            .call(Some(session), "Page.createIsolatedWorld", json!({ "frameId": frame, "worldName": "valet-storage" }))
            .await
            .ok()?;
        let ctx = w["executionContextId"].as_i64()?;
        let v = cdp
            .call(
                Some(session),
                "Runtime.evaluate",
                json!({ "expression": "(() => { try { if (!sessionStorage.length) return null; \
                    return [location.origin, JSON.stringify(Object.entries(sessionStorage))]; } catch (e) { return null; } })()",
                    "contextId": ctx, "returnByValue": true }),
            )
            .await
            .ok()?;
        let a = v["result"]["value"].as_array()?;
        let (origin, items) = (a.first()?.as_str()?, a.get(1)?.as_str()?);
        (items.len() <= STORAGE_MAX && origin.starts_with("http")).then(|| (origin.to_owned(), items.to_owned()))
    };
    tokio::time::timeout(Duration::from_secs(2), read).await.ok().flatten()
}

/// Largest sessionStorage (JSON) carried across a relaunch.
const STORAGE_MAX: usize = 2 << 20;

/// Have the page's next document on `origin` start with `items` in its
/// sessionStorage. Returns the script id to remove once it has loaded.
async fn restore_storage_script(cdp: &Cdp, session: &str, origin: &str, items: &str) -> Option<String> {
    let source = format!(
        "(() => {{ if (window !== window.top || location.origin !== {o}) return; \
         try {{ for (const [k, v] of JSON.parse({i})) sessionStorage.setItem(k, v); }} catch (e) {{}} }})()",
        o = serde_json::to_string(origin).ok()?,
        i = serde_json::to_string(items).ok()?,
    );
    let r = cdp
        .call(
            Some(session),
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": source, "worldName": "valet-storage" }),
        )
        .await
        .ok()?;
    r["identifier"].as_str().map(str::to_owned)
}

const NO_DESKTOP: &str =
    "no_desktop: the daemon has no desktop session; restart it from your desktop (valet stop, then any valet command)";

/// True if `env` (the daemon's environment) names a desktop session.
fn has_desktop(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    ["WAYLAND_DISPLAY", "DISPLAY"].iter().any(|k| env(k).is_some_and(|v| !v.is_empty()))
}

fn tab_num(id: &str) -> u64 {
    id.trim_start_matches('t').parse().unwrap_or(u64::MAX)
}

impl BrowserPool {
    pub fn new(display: Display) -> Self {
        Self {
            display,
            settle_max: Duration::from_secs(30),
            browsers: Mutex::new(HashMap::new()),
            profile_locks: Mutex::new(HashMap::new()),
            state: Arc::new(State::default()),
            handoff_display: Display::Visible,
            shown: Mutex::new(HashMap::new()),
            swapping: Mutex::new(HashSet::new()),
            recovery: Mutex::new(HashMap::new()),
            fail_launches: AtomicUsize::new(0),
            handoff_locks: Mutex::new(HashMap::new()),
            front: Mutex::new(HashMap::new()),
            saved_cookies: Mutex::new(HashMap::new()),
            drop_session_cookies: AtomicBool::new(false),
        }
    }

    /// The profile's handoff lock (separate from the profile and tab locks).
    pub fn handoff_slot(&self, profile: &str) -> HandoffSlot {
        self.handoff_locks.lock().unwrap().entry(profile.to_string()).or_default().clone()
    }

    /// Where `show` puts a profile's browser (default: the owner's
    /// desktop). Tests use `Display::Headless`.
    pub fn with_handoff_display(mut self, display: Display) -> Self {
        self.handoff_display = display;
        self
    }

    /// Test hook: make the next `n` browser launches fail (as a visible
    /// launch does when there is no desktop).
    #[doc(hidden)]
    pub fn fail_next_launches(&self, n: usize) {
        self.fail_launches.store(n, Ordering::SeqCst);
    }

    /// Test hook: every launch drops the profile's session cookies, as a
    /// desktop Chrome does at startup (headless keeps them).
    #[doc(hidden)]
    pub fn drop_session_cookies_at_launch(&self, on: bool) {
        self.drop_session_cookies.store(on, Ordering::SeqCst);
    }

    fn is_swapping(&self, profile: &str) -> bool {
        self.swapping.lock().unwrap().contains(profile)
    }

    /// Before using a tab: wait out a relaunch of its profile, and if a
    /// failed one left the tab waiting for recovery, bring it back now.
    /// Called with no profile lock held (it may relaunch).
    async fn settle_tab(&self, tab: &str) {
        let Some(profile) = self.tab_profile(tab) else { return };
        self.wait_swap(&profile).await;
        let dead = self.state.inner.lock().unwrap().dead.contains_key(tab);
        if dead {
            let _ = self.recover(&profile).await;
        }
    }

    /// Bring back the tabs a failed `show`/`hide` left for recovery: into
    /// the profile's live browser if it has one, else into a new one on the
    /// pool's display. The record is cleared once they are back.
    ///
    /// Takes ONLY the profile lock, never a tab lock: the tabs it revives
    /// are dead, so nothing runs on them, and a caller may be holding one of
    /// their (kept) locks while it calls this. Under the profile lock it
    /// re-reads the record, so a caller that finds it already used by
    /// someone else just returns.
    async fn recover(&self, profile: &str) -> Result<()> {
        if !self.recovery.lock().unwrap().contains_key(profile) {
            return Ok(());
        }
        let _held = self.profile_lock(profile).lock_owned().await;
        let Some(rec) = self.recovery.lock().unwrap().get(profile).cloned() else { return Ok(()) };
        let plan: Vec<Saved> = {
            let inner = self.state.inner.lock().unwrap();
            rec.into_iter().filter(|s| inner.dead.get(&s.id).is_some_and(|p| p == profile)).collect()
        };
        if !plan.is_empty() {
            let existing = self.browsers.lock().unwrap().get(profile).cloned();
            let live = match existing {
                Some(e) if e.alive() => Some(e),
                Some(e) => {
                    self.drop_browser(profile, &e.cdp).await;
                    None
                }
                None => None,
            };
            match live {
                Some(e) => self.reopen_into(profile, &e, &plan, false).await?,
                None => self.open_plan(profile, self.display, false, &plan, &[]).await?,
            }
        }
        self.recovery.lock().unwrap().remove(profile);
        Ok(())
    }

    /// Wait (bounded) for a `show`/`hide` of this profile to finish.
    async fn wait_swap(&self, profile: &str) {
        let end = Instant::now() + SWAP_WAIT;
        while self.is_swapping(profile) && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Pid of the profile's browser process (tests use it to simulate a crash).
    #[doc(hidden)]
    pub fn browser_pid(&self, profile: &str) -> Option<u32> {
        let e = self.browsers.lock().unwrap().get(profile).cloned()?;
        e.browser.lock().unwrap().as_ref().map(Browser::pid)
    }

    /// Number of live ref-map watcher tasks (tests check they don't leak).
    #[doc(hidden)]
    pub fn watcher_count(&self) -> usize {
        self.state.watchers.load(Ordering::SeqCst)
    }

    fn profile_lock(&self, profile: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.profile_locks.lock().unwrap().entry(profile.to_owned()).or_default().clone()
    }

    // ---- browsers -------------------------------------------------------

    /// Forget a dead browser: its tabs now answer `browser_exited:` and the
    /// next `open` relaunches. Only drops `cdp`'s own entry.
    async fn drop_browser(&self, profile: &str, cdp: &Arc<Cdp>) {
        let entry = {
            let mut b = self.browsers.lock().unwrap();
            match b.get(profile) {
                Some(e) if Arc::ptr_eq(&e.cdp, cdp) => b.remove(profile),
                _ => None,
            }
        };
        let mut saved = Vec::new();
        {
            let mut inner = self.state.inner.lock().unwrap();
            let ids: Vec<String> = inner
                .tabs
                .iter()
                .filter(|(_, t)| t.profile == profile && Arc::ptr_eq(&t.cdp, cdp))
                .map(|(id, _)| id.clone())
                .collect();
            for id in ids {
                if let Some(t) = inner.tabs.remove(&id) {
                    saved.push(Saved {
                        id: id.clone(),
                        url: t.url.clone(),
                        next_ref: t.next_ref,
                        op_lock: t.op_lock.clone(),
                        storage: None,
                        fields: None,
                    });
                }
                inner.dead.insert(id, profile.to_owned());
            }
        }
        // A shown browser that died (the owner closed the window): remember
        // where its tabs were, for `hide`.
        if let Some(rec) = self.shown.lock().unwrap().get_mut(profile) {
            for s in saved {
                match rec.iter_mut().find(|r| r.id == s.id) {
                    Some(r) => *r = s,
                    None => rec.push(s),
                }
            }
        }
        if let Some(e) = entry {
            let browser = e.browser.lock().unwrap().take();
            if let Some(b) = browser {
                b.shutdown(Duration::from_millis(500)).await;
            }
        }
    }

    /// The profile's live browser, launching it if needed. The bool is true
    /// when it was just launched. The caller holds the profile lock.
    async fn browser_for(&self, profile: &str) -> Result<(Arc<Entry>, bool)> {
        let existing = self.browsers.lock().unwrap().get(profile).cloned();
        if let Some(e) = existing {
            if e.alive() {
                return Ok((e, false));
            }
            self.drop_browser(profile, &e.cdp).await;
        }
        Ok((self.launch_entry(profile, self.display, false).await?, true))
    }

    /// Launch the profile's browser on `display` and record it. The caller
    /// holds the profile lock and has dropped any previous browser.
    async fn launch_entry(&self, profile: &str, display: Display, handoff: bool) -> Result<Arc<Entry>> {
        if self.fail_launches.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
            bail!("test: forced launch failure");
        }
        let dir = crate::paths::profile_dir(profile)?;
        let (browser, cdp) = Browser::launch(&dir, display, "about:blank").await?;
        let cdp = Arc::new(cdp);
        let ua = if display == Display::Headless {
            cdp.call(None, "Browser.getVersion", json!({}))
                .await
                .ok()
                .and_then(|v| v["userAgent"].as_str().map(|u| u.replace("HeadlessChrome", "Chrome")))
        } else {
            None
        };
        if self.drop_session_cookies.load(Ordering::SeqCst) {
            let kept: Vec<Value> = read_cookies(&cdp).await.unwrap_or_default().iter().filter_map(persistent_cookie_param).collect();
            cdp.call(None, "Storage.clearCookies", json!({})).await?;
            cdp.call(None, "Storage.setCookies", json!({ "cookies": kept })).await?;
        }
        let stub_passkeys = display != Display::Visible;
        let entry = Arc::new(Entry { cdp, browser: Mutex::new(Some(browser)), ua, stub_passkeys, handoff, display });
        self.browsers.lock().unwrap().insert(profile.to_owned(), entry.clone());
        Ok(entry)
    }

    /// Close a browser cleanly (its cookies reach the disk), then make sure
    /// its processes are gone.
    async fn close_entry(e: &Entry) {
        let _ = tokio::time::timeout(Duration::from_secs(3), e.cdp.call(None, "Browser.close", json!({}))).await;
        let browser = e.browser.lock().unwrap().take();
        if let Some(b) = browser {
            b.shutdown(Duration::from_secs(5)).await;
        }
    }

    // ---- tabs -----------------------------------------------------------

    /// Attach to a page target and prepare it; returns the session id.
    async fn setup_page(entry: &Entry, target: &str) -> Result<(String, String)> {
        let session = entry.cdp.attach(target).await?;
        let s = Some(session.as_str());
        entry.cdp.call(s, "Page.enable", json!({})).await?;
        entry.cdp.call(s, "DOM.enable", json!({})).await?;
        if let Some(ua) = &entry.ua {
            entry.cdp.call(s, "Emulation.setUserAgentOverride", json!({ "userAgent": ua })).await?;
        }
        // A headless page is not focused: without this, focus events (a
        // wrapper handing focus to its input) are not delivered. Left on, so
        // nothing is ever blurred by turning it off.
        entry.cdp.call(s, "Emulation.setFocusEmulationEnabled", json!({ "enabled": true })).await?;
        if entry.stub_passkeys {
            // No UI, and an authenticator with no credentials: a passkey
            // request fails at once with NotAllowedError, as if the user had
            // no passkey here, so the site falls back (password, code).
            entry.cdp.call(s, "WebAuthn.enable", json!({ "enableUI": false })).await?;
            entry
                .cdp
                .call(
                    s,
                    "WebAuthn.addVirtualAuthenticator",
                    // It can neither hold a passkey (no resident keys) nor
                    // verify a user, so a site's "create a passkey" fails too:
                    // nothing gets registered on the owner's account.
                    json!({ "options": { "protocol": "ctap2", "transport": "internal", "hasResidentKey": false,
                        "hasUserVerification": false, "isUserVerified": false,
                        "automaticPresenceSimulation": true } }),
                )
                .await?;
        }
        let tree = entry.cdp.call(s, "Page.getFrameTree", json!({})).await?;
        let frame = tree["frameTree"]["frame"]["id"].as_str().unwrap_or_default().to_owned();
        Ok((session, frame))
    }

    /// Record a page as a Valet tab and watch it for navigations.
    fn register(
        &self,
        profile: &str,
        entry: &Entry,
        target: &str,
        session: String,
        main_frame: String,
        url: &str,
    ) -> String {
        let id = format!("t{}", self.state.counter.fetch_add(1, Ordering::SeqCst) + 1);
        let watcher = self.spawn_watcher(entry, &id, &session, main_frame);
        let tab = Self::new_tab(profile, entry, target, session, watcher, url);
        self.state.inner.lock().unwrap().tabs.insert(id.clone(), tab);
        id
    }

    fn new_tab(
        profile: &str,
        entry: &Entry,
        target: &str,
        session: String,
        watcher: tokio::task::JoinHandle<()>,
        url: &str,
    ) -> Tab {
        Tab {
            profile: profile.to_owned(),
            target: target.to_owned(),
            session,
            cdp: entry.cdp.clone(),
            refs: HashMap::new(),
            refs_url: String::new(),
            next_ref: 0,
            watcher_paused: false,
            doc_loader: String::new(),
            doc_refs: HashMap::new(),
            last_text: String::new(),
            dialogs: DialogLog::default(),
            op_lock: Arc::default(),
            filled: HashSet::new(),
            filled_loader: String::new(),
            watcher,
            url: url.to_owned(),
        }
    }

    /// Watch tab `id`'s page (on `session`) for navigations and dialogs.
    fn spawn_watcher(&self, entry: &Entry, id: &str, session: &str, main_frame: String) -> tokio::task::JoinHandle<()> {
        // A top-level navigation (or pushState/hash change) to a new URL
        // invalidates the ref map.
        let mut rx = entry.cdp.events();
        let weak = Arc::downgrade(&self.state);
        let weak_cdp = Arc::downgrade(&entry.cdp);
        let tab_id = id.to_owned();
        let sess = session.to_owned();
        self.state.watchers.fetch_add(1, Ordering::SeqCst);
        let guard = WatcherGuard(self.state.watchers.clone());
        tokio::spawn(async move {
            let _guard = guard;
            let mut main = main_frame;
            loop {
                let ev = match rx.recv().await {
                    Ok(ev) => ev,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Events were lost: a navigation may be among them.
                        let Some(state) = weak.upgrade() else { break };
                        if let Some(tab) = state.inner.lock().unwrap().tabs.get_mut(&tab_id) {
                            // Refs go, but `filled` stays: the document may be
                            // the same, and ids never collide across documents,
                            // so keeping them can only over-mask.
                            tab.invalidate();
                        }
                        continue;
                    }
                    Err(_) => break,
                };
                if ev.session.as_deref() != Some(sess.as_str()) {
                    continue;
                }
                if ev.method == "Page.javascriptDialogOpening" {
                    // A dialog blocks the page (and every evaluate on it):
                    // answer it at once, whoever is waiting, and keep a note.
                    let kind = ev.params["type"].as_str().unwrap_or_default().to_owned();
                    let accepted = kind == "alert" || kind == "beforeunload";
                    let message = ev.params["message"].as_str().unwrap_or_default().to_owned();
                    if let Some(cdp) = weak_cdp.upgrade() {
                        let s = sess.clone();
                        tokio::spawn(async move {
                            let _ = cdp.call(Some(&s), "Page.handleJavaScriptDialog", json!({ "accept": accepted })).await;
                        });
                    }
                    let Some(state) = weak.upgrade() else { break };
                    if let Some(tab) = state.inner.lock().unwrap().tabs.get_mut(&tab_id) {
                        tab.dialogs.push(kind, &message, accepted);
                    }
                    continue;
                }
                // `Some(loader)`: a new document committed. `None` with a url:
                // same-document change.
                // The third value is the main frame's new URL.
                let (loader, url, now_at) = match ev.method.as_str() {
                    "Page.frameNavigated" if ev.params["frame"]["parentId"].is_null() => {
                        let f = &ev.params["frame"];
                        main = f["id"].as_str().unwrap_or_default().to_owned();
                        let at = format!(
                            "{}{}",
                            f["url"].as_str().unwrap_or_default(),
                            f["urlFragment"].as_str().unwrap_or_default()
                        );
                        (Some(f["loaderId"].as_str().unwrap_or_default().to_owned()), String::new(), at)
                    }
                    "Page.navigatedWithinDocument" if ev.params["frameId"].as_str() == Some(main.as_str()) => {
                        let u = ev.params["url"].as_str().unwrap_or_default().to_owned();
                        (None, u.clone(), u)
                    }
                    _ => continue,
                };
                let Some(state) = weak.upgrade() else { break };
                let mut inner = state.inner.lock().unwrap();
                if let Some(tab) = inner.tabs.get_mut(&tab_id) {
                    tab.url = now_at;
                }
                if let Some(tab) = inner.tabs.get_mut(&tab_id)
                    && !tab.watcher_paused
                {
                    match loader {
                        // Every cross-document commit (reload, same-URL
                        // navigation) invalidates refs, unless the current
                        // snapshot was already taken of this very document.
                        Some(l) if tab.doc_loader != l => {
                            tab.invalidate();
                            tab.reset_filled();
                        }
                        Some(_) => {}
                        None if tab.refs_url != url => tab.invalidate(),
                        None => {}
                    }
                }
            }
        })
    }

    /// Turn an error into `browser_exited:` when the browser is gone.
    pub(crate) async fn fail(&self, profile: &str, cdp: &Arc<Cdp>, err: anyhow::Error) -> anyhow::Error {
        if err.to_string().contains("connection closed") || cdp.closed() {
            // A `show`/`hide` closed this browser on purpose; judge after it.
            self.wait_swap(profile).await;
            let end = Instant::now() + Duration::from_secs(3);
            loop {
                let dead = match self.browsers.lock().unwrap().get(profile) {
                    Some(e) if Arc::ptr_eq(&e.cdp, cdp) => !e.alive(),
                    _ => true,
                };
                if dead {
                    self.drop_browser(profile, cdp).await;
                    return anyhow!("browser_exited: the browser for profile '{profile}' exited; open a new tab to relaunch it");
                }
                if Instant::now() >= end {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        err
    }

    #[doc(hidden)]
    pub async fn tab_handle(&self, tab: &str) -> Result<TabHandle> {
        self.settle_tab(tab).await;
        let mut swapped = false;
        let h = loop {
            let h = {
                let inner = self.state.inner.lock().unwrap();
                if inner.dead.contains_key(tab) {
                    bail!("browser_exited: the browser for tab {tab} exited; open a new tab");
                }
                let t = inner.tabs.get(tab).ok_or_else(|| anyhow!("unknown_tab: no tab '{tab}'"))?;
                TabHandle {
                    cdp: t.cdp.clone(),
                    session: t.session.clone(),
                    target: t.target.clone(),
                    profile: t.profile.clone(),
                }
            };
            // Mid `show`/`hide`: wait for the tab's new page, once.
            if !swapped && self.is_swapping(&h.profile) {
                self.wait_swap(&h.profile).await;
                swapped = true;
                continue;
            }
            break h;
        };
        let dead = match self.browsers.lock().unwrap().get(&h.profile) {
            Some(e) if Arc::ptr_eq(&e.cdp, &h.cdp) => !e.alive(),
            _ => true,
        };
        if dead {
            self.drop_browser(&h.profile, &h.cdp).await;
            bail!("browser_exited: the browser for profile '{}' exited; open a new tab to relaunch it", h.profile);
        }
        Ok(h)
    }

    /// The document changed: no ref is valid until the next snapshot. The
    /// ref counter is kept so old refs are never reissued.
    fn reset_doc(&self, tab: &str) {
        if let Some(t) = self.state.inner.lock().unwrap().tabs.get_mut(tab) {
            t.invalidate();
            t.reset_filled();
        }
    }

    /// Hold the tab for one top-level operation. `act`, `navigate` and
    /// `close` (and `login`) take it for their whole duration, so nothing
    /// else can act on a tab while, say, a login types a password.
    ///
    /// Lock ordering: this is a tokio mutex held across awaits by design,
    /// so it is always taken FIRST: never while holding a profile lock or a
    /// state (std) guard, and never nested for the same tab. The shared
    /// helpers (`type_text`, `click_node`, `press_enter`, `snapshot_raw`,
    /// ...) do not take it, so a holder can call them. `close` takes it
    /// too: closing a locked tab waits for the holder to finish, and the
    /// holder never calls `close`, so this can't deadlock. The guard owns
    /// its mutex, so it stays valid after the tab is forgotten. `show` and
    /// `hide` hold several: all in ascending id order, then the profile lock
    /// (see `lock_for_relaunch`).
    #[doc(hidden)]
    pub async fn lock_tab(&self, tab: &str) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        self.settle_tab(tab).await;
        let lock = {
            let inner = self.state.inner.lock().unwrap();
            if inner.dead.contains_key(tab) {
                bail!("browser_exited: the browser for tab {tab} exited; open a new tab");
            }
            inner.tabs.get(tab).ok_or_else(|| anyhow!("unknown_tab: no tab '{tab}'"))?.op_lock.clone()
        };
        Ok(lock.lock_owned().await)
    }

    /// Mask this node's value in snapshots until the document changes.
    #[doc(hidden)]
    pub fn mark_filled(&self, tab: &str, node: i64) {
        if let Some(t) = self.state.inner.lock().unwrap().tabs.get_mut(tab) {
            if !t.doc_loader.is_empty() && t.filled_loader != t.doc_loader {
                t.filled.clear();
                t.filled_loader = t.doc_loader.clone();
            }
            t.filled.insert(node);
        }
    }

    /// Give the snapshot's refs their stable names (see `stabilize`), record
    /// them as the tab's valid refs and remember the text.
    fn commit_snapshot(&self, tab: &str, snap: &mut Snapshot, url: String, loader: String) {
        if let Some(t) = self.state.inner.lock().unwrap().tabs.get_mut(tab) {
            if t.doc_loader != loader {
                t.doc_refs.clear();
            }
            // Empty: `mark_filled` ran before any snapshot; adopt this
            // document (cross-document changes clear `filled` themselves).
            if !t.filled_loader.is_empty() && t.filled_loader != loader {
                t.filled.clear();
            }
            t.filled_loader = loader.clone();
            t.doc_loader = loader;
            stabilize(t, snap);
            t.refs = snap.refs.clone();
            t.refs_url = url;
            t.last_text = snap.text.clone();
        }
    }

    fn set_last_text(&self, tab: &str, text: &str) {
        if let Some(t) = self.state.inner.lock().unwrap().tabs.get_mut(tab) {
            t.last_text = text.to_owned();
        }
    }

    /// Dialogs dismissed on the tab since the last call that reported them.
    pub fn take_dialogs(&self, tab: &str) -> Vec<DialogInfo> {
        self.state.inner.lock().unwrap().tabs.get_mut(tab).map(|t| t.dialogs.take()).unwrap_or_default()
    }

    /// The profile a tab belongs to, if Valet knows the tab.
    pub fn tab_profile(&self, tab: &str) -> Option<String> {
        let inner = self.state.inner.lock().unwrap();
        inner.tabs.get(tab).map(|t| t.profile.clone()).or_else(|| inner.dead.get(tab).cloned())
    }

    /// Text of the tab's latest snapshot (empty if none yet).
    #[doc(hidden)]
    pub fn last_snapshot_text(&self, tab: &str) -> String {
        self.state.inner.lock().unwrap().tabs.get(tab).map(|t| t.last_text.clone()).unwrap_or_default()
    }

    #[doc(hidden)]
    pub fn lookup_ref(&self, tab: &str, r: &str) -> Result<i64> {
        let inner = self.state.inner.lock().unwrap();
        let t = inner.tabs.get(tab).ok_or_else(|| anyhow!("unknown_tab: no tab '{tab}'"))?;
        t.refs
            .get(r)
            .copied()
            .ok_or_else(|| anyhow!("stale_ref: ref '{r}' is not on the current page; take a new snapshot"))
    }

    async fn eval_str(h: &TabHandle, expr: &str) -> Result<String> {
        let v = h
            .cdp
            .call(Some(&h.session), "Runtime.evaluate", json!({ "expression": expr, "returnByValue": true }))
            .await?;
        Ok(v["result"]["value"].as_str().unwrap_or_default().to_owned())
    }

    async fn info(&self, id: &str, h: &TabHandle) -> Result<TabInfo> {
        Ok(TabInfo {
            tab: id.to_owned(),
            profile: h.profile.clone(),
            url: Self::eval_str(h, "location.href").await?,
            title: Self::eval_str(h, "document.title").await?,
            dialogs: Vec::new(),
        })
    }

    // ---- commands -------------------------------------------------------

    pub async fn open(&self, profile: &str, url: &str) -> Result<TabInfo> {
        if !crate::paths::valid_profile_name(profile) {
            bail!("invalid_profile: '{profile}' (use a-z, 0-9, '-'; max 32; no leading '-')");
        }
        check_url(url)?;
        // A failed `show`/`hide` left tabs to bring back (a new browser is
        // launched below if this can't).
        let _ = self.recover(profile).await;
        // Launch, target creation and registration are one step per profile.
        let lock = self.profile_lock(profile);
        let guard = lock.lock().await;
        let (entry, fresh) = self.browser_for(profile).await?;
        let created = self.create_tab(profile, &entry, fresh).await;
        drop(guard);
        let id = match created {
            Ok(id) => id,
            Err(e) => return Err(self.fail(profile, &entry.cdp, e).await),
        };
        let r = async {
            let h = self.tab_handle(&id).await?;
            if url != "about:blank" {
                self.go(&id, &h, url).await?;
            }
            let mut info = self.info(&id, &h).await?;
            info.dialogs = self.take_dialogs(&id);
            Ok(info)
        }
        .await;
        match r {
            Ok(i) => Ok(i),
            Err(e) => {
                // The caller never learns this tab's id: don't leave it open.
                let gone = self.state.inner.lock().unwrap().tabs.remove(&id);
                if let Some(t) = gone {
                    let (cdp, target) = (t.cdp.clone(), t.target.clone());
                    drop(t);
                    if !cdp.closed() {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(5),
                            cdp.call(None, "Target.closeTarget", json!({ "targetId": target })),
                        )
                        .await;
                        wait_target_gone(&cdp, &target).await;
                    }
                }
                Err(self.fail(profile, &entry.cdp, e).await)
            }
        }
    }

    /// Find or create a page and register it. Caller holds the profile lock.
    async fn create_tab(&self, profile: &str, entry: &Arc<Entry>, fresh: bool) -> Result<String> {
        let target = if fresh {
            Self::adopt_start_page(entry).await?
        } else {
            let r = entry.cdp.call(None, "Target.createTarget", json!({ "url": "about:blank" })).await?;
            r["targetId"].as_str().context("no targetId")?.to_owned()
        };
        let (session, frame) = Self::setup_page(entry, &target).await?;
        Ok(self.register(profile, entry, &target, session, frame, "about:blank"))
    }

    /// The page a new browser started with (`about:blank`); anything else
    /// it opened is closed, so a new browser starts clean.
    async fn adopt_start_page(entry: &Entry) -> Result<String> {
        let end = Instant::now() + Duration::from_secs(5);
        let (start, others) = loop {
            let pages = entry.cdp.pages().await?;
            let blank = pages.iter().position(|(_, u)| u == "about:blank");
            if let Some(i) = blank.or_else(|| (Instant::now() >= end).then_some(0)).filter(|&i| i < pages.len()) {
                let start = pages[i].0.clone();
                let others: Vec<String> = pages.into_iter().map(|(t, _)| t).filter(|t| *t != start).collect();
                break (start, others);
            }
            if Instant::now() >= end {
                bail!("the new browser has no page");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        for t in others {
            let _ = entry.cdp.call(None, "Target.closeTarget", json!({ "targetId": t })).await;
        }
        Ok(start)
    }

    /// Navigate, clear refs, wait to settle. Returns whether it settled.
    async fn go(&self, id: &str, h: &TabHandle, url: &str) -> Result<bool> {
        let r = h.cdp.call(Some(&h.session), "Page.navigate", json!({ "url": url })).await.map_err(|e| {
            if e.to_string().contains("connection closed") { e } else { anyhow!("navigation_failed: {e} ({url})") }
        })?;
        if let Some(err) = r["errorText"].as_str() {
            bail!("navigation_failed: {err} ({url})");
        }
        self.reset_doc(id);
        crate::settle::wait(&h.cdp, &h.session, self.settle_max).await
    }

    /// Test hook: what the watcher does when it lost events.
    #[doc(hidden)]
    pub fn simulate_lagged(&self, tab: &str) {
        if let Some(t) = self.state.inner.lock().unwrap().tabs.get_mut(tab) {
            t.invalidate();
        }
    }

    /// Test hook: stop the tab's watcher from invalidating refs, as if it
    /// were late, so `verify_document` is the only guard.
    #[doc(hidden)]
    pub fn pause_watcher(&self, tab: &str, paused: bool) {
        if let Some(t) = self.state.inner.lock().unwrap().tabs.get_mut(tab) {
            t.watcher_paused = paused;
        }
    }

    /// loaderId of the tab's main-frame document.
    async fn main_loader(h: &TabHandle) -> Result<String> {
        let t = h.cdp.call(Some(&h.session), "Page.getFrameTree", json!({})).await?;
        Ok(t["frameTree"]["frame"]["loaderId"].as_str().unwrap_or_default().to_owned())
    }

    /// Fail with `stale_ref:` unless the page is still the document the
    /// tab's refs were taken from.
    #[doc(hidden)]
    pub async fn verify_document(&self, tab: &str, h: &TabHandle) -> Result<()> {
        let now = Self::main_loader(h).await?;
        let ok = self.state.inner.lock().unwrap().tabs.get(tab).is_some_and(|t| !now.is_empty() && t.doc_loader == now);
        if !ok {
            bail!("stale_ref: the page changed since the last snapshot; take a new snapshot");
        }
        Ok(())
    }

    /// Backend ids of the main frame's password and one-time-code inputs,
    /// plus the nodes `mark_filled` recorded. Uses the DOM domain, never
    /// page JavaScript (a page could break `querySelectorAll`). Fails
    /// closed: any CDP error, or too many fields, means no snapshot.
    async fn masked_nodes(&self, id: &str, h: &TabHandle) -> Result<HashSet<i64>> {
        const MAX_MASKED: usize = 200;
        let s = Some(h.session.as_str());
        let mut out: HashSet<i64> = self
            .state
            .inner
            .lock()
            .unwrap()
            .tabs
            .get(id)
            .map(|t| t.filled.clone())
            .unwrap_or_default();
        let doc = h.cdp.call(s, "DOM.getDocument", json!({ "depth": 0 })).await?;
        let root = doc["root"]["nodeId"].as_i64().ok_or_else(|| anyhow!("internal: no document node"))?;
        let found = h
            .cdp
            .call(
                s,
                "DOM.querySelectorAll",
                json!({ "nodeId": root, "selector": "input[type=password i], [autocomplete~=one-time-code i]" }),
            )
            .await?;
        let ids: Vec<i64> = found["nodeIds"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
        if ids.len() > MAX_MASKED {
            bail!("internal: too many sensitive fields to mask");
        }
        for nid in ids {
            let d = h.cdp.call(s, "DOM.describeNode", json!({ "nodeId": nid })).await?;
            let b = d["node"]["backendNodeId"].as_i64().ok_or_else(|| anyhow!("internal: no backend id for a sensitive field"))?;
            out.insert(b);
        }
        Ok(out)
    }

    async fn take_snapshot(&self, id: &str, h: &TabHandle) -> Result<Snapshot> {
        let loader = Self::main_loader(h).await?;
        let masked = self.masked_nodes(id, h).await?;
        let tree = h.cdp.call(Some(&h.session), "Accessibility.getFullAXTree", json!({})).await?;
        let nodes: Vec<Value> = tree["nodes"].as_array().cloned().unwrap_or_default();
        let url = Self::eval_str(h, "location.href").await?;
        let mut snap = snapshot::from_ax_tree_masked(&nodes, &origin_of(&url), snapshot::DEFAULT_MAX_LINES, &masked);
        self.commit_snapshot(id, &mut snap, url, loader);
        Ok(snap)
    }

    pub async fn navigate(&self, tab: &str, url: &str) -> Result<Snapshot> {
        check_url(url)?;
        let _lock = self.lock_tab(tab).await?;
        let h = self.tab_handle(tab).await?;
        let r: Result<Snapshot> = async {
            let settled = self.go(tab, &h, url).await?;
            let mut snap = self.take_snapshot(tab, &h).await?;
            if !settled {
                snap.text.push_str(&format!("# Page still loading after {}s.\n", self.settle_max.as_secs()));
                self.set_last_text(tab, &snap.text);
            }
            // Reported to the caller only; `last_text` (the diff base) stays without them.
            snap.text = with_dialogs(&snap.text, &self.take_dialogs(tab));
            Ok(snap)
        }
        .await;
        match r {
            Ok(s) => Ok(s),
            Err(e) => Err(self.fail(&h.profile, &h.cdp, e).await),
        }
    }

    /// The tab's snapshot, with a `# Dialog dismissed:` line after the
    /// header for each dialog answered since the last report.
    pub async fn snapshot(&self, tab: &str) -> Result<Snapshot> {
        let mut snap = self.snapshot_raw(tab).await?;
        snap.text = with_dialogs(&snap.text, &self.take_dialogs(tab));
        Ok(snap)
    }

    /// The tab's snapshot without reporting dialogs (`act` reports them itself).
    pub(crate) async fn snapshot_raw(&self, tab: &str) -> Result<Snapshot> {
        let h = self.tab_handle(tab).await?;
        match self.take_snapshot(tab, &h).await {
            Ok(s) => Ok(s),
            Err(e) => Err(self.fail(&h.profile, &h.cdp, e).await),
        }
    }

    /// Takes the tab lock, so it never captures a page mid-login.
    pub async fn screenshot(&self, tab: &str) -> Result<Vec<u8>> {
        let _lock = self.lock_tab(tab).await?;
        let h = self.tab_handle(tab).await?;
        let r: Result<Vec<u8>> = async {
            let shot = h.cdp.call(Some(&h.session), "Page.captureScreenshot", json!({ "format": "png" })).await?;
            Ok(base64::engine::general_purpose::STANDARD.decode(shot["data"].as_str().unwrap_or_default())?)
        }
        .await;
        match r {
            Ok(p) => Ok(p),
            Err(e) => Err(self.fail(&h.profile, &h.cdp, e).await),
        }
    }

    pub async fn close(&self, tab: &str) -> Result<()> {
        if self.state.inner.lock().unwrap().dead.remove(tab).is_some() {
            return Ok(());
        }
        let _lock = self.lock_tab(tab).await?;
        let h = self.tab_handle(tab).await?;
        let r = h.cdp.call(None, "Target.closeTarget", json!({ "targetId": h.target })).await;
        match r {
            Ok(_) => {
                self.state.inner.lock().unwrap().tabs.remove(tab);
                wait_target_gone(&h.cdp, &h.target).await;
                Ok(())
            }
            Err(e) => Err(self.fail(&h.profile, &h.cdp, e).await),
        }
    }

    /// All open tabs, registering pages Valet didn't open (popups) and
    /// forgetting pages that have gone.
    pub async fn tabs(&self) -> Result<Vec<TabInfo>> {
        // targetId -> (url, title) as the browser reports them: the fallback
        // for a tab too busy to answer an evaluate.
        let mut reported: HashMap<String, (String, String)> = HashMap::new();
        let entries: Vec<(String, Arc<Entry>)> =
            self.browsers.lock().unwrap().iter().map(|(p, e)| (p.clone(), e.clone())).collect();
        for (profile, entry) in entries {
            // No tab creation on this profile while we scan and register.
            let lock = self.profile_lock(&profile);
            let _g = lock.lock().await;
            if !entry.alive() {
                self.drop_browser(&profile, &entry.cdp).await;
                continue;
            }
            let r = entry.cdp.call(None, "Target.getTargets", json!({})).await;
            let targets = match r {
                Ok(v) => v,
                Err(e) if entry.cdp.closed() => {
                    let _ = self.fail(&profile, &entry.cdp, e).await;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let pages: Vec<(String, String, String)> = targets["targetInfos"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|t| t["type"] == "page" && !browser_ui(t["url"].as_str().unwrap_or_default()))
                .map(|t| {
                    let s = |k: &str| t[k].as_str().unwrap_or_default().to_owned();
                    (s("targetId"), s("url"), s("title"))
                })
                .collect();
            for (t, u, ti) in &pages {
                reported.insert(t.clone(), (u.clone(), ti.clone()));
            }
            let known: HashSet<String> = {
                let mut inner = self.state.inner.lock().unwrap();
                let gone: Vec<String> = inner
                    .tabs
                    .iter()
                    .filter(|(_, t)| {
                        t.profile == profile
                            && Arc::ptr_eq(&t.cdp, &entry.cdp)
                            && !pages.iter().any(|(id, _, _)| *id == t.target)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in gone {
                    inner.tabs.remove(&id);
                }
                inner.tabs.values().filter(|t| t.profile == profile).map(|t| t.target.clone()).collect()
            };
            for (target, url, _) in pages.iter().filter(|(t, _, _)| !known.contains(t)) {
                // A target that is closing may never answer: don't wait long.
                if let Ok(Ok((session, frame))) =
                    tokio::time::timeout(Duration::from_secs(5), Self::setup_page(&entry, target)).await
                {
                    self.register(&profile, &entry, target, session, frame, url);
                }
            }
        }
        let mut ids: Vec<String> = self.state.inner.lock().unwrap().tabs.keys().cloned().collect();
        ids.sort_by_key(|id| tab_num(id));
        let mut out: Vec<TabInfo> = Vec::new();
        for id in ids {
            let Ok(h) = self.tab_handle(&id).await else { continue };
            // One stuck tab (busy script, a dialog not yet answered) must
            // not stall the listing.
            match tokio::time::timeout(TAB_INFO_WAIT, self.info(&id, &h)).await {
                Ok(Ok(i)) => out.push(i),
                Ok(Err(_)) => {}
                Err(_) => {
                    let (url, title) = reported.get(&h.target).cloned().unwrap_or_default();
                    out.push(TabInfo { tab: id, profile: h.profile.clone(), url, title, dialogs: Vec::new() });
                }
            }
        }
        Ok(out)
    }

    // ---- handoff ----------------------------------------------------------

    /// Relaunch the profile's browser on the handoff display (normally the
    /// owner's desktop), reopening every tab at its URL under the same id.
    /// Cookies (session ones carried across explicitly) and storage
    /// (sessionStorage per tab, best effort) carry over, and so does what was
    /// typed into the page's fields (see `fields`); other in-page state does
    /// not.
    pub async fn show(&self, profile: &str) -> Result<()> {
        if self.handoff_display == Display::Visible && !has_desktop(|k| std::env::var_os(k)) {
            bail!("{NO_DESKTOP}");
        }
        self.relaunch(profile, self.handoff_display, true).await
    }

    /// Relaunch a shown profile's browser back on the pool's own display,
    /// tabs reopened as for `show`. Also brings back the tabs of a shown
    /// browser the owner closed.
    pub async fn hide(&self, profile: &str) -> Result<()> {
        // Tabs left by a failed relaunch go back into a running browser
        // first; `relaunch` picks up whatever this couldn't.
        let _ = self.recover(profile).await;
        self.relaunch(profile, self.display, false).await
    }

    /// Bring the tab's page to the front of its browser window (after
    /// `show`, so the owner sees the tab they were asked about).
    pub async fn bring_to_front(&self, tab: &str) -> Result<()> {
        let h = self.tab_handle(tab).await?;
        h.cdp.call(Some(&h.session), "Page.bringToFront", json!({})).await?;
        self.front.lock().unwrap().insert(h.profile, h.target);
        Ok(())
    }

    /// The tab Valet last brought to front in the profile's browser.
    #[doc(hidden)]
    pub fn front_tab(&self, profile: &str) -> Option<String> {
        let target = self.front.lock().unwrap().get(profile).cloned()?;
        let inner = self.state.inner.lock().unwrap();
        inner.tabs.iter().find(|(_, t)| t.profile == profile && t.target == target).map(|(id, _)| id.clone())
    }

    /// True between `show` and `hide`.
    pub fn shown(&self, profile: &str) -> bool {
        self.shown.lock().unwrap().contains_key(profile)
    }

    /// Note the shown browser's session cookies, so they survive the owner
    /// closing the window (`hide` then has no browser to read them from).
    pub async fn remember_session_cookies(&self, profile: &str) {
        if !self.shown(profile) {
            return;
        }
        let entry = self.browsers.lock().unwrap().get(profile).cloned();
        let Some(e) = entry.filter(|e| e.handoff && e.alive()) else { return };
        let Some(cookies) = read_cookies(&e.cdp).await else { return };
        let session: Vec<Value> = cookies.iter().filter_map(session_cookie_param).collect();
        if self.shown(profile) {
            self.saved_cookies.lock().unwrap().insert(profile.to_owned(), session);
        }
    }

    /// True when the profile is shown but its shown browser has exited
    /// (the owner closed the window).
    pub async fn visible_closed(&self, profile: &str) -> bool {
        if !self.shown(profile) {
            return false;
        }
        let entry = self.browsers.lock().unwrap().get(profile).cloned();
        match entry {
            Some(e) if e.handoff => !e.alive(),
            _ => true,
        }
    }

    /// Live tab ids of a profile, in ascending order.
    fn profile_tab_ids(&self, profile: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .state
            .inner
            .lock()
            .unwrap()
            .tabs
            .iter()
            .filter(|(_, t)| t.profile == profile)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort_by_key(|id| tab_num(id));
        ids
    }

    /// Hold every tab of the profile, then the profile itself.
    ///
    /// Lock order: tab locks (ascending id) BEFORE the profile lock. `act`
    /// holds its tab lock while `tabs()` takes every profile lock, so taking
    /// the profile lock first and then waiting on a tab held by an `act`
    /// would deadlock. Ascending ids keep two relaunches of one profile from
    /// deadlocking each other. A tab registered after the ids were read (a
    /// popup) can't be locked under the profile lock without inverting the
    /// order, so everything is released and taken again; after a few tries
    /// the newcomer is rebound unheld (an operation on it then fails).
    async fn lock_for_relaunch(
        &self,
        profile: &str,
    ) -> (Vec<tokio::sync::OwnedMutexGuard<()>>, tokio::sync::OwnedMutexGuard<()>) {
        let mut attempt = 0;
        loop {
            let ids = self.profile_tab_ids(profile);
            let mut guards = Vec::new();
            let mut held = HashSet::new();
            for id in ids {
                let lock = self.state.inner.lock().unwrap().tabs.get(&id).map(|t| t.op_lock.clone());
                if let Some(lock) = lock {
                    guards.push(lock.lock_owned().await);
                    held.insert(id);
                }
            }
            let p = self.profile_lock(profile).lock_owned().await;
            attempt += 1;
            if attempt >= 5 || self.profile_tab_ids(profile).iter().all(|id| held.contains(id)) {
                return (guards, p);
            }
        }
    }

    async fn relaunch(&self, profile: &str, display: Display, handoff: bool) -> Result<()> {
        if !crate::paths::valid_profile_name(profile) {
            bail!("invalid_profile: '{profile}' (use a-z, 0-9, '-'; max 32; no leading '-')");
        }
        let (_tabs_held, _profile_held) = self.lock_for_relaunch(profile).await;
        self.swapping.lock().unwrap().insert(profile.to_owned());
        let _swapping = Swapping(&self.swapping, profile.to_owned());
        // Already where it should be: relaunching would only lose page state.
        let current = self.browsers.lock().unwrap().get(profile).cloned();
        if current.is_some_and(|e| e.alive() && e.handoff == handoff) && self.shown(profile) == handoff {
            return Ok(());
        }

        // A dead browser's tabs are tombstoned (a shown one's URLs recorded).
        let old = self.browsers.lock().unwrap().get(profile).cloned();
        let old = match old {
            Some(e) if e.alive() => Some(e),
            Some(e) => {
                self.drop_browser(profile, &e.cdp).await;
                None
            }
            None => None,
        };
        // What to reopen: the live tabs at their current URLs, plus the
        // tabs of a shown browser that died (unless closed since).
        let mut plan: Vec<Saved> = Vec::new();
        // Each planned tab's session, and whether Valet typed a secret there.
        let mut sessions: Vec<(String, bool)> = Vec::new();
        if let Some(e) = &old {
            let reported: HashMap<String, String> =
                match tokio::time::timeout(Duration::from_secs(5), e.cdp.call(None, "Target.getTargets", json!({})))
                    .await
                {
                    Ok(Ok(v)) => v["targetInfos"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|t| {
                            (
                                t["targetId"].as_str().unwrap_or_default().to_owned(),
                                t["url"].as_str().unwrap_or_default().to_owned(),
                            )
                        })
                        .collect(),
                    _ => HashMap::new(),
                };
            let inner = self.state.inner.lock().unwrap();
            for (id, t) in inner.tabs.iter().filter(|(_, t)| t.profile == profile && Arc::ptr_eq(&t.cdp, &e.cdp)) {
                let url = reported.get(&t.target).cloned().unwrap_or_else(|| t.url.clone());
                plan.push(Saved {
                    id: id.clone(),
                    url,
                    next_ref: t.next_ref,
                    op_lock: t.op_lock.clone(),
                    storage: None,
                    fields: None,
                });
                sessions.push((t.session.clone(), !t.filled.is_empty()));
            }
        }
        // Session cookies and sessionStorage live only in the running
        // browser (a desktop Chrome drops session cookies at startup): read
        // them now, write them back into the new one. A shown browser the
        // owner closed left its cookies from the last poll (`remember_session_cookies`).
        let cookies = match &old {
            Some(e) => {
                for (s, (session, secret)) in plan.iter_mut().zip(&sessions) {
                    s.storage = session_storage(&e.cdp, session).await;
                    if !secret {
                        s.fields = crate::fields::read(&e.cdp, session).await;
                    }
                }
                session_cookies(&e.cdp).await
            }
            None => self.saved_cookies.lock().unwrap().get(profile).cloned().unwrap_or_default(),
        };
        let shown_rec = self.shown.lock().unwrap().get(profile).cloned();
        let recovery = self.recovery.lock().unwrap().get(profile).cloned();
        for rec in [shown_rec, recovery].into_iter().flatten() {
            let inner = self.state.inner.lock().unwrap();
            for s in rec {
                if inner.dead.get(&s.id).is_some_and(|p| p == profile) && !plan.iter().any(|p| p.id == s.id) {
                    plan.push(s);
                }
            }
        }
        plan.sort_by_key(|s| tab_num(&s.id));
        if old.is_none() && plan.is_empty() && !handoff {
            // Nothing running and nothing to bring back.
            self.shown.lock().unwrap().remove(profile);
            self.recovery.lock().unwrap().remove(profile);
            self.saved_cookies.lock().unwrap().remove(profile);
            return Ok(());
        }
        // Where to go back to if the new display won't start.
        let prev = old.as_ref().map(|e| (e.display, e.handoff)).unwrap_or((self.display, false));

        if let Some(e) = old {
            {
                let mut b = self.browsers.lock().unwrap();
                if b.get(profile).is_some_and(|cur| Arc::ptr_eq(&cur.cdp, &e.cdp)) {
                    b.remove(profile);
                }
            }
            Self::close_entry(&e).await;
        }
        if let Err(err) = self.open_plan(profile, display, handoff, &plan, &cookies).await {
            // Best effort: back on the display it came from, same tab ids.
            if self.open_plan(profile, prev.0, prev.1, &plan, &cookies).await.is_err() {
                // Nothing runs now: the tabs wait, tombstoned, for the next
                // access (`open`, `hide`, any tab command) to reopen them.
                {
                    let mut inner = self.state.inner.lock().unwrap();
                    for s in &plan {
                        if inner.tabs.remove(&s.id).is_some() {
                            inner.dead.insert(s.id.clone(), profile.to_owned());
                        }
                    }
                }
                self.recovery.lock().unwrap().insert(profile.to_owned(), plan);
                self.shown.lock().unwrap().remove(profile);
            }
            return Err(err);
        }
        self.recovery.lock().unwrap().remove(profile);
        self.saved_cookies.lock().unwrap().remove(profile);
        let mut shown = self.shown.lock().unwrap();
        if handoff {
            let inner = self.state.inner.lock().unwrap();
            let now: Vec<Saved> = plan
                .iter()
                .filter_map(|s| {
                    inner.tabs.get(&s.id).map(|t| Saved {
                        id: s.id.clone(),
                        url: t.url.clone(),
                        next_ref: t.next_ref,
                        op_lock: t.op_lock.clone(),
                        storage: None,
                        fields: None,
                    })
                })
                .collect();
            shown.insert(profile.to_owned(), now);
        } else {
            shown.remove(profile);
        }
        Ok(())
    }

    /// Launch on `display` and reopen `plan` there (see `relaunch`). On
    /// failure the new browser is closed again; tabs already rebound to it
    /// stay registered, so a second attempt can rebind them.
    async fn open_plan(
        &self,
        profile: &str,
        display: Display,
        handoff: bool,
        plan: &[Saved],
        cookies: &[Value],
    ) -> Result<()> {
        let entry = self.launch_entry(profile, display, handoff).await?;
        if !cookies.is_empty() {
            // Before any page loads, so the first requests carry them.
            let set = entry.cdp.call(None, "Storage.setCookies", json!({ "cookies": cookies }));
            if !matches!(tokio::time::timeout(Duration::from_secs(5), set).await, Ok(Ok(_))) {
                eprintln!("valet: couldn't carry session cookies into the relaunched browser");
            }
        }
        let r = self.reopen_into(profile, &entry, plan, true).await;
        if r.is_err() {
            {
                let mut b = self.browsers.lock().unwrap();
                if b.get(profile).is_some_and(|cur| Arc::ptr_eq(&cur.cdp, &entry.cdp)) {
                    b.remove(profile);
                }
            }
            Self::close_entry(&entry).await;
        }
        r
    }

    /// Open one page per `plan` tab in `entry` and rebind the tab to it,
    /// then load the URLs. `fresh`: the browser was just launched, so its
    /// start page is used for the first tab and the first tab is brought to
    /// front. The caller holds the profile lock.
    async fn reopen_into(&self, profile: &str, entry: &Arc<Entry>, plan: &[Saved], fresh: bool) -> Result<()> {
        let start = if fresh { Some(Self::adopt_start_page(entry).await?) } else { None };
        let mut start_used = false;
        let mut opened: Vec<Reopened> = Vec::new();
        for (i, s) in plan.iter().enumerate() {
            let target = if let (0, Some(start)) = (i, &start) {
                start.clone()
            } else {
                let r = entry.cdp.call(None, "Target.createTarget", json!({ "url": "about:blank" })).await?;
                r["targetId"].as_str().context("no targetId")?.to_owned()
            };
            let (session, frame) = Self::setup_page(entry, &target).await?;
            // Only pages an agent could open itself are reopened (no
            // `file:`, `chrome:`, error pages): the rest stay blank.
            let url = if check_url(&s.url).is_ok() { s.url.clone() } else { "about:blank".to_owned() };
            let is_start = start.as_deref() == Some(target.as_str());
            if self.rebind(profile, entry, s, &target, session.clone(), frame, &url) {
                start_used |= is_start;
                opened.push(Reopened { session, url, target: target.clone(), storage: s.storage.clone(), fields: s.fields.clone() });
            } else if !is_start {
                let _ = entry.cdp.call(None, "Target.closeTarget", json!({ "targetId": target })).await;
            }
        }
        // The start page nobody took, unless closing it would leave
        // the browser without a page.
        if let Some(start) = start.filter(|_| !start_used && !opened.is_empty()) {
            let _ = entry.cdp.call(None, "Target.closeTarget", json!({ "targetId": start })).await;
        }
        // Load them all at once, waiting a bounded time for them to settle.
        let end = Instant::now() + REOPEN_SETTLE.min(self.settle_max);
        let mut loads = Vec::new();
        for o in opened.iter().filter(|o| o.url != "about:blank") {
            let (cdp, session, url) = (entry.cdp.clone(), o.session.clone(), o.url.clone());
            let fields = o.fields.clone();
            let storage = o.storage.clone().filter(|(origin, _)| origin_of(&url) == *origin);
            loads.push(tokio::spawn(async move {
                let restore = match storage {
                    Some((origin, items)) => restore_storage_script(&cdp, &session, &origin, &items).await,
                    None => None,
                };
                if cdp.call(Some(&session), "Page.navigate", json!({ "url": url })).await.is_ok() {
                    let _ = crate::settle::wait(&cdp, &session, end.saturating_duration_since(Instant::now())).await;
                }
                if let Some(f) = fields {
                    crate::fields::restore(&cdp, &session, &f).await;
                }
                if let Some(id) = restore {
                    let _ = cdp
                        .call(Some(&session), "Page.removeScriptToEvaluateOnNewDocument", json!({ "identifier": id }))
                        .await;
                }
            }));
        }
        for l in loads {
            let _ = l.await;
        }
        if let Some(o) = opened.first().filter(|_| fresh)
            && entry.cdp.call(Some(&o.session), "Page.bringToFront", json!({})).await.is_ok()
        {
            self.front.lock().unwrap().insert(profile.to_owned(), o.target.clone());
        }
        Ok(())
    }

    /// Point tab `s.id` at a new page: a live tab keeps its id, lock and ref
    /// counter; a tombstoned one comes back with its old lock and counter.
    /// Document state starts over.
    /// False if the tab was closed meanwhile.
    #[allow(clippy::too_many_arguments)]
    fn rebind(
        &self,
        profile: &str,
        entry: &Entry,
        s: &Saved,
        target: &str,
        session: String,
        frame: String,
        url: &str,
    ) -> bool {
        let watcher = self.spawn_watcher(entry, &s.id, &session, frame);
        let mut inner = self.state.inner.lock().unwrap();
        if let Some(t) = inner.tabs.get_mut(&s.id) {
            t.target = target.to_owned();
            t.session = session;
            t.cdp = entry.cdp.clone();
            t.invalidate();
            t.reset_filled();
            t.last_text.clear();
            t.dialogs = DialogLog::default();
            t.url = url.to_owned();
            std::mem::replace(&mut t.watcher, watcher).abort();
            true
        } else if inner.dead.remove(&s.id).is_some() {
            let mut tab = Self::new_tab(profile, entry, target, session, watcher, url);
            tab.next_ref = s.next_ref;
            tab.op_lock = s.op_lock.clone();
            inner.tabs.insert(s.id.clone(), tab);
            true
        } else {
            watcher.abort();
            false
        }
    }

    /// Close every browser.
    pub async fn shutdown(&self) {
        let entries: Vec<Arc<Entry>> = self.browsers.lock().unwrap().drain().map(|(_, e)| e).collect();
        {
            let mut inner = self.state.inner.lock().unwrap();
            inner.tabs.clear();
            inner.dead.clear();
        }
        self.shown.lock().unwrap().clear();
        self.saved_cookies.lock().unwrap().clear();
        for e in entries {
            Self::close_entry(&e).await;
        }
    }
}

#[cfg(test)]
mod dialog_log_tests {
    use super::*;

    #[test]
    fn desktop_needs_wayland_or_x() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| std::ffi::OsString::from(v))
        };
        assert!(has_desktop(env(&[("WAYLAND_DISPLAY", "wayland-0")])));
        assert!(has_desktop(env(&[("DISPLAY", ":0")])));
        assert!(!has_desktop(env(&[])));
        assert!(!has_desktop(env(&[("DISPLAY", "")])));
        assert!(NO_DESKTOP.starts_with("no_desktop: "));
    }

    #[test]
    fn long_messages_are_cut() {
        let mut log = DialogLog::default();
        log.push("alert".into(), &"x".repeat(10_000), true);
        log.push("alert".into(), "short", true);
        log.push("alert".into(), &"y".repeat(MAX_DIALOG_CHARS), true);
        let got = log.take();
        assert_eq!(got[0].message.chars().count(), MAX_DIALOG_CHARS + 1);
        assert!(got[0].message.ends_with('…'));
        assert_eq!(got[1].message, "short");
        assert_eq!(got[2].message, "y".repeat(MAX_DIALOG_CHARS), "exactly at the cap: not cut");
    }

    #[test]
    fn floods_are_counted_not_kept() {
        let mut log = DialogLog::default();
        for _ in 0..1000 {
            log.push("alert".into(), "spam", true);
        }
        let got = log.take();
        assert_eq!(got.len(), MAX_DIALOGS + 1);
        let last = got.last().unwrap();
        assert_eq!((last.kind.as_str(), last.message.as_str()), ("more", "980 more dialogs dismissed"));
        assert!(log.take().is_empty(), "take resets the log");
    }
}
