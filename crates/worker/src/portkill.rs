//! Free a TCP port by terminating whichever local process is listening on it (Linux).
//!
//! Finds the listening socket's inode in /proc/net/tcp{,6}, then the process that
//! holds that inode in /proc/<pid>/fd, sends SIGTERM, and escalates to SIGKILL.

use std::collections::HashSet;
use std::fs;
use std::net::TcpListener;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};

fn port_free(port: u16) -> bool {
    TcpListener::bind(("0.0.0.0", port)).is_ok()
}

fn listening_inodes(port: u16) -> HashSet<u64> {
    let mut inodes = HashSet::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = fs::read_to_string(table) else { continue };
        for line in text.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 10 {
                continue;
            }
            // local_address is "HEXIP:HEXPORT"; state 0A == LISTEN
            let local_port = cols[1].rsplit(':').next().and_then(|p| u16::from_str_radix(p, 16).ok());
            if local_port == Some(port) && cols[3] == "0A" {
                if let Ok(inode) = cols[9].parse::<u64>() {
                    inodes.insert(inode);
                }
            }
        }
    }
    inodes
}

fn pids_holding(inodes: &HashSet<u64>) -> Vec<i32> {
    let me = std::process::id() as i32;
    let mut pids = Vec::new();
    let Ok(procs) = fs::read_dir("/proc") else { return pids };
    for entry in procs.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
        if pid == me {
            continue;
        }
        let Ok(fds) = fs::read_dir(entry.path().join("fd")) else { continue };
        let holds = fds.flatten().any(|fd| {
            fs::read_link(fd.path())
                .ok()
                .and_then(|l| {
                    let s = l.to_string_lossy().into_owned();
                    s.strip_prefix("socket:[")?.strip_suffix(']')?.parse::<u64>().ok()
                })
                .is_some_and(|ino| inodes.contains(&ino))
        });
        if holds {
            pids.push(pid);
        }
    }
    pids
}

fn wait_free(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if port_free(port) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    port_free(port)
}

/// Make sure `port` can be bound, killing its current owner if necessary.
pub fn ensure_port_free(port: u16, log: impl Fn(&str)) -> Result<()> {
    if port_free(port) {
        return Ok(());
    }
    let pids = pids_holding(&listening_inodes(port));
    if pids.is_empty() {
        bail!("port {port} is in use but no owning process was found (another user's process?)");
    }
    for &pid in &pids {
        log(&format!("port {port} held by pid {pid}: sending SIGTERM"));
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    if wait_free(port, Duration::from_secs(2)) {
        return Ok(());
    }
    for &pid in &pids {
        log(&format!("pid {pid} still alive: sending SIGKILL"));
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    if wait_free(port, Duration::from_secs(2)) {
        Ok(())
    } else {
        bail!("port {port} still in use after killing {pids:?}")
    }
}
