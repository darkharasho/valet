//! `act`: click, type, select, scroll and upload on a ref from the latest
//! snapshot, then settle and report what changed.

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use crate::notify::{Ask, Notifier};
use crate::pool::{BrowserPool, TabHandle};
use crate::snapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Click,
    Type,
    Select,
    Scroll,
    Upload,
}

pub use crate::pool::DialogInfo;

#[derive(Debug, Clone, Serialize)]
pub struct ActResult {
    pub diff: String,
    pub url: String,
    /// The most recent dialog answered (see `dialogs` for all of them).
    pub dialog: Option<DialogInfo>,
    /// Every dialog answered on the tab since it was last reported.
    pub dialogs: Vec<DialogInfo>,
    pub opened_tabs: Vec<String>,
}

const SETTLE_MAX: Duration = Duration::from_secs(10);

/// A node that no longer exists in the page means the ref is stale.
fn node_err(e: anyhow::Error) -> anyhow::Error {
    let m = e.to_string();
    if m.contains("Could not find node") || m.contains("No node with given id") || m.contains("Node is detached") {
        anyhow!("stale_ref: the element is no longer on the page; take a new snapshot")
    } else {
        e
    }
}

async fn centre(h: &TabHandle, node: i64) -> Result<(f64, f64)> {
    let s = Some(h.session.as_str());
    h.cdp.call(s, "DOM.scrollIntoViewIfNeeded", json!({ "backendNodeId": node })).await.map_err(node_err)?;
    let bm = h.cdp.call(s, "DOM.getBoxModel", json!({ "backendNodeId": node })).await.map_err(node_err)?;
    let q: Vec<f64> = bm["model"]["content"].as_array().into_iter().flatten().filter_map(Value::as_f64).collect();
    if q.len() < 8 {
        bail!("bad_request: the element has no visible box");
    }
    Ok(((q[0] + q[2] + q[4] + q[6]) / 4.0, (q[1] + q[3] + q[5] + q[7]) / 4.0))
}

/// A point that really hits the element: the centre of the first content
/// quad (wrapped inline links have several) whose topmost element is the
/// target or inside it. Fails if something else covers it.
async fn click_point(h: &TabHandle, node: i64) -> Result<(f64, f64)> {
    let s = Some(h.session.as_str());
    h.cdp.call(s, "DOM.scrollIntoViewIfNeeded", json!({ "backendNodeId": node })).await.map_err(node_err)?;
    let q = h.cdp.call(s, "DOM.getContentQuads", json!({ "backendNodeId": node })).await.map_err(node_err)?;
    let mut points: Vec<(f64, f64)> = Vec::new();
    for quad in q["quads"].as_array().into_iter().flatten() {
        let v: Vec<f64> = quad.as_array().into_iter().flatten().filter_map(Value::as_f64).collect();
        if v.len() < 8 {
            continue;
        }
        let w = (v[2] - v[0]).abs().max((v[4] - v[6]).abs());
        let ht = (v[5] - v[1]).abs().max((v[7] - v[3]).abs());
        if w > 0.0 && ht > 0.0 {
            points.push(((v[0] + v[2] + v[4] + v[6]) / 4.0, (v[1] + v[3] + v[5] + v[7]) / 4.0));
        }
    }
    if points.is_empty() {
        points.push(centre(h, node).await?);
    }
    let obj = resolve(h, node).await?;
    let mut covered = String::new();
    for (x, y) in points {
        let r = call_on(
            h,
            &obj,
            "function(x, y) { const root = this.getRootNode(); \
             let h = (root.elementFromPoint ? root : document).elementFromPoint(x, y); \
             if (!h) h = document.elementFromPoint(x, y); \
             if (!h) return 'nothing (outside the viewport)'; \
             if (this.contains(h) || h.closest('label')?.control === this) return ''; \
             let d = h.tagName.toLowerCase(); if (h.id) d += '#' + h.id; \
             const c = typeof h.className === 'string' ? h.className.trim().split(/\\s+/)[0] : ''; \
             if (c) d += '.' + c; return d; }",
            vec![json!(x), json!(y)],
        )
        .await?;
        let d = r.as_str().unwrap_or_default();
        if d.is_empty() {
            return Ok((x, y));
        }
        if covered.is_empty() {
            covered = d.to_owned();
        }
    }
    bail!("bad_request: element is covered by {covered}")
}

