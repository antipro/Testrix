use std::net::SocketAddr;

use tracing::debug;
#[cfg(target_os = "windows")]
use tracing::warn;

use crate::model::ProcessInfo;

/// Resolves the local client process (PID + name) that initiated a TCP connection to the proxy.
///
/// Always skips the current Testrix process ID so the client socket is returned rather than the
/// proxy's own accepted socket.
pub fn resolve_client_process(peer_addr: SocketAddr, proxy_addr: SocketAddr) -> Option<ProcessInfo> {
    if !peer_addr.ip().is_loopback() {
        debug!(peer = %peer_addr, "skipping process lookup for non-loopback peer");
        return None;
    }
    let self_pid = std::process::id();
    let res = resolve_platform(peer_addr, proxy_addr, self_pid);
    match &res {
        Some(info) => {
            debug!(
                peer = %peer_addr,
                proxy = %proxy_addr,
                pid = info.pid,
                process = %info.name,
                "resolved client process"
            );
        }
        None => {
            debug!(
                peer = %peer_addr,
                proxy = %proxy_addr,
                self_pid,
                "could not resolve client process for connection"
            );
        }
    }
    res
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
    let pid = match peer_addr {
        SocketAddr::V4(_) => find_windows_tcp4_pid(peer_addr.port(), proxy_addr.port(), self_pid)
            .or_else(|| find_windows_tcp6_pid(peer_addr.port(), proxy_addr.port(), self_pid)),
        SocketAddr::V6(_) => find_windows_tcp6_pid(peer_addr.port(), proxy_addr.port(), self_pid)
            .or_else(|| find_windows_tcp4_pid(peer_addr.port(), proxy_addr.port(), self_pid)),
    }?;
    let (name, exe_path) = lookup_windows_process_name(pid);
    Some(ProcessInfo {
        pid,
        name,
        exe_path,
    })
}

#[cfg(target_os = "windows")]
fn query_extended_tcp_table(af: u32) -> Option<(Vec<u64>, usize)> {
    use windows_sys::Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR},
        NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_ALL},
    };

    let mut size: u32 = 0;
    // SAFETY: Passing null buffer queries the required byte size into `size`.
    let rc = unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            af,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    };
    if rc != ERROR_INSUFFICIENT_BUFFER && rc != NO_ERROR {
        warn!(af, rc, "GetExtendedTcpTable size query failed");
        return None;
    }

    for _ in 0..3 {
        let alloc_bytes = (size as usize).saturating_add(4096);
        let words = alloc_bytes.div_ceil(std::mem::size_of::<u64>());
        let mut buf: Vec<u64> = vec![0u64; words];
        let mut buf_size = (words * std::mem::size_of::<u64>()) as u32;

        // SAFETY: `buf` is 8-byte aligned and holds `buf_size` writable bytes.
        let status = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr().cast(),
                &mut buf_size,
                0,
                af,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if status == NO_ERROR {
            return Some((buf, buf_size as usize));
        }
        if status == ERROR_INSUFFICIENT_BUFFER {
            size = buf_size;
            continue;
        }
        warn!(af, status, "GetExtendedTcpTable fetch failed");
        return None;
    }
    warn!(af, "GetExtendedTcpTable exhausted buffer growth retries");
    None
}

