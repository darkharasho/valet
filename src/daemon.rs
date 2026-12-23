//! `valet serve`: owns the BrowserPool and answers requests on a private
//! Unix socket.

use crate::actions::{self, Action};
use crate::audit::{Audit, AuditEntry, now_rfc3339};
use crate::auth::{Clients, clients_path};
use crate::chrome::Display;
use crate::config;
use crate::handoff;
use crate::notify::Notifier;
use crate::login::Login;
use crate::onepassword::Op;
use crate::paths;
use crate::pool::BrowserPool;
use crate::rpc::{MAX_LINE, Request, Response};
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::task::JoinSet;

/// `wait_human` timeout in seconds: default and maximum.
const WAIT_DEFAULT_S: u64 = 600;
const WAIT_MAX_S: u64 = 1800;

/// File stamp (mtime, size, inode) of the cached `clients.json`.
type FileStamp = (SystemTime, u64, u64);

/// `clients.json`, reloaded whenever the file changes on disk.
struct ClientStore {
    path: PathBuf,
    cached: Mutex<(Option<FileStamp>, Clients)>,
}

impl ClientStore {
    fn new(path: PathBuf) -> Self {
        ClientStore { path, cached: Mutex::new((None, Clients::default())) }
    }

    fn stamp(&self) -> Option<(SystemTime, u64, u64)> {
        let m = std::fs::metadata(&self.path).ok()?;
        Some((m.modified().ok()?, m.len(), m.ino()))
    }

    fn verify(&self, token: &str) -> Option<String> {
        let stamp = self.stamp();
        let mut g = self.cached.lock().unwrap_or_else(|p| p.into_inner());
        if g.0 != stamp {
            match Clients::load(&self.path) {
                Ok(c) => *g = (stamp, c),
                // An unreadable file keeps the last good list.
                Err(e) => eprintln!("valet: cannot reload {}: {e:#}", self.path.display()),
            }
        }
        g.1.verify(token)
    }
}

struct Ctx {
    pool: Arc<BrowserPool>,
    login: Login,
    vault: String,
    audit: Option<Audit>,
    clients: ClientStore,
    notifier: Arc<Notifier>,
    confirm: Option<actions::Confirm>,
    shutdown: Notify,
}

/// The socket's directory must be ours with mode 0700.
fn ensure_private_dir(dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) => {
            if m.file_type().is_symlink() {
                bail!("refusing to use {}: it is a symlink", dir.display());
            }
            if !m.is_dir() {
                bail!("{} is not a directory", dir.display());
            }
            // SAFETY: getuid has no preconditions.
            let uid = unsafe { libc::getuid() };
            if m.uid() != uid {
                bail!("refusing to use {}: owned by uid {}, not by you (uid {uid})", dir.display(), m.uid());
            }
            if m.permissions().mode() & 0o777 != 0o700 {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).with_context(|| {
                    format!("refusing to use {}: its mode is not 0700 and cannot be fixed", dir.display())
                })?;
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => paths::private_dir(dir),
        Err(e) => Err(e).with_context(|| format!("checking {}", dir.display())),
    }
}

/// True if a daemon answers `ping` on `socket` within a second.
async fn daemon_answers(socket: &Path) -> bool {
    let probe = async {
        let mut s = UnixStream::connect(socket).await.ok()?;
        s.write_all(b"{\"id\":1,\"token\":\"\",\"method\":\"ping\",\"params\":{}}\n").await.ok()?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).await.ok()?;
        let r: Response = serde_json::from_str(&line).ok()?;
        r.result.map(|_| ())
    };
    matches!(tokio::time::timeout(Duration::from_secs(1), probe).await, Ok(Some(())))
}

/// Exclusive non-blocking lock on `valet.lock` next to the socket.
fn lock_daemon(dir: &Path, socket: &Path) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join("valet.lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: flock on a valid, owned fd.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::WouldBlock {
            bail!("another valet daemon is running ({})", socket.display());
        }
        return Err(e).with_context(|| format!("locking {}", path.display()));
    }
    Ok(f)
}

pub async fn serve(display: Display, socket: &Path) -> Result<()> {
    serve_with_notifier(display, socket, None, Vec::new(), Arc::new(Notifier::from_env())).await
}

/// `serve` with a chosen `op` binary and extra child env (tests only; `None`
/// means `$VALET_OP` or `op`).
#[doc(hidden)]
pub async fn serve_with_op(
    display: Display,
    socket: &Path,
    op_binary: Option<PathBuf>,
    op_env: Vec<(String, String)>,
) -> Result<()> {
    // Tests never reach the real notify-send.
    serve_with_notifier(display, socket, op_binary, op_env, Arc::new(Notifier::disabled())).await
}

