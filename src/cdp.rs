//! Minimal Chrome DevTools Protocol client over Chromium's
//! `--remote-debugging-pipe` (no TCP port): flattened sessions for pages,
//! request/response matching by id.
//!
//! Wire format: JSON messages terminated by a NUL byte. Chromium reads
//! commands from its fd 3 and writes responses and events to its fd 4.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::sync::{broadcast, mpsc, oneshot};

type Pending = Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

/// Removes a call's waiter if the call is dropped (e.g. by a timeout)
/// before its reply arrives.
struct PendingGuard<'a>(&'a Pending, u64);

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.1);
    }
}

/// A protocol event (a message without an id).
#[derive(Debug, Clone)]
pub struct Event {
    pub method: String,
    pub session: Option<String>,
    pub params: Value,
}

pub struct Cdp {
    tx: mpsc::UnboundedSender<String>,
    pending: Pending,
    next_id: AtomicU64,
    events: broadcast::Sender<Event>,
    closed: Arc<AtomicBool>,
}

impl Cdp {
    /// Talk to Chromium over its debugging pipe: `to_browser` is the write
    /// end of the pipe Chromium reads as fd 3, `from_browser` the read end of
    /// the pipe it writes as fd 4.
    pub fn from_pipe(to_browser: OwnedFd, from_browser: OwnedFd) -> Result<Self> {
        let mut sink = pipe::Sender::from_owned_fd(to_browser).context("debugging pipe (write end)")?;
        let mut stream = pipe::Receiver::from_owned_fd(from_browser).context("debugging pipe (read end)")?;
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::new(std::sync::Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            while let Some(text) = rx.recv().await {
                let mut msg = text.into_bytes();
                msg.push(0);
                if sink.write_all(&msg).await.is_err() {
                    break;
                }
            }
            // Dropping `sink` closes the pipe; Chromium exits when it sees that.
        });

        let reader_pending = pending.clone();
        let (events, _) = broadcast::channel::<Event>(1024);
        let reader_events = events.clone();
        let closed = Arc::new(AtomicBool::new(false));
        let reader_closed = closed.clone();
        tokio::spawn(async move {
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let n = match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let scan_from = buf.len();
                buf.extend_from_slice(&chunk[..n]);
                let mut start = 0;
                let mut i = scan_from;
                while let Some(off) = buf[i..].iter().position(|&b| b == 0) {
                    let end = i + off;
                    let msg = &buf[start..end];
                    start = end + 1;
                    i = start;
                    let Ok(v) = serde_json::from_slice::<Value>(msg) else { continue };
                    // Events have no id.
                    let Some(id) = v.get("id").and_then(Value::as_u64) else {
                        if let Some(method) = v.get("method").and_then(Value::as_str) {
                            // No receivers is fine; lagging receivers skip.
                            let _ = reader_events.send(Event {
                                method: method.to_owned(),
                                session: v.get("sessionId").and_then(Value::as_str).map(str::to_owned),
                                params: v.get("params").cloned().unwrap_or(Value::Null),
                            });
                        }
                        continue;
                    };
                    let waiter = reader_pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
                    if let Some(waiter) = waiter {
                        let res = match v.get("error") {
                            Some(e) => Err(anyhow!("CDP error: {e}")),
                            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = waiter.send(res);
                    }
                }
                buf.drain(..start);
                if buf.len() > 512 * 1024 * 1024 {
                    break; // a runaway message; treat the pipe as broken
                }
            }
            // Pipe closed: fail everyone still waiting.
            reader_closed.store(true, Ordering::SeqCst);
            let waiters: Vec<_> = reader_pending.lock().unwrap_or_else(|p| p.into_inner()).drain().collect();
            for (_, w) in waiters {
                let _ = w.send(Err(anyhow!("DevTools connection closed")));
            }
        });

        Ok(Self { tx, pending, next_id: AtomicU64::new(1), events, closed })
    }

    /// Subscribe to protocol events from now on.
    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// True once the pipe reader has ended.
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Send a command, optionally on a page session, and wait for its result.
    pub async fn call(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        if self.closed() {
            bail!("DevTools connection closed");
        }
        let (otx, orx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).insert(id, otx);
        let _guard = PendingGuard(&self.pending, id);
        self.tx.send(msg.to_string()).map_err(|_| anyhow!("DevTools connection closed"))?;
        // Poll so a dead pipe fails fast instead of waiting out the timeout
        // (the reader may have drained `pending` just before we inserted).
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        tokio::pin!(orx);
        loop {
            match tokio::time::timeout(std::time::Duration::from_millis(100), &mut orx).await {
                Ok(res) => return res.map_err(|_| anyhow!("DevTools connection closed"))?,
                Err(_) => {
                    if self.closed() {
                        bail!("DevTools connection closed");
                    }
                    if tokio::time::Instant::now() >= deadline {
                        bail!("{method} timed out");
                    }
                }
            }
        }
    }

    /// Attach to a target with a flattened session; returns the session id.
    pub async fn attach(&self, target_id: &str) -> Result<String> {
        let r = self
            .call(None, "Target.attachToTarget", json!({ "targetId": target_id, "flatten": true }))
            .await?;
        r["sessionId"].as_str().map(str::to_owned).context("no sessionId")
    }

    /// All page targets as (targetId, url).
    pub async fn pages(&self) -> Result<Vec<(String, String)>> {
        let r = self.call(None, "Target.getTargets", json!({})).await?;
        Ok(r["targetInfos"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| t["type"] == "page")
            .map(|t| {
                (
                    t["targetId"].as_str().unwrap_or_default().to_owned(),
                    t["url"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect())
    }
}
