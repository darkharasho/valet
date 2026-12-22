//! `login(tab)`: sign a tab in with the matching 1Password item, typing the
//! credentials straight into the page.
//!
//! Security rules (see the milestone 3 spec, "The login loop"):
//! - a credential is typed only into a page whose host exactly matches the
//!   item, checked (with the document identity) immediately before each field;
//! - a field kind asked for again right after it was submitted is a
//!   rejection: stop, never resubmit, and cool the item down;
//! - no secret ever reaches a result, an error or a log. Secrets live in
//!   `Secret`s for the duration of one call; errors from the typing path
//!   are replaced with fixed text.

use anyhow::{Result, anyhow};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};
use url::Url;

use crate::actions;
use crate::onepassword::{self, Cooldowns, Credentials, Op, OpItem, Secret};
use crate::pool::{BrowserPool, TabHandle};

const MAX_STEPS: usize = 5;
/// Times a step may start over because the page changed before anything
/// was typed in it.
const MAX_RESTARTS: usize = 3;
const COOLDOWN: Duration = Duration::from_secs(15 * 60);
const SETTLE_MAX: Duration = Duration::from_secs(10);
/// After a submit that left the URL alone, wait this long for the page to
/// go quiet (no DOM mutations) before looking at it again.
const QUIET_FOR: Duration = Duration::from_millis(500);
const QUIET_MAX: Duration = Duration::from_secs(5);
const REASON_MAX: usize = 120;
/// A main heading containing one of these (case-insensitive) is an error.
const ERROR_WORDS: [&str; 10] =
    ["couldn't", "can't", "wrong", "incorrect", "try again", "too many", "unusual", "verify", "blocked", "denied"];
const CHANGED: &str = "the page changed while signing in";
const WORLD: &str = "valet-login";
const GROUP: &str = "valet-login";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginStatus {
    LoggedIn,
    NeedsHuman,
    NoMatch,
}

#[derive(Debug, Clone, Serialize)]
pub struct LoginResult {
    pub status: LoginStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// Field kinds typed, in order: `username`, `password`, `otp`.
    pub steps: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Username,
    Password,
    Otp,
}

impl Kind {
    fn step(self) -> &'static str {
        match self {
            Kind::Username => "username",
            Kind::Password => "password",
            Kind::Otp => "otp",
        }
    }
    /// How the field is named in reasons.
    fn word(self) -> &'static str {
        match self {
            Kind::Username => "username",
            Kind::Password => "password",
            Kind::Otp => "code",
        }
    }
}

/// What the page asks for (backend node ids), from one page-side check.
#[derive(Debug, Default, PartialEq, Eq)]
struct Fields {
    username: Option<i64>,
    password: Option<i64>,
    otp: Option<i64>,
    submit: Option<i64>,
    /// Visible password fields in the sign-in form (more than one: not a
    /// sign-in form, e.g. "new password / confirm").
    passwords: i64,
    heading: String,
}

impl Fields {
    fn fillable(&self) -> Vec<(Kind, i64)> {
        [(Kind::Username, self.username), (Kind::Password, self.password), (Kind::Otp, self.otp)]
            .into_iter()
            .filter_map(|(k, n)| n.map(|n| (k, n)))
            .collect()
    }
}

/// The tab's main frame as the browser reports it (not page script).
struct Frame {
    id: String,
    url: String,
    loader: String,
}

async fn main_frame(h: &TabHandle) -> Result<Frame> {
    let t = h.cdp.call(Some(&h.session), "Page.getFrameTree", json!({})).await?;
    let f = &t["frameTree"]["frame"];
    let s = |k: &str| f[k].as_str().unwrap_or_default().to_owned();
    Ok(Frame { id: s("id"), url: s("url"), loader: s("loaderId") })
}

fn host_of(url: &str) -> String {
    Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_else(|| "this page".into())
}

fn host_path(url: &str) -> String {
    match Url::parse(url) {
        Ok(u) => format!("{}{}", u.host_str().unwrap_or_default().to_ascii_lowercase(), u.path()),
        Err(_) => url.to_owned(),
    }
}

fn is_error_heading(heading: &str) -> bool {
    let h = heading.to_lowercase().replace('\u{2019}', "'");
    ERROR_WORDS.iter().any(|w| h.contains(w))
}

