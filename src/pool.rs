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
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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
}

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

/// How long `tabs` waits for one tab to report its URL and title.
const TAB_INFO_WAIT: Duration = Duration::from_secs(2);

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
        {
            let mut inner = self.state.inner.lock().unwrap();
            let ids: Vec<String> = inner
                .tabs
                .iter()
                .filter(|(_, t)| t.profile == profile && Arc::ptr_eq(&t.cdp, cdp))
                .map(|(id, _)| id.clone())
                .collect();
            for id in ids {
                inner.tabs.remove(&id);
                inner.dead.insert(id, profile.to_owned());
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
        let dir = crate::paths::profile_dir(profile)?;
        let (browser, cdp) = Browser::launch(&dir, self.display, "about:blank").await?;
        let cdp = Arc::new(cdp);
        let ua = if self.display == Display::Headless {
            cdp.call(None, "Browser.getVersion", json!({}))
                .await
                .ok()
                .and_then(|v| v["userAgent"].as_str().map(|u| u.replace("HeadlessChrome", "Chrome")))
        } else {
            None
        };
        let stub_passkeys = self.display != Display::Visible;
        let entry = Arc::new(Entry { cdp, browser: Mutex::new(Some(browser)), ua, stub_passkeys });
        self.browsers.lock().unwrap().insert(profile.to_owned(), entry.clone());
        Ok((entry, true))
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
    fn register(&self, profile: &str, entry: &Entry, target: &str, session: String, main_frame: String) -> String {
        let id = format!("t{}", self.state.counter.fetch_add(1, Ordering::SeqCst) + 1);
        // A top-level navigation (or pushState/hash change) to a new URL
        // invalidates the ref map.
        let mut rx = entry.cdp.events();
        let weak = Arc::downgrade(&self.state);
        let weak_cdp = Arc::downgrade(&entry.cdp);
        let tab_id = id.clone();
        let sess = session.clone();
        self.state.watchers.fetch_add(1, Ordering::SeqCst);
        let guard = WatcherGuard(self.state.watchers.clone());
        let watcher = tokio::spawn(async move {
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
                let (loader, url) = match ev.method.as_str() {
                    "Page.frameNavigated" if ev.params["frame"]["parentId"].is_null() => {
                        main = ev.params["frame"]["id"].as_str().unwrap_or_default().to_owned();
                        (
                            Some(ev.params["frame"]["loaderId"].as_str().unwrap_or_default().to_owned()),
                            String::new(),
                        )
                    }
                    "Page.navigatedWithinDocument" if ev.params["frameId"].as_str() == Some(main.as_str()) => {
                        (None, ev.params["url"].as_str().unwrap_or_default().to_owned())
                    }
                    _ => continue,
                };
                let Some(state) = weak.upgrade() else { break };
                let mut inner = state.inner.lock().unwrap();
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
        });
        self.state.inner.lock().unwrap().tabs.insert(
            id.clone(),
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
            },
        );
        id
    }

    /// Turn an error into `browser_exited:` when the browser is gone.
    pub(crate) async fn fail(&self, profile: &str, cdp: &Arc<Cdp>, err: anyhow::Error) -> anyhow::Error {
        if err.to_string().contains("connection closed") || cdp.closed() {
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
    /// its mutex, so it stays valid after the tab is forgotten.
    #[doc(hidden)]
    pub async fn lock_tab(&self, tab: &str) -> Result<tokio::sync::OwnedMutexGuard<()>> {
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
            // Adopt the page the browser started with (`about:blank`), and
            // close anything else it opened, so a new browser starts clean.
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
            start
        } else {
            let r = entry.cdp.call(None, "Target.createTarget", json!({ "url": "about:blank" })).await?;
            r["targetId"].as_str().context("no targetId")?.to_owned()
        };
        let (session, frame) = Self::setup_page(entry, &target).await?;
        Ok(self.register(profile, entry, &target, session, frame))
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
            for (target, _, _) in pages.iter().filter(|(t, _, _)| !known.contains(t)) {
                // A target that is closing may never answer: don't wait long.
                if let Ok(Ok((session, frame))) =
                    tokio::time::timeout(Duration::from_secs(5), Self::setup_page(&entry, target)).await
                {
                    self.register(&profile, &entry, target, session, frame);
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

    /// Close every browser.
    pub async fn shutdown(&self) {
        let entries: Vec<Arc<Entry>> = self.browsers.lock().unwrap().drain().map(|(_, e)| e).collect();
        {
            let mut inner = self.state.inner.lock().unwrap();
            inner.tabs.clear();
            inner.dead.clear();
        }
        for e in entries {
            let _ = tokio::time::timeout(Duration::from_secs(3), e.cdp.call(None, "Browser.close", json!({}))).await;
            let browser = e.browser.lock().unwrap().take();
            if let Some(b) = browser {
                b.shutdown(Duration::from_secs(5)).await;
            }
        }
    }
}

#[cfg(test)]
mod dialog_log_tests {
    use super::*;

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
