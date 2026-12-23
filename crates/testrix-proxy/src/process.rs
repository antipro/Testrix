use std::net::SocketAddr;

use crate::model::ProcessInfo;

/// Resolves the local client process (PID + name) that initiated a TCP connection to the proxy.
///
/// Always skips the current Testrix process ID so the client socket is returned rather than the
/// proxy's own accepted socket.
pub fn resolve_client_process(peer_addr: SocketAddr, proxy_addr: SocketAddr) -> Option<ProcessInfo> {
    if !peer_addr.ip().is_loopback() {
        return None;
    }
    let self_pid = std::process::id();
    resolve_platform(peer_addr, proxy_addr, self_pid)
}

#[cfg(target_os = "macos")]
fn resolve_platform(
    peer_addr: SocketAddr,
    _proxy_addr: SocketAddr,
    self_pid: u32,
) -> Option<ProcessInfo> {
    use std::process::Command;

    let port_spec = format!("-iTCP:{}", peer_addr.port());
    let output = Command::new("lsof")
        .args(["-n", "-P", &port_spec, "-sTCP:ESTABLISHED", "-F", "pc"])
        .output()
        .ok()?;
    if !output.status.success() && output.stdout.is_empty() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut current_pid: Option<u32> = None;
    let mut current_name: Option<String> = None;

    for line in stdout.lines() {
        if let Some(pid_str) = line.strip_prefix('p') {
            if let Some(pid) = current_pid.take()
                && pid != self_pid
            {
                return Some(ProcessInfo {
                    pid,
                    name: current_name.take().unwrap_or_default(),
                    exe_path: None,
                });
            }
            current_pid = pid_str.parse::<u32>().ok();
            current_name = None;
        } else if let Some(cmd) = line.strip_prefix('c') {
            current_name = Some(cmd.to_string());
        }
    }

    if let Some(pid) = current_pid
        && pid != self_pid
    {
        return Some(ProcessInfo {
            pid,
            name: current_name.unwrap_or_default(),
            exe_path: None,
        });
    }
    None
}

#[cfg(target_os = "linux")]
fn resolve_platform(
    peer_addr: SocketAddr,
    proxy_addr: SocketAddr,
    self_pid: u32,
) -> Option<ProcessInfo> {
    let target_inode = find_linux_socket_inode(peer_addr, proxy_addr)?;
    let proc_dir = std::fs::read_dir("/proc").ok()?;
    let needle = format!("socket:[{target_inode}]");

    for entry in proc_dir.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = std::fs::read_dir(fd_dir) else {
            continue;
        };
        let matched = fds.flatten().any(|fd| {
            std::fs::read_link(fd.path())
                .map(|target| target.to_string_lossy() == needle)
                .unwrap_or(false)
        });
        if matched {
            let name = std::fs::read_to_string(entry.path().join("comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let exe_path = std::fs::read_link(entry.path().join("exe"))
                .ok()
                .map(|p| p.display().to_string());
            return Some(ProcessInfo {
                pid,
                name,
                exe_path,
            });
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn find_linux_socket_inode(peer_addr: SocketAddr, proxy_addr: SocketAddr) -> Option<u64> {
    let files = match peer_addr {
        SocketAddr::V4(_) => ["/proc/net/tcp", "/proc/net/tcp6"],
        SocketAddr::V6(_) => ["/proc/net/tcp6", "/proc/net/tcp"],
    };
    let peer_port_hex = format!("{:04X}", peer_addr.port());
    let proxy_port_hex = format!("{:04X}", proxy_addr.port());

    for file in files {
        let Ok(contents) = std::fs::read_to_string(file) else {
            continue;
        };
        for line in contents.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 10 {
                continue;
            }
            // Match client socket row: local_port == peer_addr.port && remote_port == proxy_addr.port.
            let local_matches = cols[1]
                .rsplit_once(':')
                .is_some_and(|(_, p)| p.eq_ignore_ascii_case(&peer_port_hex));
            let remote_matches = cols[2]
                .rsplit_once(':')
                .is_some_and(|(_, p)| p.eq_ignore_ascii_case(&proxy_port_hex));
            if local_matches
                && remote_matches
                && let Ok(inode) = cols[9].parse::<u64>()
                && inode != 0
            {
                return Some(inode);
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn resolve_platform(
    peer_addr: SocketAddr,
    proxy_addr: SocketAddr,
    self_pid: u32,
) -> Option<ProcessInfo> {
    use std::{os::windows::process::CommandExt as _, process::Command};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut cmd = Command::new("netstat");
    cmd.args(["-ano", "-p", "tcp"])
        .creation_flags(CREATE_NO_WINDOW);
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }

    let peer_suffix = format!(":{}", peer_addr.port());
    let proxy_suffix = format!(":{}", proxy_addr.port());
    let stdout = String::from_utf8_lossy(&output.stdout);

    let mut matched_pid: Option<u32> = None;
    for line in stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 {
            continue;
        }
        if cols[1].ends_with(&peer_suffix) && cols[2].ends_with(&proxy_suffix) {
            if let Ok(pid) = cols[4].parse::<u32>()
                && pid != self_pid
                && pid != 0
            {
                matched_pid = Some(pid);
                break;
            }
        }
    }

    let pid = matched_pid?;
    let mut name_cmd = Command::new("tasklist");
    name_cmd
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW);
    let name = name_cmd
        .output()
        .ok()
        .and_then(|out| {
            let line = String::from_utf8_lossy(&out.stdout).lines().next()?.to_string();
            let first = line.split(',').next()?;
            let trimmed = first.trim().trim_matches('"');
            if trimmed.is_empty() || trimmed.starts_with("INFO:") {
                None
            } else {
                Some(trimmed.to_string())
            }
        })
        .unwrap_or_default();

    Some(ProcessInfo {
        pid,
        name,
        exe_path: None,
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn resolve_platform(
    _peer_addr: SocketAddr,
    _proxy_addr: SocketAddr,
    _self_pid: u32,
) -> Option<ProcessInfo> {
    None
}
