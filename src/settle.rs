//! Wait for a page to finish loading: `readyState` is `complete` and the URL
//! has stayed the same for 500 ms.

use anyhow::Result;
use serde_json::json;
use std::time::{Duration, Instant};

use crate::cdp::Cdp;

const STABLE_FOR: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(100);

/// True once settled; false if `max` passes first. Errors only when the
/// browser connection is gone (evaluate errors mid-navigation are retried).
pub async fn wait(cdp: &Cdp, session: &str, max: Duration) -> Result<bool> {
    let start = Instant::now();
    let mut last_href = String::new();
    let mut stable_since = Instant::now();
    loop {
        let r = cdp
            .call(
                Some(session),
                "Runtime.evaluate",
                json!({ "expression": "location.href + '\\n' + document.readyState", "returnByValue": true }),
            )
            .await;
        match r {
            Ok(v) => {
                let val = v["result"]["value"].as_str().unwrap_or_default();
                let (href, state) = val.split_once('\n').unwrap_or((val, ""));
                if href != last_href {
                    last_href = href.to_owned();
                    stable_since = Instant::now();
                }
                if state == "complete" && stable_since.elapsed() >= STABLE_FOR {
                    return Ok(true);
                }
            }
            Err(e) => {
                if cdp.closed() {
                    return Err(e);
                }
                // Execution context replaced by a navigation; try again.
                stable_since = Instant::now();
            }
        }
        if start.elapsed() >= max {
            return Ok(false);
        }
        tokio::time::sleep(POLL).await;
    }
}