/// Page-side field detection, run in an isolated world so page script
/// can't tamper with it. Only visible, enabled, editable inputs of the top
/// document (and its open shadow roots) count; iframes are never searched.
const DETECT_JS: &str = r#"(() => {
  const inputs = [];
  const walk = root => {
    for (const el of root.querySelectorAll('*')) {
      if (el.tagName === 'INPUT') inputs.push(el);
      if (el.shadowRoot) walk(el.shadowRoot);
    }
  };
  walk(document);
  const shown = el => {
    if (el.disabled || el.readOnly || el.matches(':disabled')) return false;
    if (el.closest('[aria-hidden="true"],[inert]')) return false;
    if (el.checkVisibility && !el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) return false;
    const cs = getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility !== 'visible') return false;
    const r = el.getBoundingClientRect();
    if (r.width < 2 || r.height < 2) return false;
    if (r.right + scrollX <= 0 || r.bottom + scrollY <= 0) return false;
    return true;
  };
  const hint = el => {
    const t = [el.name, el.id, el.getAttribute('aria-label'), el.placeholder];
    for (const l of el.labels || []) t.push(l.textContent);
    for (const id of (el.getAttribute('aria-labelledby') || '').split(/\s+/)) {
      const n = id && el.getRootNode().getElementById?.(id);
      if (n) t.push(n.textContent);
    }
    return t.filter(Boolean).join(' ').toLowerCase();
  };
  const kind = el => {
    const t = (el.getAttribute('type') || 'text').toLowerCase();
    const ac = (el.getAttribute('autocomplete') || '').toLowerCase().split(/\s+/);
    if (ac.includes('one-time-code')) return 'otp';
    if (t === 'password') return 'password';
    if (!['text', 'tel', 'number', 'email'].includes(t)) return null;
    const h = hint(el);
    const numeric = ['numeric', 'decimal'].includes((el.inputMode || '').toLowerCase()) ||
      t === 'tel' || t === 'number' || (el.maxLength > 0 && el.maxLength <= 10) || /\d|0-9/.test(el.pattern || '');
    if (t !== 'email' && numeric && /code|otp|2fa|totp|one.?time/.test(h)) return 'otp';
    if (ac.includes('username') || ac.includes('email') || t === 'email') return 'username';
    if (t === 'text' && /user|e-?mail|login|identifier/.test(h)) return 'username';
    return null;
  };
  const found = { username: [], password: [], otp: [] };
  for (const el of inputs) {
    if (!shown(el)) continue;
    const k = kind(el);
    if (k) found[k].push(el);
  }
  const anchor = found.password[0] || found.otp[0];
  const form = anchor ? anchor.form : null;
  const pick = list => form ? (list.find(e => e.form === form) || null) : (list[0] || null);
  const username = pick(found.username), password = pick(found.password), otp = pick(found.otp);
  const last = otp || password || username;
  let submit = null;
  if (last) {
    if (last.form) {
      submit = Array.from(last.form.elements).find(b =>
        (b.tagName === 'BUTTON' || b.tagName === 'INPUT') && (b.type === 'submit' || b.type === 'image') && shown(b)) || null;
    }
    const words = /^\s*(sign in|log in|login|next|continue|submit|verify)\b/i;
    for (let n = last.parentElement, i = 0; !submit && n && i < 6; n = n.parentElement, i++) {
      submit = Array.from(n.querySelectorAll('button,[role=button],input[type=submit]')).find(b =>
        shown(b) && words.test(b.textContent || b.value || b.getAttribute('aria-label') || '')) || null;
    }
  }
  const vis = e => !e.checkVisibility || e.checkVisibility({ checkVisibilityCSS: true });
  let heading = '';
  for (const sel of ['h1,[role=heading][aria-level="1"]', 'h2,[role=heading][aria-level="2"]', '[role=heading],h3']) {
    const e = Array.from(document.querySelectorAll(sel)).find(vis);
    if (e) { heading = e.innerText || e.textContent || ''; break; }
  }
  if (!heading.trim()) heading = document.title || '';
  return {
    username, password, otp, submit,
    passwords: found.password.filter(e => !form || e.form === form).length,
    heading: heading.replace(/\s+/g, ' ').trim().slice(0, 400),
  };
})()"#;

