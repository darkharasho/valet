//! Minimal Chrome DevTools Protocol client: one browser-level websocket,
//! flattened sessions for pages, request/response matching by id.

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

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
    /// Connect to the browser endpoint advertised on the debugging port.
    pub async fn connect(port: u16) -> Result<Self> {
        let url = browser_ws_url(port).await?;
        let (ws, _) = tokio_tungstenite::connect_async(url.as_str())
            .await
            .context("connecting to the DevTools websocket")?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            while let Some(text) = rx.recv().await {
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        });

        let reader_pending = pending.clone();
        let (events, _) = broadcast::channel::<Event>(1024);
        let reader_events = events.clone();
        let closed = Arc::new(AtomicBool::new(false));
        let reader_closed = closed.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else { continue };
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
                if let Some(waiter) = reader_pending.lock().await.remove(&id) {
                    let res = match v.get("error") {
                        Some(e) => Err(anyhow!("CDP error: {e}")),
                        None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = waiter.send(res);
                }
            }
            // Socket closed: fail everyone still waiting.
            reader_closed.store(true, Ordering::SeqCst);
            for (_, w) in reader_pending.lock().await.drain() {
                let _ = w.send(Err(anyhow!("DevTools connection closed")));
            }
        });

        Ok(Self { tx, pending, next_id: AtomicU64::new(1), events, closed })
    }

    /// Subscribe to protocol events from now on.
    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// True once the websocket reader has ended.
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
        self.pending.lock().await.insert(id, otx);
        self.tx.send(msg.to_string()).map_err(|_| anyhow!("DevTools connection closed"))?;
        // Poll so a dead socket fails fast instead of waiting out the timeout
        // (the reader may have drained `pending` just before we inserted).
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        tokio::pin!(orx);
        loop {
            match tokio::time::timeout(std::time::Duration::from_millis(100), &mut orx).await {
                Ok(res) => return res.map_err(|_| anyhow!("DevTools connection closed"))?,
                Err(_) => {
                    if self.closed() {
                        self.pending.lock().await.remove(&id);
                        bail!("DevTools connection closed");
                    }
                    if tokio::time::Instant::now() >= deadline {
                        self.pending.lock().await.remove(&id);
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

/// Read webSocketDebuggerUrl from http://127.0.0.1:<port>/json/version.
pub async fn browser_ws_url(port: u16) -> Result<String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await?;
    // Chrome builds the websocket URL from the Host header, so include the port.
    let req = format!("GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await?;
    // Chrome may keep the connection open, so read by Content-Length.
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let body = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let n = s.read(&mut chunk).await?;
            if n == 0 {
                bail!("connection closed before the full response");
            }
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf).into_owned();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok())?
                    })
                    .context("no Content-Length")?;
                if body.len() >= len {
                    return Ok(body[..len].to_owned());
                }
            }
        }
    })
    .await
    .context("/json/version timed out")??;
    let v: Value = serde_json::from_str(body.trim())?;
    match v["webSocketDebuggerUrl"].as_str() {
        Some(u) => Ok(u.to_owned()),
        None => bail!("no webSocketDebuggerUrl in /json/version"),
    }
}
