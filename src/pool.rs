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
use std::sync::atomic::{AtomicU64, Ordering};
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
}

#[derive(Default)]
struct Inner {
    tabs: HashMap<String, Tab>,
    /// Ids of tabs whose browser died, so they keep answering `browser_exited:`.
    dead: HashSet<String>,
}

#[derive(Default)]
struct State {
    inner: Mutex<Inner>,
    counter: AtomicU64,
}

pub struct BrowserPool {
    display: Display,
    /// How long `navigate`/`open` wait for a page to settle.
    pub settle_max: Duration,
    browsers: Mutex<HashMap<String, Arc<Entry>>>,
    launch: tokio::sync::Mutex<()>,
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

fn tab_num(id: &str) -> u64 {
    id.trim_start_matches('t').parse().unwrap_or(u64::MAX)
}

impl BrowserPool {
    pub fn new(display: Display) -> Self {
        Self {
            display,
            settle_max: Duration::from_secs(30),
            browsers: Mutex::new(HashMap::new()),
            launch: tokio::sync::Mutex::new(()),
            state: Arc::new(State::default()),
        }
    }

    /// Pid of the profile's browser process (tests use it to simulate a crash).
    #[doc(hidden)]
    pub fn browser_pid(&self, profile: &str) -> Option<u32> {
        let e = self.browsers.lock().unwrap().get(profile).cloned()?;
        e.browser.lock().unwrap().as_ref().map(Browser::pid)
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
                inner.dead.insert(id);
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
    /// when it was just launched.
    async fn browser_for(&self, profile: &str) -> Result<(Arc<Entry>, bool)> {
        let _launching = self.launch.lock().await;
        let existing = self.browsers.lock().unwrap().get(profile).cloned();
        if let Some(e) = existing {
            if e.alive() {
                return Ok((e, false));
            }
            self.drop_browser(profile, &e.cdp).await;
        }
        let dir = crate::paths::profile_dir(profile)?;
        let browser = Browser::launch(&dir, self.display, "about:blank").await?;
        let cdp = match Cdp::connect(browser.port).await {
            Ok(c) => Arc::new(c),
            Err(e) => {
                browser.shutdown(Duration::from_millis(200)).await;
                return Err(e);
            }
        };
        let ua = if self.display == Display::Headless {
            cdp.call(None, "Browser.getVersion", json!({}))
                .await
                .ok()
                .and_then(|v| v["userAgent"].as_str().map(|u| u.replace("HeadlessChrome", "Chrome")))
        } else {
            None
        };
        let entry = Arc::new(Entry { cdp, browser: Mutex::new(Some(browser)), ua });
        self.browsers.lock().unwrap().insert(profile.to_owned(), entry.clone());
        Ok((entry, true))
    }

    // ---- tabs -----------------------------------------------------------

    /// Attach to a page target and prepare it; returns the session id.
    async fn setup_page(entry: &Entry, target: &str) -> Result<String> {
        let session = entry.cdp.attach(target).await?;
        let s = Some(session.as_str());
        entry.cdp.call(s, "Page.enable", json!({})).await?;
        entry.cdp.call(s, "DOM.enable", json!({})).await?;
        if let Some(ua) = &entry.ua {
            entry.cdp.call(s, "Emulation.setUserAgentOverride", json!({ "userAgent": ua })).await?;
        }
        Ok(session)
    }

    /// Record a page as a Valet tab and watch it for navigations.
    fn register(&self, profile: &str, entry: &Entry, target: &str, session: String) -> String {
        let id = format!("t{}", self.state.counter.fetch_add(1, Ordering::SeqCst) + 1);
        self.state.inner.lock().unwrap().tabs.insert(
            id.clone(),
            Tab {
                profile: profile.to_owned(),
                target: target.to_owned(),
                session: session.clone(),
                cdp: entry.cdp.clone(),
                refs: HashMap::new(),
                refs_url: String::new(),
            },
        );
        // A top-level navigation to a new URL invalidates the ref map.
        let mut rx = entry.cdp.events();
        let weak = Arc::downgrade(&self.state);
        let tab_id = id.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev)
                        if ev.method == "Page.frameNavigated"
                            && ev.session.as_deref() == Some(session.as_str())
                            && ev.params["frame"]["parentId"].is_null() =>
                    {
                        let Some(state) = weak.upgrade() else { break };
                        let url = ev.params["frame"]["url"].as_str().unwrap_or_default();
                        let mut inner = state.inner.lock().unwrap();
                        let Some(tab) = inner.tabs.get_mut(&tab_id) else { break };
                        if tab.refs_url != url {
                            tab.refs.clear();
                            tab.refs_url.clear();
                        }
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        });
        id
    }

    /// Turn an error into `browser_exited:` when the browser is gone.
    async fn fail(&self, profile: &str, cdp: &Arc<Cdp>, err: anyhow::Error) -> anyhow::Error {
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
            if inner.dead.contains(tab) {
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

    pub(crate) fn set_refs(&self, tab: &str, refs: HashMap<String, i64>, url: String) {
        if let Some(t) = self.state.inner.lock().unwrap().tabs.get_mut(tab) {
            t.refs = refs;
            t.refs_url = url;
        }
    }

    #[allow(dead_code)]
    pub(crate) fn lookup_ref(&self, tab: &str, r: &str) -> Result<i64> {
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
        })
    }

