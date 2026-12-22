//! Wire format and client for the daemon socket.
//!
//! One JSON object per line. Request: `{"id","token","method","params"}`.
//! Response: `{"id","result"}` or `{"id","error":{"code","message"}}`.

use crate::paths;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

/// Longest request line the daemon accepts.
pub const MAX_LINE: usize = 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_uid_must_match() {
        let p = Path::new("/x/valet.sock");
        assert!(check_peer(1000, 1000, p).is_ok());
        let e = check_peer(0, 1000, p).unwrap_err().to_string();
        assert!(e.contains("uid 0") && e.contains("not by you"), "{e}");
    }
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Request {
    pub id: u64,
    #[serde(default)]
    pub token: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct RpcError {
    pub code: String,
    pub message: String,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Response {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: u64, result: Value) -> Self {
        Response { id, result: Some(result), error: None }
    }

    pub fn err(id: u64, code: &str, message: &str) -> Self {
        Response { id, result: None, error: Some(RpcError { code: code.into(), message: message.into() }) }
    }

    /// Split an `anyhow` message `"<code>: <message>"` into code and message;
    /// anything without a stable code is `internal`.
    pub fn from_error(id: u64, e: &anyhow::Error) -> Self {
        let (code, message) = split_code(&e.to_string());
        Response::err(id, &code, &message)
    }
}

pub fn split_code(msg: &str) -> (String, String) {
    if let Some((code, rest)) = msg.split_once(':')
        && !code.is_empty()
        && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
    {
        return (code.to_string(), rest.trim_start().to_string());
    }
    ("internal".to_string(), msg.to_string())
}

pub struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    token: String,
    next_id: u64,
}

impl Client {
    pub async fn connect(socket: &Path, token: String) -> Result<Client> {
        let s = UnixStream::connect(socket)
            .await
            .with_context(|| format!("connecting to {}", socket.display()))?;
        // SAFETY: getuid has no preconditions.
        let mine = unsafe { libc::getuid() };
        check_peer(s.peer_cred().context("reading the socket peer's credentials")?.uid(), mine, socket)?;
        let (r, w) = s.into_split();
        Ok(Client { reader: BufReader::new(r), writer: w, token, next_id: 1 })
    }

    /// Connect to the daemon, starting `valet serve` first if it isn't running.
    pub async fn connect_or_start(token: String) -> Result<Client> {
        let exe = std::env::current_exe().context("finding the valet executable")?;
        Self::connect_or_start_with(&exe, token).await
    }

    pub async fn connect_or_start_with(exe: &Path, token: String) -> Result<Client> {
        let socket = paths::socket_path();
        if let Ok(c) = Self::connect(&socket, token.clone()).await {
            return Ok(c);
        }
        spawn_daemon(exe)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match Self::connect(&socket, token.clone()).await {
                Ok(c) => return Ok(c),
                Err(e) if Instant::now() >= deadline => {
                    return Err(e).context("the valet daemon did not start (see daemon.log in the state dir)");
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({ "id": id, "token": self.token, "method": method, "params": params });
        let mut line = serde_json::to_vec(&req)?;
        line.push(b'\n');
        self.writer.write_all(&line).await.context("writing to the valet daemon")?;
        let mut buf = String::new();
        if self.reader.read_line(&mut buf).await.context("reading from the valet daemon")? == 0 {
            bail!("internal: the valet daemon closed the connection");
        }
        let resp: Response = serde_json::from_str(&buf).context("internal: unreadable daemon response")?;
        if resp.id != id && resp.id != 0 {
            bail!("internal: response id {} does not match request {id}", resp.id);
        }
        match (resp.error, resp.result) {
            (Some(e), _) => Err(anyhow!("{}: {}", e.code, e.message)),
            (None, Some(r)) => Ok(r),
            (None, None) => Ok(Value::Null),
        }
    }
}

/// Refuse to talk to a socket served by another user.
pub fn check_peer(peer_uid: u32, my_uid: u32, socket: &Path) -> Result<()> {
    if peer_uid != my_uid {
        bail!(
            "refusing to use {}: it is served by uid {peer_uid}, not by you (uid {my_uid})",
            socket.display()
        );
    }
    Ok(())
}

fn spawn_daemon(exe: &Path) -> Result<()> {
    let state = paths::state_dir();
    paths::private_dir(&state)?;
    let log: PathBuf = state.join("daemon.log");
    let open = || {
        std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&log)
    };
    let mut cmd = Command::new(exe);
    cmd.arg("serve").stdin(Stdio::null()).stdout(open()?).stderr(open()?);
    // SAFETY: setsid is async-signal-safe and runs between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().with_context(|| format!("starting {} serve", exe.display()))?;
    // Reap it if it exits while we are still around.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}
