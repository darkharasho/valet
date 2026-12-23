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
/// The longest the sign-in loop of one call may run.
const DEADLINE: Duration = Duration::from_secs(120);
/// A main heading containing one of these (case-insensitive) is an error.
const ERROR_WORDS: [&str; 10] =
    ["couldn't", "can't", "wrong", "incorrect", "try again", "too many", "unusual", "verify", "blocked", "denied"];
/// Error words that mean the page rejected what was submitted: only these
/// (or the same field asked for again) put an item on cooldown.
const REJECT_WORDS: [&str; 4] = ["wrong", "incorrect", "try again", "too many"];
/// A main heading containing one of these (case-insensitive) is a
/// challenge or a prompt still in progress, not a signed-in page.
const PENDING_WORDS: [&str; 12] = [
    "verification",
    "2-step",
    "two-step",
    "check your",
    "approve",
    "confirm",
    "passkey",
    "security key",
    "sign in",
    "signing in",
    "robot",
    "choose an account",
];
/// How long a submitted page that still shows the same fields may take
/// to respond before Valet gives up (without calling it a rejection).
const RESPOND_MAX: Duration = Duration::from_secs(10);
const NO_RESPONSE: &str = "the sign-in page didn't respond";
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
    /// Chosen fields whose value is empty (a filled field cleared = rejected).
    empties: i64,
    /// Empty sign-in fields that are laid out but not usable yet (disabled,
    /// read-only or fully transparent): the page is still getting ready.
    pending: i64,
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

/// The URL path looks like a step of a sign-in flow, so the page can't be
/// taken as signed in, whatever its heading says.
fn signin_path(url: &str) -> bool {
    const STEPS: [&str; 13] = [
        "signin", "sign-in", "login", "log-in", "logon", "challenge", "verify", "2fa", "mfa", "otp", "passkey",
        "webauthn", "auth",
    ];
    let Ok(u) = Url::parse(url) else { return true };
    let path = u.path().to_ascii_lowercase();
    STEPS.iter().any(|w| path.contains(w))
}

/// No sign-in field (and none on its way), a heading that reads neither as
/// an error nor as a prompt, and a URL that isn't a sign-in step: the only
/// shape Valet calls signed in.
fn looks_signed_in(f: &Fields, url: &str) -> bool {
    f.fillable().is_empty()
        && f.pending == 0
        && !is_error_heading(&f.heading)
        && !is_pending_heading(&f.heading)
        && !signin_path(url)
}

fn heading_has(heading: &str, words: &[&str]) -> bool {
    let h = heading.to_lowercase().replace('\u{2019}', "'");
    words.iter().any(|w| h.contains(w))
}

fn is_error_heading(heading: &str) -> bool {
    heading_has(heading, &ERROR_WORDS)
}

fn is_rejection_heading(heading: &str) -> bool {
    heading_has(heading, &REJECT_WORDS)
}