async fn mouse(h: &TabHandle, kind: &str, x: f64, y: f64, extra: Value) -> Result<()> {
    let mut p = json!({ "type": kind, "x": x, "y": y });
    if let (Some(p), Some(e)) = (p.as_object_mut(), extra.as_object()) {
        p.extend(e.clone());
    }
    h.cdp.call(Some(&h.session), "Input.dispatchMouseEvent", p).await?;
    Ok(())
}

async fn resolve(h: &TabHandle, node: i64) -> Result<String> {
    let r = h.cdp.call(Some(&h.session), "DOM.resolveNode", json!({ "backendNodeId": node })).await.map_err(node_err)?;
    Ok(r["object"]["objectId"].as_str().ok_or_else(|| anyhow!("stale_ref: the element is gone"))?.to_owned())
}

async fn call_on(h: &TabHandle, object: &str, func: &str, args: Vec<Value>) -> Result<Value> {
    let args: Vec<Value> = args.into_iter().map(|v| json!({ "value": v })).collect();
    let r = h
        .cdp
        .call(
            Some(&h.session),
            "Runtime.callFunctionOn",
            json!({ "objectId": object, "functionDeclaration": func, "arguments": args, "returnByValue": true }),
        )
        .await?;
    if r.get("exceptionDetails").is_some() {
        bail!("the page rejected the action: {}", r["exceptionDetails"]["exception"]["description"].as_str().unwrap_or("script error"));
    }
    Ok(r["result"]["value"].clone())
}

/// Hit-tested left click on a node. Checks the document is still the one
/// the refs came from. Does not take the tab lock (see `BrowserPool::lock_tab`).
#[doc(hidden)]
pub async fn click_node(pool: &BrowserPool, tab: &str, h: &TabHandle, node: i64) -> Result<()> {
    click_node_gated(pool, tab, h, node, None).await
}

/// Replace a field's text: focus it, select what is there, check where the
/// focus landed, then insert the text. Does not take the tab lock.
///
/// `strict` (login): the element itself must be the active element in the
/// top frame. Not strict (`act type`): focus must be in the top frame on the
/// element or inside it (an ARIA combobox wrapper hands focus to its input).
/// `secret`: the node is marked filled (masked in snapshots) BEFORE the
/// text goes in, so no snapshot can show it even if typing then fails.
#[doc(hidden)]
pub async fn type_text(
    pool: &BrowserPool,
    tab: &str,
    h: &TabHandle,
    node: i64,
    text: &str,
    strict: bool,
    secret: bool,
) -> Result<()> {
    pool.verify_document(tab, h).await?;
    if secret {
        pool.mark_filled(tab, node);
    }
    type_focused(h, node, text, strict).await
}

async fn type_focused(h: &TabHandle, node: i64, text: &str, strict: bool) -> Result<()> {
    let s = Some(h.session.as_str());
    h.cdp.call(s, "DOM.focus", json!({ "backendNodeId": node })).await.map_err(node_err)?;
    let obj = resolve(h, node).await?;
    // A wrapper may hand focus to an inner field a moment later (the focus
    // event is not always delivered inside the DOM.focus call): if focus is
    // on a non-editable wrapper, wait a tick and look again.
    let check = "function(strict, last) { const w = this.ownerDocument.defaultView; \
         if (!w || w !== w.top) return 'no'; \
         let t = this, ok = false; \
         if (strict) ok = this.getRootNode().activeElement === this; \
         else { \
           let a = document.activeElement; \
           while (a && a.shadowRoot && a.shadowRoot.activeElement) a = a.shadowRoot.activeElement; \
           if (a === this) ok = true; \
           else if (a && a.tagName !== 'IFRAME' && a.tagName !== 'FRAME') { \
             for (let n = a; n; n = n.parentNode || n.host) if (n === this) { ok = true; t = a; break; } \
           } \
         } \
         if (!ok) return 'no'; \
         if (t === this && !strict && !last && !this.isContentEditable && typeof this.select !== 'function') return 'wait'; \
         if (t.isContentEditable) document.getSelection().selectAllChildren(t); else t.select?.(); \
         return 'ok'; }";
    let mut r = call_on(h, &obj, check, vec![json!(strict), json!(false)]).await?;
    if r == json!("wait") {
        tokio::time::sleep(Duration::from_millis(50)).await;
        r = call_on(h, &obj, check, vec![json!(strict), json!(true)]).await?;
    }
    if r != json!("ok") {
        bail!("bad_request: the element did not take focus in the top frame");
    }
    h.cdp.call(s, "Input.insertText", json!({ "text": text })).await?;
    Ok(())
}