/// `serve_with_op` with a chosen notifier (tests supply a fake).
#[doc(hidden)]
pub async fn serve_with_notifier(
    display: Display,
    socket: &Path,
    op_binary: Option<PathBuf>,
    op_env: Vec<(String, String)>,
    notifier: Arc<Notifier>,
) -> Result<()> {
    serve_full(display, None, socket, op_binary, op_env, notifier).await
}

/// `serve_with_notifier` with a chosen handoff display (`None`: the owner's
/// desktop). Tests pass `Display::Headless` so no window ever appears.
#[doc(hidden)]
pub async fn serve_full(
    display: Display,
    handoff_display: Option<Display>,
    socket: &Path,
    op_binary: Option<PathBuf>,
    op_env: Vec<(String, String)>,
    notifier: Arc<Notifier>,
) -> Result<()> {
    let cfg_path = config::config_path();
    let cfg = config::load(&cfg_path)
        .with_context(|| format!("cannot start: {} is not valid (fix or remove it)", cfg_path.display()))?;
    let vault = if cfg.onepassword.vault.is_empty() { "all vaults".to_string() } else { cfg.onepassword.vault.clone() };
    let loopback = cfg.onepassword.insecure_loopback_http;
    let confirm = cfg.confirm.enabled.then(|| actions::Confirm::new(notifier.clone(), &cfg.confirm.all_words()));
    let mut op = match op_binary {
        Some(bin) => Op::new_with_binary(cfg.onepassword, bin),
        None => Op::new(cfg.onepassword),
    };
    for (k, v) in &op_env {
        op = op.with_env(k, v);
    }
    let op = op.with_notifier(notifier.clone());
    let login = Login::new(op, loopback);
    let dir = socket.parent().context("socket path has no parent directory")?;
    ensure_private_dir(dir)?;
    // Handlers first, so a signal during startup is not lost to the default action.
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    // Held (via the open file) for the daemon's whole life; the check, removal
    // and bind below happen under it, so two daemons can't race.
    let _lock = lock_daemon(dir, socket)?;
    if std::fs::symlink_metadata(socket).is_ok() {
        if daemon_answers(socket).await {
            bail!("another valet daemon is running ({})", socket.display());
        }
        std::fs::remove_file(socket).with_context(|| format!("removing stale {}", socket.display()))?;
    }
    let listener = UnixListener::bind(socket).with_context(|| format!("binding {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    let our_ino = std::fs::symlink_metadata(socket).map(|m| m.ino()).ok();
    let remove_ours = || {
        if std::fs::symlink_metadata(socket).map(|m| Some(m.ino()) == our_ino).unwrap_or(false) {
            let _ = std::fs::remove_file(socket);
        }
    };

    let state = paths::state_dir();
    paths::private_dir(&state)?;
    let audit = match Audit::open(&state.join("audit.jsonl")) {
        Ok(a) => Some(a),
        Err(e) => {
            remove_ours();
            return Err(e.context("opening the audit log"));
        }
    };
    let mut pool = BrowserPool::new(display);
    if let Some(d) = handoff_display {
        pool = pool.with_handoff_display(d);
    }
    let ctx = Arc::new(Ctx {
        pool: Arc::new(pool),
        login,
        vault,
        audit,
        clients: ClientStore::new(clients_path()),
        notifier,
        confirm,
        shutdown: Notify::new(),
    });

    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            r = listener.accept() => match r {
                Ok((s, _)) => { conns.spawn(connection(ctx.clone(), s)); }
                Err(e) => eprintln!("valet: accept failed: {e}"),
            },
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
            _ = ctx.shutdown.notified() => break,
            _ = term.recv() => break,
            _ = int.recv() => break,
        }
    }
    drop(listener);
    conns.abort_all();
    ctx.pool.shutdown().await;
    remove_ours();
    Ok(())
}

/// Next request line, or None at EOF. `Err(())` means the line was too long.
async fn read_line<R: AsyncBufReadExt + Unpin>(r: &mut R) -> std::io::Result<Option<Result<String, ()>>> {
    let mut buf = Vec::new();
    let n = (&mut *r).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf).await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE && buf.last() != Some(&b'\n') {
        return Ok(Some(Err(())));
    }
    Ok(Some(Ok(String::from_utf8_lossy(&buf).into_owned())))
}

/// Run `work`, or drop it (None) as soon as the client hangs up. Bytes the
/// client sends meanwhile (a next request) stay buffered for later.
async fn unless_hung_up<R: AsyncBufReadExt + Unpin, T>(r: &mut R, work: impl Future<Output = T>) -> Option<T> {
    tokio::pin!(work);
    let mut watching = true;
    loop {
        tokio::select! {
            v = &mut work => return Some(v),
            eof = async { r.fill_buf().await.map(|b| b.is_empty()) }, if watching => match eof {
                Ok(false) => watching = false,
                _ => return None,
            },
        }
    }
}

