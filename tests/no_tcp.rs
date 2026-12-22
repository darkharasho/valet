//! Chromium must never listen on TCP: CDP runs over a private pipe.
mod common;
use std::collections::HashSet;
use valet::chrome::Display;
use valet::pool::BrowserPool;

/// Pids whose process group is `pgid`.
fn group_members(pgid: u32) -> Vec<u32> {
    let mut out = vec![];
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        // Fields after the ")" of the command name: state ppid pgrp ...
        let rest = &stat[stat.rfind(')').unwrap() + 2..];
        let pgrp: u32 = rest.split(' ').nth(2).unwrap().parse().unwrap();
        if pgrp == pgid {
            out.push(pid);
        }
    }
    out
}

fn socket_inodes(pid: u32) -> HashSet<u64> {
    let mut out = HashSet::new();
    let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { return out };
    for e in dir.flatten() {
        if let Ok(t) = std::fs::read_link(e.path()) {
            let t = t.to_string_lossy().into_owned();
            if let Some(ino) = t.strip_prefix("socket:[").and_then(|r| r.strip_suffix(']')) {
                out.insert(ino.parse().unwrap());
            }
        }
    }
    out
}

/// Inodes of TCP sockets in LISTEN state (v4 and v6).
fn listening_inodes() -> HashSet<u64> {
    let mut out = HashSet::new();
    for f in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = std::fs::read_to_string(f) else { continue };
        for line in text.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() > 9 && cols[3] == "0A" {
                out.insert(cols[9].parse().unwrap());
            }
        }
    }
    out
}

#[tokio::test]
async fn chromium_opens_no_tcp_port() {
    if common::chrome_or_skip().is_none() {
        return;
    }
    common::test_home();
    let pool = BrowserPool::new(Display::Headless);
    let r: anyhow::Result<()> = async {
        pool.open("no-tcp", "about:blank").await?;
        let pid = pool.browser_pid("no-tcp").expect("pid");
        let cmdline = std::fs::read_to_string(format!("/proc/{pid}/cmdline"))?.replace('\0', " ");
        assert!(!cmdline.contains("--remote-debugging-port"), "{cmdline}");
        assert!(cmdline.contains("--remote-debugging-pipe"), "{cmdline}");
        let members = group_members(pid);
        assert!(members.contains(&pid));
        let listening = listening_inodes();
        for m in members {
            let open: Vec<u64> = socket_inodes(m).intersection(&listening).copied().collect();
            assert!(open.is_empty(), "pid {m} listens on TCP (inodes {open:?})");
        }
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}
