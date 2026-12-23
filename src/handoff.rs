//! `wait_human`: hand a tab to the owner and wait until they are done.

use crate::notify::{Ask, Notifier};
use crate::pool::BrowserPool;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

const POLL: Duration = Duration::from_millis(500);

/// Isolated world for the Done bar: page script can't reach it, and every
/// document of a tab gets the same world (so a click is seen on any page).
const BAR_WORLD: &str = "valet-done-bar";

/// The handoff overlay: a glowing frame around the window (clicks pass
/// through it) and a compact "Valet" pill with an "I'm done" button (the
/// agent's reason shows on hover; a swap button moves it to the other
/// corner when it covers something), so
/// it can't be mistaken for the site's own UI. Runs in `BAR_WORLD`, so page
/// script can't call into it; only a trusted (real) click counts; it comes
/// back if the page removes it. `__REASON__` is replaced with a JSON string.
const BAR_JS: &str = r#"(() => {
  if (globalThis.__valetBar) return;
  globalThis.__valetBar = true;
  const reason = __REASON__;
  let host = null;
  const css = `
    :host { all: initial; }
    .frame { position: fixed; inset: 0; pointer-events: none; z-index: 2147483646;
      border: 4px solid #f5a524; box-shadow: inset 0 0 24px rgba(245,165,36,.55);
      animation: glow 2s ease-in-out infinite; }
    .card { position: fixed; right: 16px; bottom: 16px; z-index: 2147483647; box-sizing: border-box;
      max-width: 300px; padding: 6px 6px 6px 12px; border-radius: 999px; background: #111418; color: #f2f2f2;
      border: 2px solid #f5a524; box-shadow: 0 6px 24px rgba(0,0,0,.45);
      font: 13px/1.35 system-ui, sans-serif; display: flex; flex-direction: column; gap: 6px; }
    .card.left { right: auto; left: 16px; }
    .card:hover { border-radius: 12px; }
    .head { font-weight: 700; font-size: 13px; color: #f5a524; letter-spacing: .02em; white-space: nowrap; }
    .why, .hint { display: none; }
    .card:hover .why { display: block; color: #d6d6d6; overflow-wrap: anywhere; max-height: 5.4em; overflow: hidden; }
    .card:hover .hint { display: inline; color: #9aa0a6; font-size: 11px; }
    .row { display: flex; justify-content: flex-start; align-items: center; gap: 8px; }
    .bar { display: flex; align-items: center; gap: 8px; }
    .swap { all: initial; cursor: pointer; color: #f5a524; font: 700 15px system-ui, sans-serif; padding: 4px 6px;
      border-radius: 6px; }
    .swap:hover { background: rgba(245,165,36,.18); }
    button { all: initial; cursor: pointer; font: 700 14px system-ui, sans-serif; color: #111418;
      background: #f5a524; padding: 9px 16px; border-radius: 8px;
      animation: pulse 1.6s ease-in-out infinite; }
    button.done { background: #3fb950; animation: none; }
    @keyframes glow { 50% { box-shadow: inset 0 0 40px rgba(245,165,36,.8); } }
    @keyframes pulse { 50% { box-shadow: 0 0 0 6px rgba(245,165,36,.35); } }`;
  const make = () => {
    const root = document.documentElement;
    if (!root) return;
    host = document.createElement('div');
    const sr = host.attachShadow({ mode: 'closed' });
    const style = document.createElement('style');
    style.textContent = css;
    const frame = document.createElement('div');
    frame.className = 'frame';
    const card = document.createElement('div');
    card.className = 'card';
    const head = document.createElement('div');
    head.className = 'head';
    head.textContent = '\u25C6 Valet';
    const why = document.createElement('div');
    why.className = 'why';
    why.textContent = reason;
    const row = document.createElement('div');
    row.className = 'row';
    const hint = document.createElement('span');
    hint.className = 'hint';
    hint.textContent = 'Or close this window';
    const b = document.createElement('button');
    const done = () => { b.textContent = 'Done \u2713'; b.className = 'done'; };
    b.textContent = "I'm done";
    if (globalThis.__valetDone) done();
    b.addEventListener('click', e => {
      if (!e.isTrusted) return;
      globalThis.__valetDone = true;
      done();
    });
    // Swap corners when the card covers something on the page.
    const swap = document.createElement('button');
    swap.className = 'swap';
    swap.textContent = '\u21C6';
    swap.title = 'Move to the other corner';
    swap.addEventListener('click', e => {
      if (!e.isTrusted) return;
      card.classList.toggle('left');
    });
    const bar = document.createElement('div');
    bar.className = 'bar';
    bar.append(head, swap, b);
    row.append(hint);
    // Details grow upward on hover, so the buttons never move under the pointer.
    card.append(why, row, bar);
    sr.append(style, frame, card);
    root.appendChild(host);
  };
  const ensure = () => { if (!host || !host.isConnected) make(); };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', ensure);
  else ensure();
  setInterval(ensure, 1000);
})()"#;