/// The page is waiting on something only the owner can do.
fn is_pending_heading(heading: &str) -> bool {
    heading_has(heading, &PENDING_WORDS)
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
    // Card fields (cc-csc, cc-number, ...) are never sign-in fields.
    if (ac.some(a => a.startsWith('cc-'))) return null;
    if (t === 'password') return 'password';
    if (!['text', 'tel', 'number', 'email'].includes(t)) return null;
    const h = hint(el);
    const numeric = ['numeric', 'decimal'].includes((el.inputMode || '').toLowerCase()) ||
      t === 'tel' || t === 'number' || (el.maxLength > 0 && el.maxLength <= 10) || /\d|0-9/.test(el.pattern || '');
    if (t !== 'email' && numeric && /code|otp|2fa|totp|one.?time/.test(h) &&
      !/postal|zip|promo|coupon|gift|discount|referral|voucher|cvc|cvv|csc|security code|card|area|phone|tel/.test(h)) return 'otp';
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
  // Laid out, but held back only by disabled / read-only / opacity 0.
  const laidOut = el => {
    if (el.closest('[aria-hidden="true"]')) return false;
    if (el.checkVisibility && !el.checkVisibility({ checkVisibilityCSS: true })) return false;
    const cs = getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility !== 'visible') return false;
    const r = el.getBoundingClientRect();
    return r.width >= 2 && r.height >= 2 && r.right + scrollX > 0 && r.bottom + scrollY > 0;
  };
  let pending = 0;
  for (const el of inputs) {
    if (!shown(el) && el.value === '' && laidOut(el) && kind(el)) pending++;
  }
  const vis = e => !e.checkVisibility || e.checkVisibility({ checkVisibilityCSS: true });
  // Every visible top-level heading: a prompt is often only in an h2
  // (Google's passkey step: h1 "Welcome", h2 "Verifying it's you...").
  const parts = [];
  for (const sel of ['h1,[role=heading][aria-level="1"]', 'h2,[role=heading][aria-level="2"]', 'h3,[role=heading][aria-level="3"]']) {
    for (const e of Array.from(document.querySelectorAll(sel)).filter(vis).slice(0, 3)) {
      const t = (e.innerText || e.textContent || '').trim();
      if (t && !parts.includes(t)) parts.push(t);
    }
  }
  let heading = parts.join(' · ');
  if (!heading.trim()) heading = document.title || '';
  const anchor = found.password[0] || found.otp[0];
  const form = anchor ? anchor.form : null;
  const pick = list => form ? (list.find(e => e.form === form) || null) : (list[0] || null);
  let username = pick(found.username), otp = pick(found.otp);
  const password = pick(found.password);
  const label = b => b ? (b.textContent || b.value || b.getAttribute('aria-label') || '') : '';
  const submitOf = el => {
    let b = null;
    if (el.form) {
      b = Array.from(el.form.elements).find(b =>
        (b.tagName === 'BUTTON' || b.tagName === 'INPUT') && (b.type === 'submit' || b.type === 'image') && shown(b)) || null;
    }
    const words = /^\s*(sign in|log in|login|next|continue|submit|verify)\b/i;
    for (let n = el.parentElement, i = 0; !b && n && i < 6; n = n.parentElement, i++) {
      b = Array.from(n.querySelectorAll('button,[role=button],input[type=submit]')).find(b =>
        shown(b) && words.test(label(b))) || null;
    }
    return b;
  };
  // A code field without a password counts only if it says so
  // (autocomplete) or its submit control or the heading reads like
  // signing in / verification (not a checkout or profile form).
  if (otp && !password) {
    const ac = (otp.getAttribute('autocomplete') || '').toLowerCase().split(/\s+/);
    const signin = /verif|code|sign[ -]?in|log ?in|2-step|two-step|continue|next|submit/i;
    if (!ac.includes('one-time-code') && !signin.test(label(submitOf(otp))) && !signin.test(heading)) otp = null;
  }
  const last = otp || password || username;
  let submit = last ? submitOf(last) : null;
  // A username-only page is a sign-in form only if the field says so
  // (autocomplete) or its submit control reads like signing in.
  if (username && !password && !otp) {
    const ac = (username.getAttribute('autocomplete') || '').toLowerCase().split(/\s+/);
    if (!ac.includes('username') && !ac.includes('webauthn') &&
        !/sign[ -]?in|log ?in|next|continue/i.test(label(submit))) {
      username = null;
      submit = null;
    }
  }
  return {
    username, password, otp, submit,
    passwords: found.password.filter(e => !form || e.form === form).length,
    empties: [username, password, otp].filter(e => e && e.value === '').length,
    pending,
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

/// The watcher's (submits, mutations, ms since the last of either).
async fn watch_read(h: &TabHandle, ctx: i64) -> Option<(f64, f64, f64)> {
    let v = eval_in(h, ctx, WATCH_READ_JS, true).await.ok()?;
    let a = v["value"].as_array()?;
    if a.len() != 3 {
        return None;
    }
    Some((a[0].as_f64()?, a[1].as_f64()?, a[2].as_f64()?))
}

/// A page with nothing to fill right after a submit may still be
/// rendering: look again until the DOM has been quiet for QUIET_FOR with no
/// field held back (disabled, transparent), or RESPOND_MAX passes. `None`
/// when the document changed meanwhile.
async fn settle_fields(h: &TabHandle, ctx: i64, loader: &str, mut f: Fields) -> Result<Option<Fields>> {
    let watching = eval_in(h, ctx, WATCH_JS, true).await.is_ok();
    let started = Instant::now();
    loop {
        if !f.fillable().is_empty() {
            return Ok(Some(f));
        }
        let idle = match watching {
            true => watch_read(h, ctx).await.map(|(_, _, i)| Duration::from_millis(i as u64)),
            false => None,
        }
        .unwrap_or_else(|| started.elapsed());
        if (f.pending == 0 && idle >= QUIET_FOR) || started.elapsed() >= RESPOND_MAX {
            return Ok(Some(f));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        if main_frame(h).await?.loader != loader {
            return Ok(None);
        }
        f = match detect(h, ctx).await {
            Ok(g) => g,
            Err(_) => return Ok(None),
        };
    }
}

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
                "empties" => f.empties = v["value"].as_i64().unwrap_or(0),
                "pending" => f.pending = v["value"].as_i64().unwrap_or(0),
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

/// True when `node` is the focused element of the top frame (checked in
/// the isolated world).
async fn still_focused(h: &TabHandle, ctx: i64, node: i64) -> bool {
    let s = Some(h.session.as_str());
    let r: Result<bool> = async {
        let o = h
            .cdp
            .call(s, "DOM.resolveNode", json!({ "backendNodeId": node, "executionContextId": ctx, "objectGroup": GROUP }))
            .await?;
        let id = o["object"]["objectId"].as_str().ok_or_else(|| anyhow!("internal: node gone"))?;
        let v = h
            .cdp
            .call(
                s,
                "Runtime.callFunctionOn",
                json!({
                    "objectId": id,
                    "functionDeclaration": "function() { const w = this.ownerDocument.defaultView; \
                        return !!w && w === w.top && this.isConnected && this.getRootNode().activeElement === this; }",
                    "returnByValue": true,
                }),
            )
            .await?;
        Ok(v["result"]["value"] == json!(true))
    }
    .await;
    let _ = h.cdp.call(s, "Runtime.releaseObjectGroup", json!({ "objectGroup": GROUP })).await;
    r.unwrap_or(false)
}

/// Fields Valet typed into in one document that no submit has visibly
/// taken yet. Cleared from the page when a call ends without signing in.
#[derive(Default)]
struct Unsent {
    loader: String,
    nodes: Vec<i64>,
}

/// Empty the fields in `u` (value, or text for contenteditable) and tell
/// the page with an input event; only if the main frame still shows the
/// document they were typed into. Best effort, from an isolated world.
async fn clear_unsent(h: &TabHandle, u: &Unsent) {
    if u.nodes.is_empty() {
        return;
    }
    let Ok(now) = main_frame(h).await else { return };
    if now.loader != u.loader {
        return;
    }
    let Ok(ctx) = isolated_world(h, &now.id).await else { return };
    let s = Some(h.session.as_str());
    for node in &u.nodes {
        let Ok(o) = h
            .cdp
            .call(s, "DOM.resolveNode", json!({ "backendNodeId": node, "executionContextId": ctx, "objectGroup": GROUP }))
            .await
        else {
            continue;
        };
        let Some(id) = o["object"]["objectId"].as_str() else { continue };
        let _ = h
            .cdp
            .call(
                s,
                "Runtime.callFunctionOn",
                json!({
                    "objectId": id,
                    "functionDeclaration": "function() { if (this.isContentEditable) this.textContent = ''; \
                        else if ('value' in this) this.value = ''; \
                        this.dispatchEvent(new Event('input', { bubbles: true })); }",
                }),
            )
            .await;
    }
    let _ = h.cdp.call(s, "Runtime.releaseObjectGroup", json!({ "objectGroup": GROUP })).await;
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

/// A 1Password call failed. Before anything was typed that is an error
/// for the caller; after, the steps taken so far are kept and the call
/// ends as needs_human with the (scrubbed) reason.
fn op_failed(e: anyhow::Error, typed: bool, held: &Held, out: &mut LoginResult) -> Result<()> {
    if !typed {
        return Err(e);
    }
    let msg = e.to_string();
    let msg = msg.strip_prefix("onepassword_unavailable:").unwrap_or(&msg).trim();
    out.status = LoginStatus::NeedsHuman;
    out.reason = Some(format!("1Password didn't answer ({})", reason_from(msg, held, "no reason given")));
    Ok(())
}

fn rfc3339(t: std::time::SystemTime) -> String {
    crate::audit::format_rfc3339(t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0))
}

pub struct Login {
    op: Op,
    cooldowns: Mutex<Cooldowns>,
    loopback_http: bool,
    deadline: Duration,
}

/// Document loader, URL and fields of the last submit.
type LastSubmit = (String, String, Vec<(Kind, i64)>);

/// What a step's submit did.
enum Submitted {
    Ok,
    /// Enter changed nothing and there is no submit button to click.
    NoSubmit,
    /// The last filled field lost focus before Enter.
    FocusLost,
}

impl Login {
    pub fn new(op: Op, loopback_http: bool) -> Self {
        Self { op, cooldowns: Mutex::new(Cooldowns::new(COOLDOWN)), loopback_http, deadline: DEADLINE }
    }

    /// Tests: a shorter overall deadline for the sign-in loop.
    #[doc(hidden)]
    pub fn with_deadline(mut self, d: Duration) -> Self {
        self.deadline = d;
        self
    }

    /// Every item in the vault, with a warning for bare-parent websites.
    /// Reads the token afresh, so a changed token is picked up.
    pub async fn check(&self) -> Result<Vec<(OpItem, Option<String>)>> {
        self.op.forget_token().await;
        let items = self.op.items().await?;
        Ok(items
            .into_iter()
            .map(|i| {
                let w = onepassword::bare_parent_warning(&i);
                (i, w)
            })
            .collect())
    }

    /// Clear the rejection cooldown of every item with this title. True if
    /// any was cooling down.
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
            Some(n) => match matches.iter().filter(|i| i.title == n).collect::<Vec<_>>().as_slice() {
                [] => return Ok(no_match(format!("no item \"{n}\" in the vault matches {host}"), Vec::new())),
                [i] => (**i).clone(),
                dups => {
                    // Never guess between items that share a title.
                    return Ok(no_match(
                        format!("{} items named \"{n}\" match {host}; rename one in 1Password", dups.len()),
                        dups.iter().map(|i| i.title.clone()).collect(),
                    ));
                }
            },
            None => match matches.as_slice() {
                [] => {
                    // Signed-in pages often live on a host with no item
                    // (Google signs in on accounts.google.com, not
                    // play.google.com). Look (read-only, never typing): no
                    // sign-in form and a plain heading means signed in.
                    if self.signed_in_without_form(h, &start).await {
                        return Ok(LoginResult {
                            status: LoginStatus::LoggedIn,
                            item: None,
                            steps: Vec::new(),
                            reason: Some("no sign-in form on this page".into()),
                            candidates: Vec::new(),
                        });
                    }
                    return Ok(no_match(format!("no 1Password item matches {host}"), Vec::new()));
                }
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
        let blocked = self.cooldowns.lock().unwrap_or_else(|p| p.into_inner()).blocked(&item.id);
        if let Some(at) = blocked {
            out.reason = Some(format!("{} was rejected at {}; check it in 1Password", item.title, rfc3339(at)));
            return Ok(out);
        }

        let mut held = Held::default();
        let mut unsent = Unsent::default();
        // The loop never runs past the deadline (a page whose fields keep
        // flapping could otherwise hold the tab for minutes). The item and
        // token lookups above have their own timeouts.
        let r = match tokio::time::timeout(
            self.deadline,
            self.steps(pool, tab, h, &item, &host, &mut held, &mut unsent, &mut out),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => {
                out.status = LoginStatus::NeedsHuman;
                out.reason = Some("sign-in took too long".into());
                Ok(())
            }
        };
        // Secrets are wiped as `held` drops; the result never holds one.
        drop(held);
        // Not signed in: take back anything typed that wasn't submitted.
        if r.is_err() || out.status != LoginStatus::LoggedIn {
            clear_unsent(h, &unsent).await;
        }
        r.map(|()| out)
    }

    /// Read-only: the page shows no sign-in field (once it has finished
    /// rendering) and its heading is neither an error nor a prompt. Any
    /// failure to look counts as "not shown signed in".
    async fn signed_in_without_form(&self, h: &TabHandle, start: &Frame) -> bool {
        let Ok(ctx) = isolated_world(h, &start.id).await else { return false };
        let Ok(mut f) = detect(h, ctx).await else { return false };
        if f.fillable().is_empty() && f.pending > 0 {
            match settle_fields(h, ctx, &start.loader, f).await {
                Ok(Some(g)) => f = g,
                _ => return false,
            }
        }
        looks_signed_in(&f, &start.url)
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
        unsent: &mut Unsent,
        out: &mut LoginResult,
    ) -> Result<()> {
        let lb = self.loopback_http;
        let left = format!("page left {host}");
        let mut filled_at: Vec<String> = Vec::new();
        // Every kind typed during this call: asking for any of them again
        // is a rejection (nothing is ever typed twice in one call).
        let mut typed: Vec<Kind> = Vec::new();
        // The last secret kind (password / code) submitted in this call.
        let mut secret_sent: Option<Kind> = None;
        // Document, URL and fields of the last submit.
        let mut last: Option<LastSubmit> = None;
        let mut step = 0;
        let mut restarts = 0;
        let human = |out: &mut LoginResult, reason: String| {
            out.status = LoginStatus::NeedsHuman;
            out.reason = Some(reason);
        };
        let reject = |out: &mut LoginResult, reason: String, secret_sent: Option<Kind>| {
            if secret_sent.is_some() {
                self.cooldowns.lock().unwrap_or_else(|p| p.into_inner()).reject(&item.id, &item.title);
            }
            out.status = LoginStatus::NeedsHuman;
            out.reason = Some(reason);
        };
        'step: while step < MAX_STEPS {
            // 1. Commit a snapshot so refs/loader are current, then check
            //    the host and find the fields of one document.
            pool.snapshot_raw(tab).await?;
            let fr = main_frame(h).await?;
            // Off the item's host nothing is ever typed. After a submit the
            // page is still looked at (read-only): sign-ins often end on
            // another host (accounts.google.com -> myaccount.google.com).
            let on_host = onepassword::page_matches(&fr.url, &item.urls, lb);
            if !on_host && step == 0 {
                human(out, left.clone());
                return Ok(());
            }
            let ctx = isolated_world(h, &fr.id).await?;
            let mut f = detect(h, ctx).await?;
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
            // Nothing to fill after a submit (or fields not ready yet): give
            // the page time to finish rendering before deciding.
            if f.fillable().is_empty() && (step > 0 || f.pending > 0) {
                match settle_fields(h, ctx, &fr.loader, f).await? {
                    Some(g) => f = g,
                    None => {
                        crate::settle::wait(&h.cdp, &h.session, SETTLE_MAX).await?;
                        continue;
                    }
                }
            }
            let fields = f.fillable();
            // The page moved on from the last submit: what was typed then
            // was taken by the page.
            if last.as_ref().is_some_and(|(lo, u, lf)| *lo != fr.loader || *u != fr.url || *lf != fields) {
                *unsent = Unsent::default();
            }
            if !on_host {
                // Signed in only on a positive signal: no sign-in field and
                // a heading that reads neither as an error nor as a prompt.
                let done = looks_signed_in(&f, &fr.url);
                if done {
                    out.status = LoginStatus::LoggedIn;
                    out.reason = None;
                } else {
                    human(out, left.clone());
                }
                return Ok(());
            }
            let rejected_word = |asked: Kind| match (asked, secret_sent) {
                (Kind::Username, Some(s)) => s.word(),
                (k, _) => k.word(),
            };

            // Same document, same URL, same fields as the last submit: the
            // page may still be working. A rejection needs evidence (a
            // filled field cleared, an error heading, or a real change);
            // otherwise wait, then give up without a cooldown.
            if let Some((l_loader, l_url, l_fields)) = &last
                && *l_loader == fr.loader
                && *l_url == fr.url
                && *l_fields == fields
            {
                let started = Instant::now();
                let mut g = f;
                loop {
                    if g.empties > 0 || is_rejection_heading(&g.heading) {
                        let asked = g.fillable().last().map(|(k, _)| *k).unwrap_or(Kind::Password);
                        reject(out, format!("sign-in rejected the {}", rejected_word(asked)), secret_sent);
                        return Ok(());
                    }
                    if is_error_heading(&g.heading) {
                        // "Verify it's you", "couldn't sign you in": not a
                        // rejection of the secret; no cooldown.
                        human(out, reason_from(&g.heading, held, "the sign-in page needs attention"));
                        return Ok(());
                    }
                    if started.elapsed() >= RESPOND_MAX {
                        human(out, NO_RESPONSE.into());
                        return Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let now = main_frame(h).await?;
                    if now.loader != fr.loader || now.url != fr.url {
                        crate::settle::wait(&h.cdp, &h.session, SETTLE_MAX).await?;
                        continue 'step;
                    }
                    g = match detect(h, ctx).await {
                        Ok(g) => g,
                        Err(_) => continue 'step,
                    };
                    if g.fillable() != *l_fields {
                        continue 'step;
                    }
                }
            }

            // 3. Nothing to fill.
            if fields.is_empty() {
                if step == 0 {
                    // No form, but an error or a prompt (account chooser,
                    // passkey, "verify it's you"): not signed in.
                    if !looks_signed_in(&f, &fr.url) {
                        human(out, reason_from(&f.heading, held, "the sign-in page needs attention"));
                    } else {
                        out.status = LoginStatus::LoggedIn;
                        out.reason = Some("no sign-in form on this page".into());
                    }
                    return Ok(());
                }
                if !filled_at.contains(&host_path(&fr.url)) && looks_signed_in(&f, &fr.url) {
                    out.status = LoginStatus::LoggedIn;
                    out.reason = None;
                    return Ok(());
                }
                let reason = reason_from(&f.heading, held, "the page after signing in needs attention");
                if is_rejection_heading(&f.heading) {
                    // "Wrong password", "too many attempts" right after a
                    // password or code: rejected.
                    reject(out, reason, secret_sent);
                } else {
                    human(out, reason);
                }
                return Ok(());
            }
            if f.passwords > 1 {
                human(out, "the page asks for more than one password".into());
                return Ok(());
            }
            // Asked again for anything already typed in this call: rejected.
            if let Some((k, _)) = fields.iter().find(|(k, _)| typed.contains(k)) {
                reject(out, format!("sign-in rejected the {}", rejected_word(*k)), secret_sent);
                return Ok(());
            }

            // The item must have everything the page asks for, before
            // anything is typed.
            let wants = |k: Kind| fields.iter().any(|(fk, _)| *fk == k);
            if (wants(Kind::Username) || wants(Kind::Password)) && held.creds.is_none() {
                match self.op.credentials(&item.id).await {
                    Ok(c) => held.creds = Some(c),
                    Err(e) => return op_failed(e, !typed.is_empty(), held, out),
                }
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
                held.otp = match self.op.otp(&item.id).await {
                    Ok(o) => o,
                    Err(e) => return op_failed(e, !typed.is_empty(), held, out),
                };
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
                typed.push(*k);
                if unsent.loader != fr.loader {
                    *unsent = Unsent { loader: fr.loader.clone(), nodes: Vec::new() };
                }
                unsent.nodes.push(*node);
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
            if let Some((k, _)) = fields.iter().rev().find(|(k, _)| *k != Kind::Username) {
                secret_sent = Some(*k);
            }

            // 4b. Submit, 6. wait for the page.
            let last_node = fields.last().map(|(_, n)| *n).unwrap_or_default();
            match self.submit(pool, tab, h, item, &fr, ctx, &f, last_node).await? {
                Submitted::Ok => {}
                Submitted::NoSubmit => {
                    human(out, "couldn't find how to submit the sign-in form".into());
                    return Ok(());
                }
                Submitted::FocusLost => {
                    human(out, CHANGED.into());
                    return Ok(());
                }
            }
            last = Some((fr.loader.clone(), fr.url.clone(), fields));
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
        last_node: i64,
    ) -> Result<Submitted> {
        let watching = eval_in(h, ctx, WATCH_JS, true).await.is_ok();
        // Enter goes to whatever has focus: it must still be the last
        // filled field, in the top frame of the same document.
        let now = main_frame(h).await?;
        if now.loader == fr.loader && !still_focused(h, ctx, last_node).await {
            return Ok(Submitted::FocusLost);
        }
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
            let Some((subs, muts, idle)) = watch_read(h, ctx).await else { break };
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
    fn rejection_headings() {
        assert!(is_rejection_heading("Wrong password. Try again"));
        assert!(is_rejection_heading("Too many attempts"));
        assert!(is_rejection_heading("Incorrect code"));
        assert!(!is_rejection_heading("Verify it\u{2019}s you"));
        assert!(!is_rejection_heading("Couldn't sign you in"));
        assert!(!is_rejection_heading("Unusual activity"));
    }

    #[test]
    fn pending_headings() {
        assert!(is_pending_heading("2-Step Verification"));
        assert!(is_pending_heading("Check your phone"));
        assert!(is_pending_heading("Use your passkey"));
        assert!(is_pending_heading("Choose an account"));
        assert!(!is_pending_heading("Welcome"));
        assert!(!is_pending_heading("Signed in as dev"));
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
    fn signin_paths() {
        for u in ["https://accounts.google.com/v3/signin/challenge/pk?x=1", "https://x.com/login",
                  "https://idmsa.apple.com/appleauth/auth/signin", "https://a.com/u/2fa", "https://a.com/verify-email",
                  "https://a.com/Sign-In", "https://a.com/passkey"] {
            assert!(signin_path(u), "{u}");
        }
        for u in ["https://play.google.com/console/developers", "https://myaccount.google.com/",
                  "https://a.com/home", "https://a.com/dashboard?next=/login"] {
            assert!(!signin_path(u), "{u}");
        }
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