/// Watch the document (in the isolated world) for a submit event and DOM
/// mutations, so Valet can tell whether pressing Enter did anything.
const WATCH_JS: &str = r#"(() => {
  const s = { submits: 0, muts: 0, last: performance.now() };
  globalThis.__valetWatch = s;
  document.addEventListener('submit', () => { s.submits++; s.last = performance.now(); }, true);
  new MutationObserver(m => { s.muts += m.length; s.last = performance.now(); })
    .observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
  return true;
})()"#;

const WATCH_READ_JS: &str = r#"(() => {
  const s = globalThis.__valetWatch;
  return s ? [s.submits, s.muts, performance.now() - s.last] : null;
})()"#;

/// A fresh isolated world in the main frame; its execution context id.
async fn isolated_world(h: &TabHandle, frame: &str) -> Result<i64> {
    let r = h
        .cdp
        .call(Some(&h.session), "Page.createIsolatedWorld", json!({ "frameId": frame, "worldName": WORLD }))
        .await?;
    r["executionContextId"].as_i64().ok_or_else(|| anyhow!("internal: no isolated world"))
}

async fn eval_in(h: &TabHandle, ctx: i64, expr: &str, by_value: bool) -> Result<Value> {
    let r = h
        .cdp
        .call(
            Some(&h.session),
            "Runtime.evaluate",
            json!({ "expression": expr, "contextId": ctx, "returnByValue": by_value, "objectGroup": GROUP }),
        )
        .await?;
    if r.get("exceptionDetails").is_some() {
        // Never pass page-provided text on; fixed message only.
        return Err(anyhow!("internal: sign-in field check failed in the page"));
    }
    Ok(r["result"].clone())
}

async fn detect(h: &TabHandle, ctx: i64) -> Result<Fields> {
    let res: Result<Fields> = async {
        let obj = eval_in(h, ctx, DETECT_JS, false).await?;
        let id = obj["objectId"].as_str().ok_or_else(|| anyhow!("internal: no field check result"))?;
        let props = h
            .cdp
            .call(Some(&h.session), "Runtime.getProperties", json!({ "objectId": id, "ownProperties": true }))
            .await?;
        let mut f = Fields::default();
        for p in props["result"].as_array().into_iter().flatten() {
            let v = &p["value"];
            let name = p["name"].as_str().unwrap_or_default();
            match name {
                "passwords" => f.passwords = v["value"].as_i64().unwrap_or(0),
                "heading" => f.heading = v["value"].as_str().unwrap_or_default().to_owned(),
                "username" | "password" | "otp" | "submit" => {
                    let Some(oid) = v["objectId"].as_str() else { continue };
                    let d = h.cdp.call(Some(&h.session), "DOM.describeNode", json!({ "objectId": oid })).await?;
                    let b = d["node"]["backendNodeId"].as_i64().ok_or_else(|| anyhow!("internal: no backend id"))?;
                    let slot = match name {
                        "username" => &mut f.username,
                        "password" => &mut f.password,
                        "otp" => &mut f.otp,
                        _ => &mut f.submit,
                    };
                    *slot = Some(b);
                }
                _ => {}
            }
        }
        Ok(f)
    }
    .await;
    let _ = h.cdp.call(Some(&h.session), "Runtime.releaseObjectGroup", json!({ "objectGroup": GROUP })).await;
    res
}

/// Per-call secrets; dropped (and wiped) when the call ends.
#[derive(Default)]
struct Held {
    creds: Option<Credentials>,
    otp: Option<Secret>,
}

impl Held {
    /// `text` with every held secret (and the username) replaced by •••.
    fn scrub(&self, text: &str) -> String {
        let mut out = text.to_owned();
        let c = self.creds.as_ref();
        for s in [c.and_then(|c| c.password.as_ref()), c.and_then(|c| c.username.as_ref()), self.otp.as_ref()]
            .into_iter()
            .flatten()
        {
            if !s.expose().is_empty() {
                out = out.replace(s.expose(), "•••");
            }
        }
        out
    }
}

/// A heading as a one-line reason: secrets scrubbed, at most REASON_MAX chars.
fn reason_from(heading: &str, held: &Held, fallback: &str) -> String {
    let one: String = heading.split_whitespace().collect::<Vec<_>>().join(" ");
    let one = held.scrub(&one);
    if one.is_empty() {
        return fallback.to_owned();
    }
    let mut out: String = one.chars().take(REASON_MAX).collect();
    if one.chars().count() > REASON_MAX {
        out.push('…');
    }
    out
}