/// The overlay script with the agent's reason in it (as a JSON string, so
/// nothing in the reason can break out of it).
fn bar_js(reason: &str) -> String {
    let r = serde_json::to_string(&cap_reason(reason)).unwrap_or_else(|_| "\"\"".into());
    BAR_JS.replace("__REASON__", &r)
}
pub const REASON_MAX: usize = 120;
const TITLE_MAX: usize = 80;

#[derive(Serialize, Debug, Clone)]
pub struct WaitResult {
    /// `done`, `closed` or `timeout`.
    pub outcome: String,
    pub url: String,
    pub title: String,
    /// False when the notification couldn't be shown or the owner
    /// dismissed it (no Done button then: they close the window instead).
    pub notified: bool,
    /// Set when the browser couldn't be put back out of sight afterwards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// `reason` capped at `REASON_MAX` characters.
pub fn cap_reason(reason: &str) -> String {
    reason.chars().take(REASON_MAX).collect()
}

fn host_of(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default()
}

async fn tab_now(pool: &BrowserPool, tab: &str) -> Result<(String, String)> {
    match pool.tabs().await?.into_iter().find(|t| t.tab == tab) {
        Some(t) => Ok((t.url, t.title)),
        None => bail!("unknown_tab: no tab {tab}"),
    }
}

/// A profile's handoff lock, held for the whole handoff (hide included).
type SlotGuard = tokio::sync::OwnedMutexGuard<Option<(String, bool)>>;

/// Puts the profile back out of sight however the handoff ends, also when
/// the caller gives up and drops `wait_human` mid-wait (an agent cancelling
/// the call). The hide runs on its own task, after the show it may still be
/// waiting for, and keeps the handoff lock until the browser is back.
struct Hide {
    pool: Arc<BrowserPool>,
    profile: String,
    show: Option<JoinHandle<Result<()>>>,
    /// Taken when the hide starts (armed while Some).
    slot: Option<SlotGuard>,
}

impl Hide {
    fn start(&mut self) -> Option<JoinHandle<(Result<()>, SlotGuard)>> {
        let slot = self.slot.take()?;
        let (pool, profile, show) = (self.pool.clone(), self.profile.clone(), self.show.take());
        let rt = tokio::runtime::Handle::try_current().ok()?;
        Some(rt.spawn(async move {
            if let Some(s) = show {
                let _ = s.await;
            }
            (pool.hide(&profile).await, slot)
        }))
    }
}

impl Drop for Hide {
    fn drop(&mut self) {
        let _ = self.start();
    }
}

/// Show the tab's profile to the owner, notify them, wait for Done, a closed
/// window or `timeout`, then put the browser back out of sight (also if this
/// future is dropped before it finishes).
pub async fn wait_human(
    pool: &Arc<BrowserPool>,
    n: &Notifier,
    tab: &str,
    reason: &str,
    timeout: Duration,
) -> Result<WaitResult> {
    // Must not hold the tab's own lock: show/hide take every tab lock.
    let profile = pool.tab_handle(tab).await?.profile;
    let slot = pool.handoff_slot(&profile);
    // Busy on arrival: another handoff is running, so this call overlaps it
    // and may share its answer. Free on arrival: always a fresh handoff.
    let (mut last, overlapped) = match slot.clone().try_lock_owned() {
        Ok(g) => (g, false),
        Err(_) => (slot.lock_owned().await, true),
    };
    if overlapped && let Some((outcome, notified)) = last.clone() {
        let (url, title) = tab_now(pool, tab).await?;
        return Ok(WaitResult { outcome, url, title, notified, warning: None });
    }
    *last = None;
    let (url0, title0) = tab_now(pool, tab).await?;
    let short: String = title0.chars().take(TITLE_MAX).collect();
    // The how-to first: the notifier caps the body, and reasons can be long.
    let body = format!(
        "Click Done here or on the page when finished. {} \u{2014} {}: {}",
        cap_reason(reason),
        host_of(&url0),
        short
    );

    let mut hide = Hide { pool: pool.clone(), profile: profile.clone(), show: None, slot: Some(last) };
    let show = {
        let (pool, profile) = (pool.clone(), profile.clone());
        // On its own task: a relaunch cut off halfway would strand the tabs.
        tokio::spawn(async move { pool.show(&profile).await })
    };
    let shown = hide.show.insert(show).await;
    hide.show = None;
    let waited = match shown {
        Ok(Ok(())) => {
            // `show` fronts the first tab; the owner needs this one.
            let _ = pool.bring_to_front(tab).await;
            install_bar(pool, &profile, reason).await;
            Ok(wait(pool, n, &profile, &body, timeout).await)
        }
        Ok(Err(e)) => Err(e),
        Err(e) => Err(anyhow::anyhow!("show failed: {e}")),
    };
    // Always put the browser back, whatever happened.
    let (hidden, mut last) = hide.start().context("no runtime to hide the browser on")?.await?;
    let (outcome, notified) = waited?;
    // A timeout means nobody answered, so overlapping waiters ask again.
    if outcome != "timeout" {
        *last = Some((outcome.clone(), notified));
    }
    drop(last);
    let warning = hidden.err().map(|e| format!("the browser couldn't be put back out of sight: {e:#}"));
    let (url, title) = match tab_now(pool, tab).await {
        Ok(now) => now,
        // A failed hide leaves the tab waiting to be reopened on its next use.
        Err(_) if warning.is_some() => (url0, title0),
        Err(e) => return Err(e),
    };
    Ok(WaitResult { outcome, url, title, notified, warning })
}

/// The profile's tabs' CDP handles (for the Done bar).
async fn profile_tabs(pool: &BrowserPool, profile: &str) -> Vec<crate::pool::TabHandle> {
    let mut out = Vec::new();
    for t in pool.tabs().await.unwrap_or_default().into_iter().filter(|t| t.profile == profile) {
        if let Ok(h) = pool.tab_handle(&t.tab).await {
            out.push(h);
        }
    }
    out
}

/// The `BAR_WORLD` context of a tab's current main-frame document.
async fn bar_context(h: &crate::pool::TabHandle) -> Option<i64> {
    let tree = h.cdp.call(Some(&h.session), "Page.getFrameTree", serde_json::json!({})).await.ok()?;
    let frame = tree["frameTree"]["frame"]["id"].as_str()?.to_owned();
    let w = h
        .cdp
        .call(Some(&h.session), "Page.createIsolatedWorld", serde_json::json!({ "frameId": frame, "worldName": BAR_WORLD }))
        .await
        .ok()?;
    w["executionContextId"].as_i64()
}

/// Puts the Done bar on every tab of the shown profile, now and on each
/// page it loads. Best effort: without it the notification and closing the
/// window still work.
async fn install_bar(pool: &BrowserPool, profile: &str, reason: &str) {
    let js = bar_js(reason);
    for h in profile_tabs(pool, profile).await {
        let _ = h
            .cdp
            .call(
                Some(&h.session),
                "Page.addScriptToEvaluateOnNewDocument",
                serde_json::json!({ "source": js, "worldName": BAR_WORLD }),
            )
            .await;
        if let Some(ctx) = bar_context(&h).await {
            let _ = h
                .cdp
                .call(Some(&h.session), "Runtime.evaluate", serde_json::json!({ "expression": js, "contextId": ctx }))
                .await;
        }
    }
}

/// Whether the owner clicked the Done bar on any of the profile's tabs.
async fn bar_clicked(pool: &BrowserPool, profile: &str) -> bool {
    for h in profile_tabs(pool, profile).await {
        let Some(ctx) = bar_context(&h).await else { continue };
        let v = h
            .cdp
            .call(
                Some(&h.session),
                "Runtime.evaluate",
                serde_json::json!({ "expression": "globalThis.__valetDone === true", "contextId": ctx, "returnByValue": true }),
            )
            .await;
        if v.is_ok_and(|v| v["result"]["value"] == true) {
            return true;
        }
    }
    false
}

/// The outcome, and whether the owner has a notification to answer.
async fn wait(pool: &BrowserPool, n: &Notifier, profile: &str, body: &str, timeout: Duration) -> (String, bool) {
    let ask = n.ask("Valet needs you", body, &[("done", "Done")], timeout);
    tokio::pin!(ask);
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(POLL);
    let mut asking = true;
    let mut notified = n.available();
    loop {
        tokio::select! {
            r = &mut ask, if asking => match r {
                Ask::Chose(a) if a == "done" => return ("done".into(), notified),
                Ask::TimedOut => return ("timeout".into(), notified),
                // Dismissed, another action or no notifier: keep waiting for the window.
                r => {
                    asking = false;
                    notified &= !matches!(r, Ask::Dismissed | Ask::Unavailable);
                }
            },
            _ = tick.tick() => {
                // Session cookies die with the window if the owner closes it.
                pool.remember_session_cookies(profile).await;
                if pool.visible_closed(profile).await {
                    return ("closed".into(), notified);
                }
                if bar_clicked(pool, profile).await {
                    return ("done".into(), notified);
                }
            }
            _ = &mut deadline => return ("timeout".into(), notified),
        }
    }
}
