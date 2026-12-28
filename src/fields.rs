//! What was typed into a page, carried across the reload a handoff causes
//! (see `BrowserPool::show`): read before the browser closes, put back once
//! the same page has loaded again. Held in memory only, never logged.
//!
//! Best effort, main document and its open shadow roots only. Never carried:
//! passwords, one-time codes, card details, hidden, read-only and file
//! fields, and any page Valet typed a secret into.

use serde_json::{Value, json};
use std::time::{Duration, Instant};

use crate::cdp::Cdp;

const WORLD: &str = "valet-fields";
/// Largest set of field values (JSON) carried.
const MAX: usize = 1 << 20;
const READ_WAIT: Duration = Duration::from_secs(2);
/// How long to wait for fields a page adds after it has loaded.
const LATE_FIELDS: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(200);

/// A page's field values and the page they belong to.
#[derive(Clone)]
pub struct Fields {
    /// URL without its fragment.
    page: String,
    /// JSON list for `RESTORE_JS`.
    items: String,
}

/// Shared by both scripts: which fields count, and how to find one again
/// (its key, then its position among fields with the same key).
const COMMON_JS: &str = r#"
  const page = location.href.split('#')[0];
  const secret = /pass(word|code|phrase)?|pwd|secret|token|api.?key|otp|2fa|mfa|one.?time|verification|(security|auth|login).?code|\bpin\b|cvc|cvv|card.?(num|no\b)|cc.?num|iban|\bssn\b/i;
  const text = e => {
    const l = e.labels && e.labels[0] ? e.labels[0].textContent : '';
    return (e.getAttribute('aria-label') || l || e.getAttribute('placeholder') || '').replace(/\d+/g, '').replace(/\s+/g, ' ').trim().slice(0, 80);
  };
  const kind = e => {
    if (e.isContentEditable) return e.parentElement && e.parentElement.isContentEditable ? null : 'rich';
    if (e.disabled || e.readOnly) return null;
    const t = e.tagName;
    if (t === 'TEXTAREA') return 'text';
    if (t === 'SELECT') return 'select';
    if (t !== 'INPUT') return null;
    if (e.type === 'checkbox' || e.type === 'radio') return 'check';
    return ['password', 'hidden', 'file', 'submit', 'button', 'image', 'reset'].includes(e.type) ? null : 'text';
  };
  const all = () => {
    const out = [], seen = new Map();
    const walk = root => {
      for (const e of root.querySelectorAll('*')) {
        if (e.shadowRoot) walk(e.shadowRoot);
        const k = kind(e);
        if (!k) continue;
        const label = text(e), ac = (e.getAttribute('autocomplete') || '').toLowerCase();
        if (/\bcc-|one-time-code|password/.test(ac) || secret.test([e.id, e.name, label].join(' '))) continue;
        const key = JSON.stringify([e.tagName, e.type || '', e.id || '', e.name || '', label, e.type === 'radio' ? e.value : '']);
        const n = seen.get(key) || 0;
        seen.set(key, n + 1);
        out.push({ e, k, key, n });
      }
    };
    walk(document);
    for (const f of out) f.of = seen.get(f.key);
    return out;
  };
  const get = (e, k) => k === 'check' ? e.checked : k === 'rich' ? e.innerText
    : k === 'select' ? JSON.stringify([...e.options].filter(o => o.selected).map(o => o.value)) : e.value;
"#;

const READ_JS: &str = r#"
  const items = all().map(({ e, k, key, n, of }) => ({ k, key, n, of, v: get(e, k) }))
    // A card number under a name that doesn't say so.
    .filter(f => !(typeof f.v === 'string' && /^\s*(\d[ -]?){13,19}\s*$/.test(f.v)));
  return items.length ? [page, JSON.stringify(items)] : null;
"#;

/// Puts back what differs and returns the fields not found yet (null: this
/// is another page). In an isolated world, so a framework that tracks
/// `value` on the element (React) still sees the change.
const RESTORE_JS: &str = r#"
  if (page !== wantPage) return null;
  const now = new Map(all().map(f => [f.key + f.n, f]));
  return JSON.stringify(items.filter(want => {
    const f = now.get(want.key + want.n);
    // Another number of such fields: can't tell which is which.
    if (!f || f.k !== want.k || f.of !== want.of) return true;
    const { e, k } = f;
    if (get(e, k) === want.v) return false;
    if (k === 'check') {
      // A radio is only ever turned on; that turns the others off.
      if (e.type !== 'radio' || want.v) e.click();
      return false;
    }
    if (k === 'rich') {
      if (e.innerText.trim() || !want.v.trim()) return false;
      const active = document.activeElement;
      e.focus();
      getSelection().selectAllChildren(e);
      document.execCommand('insertText', false, want.v);
      if (active && active !== e && active.focus) active.focus(); else e.blur();
      return false;
    }
    if (k === 'select') {
      const vals = JSON.parse(want.v), have = [...e.options].map(o => o.value);
      if (!vals.every(v => have.includes(v))) return true;
      for (const o of e.options) o.selected = vals.includes(o.value);
    } else e.value = want.v;
    e.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    e.dispatchEvent(new Event('change', { bubbles: true }));
    return false;
  }));
"#;

/// Run a script's body in Valet's own world of the main frame.
async fn eval(cdp: &Cdp, session: &str, js: &str) -> Option<Value> {
    let s = Some(session);
    let tree = cdp.call(s, "Page.getFrameTree", json!({})).await.ok()?;
    let frame = tree["frameTree"]["frame"]["id"].as_str()?.to_owned();
    let w = cdp.call(s, "Page.createIsolatedWorld", json!({ "frameId": frame, "worldName": WORLD })).await.ok()?;
    let ctx = w["executionContextId"].as_i64()?;
    let v = cdp
        .call(
            s,
            "Runtime.evaluate",
            json!({ "expression": format!("(() => {{ {COMMON_JS} {js} }})()"), "contextId": ctx, "returnByValue": true }),
        )
        .await
        .ok()?;
    Some(v["result"]["value"].clone())
}

/// The page's field values, if it has any worth carrying.
pub async fn read(cdp: &Cdp, session: &str) -> Option<Fields> {
    let v = tokio::time::timeout(READ_WAIT, eval(cdp, session, READ_JS)).await.ok()??;
    let (page, items) = (v[0].as_str()?, v[1].as_str()?);
    (items.len() <= MAX && page.starts_with("http")).then(|| Fields { page: page.to_owned(), items: items.to_owned() })
}

/// Put the values back into the loaded page, waiting a little for fields it
/// adds late. Does nothing on any other page (a redirect to a sign-in).
pub async fn restore(cdp: &Cdp, session: &str, fields: &Fields) {
    let Ok(page) = serde_json::to_string(&fields.page) else { return };
    let end = Instant::now() + LATE_FIELDS;
    let mut items = fields.items.clone();
    loop {
        let js = format!("const wantPage = {page}, items = {items}; {RESTORE_JS}");
        let left = end.saturating_duration_since(Instant::now()).max(POLL);
        match tokio::time::timeout(left, eval(cdp, session, &js)).await {
            Ok(Some(Value::String(rest))) if rest != "[]" => items = rest,
            _ => return,
        }
        if Instant::now() >= end {
            return;
        }
        tokio::time::sleep(POLL).await;
    }
}