async fn connection(ctx: Arc<Ctx>, s: UnixStream) {
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    loop {
        let (resp, close, shutdown) = match read_line(&mut r).await {
            Ok(Some(Ok(line))) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Request>(line) {
                    Ok(req) => {
                        let is_shutdown = req.method == "shutdown";
                        // A client that hangs up has given up on the answer:
                        // stop working for it (a `wait_human` then puts the
                        // window away at once instead of at its timeout).
                        let Some(resp) = unless_hung_up(&mut r, handle(&ctx, req)).await else { return };
                        let stop = is_shutdown && resp.error.is_none();
                        (resp, stop, stop)
                    }
                    Err(e) => (Response::err(0, "bad_request", &format!("invalid request: {e}")), false, false),
                }
            }
            Ok(Some(Err(()))) => {
                (Response::err(0, "bad_request", &format!("request line over {MAX_LINE} bytes")), true, false)
            }
            _ => return,
        };
        let mut out = serde_json::to_vec(&resp).unwrap_or_default();
        out.push(b'\n');
        let wrote = w.write_all(&out).await.is_ok();
        if shutdown {
            ctx.shutdown.notify_one();
        }
        if !wrote || close {
            return;
        }
    }
}

#[derive(Deserialize)]
struct OpenP {
    profile: String,
    url: String,
}
#[derive(Deserialize)]
struct NavP {
    tab: String,
    url: String,
}
#[derive(Deserialize)]
struct TabP {
    tab: String,
}
#[derive(Deserialize)]
struct LoginP {
    tab: String,
    item: Option<String>,
}
#[derive(Deserialize)]
struct WaitP {
    tab: String,
    reason: String,
    timeout_s: Option<u64>,
}
#[derive(Deserialize)]
struct ResetP {
    title: String,
}
#[derive(Deserialize)]
struct ActP {
    tab: String,
    r#ref: String,
    action: Action,
    value: Option<String>,
}

fn params<T: serde::de::DeserializeOwned>(p: Value) -> Result<T> {
    serde_json::from_value(p).map_err(|e| anyhow::anyhow!("bad_request: {e}"))
}

fn base_entry(client: &str, method: &str) -> AuditEntry {
    AuditEntry {
        ts: now_rfc3339(),
        client: client.into(),
        method: method.into(),
        profile: None,
        tab: None,
        url: None,
        r#ref: None,
        action: None,
        value_len: None,
        opened_tabs: None,
        item: None,
        steps: None,
        status: None,
        reason: None,
        ok: true,
        error: None,
    }
}

/// Writes a request's audit entry exactly once: normally when the request
/// finishes, or, if its work is dropped (the client hung up or cancelled),
/// as `ok:false, error:"cancelled"` with whatever the request had recorded
/// so far (an approved click or typed password must not go unlogged).
struct AuditGuard<'a> {
    audit: Option<&'a Audit>,
    entry: AuditEntry,
    recorded: bool,
}

impl AuditGuard<'_> {
    fn record(&mut self) {
        self.recorded = true;
        if let Some(a) = self.audit
            && let Err(e) = a.record(&self.entry)
        {
            eprintln!("valet: audit write failed: {e}");
        }
    }
}

impl Drop for AuditGuard<'_> {
    fn drop(&mut self) {
        if !self.recorded {
            self.entry.ok = false;
            self.entry.error = Some("cancelled".into());
            self.record();
        }
    }
}

async fn handle(ctx: &Ctx, req: Request) -> Response {
    let id = req.id;
    if req.method == "ping" {
        return Response::ok(id, json!({ "version": env!("CARGO_PKG_VERSION") }));
    }
    let Some(client) = ctx.clients.verify(&req.token) else {
        return Response::err(id, "unauthorized", "missing or invalid token");
    };
    let mut g = AuditGuard { audit: ctx.audit.as_ref(), entry: base_entry(&client, &req.method), recorded: false };
    let result = dispatch(ctx, &req.method, req.params, &mut g.entry).await;
    if let Err(e) = &result {
        g.entry.ok = false;
        let msg = e.to_string();
        // Never keep anything beyond the code for `act`, which handles typed text.
        g.entry.error = Some(if req.method == "act" { crate::rpc::split_code(&msg).0 } else { msg });
    }
    g.record();
    match result {
        Ok(v) => Response::ok(id, v),
        Err(e) => Response::from_error(id, &e),
    }
}

