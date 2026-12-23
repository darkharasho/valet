//! `wait_human`: hand a tab to the owner and wait until they are done.

use crate::notify::{Ask, Notifier};
use crate::pool::BrowserPool;
use anyhow::{Result, bail};
use serde::Serialize;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(500);
pub const REASON_MAX: usize = 120;
const TITLE_MAX: usize = 80;

#[derive(Serialize, Debug, Clone)]
pub struct WaitResult {
    /// `done`, `closed` or `timeout`.
    pub outcome: String,
    pub url: String,
    pub title: String,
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

/// Show the tab's profile to the owner, notify them, wait for Done, a closed
/// window or `timeout`, then put the browser back out of sight.
pub async fn wait_human(
    pool: &BrowserPool,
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
    let (mut last, overlapped) = match slot.try_lock() {
        Ok(g) => (g, false),
        Err(_) => (slot.lock().await, true),
    };
    if overlapped && let Some(outcome) = last.clone() {
        let (url, title) = tab_now(pool, tab).await?;
        return Ok(WaitResult { outcome, url, title });
    }
    *last = None;
    let (url, title) = tab_now(pool, tab).await?;
    let title: String = title.chars().take(TITLE_MAX).collect();
    let body = format!("{} \u{2014} {}: {}", cap_reason(reason), host_of(&url), title);

    let waited = async {
        pool.show(&profile).await?;
        // `show` fronts the first tab; the owner needs this one.
        let _ = pool.bring_to_front(tab).await;
        Ok::<_, anyhow::Error>(wait(pool, n, &profile, &body, timeout).await)
    }
    .await;
    // Always put the browser back, whatever happened.
    let hidden = pool.hide(&profile).await;
    let outcome = waited?;
    hidden?;
    // A timeout means nobody answered, so overlapping waiters ask again.
    if outcome != "timeout" {
        *last = Some(outcome.clone());
    }
    let (url, title) = tab_now(pool, tab).await?;
    Ok(WaitResult { outcome, url, title })
}

async fn wait(pool: &BrowserPool, n: &Notifier, profile: &str, body: &str, timeout: Duration) -> String {
    let ask = n.ask("Valet needs you", body, &[("done", "Done")], timeout);
    tokio::pin!(ask);
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(POLL);
    let mut asking = true;
    loop {
        tokio::select! {
            r = &mut ask, if asking => match r {
                Ask::Chose(a) if a == "done" => return "done".into(),
                Ask::TimedOut => return "timeout".into(),
                // Dismissed, another action or no notifier: keep waiting for the window.
                _ => asking = false,
            },
            _ = tick.tick() => {
                // Session cookies die with the window if the owner closes it.
                pool.remember_session_cookies(profile).await;
                if pool.visible_closed(profile).await {
                    return "closed".into();
                }
            }
            _ = &mut deadline => return "timeout".into(),
        }
    }
}