fn rfc3339(t: std::time::SystemTime) -> String {
    crate::audit::format_rfc3339(t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0))
}

pub struct Login {
    op: Op,
    cooldowns: Mutex<Cooldowns>,
    loopback_http: bool,
}

/// What a step's submit did.
enum Submitted {
    Ok,
    /// Enter changed nothing and there is no submit button to click.
    NoSubmit,
}

impl Login {
    pub fn new(op: Op, loopback_http: bool) -> Self {
        Self { op, cooldowns: Mutex::new(Cooldowns::new(COOLDOWN)), loopback_http }
    }

    /// Every item in the vault, with a warning for bare-parent websites.
    pub async fn check(&self) -> Result<Vec<(OpItem, Option<String>)>> {
        let items = self.op.items().await?;
        Ok(items
            .into_iter()
            .map(|i| {
                let w = onepassword::bare_parent_warning(&i);
                (i, w)
            })
            .collect())
    }

    /// Clear an item's rejection cooldown. True if it was cooling down.
    pub fn reset(&self, title: &str) -> bool {
        self.cooldowns.lock().unwrap_or_else(|p| p.into_inner()).reset(title)
    }

    /// Sign the tab in. Holds the tab lock for the whole call.
    pub async fn login(&self, pool: &BrowserPool, tab: &str, item: Option<&str>) -> Result<LoginResult> {
        let _lock = pool.lock_tab(tab).await?;
        let h = pool.tab_handle(tab).await?;
        match self.run(pool, tab, &h, item).await {
            Ok(r) => Ok(r),
            Err(e) => Err(pool.fail(&h.profile, &h.cdp, e).await),
        }
    }

    async fn run(&self, pool: &BrowserPool, tab: &str, h: &TabHandle, name: Option<&str>) -> Result<LoginResult> {
        let start = main_frame(h).await?;
        let host = host_of(&start.url);
        let items = self.op.items().await?;
        let matches = onepassword::matching_items(&items, &start.url, self.loopback_http);
        let no_match = |reason: String, candidates: Vec<String>| LoginResult {
            status: LoginStatus::NoMatch,
            item: None,
            steps: Vec::new(),
            reason: Some(reason),
            candidates,
        };
        let item: OpItem = match name {
            Some(n) => match matches.iter().find(|i| i.title == n) {
                Some(i) => (*i).clone(),
                None => return Ok(no_match(format!("no item \"{n}\" in the vault matches {host}"), Vec::new())),
            },
            None => match matches.as_slice() {
                [] => return Ok(no_match(format!("no 1Password item matches {host}"), Vec::new())),
                [one] => (*one).clone(),
                several => {
                    return Ok(no_match(
                        format!("several items match {host}; call login again with item set to one of them"),
                        several.iter().map(|i| i.title.clone()).collect(),
                    ));
                }
            },
        };
        let mut out = LoginResult {
            status: LoginStatus::NeedsHuman,
            item: Some(item.title.clone()),
            steps: Vec::new(),
            reason: None,
            candidates: Vec::new(),
        };
        let blocked = self.cooldowns.lock().unwrap_or_else(|p| p.into_inner()).blocked(&item.title);
        if let Some(at) = blocked {
            out.reason = Some(format!("{} was rejected at {}; check it in 1Password", item.title, rfc3339(at)));
            return Ok(out);
        }

        let mut held = Held::default();
        let r = self.steps(pool, tab, h, &item, &host, &mut held, &mut out).await;
        // Secrets are wiped as `held` drops; the result never holds one.
        drop(held);
        r.map(|()| out)
    }