async fn dispatch(ctx: &Ctx, method: &str, p: Value, entry: &mut AuditEntry) -> Result<Value> {
    let pool = &ctx.pool;
    match method {
        "open" => {
            let p: OpenP = params(p)?;
            entry.profile = Some(p.profile.clone());
            entry.url = Some(p.url.clone());
            let info = pool.open(&p.profile, &p.url).await?;
            entry.tab = Some(info.tab.clone());
            Ok(serde_json::to_value(info)?)
        }
        "navigate" => {
            let p: NavP = params(p)?;
            entry.tab = Some(p.tab.clone());
            entry.profile = pool.tab_profile(&p.tab);
            entry.url = Some(p.url.clone());
            let s = pool.navigate(&p.tab, &p.url).await?;
            Ok(json!({ "text": s.text, "truncated": s.truncated }))
        }
        "snapshot" => {
            let p: TabP = params(p)?;
            entry.tab = Some(p.tab.clone());
            entry.profile = pool.tab_profile(&p.tab);
            let s = pool.snapshot(&p.tab).await?;
            Ok(json!({ "text": s.text, "truncated": s.truncated }))
        }
        "act" => {
            let p: ActP = params(p)?;
            let action = p.action_name();
            *entry = AuditEntry::for_act(&entry.client, &p.tab, &p.r#ref, action, p.value.as_deref());
            entry.profile = pool.tab_profile(&p.tab);
            let r = actions::act(pool, &p.tab, &p.r#ref, p.action, p.value.as_deref(), ctx.confirm.as_ref()).await?;
            entry.url = Some(r.url.clone());
            entry.opened_tabs = Some(r.opened_tabs.clone());
            Ok(serde_json::to_value(r)?)
        }
        "screenshot" => {
            let p: TabP = params(p)?;
            entry.tab = Some(p.tab.clone());
            entry.profile = pool.tab_profile(&p.tab);
            let png = pool.screenshot(&p.tab).await?;
            Ok(json!({ "png_base64": base64::engine::general_purpose::STANDARD.encode(png) }))
        }
        "close" => {
            let p: TabP = params(p)?;
            entry.tab = Some(p.tab.clone());
            entry.profile = pool.tab_profile(&p.tab);
            pool.close(&p.tab).await?;
            Ok(json!({}))
        }
        "login" => {
            let p: LoginP = params(p)?;
            entry.tab = Some(p.tab.clone());
            entry.profile = pool.tab_profile(&p.tab);
            entry.item = p.item.clone();
            let r = ctx.login.login(pool, &p.tab, p.item.as_deref()).await;
            // The page the call ended on (best effort; the tab may be gone).
            if let Ok(tabs) = pool.tabs().await {
                entry.url = tabs.into_iter().find(|t| t.tab == p.tab).map(|t| t.url);
            }
            let r = r?;
            entry.item = r.item.clone().or(entry.item.take());
            entry.steps = Some(r.steps.clone());
            entry.status = serde_json::to_value(r.status)?.as_str().map(str::to_string);
            Ok(serde_json::to_value(r)?)
        }
        "op_check" => {
            let items = ctx.login.check().await?;
            let items: Vec<Value> = items
                .into_iter()
                .map(|(i, w)| {
                    let mut v = json!({ "title": i.title, "hosts": i.hosts() });
                    if let Some(w) = w {
                        v["warning"] = json!(w);
                    }
                    v
                })
                .collect();
            Ok(json!({ "vault": ctx.vault, "items": items }))
        }
        "op_reset" => {
            let p: ResetP = params(p)?;
            entry.item = Some(p.title.clone());
            Ok(json!({ "reset": ctx.login.reset(&p.title) }))
        }
        "wait_human" => {
            let p: WaitP = params(p)?;
            entry.tab = Some(p.tab.clone());
            entry.profile = pool.tab_profile(&p.tab);
            entry.reason = Some(handoff::cap_reason(&p.reason));
            let secs = p.timeout_s.unwrap_or(WAIT_DEFAULT_S).clamp(1, WAIT_MAX_S);
            let r = handoff::wait_human(pool, &ctx.notifier, &p.tab, &p.reason, Duration::from_secs(secs)).await?;
            entry.url = Some(r.url.clone());
            entry.status = Some(r.outcome.clone());
            Ok(serde_json::to_value(r)?)
        }
        "tabs" => Ok(serde_json::to_value(pool.tabs().await?)?),
        "shutdown" => Ok(json!({})),
        other => bail!("bad_request: unknown method '{other}'"),
    }
}

impl ActP {
    fn action_name(&self) -> &'static str {
        match self.action {
            Action::Click => "click",
            Action::Type => "type",
            Action::Select => "select",
            Action::Scroll => "scroll",
            Action::Upload => "upload",
        }
    }
}