    // ---- commands -------------------------------------------------------

    pub async fn open(&self, profile: &str, url: &str) -> Result<TabInfo> {
        if !crate::paths::valid_profile_name(profile) {
            bail!("invalid_profile: '{profile}' (use a-z, 0-9, '-'; max 32; no leading '-')");
        }
        let (entry, fresh) = self.browser_for(profile).await?;
        let r = self.open_in(profile, &entry, fresh, url).await;
        match r {
            Ok(i) => Ok(i),
            Err(e) => Err(self.fail(profile, &entry.cdp, e).await),
        }
    }

    async fn open_in(&self, profile: &str, entry: &Arc<Entry>, fresh: bool, url: &str) -> Result<TabInfo> {
        let target = if fresh {
            // Adopt the page the browser started with.
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some((t, _)) = entry.cdp.pages().await?.into_iter().next() {
                    break t;
                }
                if Instant::now() >= end {
                    bail!("the new browser has no page");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        } else {
            let r = entry.cdp.call(None, "Target.createTarget", json!({ "url": "about:blank" })).await?;
            r["targetId"].as_str().context("no targetId")?.to_owned()
        };
        let session = Self::setup_page(entry, &target).await?;
        let id = self.register(profile, entry, &target, session);
        let h = self.tab_handle(&id).await?;
        if url != "about:blank" {
            self.go(&id, &h, url).await?;
        }
        self.info(&id, &h).await
    }

    /// Navigate, clear refs, wait to settle. Returns whether it settled.
    async fn go(&self, id: &str, h: &TabHandle, url: &str) -> Result<bool> {
        let r = h.cdp.call(Some(&h.session), "Page.navigate", json!({ "url": url })).await?;
        if let Some(err) = r["errorText"].as_str() {
            bail!("navigation_failed: {err} ({url})");
        }
        self.set_refs(id, HashMap::new(), String::new());
        crate::settle::wait(&h.cdp, &h.session, self.settle_max).await
    }

    async fn take_snapshot(&self, id: &str, h: &TabHandle) -> Result<Snapshot> {
        let tree = h.cdp.call(Some(&h.session), "Accessibility.getFullAXTree", json!({})).await?;
        let nodes: Vec<Value> = tree["nodes"].as_array().cloned().unwrap_or_default();
        let url = Self::eval_str(h, "location.href").await?;
        let snap = snapshot::from_ax_tree(&nodes, &origin_of(&url), snapshot::DEFAULT_MAX_LINES);
        self.set_refs(id, snap.refs.clone(), url);
        Ok(snap)
    }

    pub async fn navigate(&self, tab: &str, url: &str) -> Result<Snapshot> {
        let h = self.tab_handle(tab).await?;
        let r: Result<Snapshot> = async {
            let settled = self.go(tab, &h, url).await?;
            let mut snap = self.take_snapshot(tab, &h).await?;
            if !settled {
                snap.text.push_str(&format!("# Page still loading after {}s.\n", self.settle_max.as_secs()));
            }
            Ok(snap)
        }
        .await;
        match r {
            Ok(s) => Ok(s),
            Err(e) => Err(self.fail(&h.profile, &h.cdp, e).await),
        }
    }

    pub async fn snapshot(&self, tab: &str) -> Result<Snapshot> {
        let h = self.tab_handle(tab).await?;
        match self.take_snapshot(tab, &h).await {
            Ok(s) => Ok(s),
            Err(e) => Err(self.fail(&h.profile, &h.cdp, e).await),
        }
    }

    pub async fn screenshot(&self, tab: &str) -> Result<Vec<u8>> {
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
        if self.state.inner.lock().unwrap().dead.remove(tab) {
            return Ok(());
        }
        let h = self.tab_handle(tab).await?;
        let r = h.cdp.call(None, "Target.closeTarget", json!({ "targetId": h.target })).await;
        match r {
            Ok(_) => {
                self.state.inner.lock().unwrap().tabs.remove(tab);
                Ok(())
            }
            Err(e) => Err(self.fail(&h.profile, &h.cdp, e).await),
        }
    }

    /// All open tabs, registering pages Valet didn't open (popups) and
    /// forgetting pages that have gone.
    pub async fn tabs(&self) -> Result<Vec<TabInfo>> {
        let entries: Vec<(String, Arc<Entry>)> =
            self.browsers.lock().unwrap().iter().map(|(p, e)| (p.clone(), e.clone())).collect();
        for (profile, entry) in entries {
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
                .filter(|t| t["type"] == "page")
                .map(|t| {
                    let s = |k: &str| t[k].as_str().unwrap_or_default().to_owned();
                    (s("targetId"), s("url"), s("title"))
                })
                .collect();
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
                if let Ok(session) = Self::setup_page(&entry, target).await {
                    self.register(&profile, &entry, target, session);
                }
            }
        }
        let mut ids: Vec<String> = self.state.inner.lock().unwrap().tabs.keys().cloned().collect();
        ids.sort_by_key(|id| tab_num(id));
        let mut out: Vec<TabInfo> = Vec::new();
        for id in ids {
            if let Ok(h) = self.tab_handle(&id).await {
                if let Ok(i) = self.info(&id, &h).await {
                    out.push(i);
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