    #[allow(clippy::too_many_arguments)]
    async fn steps(
        &self,
        pool: &BrowserPool,
        tab: &str,
        h: &TabHandle,
        item: &OpItem,
        host: &str,
        held: &mut Held,
        out: &mut LoginResult,
    ) -> Result<()> {
        let lb = self.loopback_http;
        let left = format!("page left {host}");
        let mut filled_at: Vec<String> = Vec::new();
        let mut submitted: Vec<Kind> = Vec::new();
        let mut step = 0;
        let mut restarts = 0;
        let human = |out: &mut LoginResult, reason: String| {
            out.status = LoginStatus::NeedsHuman;
            out.reason = Some(reason);
        };
        while step < MAX_STEPS {
            // 1. Commit a snapshot so refs/loader are current, then check
            //    the host and find the fields of one document.
            pool.snapshot_raw(tab).await?;
            let fr = main_frame(h).await?;
            if !onepassword::page_matches(&fr.url, &item.urls, lb) {
                human(out, left.clone());
                return Ok(());
            }
            let ctx = isolated_world(h, &fr.id).await?;
            let f = detect(h, ctx).await?;
            let again = main_frame(h).await?;
            if again.loader != fr.loader || pool.verify_document(tab, h).await.is_err() {
                // Nothing typed in this step yet: look again.
                restarts += 1;
                if restarts > MAX_RESTARTS {
                    human(out, CHANGED.into());
                    return Ok(());
                }
                crate::settle::wait(&h.cdp, &h.session, SETTLE_MAX).await?;
                continue;
            }
            let fields = f.fillable();

            // 3. Nothing to fill.
            if fields.is_empty() {
                if step == 0 {
                    out.status = LoginStatus::LoggedIn;
                    out.reason = Some("no sign-in form on this page".into());
                } else if !filled_at.contains(&host_path(&fr.url)) && !is_error_heading(&f.heading) {
                    out.status = LoginStatus::LoggedIn;
                    out.reason = None;
                } else {
                    human(out, reason_from(&f.heading, held, "the page after signing in needs attention"));
                }
                return Ok(());
            }
            if f.passwords > 1 {
                human(out, "the page asks for more than one password".into());
                return Ok(());
            }
            // Asked again for what was just submitted: rejected.
            for k in [Kind::Password, Kind::Otp, Kind::Username] {
                if submitted.contains(&k) && fields.iter().any(|(fk, _)| *fk == k) {
                    if k != Kind::Username {
                        self.cooldowns.lock().unwrap_or_else(|p| p.into_inner()).reject(&item.title);
                    }
                    human(out, format!("sign-in rejected the {}", k.word()));
                    return Ok(());
                }
            }

            // The item must have everything the page asks for, before
            // anything is typed.
            let wants = |k: Kind| fields.iter().any(|(fk, _)| *fk == k);
            if (wants(Kind::Username) || wants(Kind::Password)) && held.creds.is_none() {
                held.creds = Some(self.op.credentials(&item.id).await?);
            }
            let creds = held.creds.as_ref();
            if wants(Kind::Username) && creds.and_then(|c| c.username.as_ref()).is_none() {
                human(out, format!("{} has no username", item.title));
                return Ok(());
            }
            if wants(Kind::Password) && creds.and_then(|c| c.password.as_ref()).is_none() {
                human(out, format!("{} has no password", item.title));
                return Ok(());
            }
            if wants(Kind::Otp) {
                // Fetched only now: codes expire.
                held.otp = self.op.otp(&item.id).await?;
                if held.otp.is_none() {
                    human(out, format!("{} has no one-time code", item.title));
                    return Ok(());
                }
            }

            // 4. Fill. Immediately before each field: exact host and the
            //    same document; `type_text` then checks the document again
            //    and that the field itself has focus in the top frame.
            for (k, node) in &fields {
                let now = main_frame(h).await?;
                if !onepassword::page_matches(&now.url, &item.urls, lb) {
                    human(out, left.clone());
                    return Ok(());
                }
                if now.loader != fr.loader || pool.verify_document(tab, h).await.is_err() {
                    human(out, CHANGED.into());
                    return Ok(());
                }
                let secret = match k {
                    Kind::Username => held.creds.as_ref().and_then(|c| c.username.as_ref()),
                    Kind::Password => held.creds.as_ref().and_then(|c| c.password.as_ref()),
                    Kind::Otp => held.otp.as_ref(),
                };
                let Some(secret) = secret else {
                    human(out, CHANGED.into());
                    return Ok(());
                };
                if actions::type_text(pool, tab, h, *node, secret.expose(), true, true).await.is_err() {
                    // The error text is dropped: it must never carry a secret.
                    if h.cdp.closed() {
                        return Err(anyhow!("DevTools connection closed"));
                    }
                    human(out, CHANGED.into());
                    return Ok(());
                }
                out.steps.push(k.step().to_owned());
            }
            filled_at.push(host_path(&fr.url));
            submitted = fields.iter().map(|(k, _)| *k).collect();

            // 4b. Submit, 6. wait for the page.
            match self.submit(pool, tab, h, item, &fr, ctx, &f).await? {
                Submitted::Ok => {}
                Submitted::NoSubmit => {
                    human(out, "couldn't find how to submit the sign-in form".into());
                    return Ok(());
                }
            }
            step += 1;
        }
        human(out, format!("sign-in needs more than {MAX_STEPS} steps"));
        Ok(())
    }