#[cfg(target_os = "windows")]
fn find_windows_tcp4_pid(peer_port: u16, proxy_port: u16, self_pid: u32) -> Option<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
    };
    const AF_INET_U32: u32 = 2;

    let (buf, byte_len) = query_extended_tcp_table(AF_INET_U32)?;
    if byte_len < std::mem::size_of::<u32>() {
        return None;
    }
    let table_ptr = buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
    // SAFETY: `buf` is 8-byte aligned and `byte_len >= 4`.
    let count = unsafe { (*table_ptr).dwNumEntries as usize };
    // SAFETY: Compute offset of `table` array and verify bounds against `byte_len`.
    let rows_ptr = unsafe { std::ptr::addr_of!((*table_ptr).table).cast::<MIB_TCPROW_OWNER_PID>() };
    let header_bytes = rows_ptr as usize - buf.as_ptr() as usize;
    let max_rows = byte_len.saturating_sub(header_bytes) / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
    let n = count.min(max_rows);
    // SAFETY: `n` rows lie strictly within the allocated `buf`.
    let rows = unsafe { std::slice::from_raw_parts(rows_ptr, n) };

    for row in rows {
        let local_port = u16::from_be((row.dwLocalPort & 0xFFFF) as u16);
        let remote_port = u16::from_be((row.dwRemotePort & 0xFFFF) as u16);
        if local_port == peer_port
            && remote_port == proxy_port
            && row.dwOwningPid != 0
            && row.dwOwningPid != self_pid
        {
            return Some(row.dwOwningPid);
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn find_windows_tcp6_pid(peer_port: u16, proxy_port: u16, self_pid: u32) -> Option<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID,
    };
    const AF_INET6_U32: u32 = 23;

    let (buf, byte_len) = query_extended_tcp_table(AF_INET6_U32)?;
    if byte_len < std::mem::size_of::<u32>() {
        return None;
    }
    let table_ptr = buf.as_ptr().cast::<MIB_TCP6TABLE_OWNER_PID>();
    // SAFETY: `buf` is 8-byte aligned and `byte_len >= 4`.
    let count = unsafe { (*table_ptr).dwNumEntries as usize };
    // SAFETY: Compute offset of `table` array and verify bounds against `byte_len`.
    let rows_ptr = unsafe { std::ptr::addr_of!((*table_ptr).table).cast::<MIB_TCP6ROW_OWNER_PID>() };
    let header_bytes = rows_ptr as usize - buf.as_ptr() as usize;
    let max_rows = byte_len.saturating_sub(header_bytes) / std::mem::size_of::<MIB_TCP6ROW_OWNER_PID>();
    let n = count.min(max_rows);
    // SAFETY: `n` rows lie strictly within the allocated `buf`.
    let rows = unsafe { std::slice::from_raw_parts(rows_ptr, n) };

    for row in rows {
        let local_port = u16::from_be((row.dwLocalPort & 0xFFFF) as u16);
        let remote_port = u16::from_be((row.dwRemotePort & 0xFFFF) as u16);
        if local_port == peer_port
            && remote_port == proxy_port
            && row.dwOwningPid != 0
            && row.dwOwningPid != self_pid
        {
            return Some(row.dwOwningPid);
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn lookup_windows_process_name(pid: u32) -> (String, Option<String>) {
    use std::{
        collections::HashMap,
        path::Path,
        sync::{Mutex, OnceLock},
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        },
    };

    type PidCache = HashMap<u32, (Instant, String, Option<String>)>;
    static CACHE: OnceLock<Mutex<PidCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let now = Instant::now();

    if let Ok(guard) = cache.lock()
        && let Some((ts, name, exe)) = guard.get(&pid)
        && now.duration_since(*ts) < Duration::from_secs(15)
    {
        return (name.clone(), exe.clone());
    }

    // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` is safe for any PID and
    // returns null on failure; handle is closed via `CloseHandle`.
    let exe_path = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            debug!(pid, "OpenProcess returned null (access denied or process exited)");
            None
        } else {
            let mut wide = vec![0u16; 1024];
            let mut len = wide.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, 0, wide.as_mut_ptr(), &mut len);
            CloseHandle(handle);
            if ok != 0 && len > 0 {
                Some(String::from_utf16_lossy(&wide[..len as usize]))
            } else {
                debug!(pid, "QueryFullProcessImageNameW returned 0");
                None
            }
        }
    };

    let name = exe_path
        .as_deref()
        .and_then(|p| Path::new(p).file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 512 {
            guard.retain(|_, (ts, _, _)| now.duration_since(*ts) < Duration::from_secs(15));
        }
        guard.insert(pid, (now, name.clone(), exe_path.clone()));
    }

    (name, exe_path)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn resolve_platform(
    _peer_addr: SocketAddr,
    _proxy_addr: SocketAddr,
    _self_pid: u32,
) -> Option<ProcessInfo> {
    None
}