/// Press Enter in whatever has focus. Does not take the tab lock.
#[doc(hidden)]
pub async fn press_enter(pool: &BrowserPool, tab: &str, h: &TabHandle) -> Result<()> {
    pool.verify_document(tab, h).await?;
    let key = json!({ "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "nativeVirtualKeyCode": 13 });
    let mut down = key.clone();
    down["type"] = json!("keyDown");
    down["text"] = json!("\r");
    let mut up = key;
    up["type"] = json!("keyUp");
    h.cdp.call(Some(&h.session), "Input.dispatchKeyEvent", down).await?;
    h.cdp.call(Some(&h.session), "Input.dispatchKeyEvent", up).await?;
    Ok(())
}

async fn perform(
    pool: &BrowserPool,
    tab: &str,
    h: &TabHandle,
    node: i64,
    action: Action,
    value: Option<&str>,
    confirm: Option<&Confirm>,
) -> Result<()> {
    let s = Some(h.session.as_str());
    match action {
        Action::Click => click_node_gated(pool, tab, h, node, confirm).await?,
        Action::Type => {
            let v = value.ok_or_else(|| anyhow!("bad_request: type needs value"))?;
            type_text(pool, tab, h, node, v, false, false).await?;
        }
        Action::Select => {
            let v = value.ok_or_else(|| anyhow!("bad_request: select needs value"))?;
            let obj = resolve(h, node).await?;
            pool.verify_document(tab, h).await?;
            let found = call_on(
                h,
                &obj,
                "function(v) { const o = Array.from(this.options || []).find(o => o.value === v || o.label === v || o.text === v); \
                 if (!o) return false; this.value = o.value; \
                 this.dispatchEvent(new Event('input', { bubbles: true })); \
                 this.dispatchEvent(new Event('change', { bubbles: true })); return true; }",
                vec![json!(v)],
            )
            .await?;
            if found != json!(true) {
                bail!("bad_request: no option \"{v}\"");
            }
        }
        Action::Scroll => {
            let (x, y) = centre(h, node).await?;
            let dy = match value {
                Some("down") => 600,
                Some("up") => -600,
                Some(o) => bail!("bad_request: scroll value must be up or down, got \"{o}\""),
                None => return Ok(()),
            };
            pool.verify_document(tab, h).await?;
            mouse(h, "mouseWheel", x, y, json!({ "deltaX": 0, "deltaY": dy })).await?;
        }
        Action::Upload => {
            let v = value.ok_or_else(|| anyhow!("bad_request: upload needs value (a file path)"))?;
            // A relative path would resolve against the daemon's cwd, not
            // the caller's (the CLI makes paths absolute before sending).
            if !std::path::Path::new(v).is_absolute() {
                bail!("bad_request: upload path must be absolute");
            }
            if !std::path::Path::new(v).is_file() {
                bail!("bad_request: no such file: {v}");
            }
            pool.verify_document(tab, h).await?;
            h.cdp.call(s, "DOM.setFileInputFiles", json!({ "files": [v], "backendNodeId": node })).await.map_err(node_err)?;
        }
    }
    Ok(())
}

/// How long the owner has to answer an approval.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
const NAME_MAX: usize = 80;

/// Asks the owner before a click on a risky-looking element.
#[derive(Debug, Clone)]
pub struct Confirm {
    notifier: Arc<Notifier>,
    /// Normalised, padded with a space each side.
    words: Vec<String>,
    timeout: Duration,
}

fn normalize(s: &str) -> String {
    let mapped: String = s.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect::<String>().to_lowercase();
    mapped.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Confirm {
    pub fn new(notifier: Arc<Notifier>, words: &[String]) -> Self {
        let words = words.iter().map(|w| normalize(w)).filter(|w| !w.is_empty()).map(|w| format!(" {w} ")).collect();
        Self { notifier, words, timeout: APPROVAL_TIMEOUT }
    }

    /// Tests: answer window shorter than the default.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    /// Whole-word, case-insensitive match on the name with punctuation stripped.
    pub fn is_risky(&self, name: &str) -> bool {
        let n = format!(" {} ", normalize(name));
        self.words.iter().any(|w| n.contains(w.as_str()))
    }
}

fn tidy(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(NAME_MAX).collect()
}

/// Host of the main frame's URL from the frame tree (never page JS); the
/// scheme when there is no host (`file`, `about`).
async fn page_host(h: &TabHandle) -> String {
    let t = h.cdp.call(Some(&h.session), "Page.getFrameTree", json!({})).await.unwrap_or(Value::Null);
    let u = t["frameTree"]["frame"]["url"].as_str().unwrap_or_default();
    match url::Url::parse(u) {
        Ok(u) => match u.host_str() {
            Some(h) if !h.is_empty() => h.to_owned(),
            _ => format!("{} page", u.scheme()),
        },
        Err(_) => "this page".to_owned(),
    }
}

async fn require_approval(c: &Confirm, name: &str, h: &TabHandle) -> Result<()> {
    let name = tidy(name);
    let host = page_host(h).await;
    let body = format!("{name} on {host}");
    let ans = c.notifier.ask("Approve this action?", &body, &[("approve", "Approve"), ("deny", "Deny")], c.timeout).await;
    match ans {
        Ask::Chose(a) if a == "approve" => Ok(()),
        Ask::Unavailable => bail!("declined: the owner didn't approve \"{name}\" (no way to ask: notifications unavailable)"),
        _ => bail!("declined: the owner didn't approve \"{name}\""),
    }
}

fn unreadable() -> anyhow::Error {
    anyhow!("declined: the owner didn't approve this click (couldn't read what the click would hit)")
}

/// The DOM node under a point, by backend id (CDP, never page JS).
async fn hit_at(h: &TabHandle, x: f64, y: f64) -> Result<i64> {
    let r = h
        .cdp
        .call(
            Some(&h.session),
            "DOM.getNodeForLocation",
            json!({ "x": x.round() as i64, "y": y.round() as i64, "includeUserAgentShadowDOM": true }),
        )
        .await?;
    r["backendNodeId"].as_i64().ok_or_else(|| anyhow!("no node at the click point"))
}

/// Nodes from `from` down to the one with backend id `want` (inclusive).
fn path_to<'a>(from: &'a Value, want: i64, out: &mut Vec<&'a Value>) -> bool {
    out.push(from);
    if from["backendNodeId"].as_i64() == Some(want) {
        return true;
    }
    for key in ["children", "shadowRoots", "pseudoElements"] {
        for c in from[key].as_array().into_iter().flatten() {
            if path_to(c, want, out) {
                return true;
            }
        }
    }
    if from["contentDocument"].is_object() && path_to(&from["contentDocument"], want, out) {
        return true;
    }
    out.pop();
    false
}

fn text_of(n: &Value, deep: bool, out: &mut String) {
    if n["nodeType"].as_i64() == Some(3) {
        out.push_str(n["nodeValue"].as_str().unwrap_or_default());
        out.push(' ');
        return;
    }
    for c in n["children"].as_array().into_iter().flatten() {
        if deep || c["nodeType"].as_i64() == Some(3) {
            text_of(c, deep, out);
        }
    }
    if deep {
        for c in n["shadowRoots"].as_array().into_iter().flatten() {
            text_of(c, deep, out);
        }
    }
}

/// Current names of one element: accessible name, visible text (the whole
/// subtree for the node under the click, its own text for ancestors), and
/// the attributes that label it.
async fn names_of(h: &TabHandle, n: &Value, deep: bool, out: &mut Vec<String>) -> Result<()> {
    if n["nodeType"].as_i64() != Some(1) {
        return Ok(());
    }
    let id = n["backendNodeId"].as_i64().ok_or_else(|| anyhow!("no id"))?;
    let ax = h
        .cdp
        .call(Some(&h.session), "Accessibility.getPartialAXTree", json!({ "backendNodeId": id, "fetchRelatives": false }))
        .await?;
    for a in ax["nodes"].as_array().into_iter().flatten() {
        if let Some(v) = a["name"]["value"].as_str() {
            out.push(v.to_owned());
        }
    }
    let attrs: Vec<&str> = n["attributes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let tag = n["localName"].as_str().unwrap_or_default();
    let btn_input = tag == "input"
        && attrs.chunks(2).any(|p| p[0] == "type" && p.len() == 2 && matches!(p[1].to_lowercase().as_str(), "button" | "submit" | "reset" | "image"));
    for p in attrs.chunks(2).filter(|p| p.len() == 2) {
        if matches!(p[0], "aria-label" | "title" | "alt") || (p[0] == "value" && btn_input) {
            out.push(p[1].to_owned());
        }
    }
    let mut t = String::new();
    text_of(n, deep, &mut t);
    out.push(t);
    Ok(())
}

/// What a click at (x, y) would hit.
#[derive(Debug, PartialEq, Eq)]
struct Under {
    hit: i64,
    names: Vec<String>,
    /// Set when the click lands in an embedded page we can't read.
    opaque: Option<String>,
}

fn is_frame(n: &Value) -> bool {
    matches!(n["localName"].as_str(), Some("iframe" | "frame" | "embed" | "object"))
}

fn attr<'a>(n: &'a Value, name: &str) -> Option<&'a str> {
    let a: Vec<&str> = n["attributes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    a.chunks(2).find(|p| p.len() == 2 && p[0] == name).map(|p| p[1])
}

fn frame_label(n: &Value) -> String {
    let src = attr(n, "src").or_else(|| attr(n, "data")).unwrap_or_default();
    let host = url::Url::parse(src).ok().and_then(|u| u.host_str().map(str::to_owned));
    format!("an embedded page from {}", host.unwrap_or_else(|| "another site".to_owned()))
}

/// What a click at (x, y) would hit and every name along the way from the
/// target down to it. Fails if any of it can't be read.
async fn names_under(h: &TabHandle, target: i64, x: f64, y: f64) -> Result<Under> {
    let hit = hit_at(h, x, y).await?;
    let d = h
        .cdp
        .call(Some(&h.session), "DOM.describeNode", json!({ "backendNodeId": target, "depth": -1, "pierce": true }))
        .await?;
    let root = &d["node"];
    let mut path = Vec::new();
    let mut names = Vec::new();
    let mut opaque = None;
    if path_to(root, hit, &mut path) {
        // A pseudo-element (::before icon) is part of its parent element.
        while path.len() > 1 && path.last().is_some_and(|n| n["pseudoType"].is_string()) {
            path.pop();
        }
        let last = path.len() - 1;
        for (i, n) in path.iter().enumerate() {
            names_of(h, n, i == last, &mut names).await?;
        }
        let end = path[last];
        if is_frame(end) && !end["contentDocument"].is_object() {
            opaque = Some(frame_label(end));
        }
    } else {
        // Not under the target (a label for it, or something that now covers
        // it): what is clicked is the hit, so read it. Fail closed.
        names_of(h, root, true, &mut names).await?;
        let doc = h.cdp.call(Some(&h.session), "DOM.getDocument", json!({ "depth": -1, "pierce": true })).await?;
        let mut hp = Vec::new();
        if !path_to(&doc["root"], hit, &mut hp) {
            bail!("the node under the click isn't in the document");
        }
        // A pseudo-element is part of its parent element.
        while hp.len() > 1 && hp.last().is_some_and(|n| n["pseudoType"].is_string()) {
            hp.pop();
        }
        let last = hp.len() - 1;
        for (i, n) in hp.iter().enumerate().skip(last.saturating_sub(4)) {
            names_of(h, n, i == last, &mut names).await?;
        }
        let end = hp[last];
        if is_frame(end) && !end["contentDocument"].is_object() {
            opaque = Some(frame_label(end));
        }
    }
    names.retain(|n| !n.trim().is_empty());
    Ok(Under { hit, names, opaque })
}

/// `click_node`, asking the owner first when anything the click would land
/// on (the target or what is inside it at the click point) is named like a
/// risky action. Names are read at click time.
#[doc(hidden)]
pub async fn click_node_gated(pool: &BrowserPool, tab: &str, h: &TabHandle, node: i64, confirm: Option<&Confirm>) -> Result<()> {
    let (mut x, mut y) = click_point(h, node).await?;
    // Hover first: handlers may swap what is under the pointer, so names
    // are read only after the pointer is there.
    mouse(h, "mouseMoved", x, y, json!({})).await?;
    if let Some(c) = confirm {
        let u = names_under(h, node, x, y).await.map_err(|_| unreadable())?;
        let risky = u.opaque.clone().or_else(|| u.names.iter().find(|n| c.is_risky(n)).cloned());
        if let Some(n) = risky {
            require_approval(c, &n, h).await?;
            // The owner approved what was there; it must still be there.
            pool.verify_document(tab, h).await?;
            (x, y) = click_point(h, node).await?;
            mouse(h, "mouseMoved", x, y, json!({})).await?;
            let u2 = names_under(h, node, x, y).await.map_err(|_| unreadable())?;
            if u2 != u {
                bail!("stale_ref: the page changed while waiting for approval; take a new snapshot");
            }
        }
    }
    pool.verify_document(tab, h).await?;
    let b = json!({ "button": "left", "clickCount": 1 });
    mouse(h, "mousePressed", x, y, b.clone()).await?;
    mouse(h, "mouseReleased", x, y, b).await?;
    Ok(())
}

pub async fn act(
    pool: &BrowserPool,
    tab: &str,
    r: &str,
    action: Action,
    value: Option<&str>,
    confirm: Option<&Confirm>,
) -> Result<ActResult> {
    let _lock = pool.lock_tab(tab).await?;
    let h = pool.tab_handle(tab).await?;
    let node = pool.lookup_ref(tab, r)?;
    pool.verify_document(tab, &h).await?;
    if action == Action::Type && value.is_none() {
        bail!("bad_request: type needs value");
    }
    let res: Result<ActResult> = async {
        let before: HashSet<String> = pool.tabs().await?.into_iter().map(|t| t.tab).collect();
        let old_text = pool.last_snapshot_text(tab);
        // Dialogs are answered by the tab's watcher (a dialog blocks the
        // click that opened it); collected below.
        perform(pool, tab, &h, node, action, value, confirm).await?;
        crate::settle::wait(&h.cdp, &h.session, SETTLE_MAX).await?;
        let snap = pool.snapshot_raw(tab).await?;
        let v = h
            .cdp
            .call(Some(&h.session), "Runtime.evaluate", json!({ "expression": "location.href", "returnByValue": true }))
            .await?;
        let url = v["result"]["value"].as_str().unwrap_or_default().to_owned();
        let mut opened: Vec<String> =
            pool.tabs().await?.into_iter().map(|t| t.tab).filter(|t| !before.contains(t)).collect();
        opened.sort_by_key(|t| t.trim_start_matches('t').parse::<u64>().unwrap_or(u64::MAX));
        let dialogs = pool.take_dialogs(tab);
        Ok(ActResult {
            diff: snapshot::diff(&old_text, &snap.text),
            url,
            dialog: dialogs.last().cloned(),
            dialogs,
            opened_tabs: opened,
        })
    }
    .await;
    match res {
        Ok(v) => Ok(v),
        Err(e) => Err(pool.fail(&h.profile, &h.cdp, e).await),
    }
}

#[cfg(test)]
mod confirm_tests {
    use super::*;

    #[test]
    fn matching() {
        let words: Vec<String> = crate::config::DEFAULT_RISKY_WORDS.iter().map(|s| s.to_string()).collect();
        let c = Confirm::new(Arc::new(Notifier::disabled()), &words);
        assert!(c.is_risky("Publish app"));
        assert!(c.is_risky("DELETE!"));
        assert!(c.is_risky("Submit-for-review now"));
        assert!(!c.is_risky("Repayment info"));
        assert!(!c.is_risky("Next"));
        assert!(!c.is_risky("Payment"));
    }
}
