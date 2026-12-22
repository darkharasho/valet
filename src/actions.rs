//! `act`: click, type, select, scroll and upload on a ref from the latest
//! snapshot, then settle and report what changed.

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::cdp::Cdp;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DialogInfo {
    pub kind: String,
    pub message: String,
    pub accepted: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActResult {
    pub diff: String,
    pub url: String,
    pub dialog: Option<DialogInfo>,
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

async fn perform(pool: &BrowserPool, tab: &str, h: &TabHandle, node: i64, action: Action, value: Option<&str>) -> Result<()> {
    let s = Some(h.session.as_str());
    match action {
        Action::Click => {
            let (x, y) = click_point(h, node).await?;
            pool.verify_document(tab, h).await?;
            mouse(h, "mouseMoved", x, y, json!({})).await?;
            let b = json!({ "button": "left", "clickCount": 1 });
            mouse(h, "mousePressed", x, y, b.clone()).await?;
            mouse(h, "mouseReleased", x, y, b).await?;
        }
        Action::Type => {
            let v = value.ok_or_else(|| anyhow!("bad_request: type needs value"))?;
            pool.verify_document(tab, h).await?;
            h.cdp.call(s, "DOM.focus", json!({ "backendNodeId": node })).await.map_err(node_err)?;
            let obj = resolve(h, node).await?;
            call_on(
                h,
                &obj,
                "function() { if (this.isContentEditable) document.getSelection().selectAllChildren(this); else this.select?.(); }",
                vec![],
            ).await?;
            h.cdp.call(s, "Input.insertText", json!({ "text": v })).await?;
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

/// Answer JavaScript dialogs for one session until aborted.
fn spawn_dialog_handler(cdp: Arc<Cdp>, session: String, out: Arc<Mutex<Option<DialogInfo>>>) -> tokio::task::JoinHandle<()> {
    let mut rx = cdp.events();
    tokio::spawn(async move {
        loop {
            let ev = match rx.recv().await {
                Ok(ev) => ev,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            };
            if ev.method != "Page.javascriptDialogOpening" || ev.session.as_deref() != Some(session.as_str()) {
                continue;
            }
            let kind = ev.params["type"].as_str().unwrap_or_default().to_owned();
            let accepted = kind == "alert" || kind == "beforeunload";
            *out.lock().unwrap() = Some(DialogInfo {
                kind,
                message: ev.params["message"].as_str().unwrap_or_default().to_owned(),
                accepted,
            });
            let _ = cdp
                .call(Some(&session), "Page.handleJavaScriptDialog", json!({ "accept": accepted }))
                .await;
        }
    })
}

pub async fn act(pool: &BrowserPool, tab: &str, r: &str, action: Action, value: Option<&str>) -> Result<ActResult> {
    let h = pool.tab_handle(tab).await?;
    let node = pool.lookup_ref(tab, r)?;
    pool.verify_document(tab, &h).await?;
    if action == Action::Type && value.is_none() {
        bail!("bad_request: type needs value");
    }
    let res: Result<ActResult> = async {
        let before: HashSet<String> = pool.tabs().await?.into_iter().map(|t| t.tab).collect();
        let old_text = pool.last_snapshot_text(tab);
        let dialog = Arc::new(Mutex::new(None));
        // Subscribed before acting; a dialog blocks the click that opened it.
        let handler = spawn_dialog_handler(h.cdp.clone(), h.session.clone(), dialog.clone());
        let out = async {
            perform(pool, tab, &h, node, action, value).await?;
            crate::settle::wait(&h.cdp, &h.session, SETTLE_MAX).await?;
            let snap = pool.snapshot(tab).await?;
            let v = h
                .cdp
                .call(Some(&h.session), "Runtime.evaluate", json!({ "expression": "location.href", "returnByValue": true }))
                .await?;
            Ok::<_, anyhow::Error>((snap, v["result"]["value"].as_str().unwrap_or_default().to_owned()))
        }
        .await;
        handler.abort();
        let (snap, url) = out?;
        let mut opened: Vec<String> =
            pool.tabs().await?.into_iter().map(|t| t.tab).filter(|t| !before.contains(t)).collect();
        opened.sort_by_key(|t| t.trim_start_matches('t').parse::<u64>().unwrap_or(u64::MAX));
        let dialog = dialog.lock().unwrap().take();
        Ok(ActResult { diff: snapshot::diff(&old_text, &snap.text), url, dialog, opened_tabs: opened })
    }
    .await;
    match res {
        Ok(v) => Ok(v),
        Err(e) => Err(pool.fail(&h.profile, &h.cdp, e).await),
    }
}
