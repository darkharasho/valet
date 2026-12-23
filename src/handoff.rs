//! `wait_human`: hand a tab to the owner and wait until they are done.

use crate::notify::{Ask, Notifier};
use crate::pool::BrowserPool;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

const POLL: Duration = Duration::from_millis(500);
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
    let body = format!("{} \u{2014} {}: {}", cap_reason(reason), host_of(&url0), short);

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
            }
            _ = &mut deadline => return ("timeout".into(), notified),
        }
    }
}