    /// Press Enter in the last filled field; if that changed nothing at all
    /// (same document, same URL, no submit event, no DOM change), click the
    /// form's visible submit button. Never submits twice.
    #[allow(clippy::too_many_arguments)]
    async fn submit(
        &self,
        pool: &BrowserPool,
        tab: &str,
        h: &TabHandle,
        item: &OpItem,
        fr: &Frame,
        ctx: i64,
        f: &Fields,
    ) -> Result<Submitted> {
        let watching = eval_in(h, ctx, WATCH_JS, true).await.is_ok();
        // A field may submit by itself (a code field auto-submits when
        // full): then the document is gone and Enter is not needed.
        if actions::press_enter(pool, tab, h).await.is_err() && h.cdp.closed() {
            return Err(anyhow!("DevTools connection closed"));
        }
        crate::settle::wait(&h.cdp, &h.session, SETTLE_MAX).await?;
        let now = main_frame(h).await?;
        if now.loader != fr.loader || now.url != fr.url || !watching {
            return Ok(Submitted::Ok);
        }
        // Same document: wait for it to go quiet, then see whether anything happened.
        let started = Instant::now();
        let mut acted = true;
        loop {
            let Ok(v) = eval_in(h, ctx, WATCH_READ_JS, true).await else { break };
            let a = v["value"].as_array().cloned().unwrap_or_default();
            if a.len() != 3 {
                break;
            }
            let (subs, muts, idle) =
                (a[0].as_f64().unwrap_or(0.0), a[1].as_f64().unwrap_or(0.0), a[2].as_f64().unwrap_or(0.0));
            acted = subs > 0.0 || muts > 0.0;
            if idle >= QUIET_FOR.as_millis() as f64 || started.elapsed() >= QUIET_MAX {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if acted {
            return Ok(Submitted::Ok);
        }
        let now = main_frame(h).await?;
        if now.loader != fr.loader || now.url != fr.url {
            return Ok(Submitted::Ok);
        }
        // Field set unchanged?
        let same = detect(h, ctx).await.map(|g| g.fillable() == f.fillable()).unwrap_or(false);
        if !same {
            return Ok(Submitted::Ok);
        }
        let Some(button) = f.submit else { return Ok(Submitted::NoSubmit) };
        if !onepassword::page_matches(&now.url, &item.urls, self.loopback_http) {
            return Ok(Submitted::Ok);
        }
        if actions::click_node(pool, tab, h, button).await.is_err() {
            if h.cdp.closed() {
                return Err(anyhow!("DevTools connection closed"));
            }
            return Ok(Submitted::NoSubmit);
        }
        crate::settle::wait(&h.cdp, &h.session, SETTLE_MAX).await?;
        Ok(Submitted::Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_headings() {
        assert!(is_error_heading("Wrong password. Try again"));
        assert!(is_error_heading("Couldn\u{2019}t sign you in"));
        assert!(is_error_heading("Verify it's you"));
        assert!(!is_error_heading("Welcome"));
        assert!(!is_error_heading("Check your phone"));
    }

    #[test]
    fn reasons_are_one_short_line() {
        let held = Held::default();
        assert_eq!(reason_from("  Check\n your   phone ", &held, "x"), "Check your phone");
        assert_eq!(reason_from("", &held, "fallback"), "fallback");
        let long = "a".repeat(300);
        assert_eq!(reason_from(&long, &held, "x").chars().count(), REASON_MAX + 1);
    }

    #[test]
    fn host_path_ignores_query() {
        assert_eq!(host_path("https://Example.com/a/b?x=1#y"), "example.com/a/b");
    }

    #[test]
    fn result_omits_empty_fields() {
        let r = LoginResult {
            status: LoginStatus::LoggedIn,
            item: None,
            steps: vec![],
            reason: None,
            candidates: vec![],
        };
        assert_eq!(serde_json::to_string(&r).unwrap(), r#"{"status":"logged_in","steps":[]}"#);
    }
}
