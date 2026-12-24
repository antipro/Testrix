use std::{
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{error::ProxyError, model::default_proxy_dir};

const BACKUP_FILE: &str = "system_proxy_backup.json";

static ACTIVE_PROXY_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static PANIC_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();

/// Registers the proxy directory for emergency cleanup and installs a panic hook that
/// restores OS system proxy settings if any thread panics while system proxy is active.
pub fn install_exit_cleanup_hooks(proxy_dir: &Path) {
    let slot = ACTIVE_PROXY_DIR.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(proxy_dir.to_path_buf());
    }

    PANIC_HOOK_INSTALLED.get_or_init(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = restore_global_system_proxy_now();
            prev(info);
        }));
    });
}

/// Synchronously restores any active/leftover OS system proxy using the registered proxy directory
/// (or the default `~/.testrix/proxy` directory). Safe to call multiple times (idempotent).
pub fn restore_global_system_proxy_now() -> Result<bool, ProxyError> {
    let dir = ACTIVE_PROXY_DIR
        .get()
        .and_then(|m| m.lock().ok().and_then(|g| g.clone()))
        .unwrap_or_else(default_proxy_dir);
    let mut mgr = SystemProxyManager::new(&dir);
    mgr.recover_if_dirty()
}

/// Checks for and restores any leftover OS system proxy backup left behind by a crashed or
/// force-killed previous session. Intended to be called unconditionally on app startup.
pub fn recover_system_proxy_on_startup() -> Result<bool, ProxyError> {
    let dir = default_proxy_dir();
    install_exit_cleanup_hooks(&dir);
    let mut mgr = SystemProxyManager::new(&dir);
    mgr.recover_if_dirty()
}

/// Saved snapshot of the OS system proxy configuration prior to enabling Testrix proxy.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "platform", rename_all = "camelCase")]
enum ProxySnapshot {
    Macos {
        services: Vec<MacosServiceSnapshot>,
    },
    Windows {
        proxy_enable: Option<u32>,
        proxy_server: Option<String>,
        proxy_override: Option<String>,
    },
    LinuxGnome {
        mode: String,
        http_host: String,
        http_port: String,
        https_host: String,
        https_port: String,
        #[serde(default)]
        socks_host: String,
        #[serde(default)]
        socks_port: String,
        ignore_hosts: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MacosServiceSnapshot {
    service: String,
    http_enabled: bool,
    http_server: String,
    http_port: String,
    https_enabled: bool,
    https_server: String,
    https_port: String,
    #[serde(default)]
    socks_enabled: bool,
    #[serde(default)]
    socks_server: String,
    #[serde(default)]
    socks_port: String,
    bypass_domains: Vec<String>,
}

/// Applies and safely restores the OS HTTP/HTTPS system proxy settings with crash recovery.
pub struct SystemProxyManager {
    backup_path: PathBuf,
    active: bool,
}

impl SystemProxyManager {
    pub fn new(proxy_dir: &Path) -> Self {
        let backup_path = proxy_dir.join(BACKUP_FILE);
        Self {
            backup_path,
            active: false,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn has_pending_recovery(&self) -> bool {
        self.backup_path.is_file()
    }

    /// Restores any leftover system proxy snapshot created by a crashed prior Testrix session.
    pub fn recover_if_dirty(&mut self) -> Result<bool, ProxyError> {
        if !self.backup_path.is_file() {
            return Ok(false);
        }
        info!(path = %self.backup_path.display(), "restoring leftover system proxy backup from previous session");
        self.restore()?;
        Ok(true)
    }

    /// Enables the OS HTTP/HTTPS (and optional SOCKS5) proxy pointing to `host` and persists
    /// the previous snapshot.
    pub fn enable(
        &mut self,
        host: &str,
        port: u16,
        socks_port: Option<u16>,
        bypass_rules: &[String],
    ) -> Result<(), ProxyError> {
        if let Some(parent) = self.backup_path.parent() {
            install_exit_cleanup_hooks(parent);
        }
        if !self.backup_path.is_file() {
            let snapshot = capture_snapshot()?;
            if let Some(parent) = self.backup_path.parent() {
                std::fs::create_dir_all(parent).map_err(|source| ProxyError::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
            let json = serde_json::to_string_pretty(&snapshot)
                .map_err(|err| ProxyError::SystemProxy(err.to_string()))?;
            std::fs::write(&self.backup_path, json.as_bytes()).map_err(|source| ProxyError::Io {
                path: self.backup_path.display().to_string(),
                source,
            })?;
        }

        apply_proxy(host, port, socks_port, bypass_rules)?;
        self.active = true;
        Ok(())
    }

    /// Restores the OS HTTP/HTTPS proxy back to the saved snapshot and removes the backup marker.
    pub fn restore(&mut self) -> Result<(), ProxyError> {
        if !self.backup_path.is_file() {
            self.active = false;
            return Ok(());
        }
        let raw = std::fs::read_to_string(&self.backup_path).map_err(|source| ProxyError::Io {
            path: self.backup_path.display().to_string(),
            source,
        })?;
        let snapshot: ProxySnapshot = serde_json::from_str(&raw)
            .map_err(|err| ProxyError::SystemProxy(format!("corrupted proxy backup: {err}")))?;
        restore_snapshot(&snapshot)?;
        let _ = std::fs::remove_file(&self.backup_path);
        self.active = false;
        Ok(())
    }
}

impl Drop for SystemProxyManager {
    fn drop(&mut self) {
        if self.active
            && let Err(err) = self.restore()
        {
            warn!(error = %err, "failed restoring system proxy on drop");
        }
    }
}

#[cfg(target_os = "macos")]
fn capture_snapshot() -> Result<ProxySnapshot, ProxyError> {
    let services = list_macos_services()?;
    let mut snapshots = Vec::new();
    for service in services {
        let http = query_macos_web_proxy(&service, "-getwebproxy");
        let https = query_macos_web_proxy(&service, "-getsecurewebproxy");
        let socks = query_macos_web_proxy(&service, "-getsocksfirewallproxy");
        let bypass_domains = query_macos_bypass_domains(&service);
        snapshots.push(MacosServiceSnapshot {
            service,
            http_enabled: http.0,
            http_server: http.1,
            http_port: http.2,
            https_enabled: https.0,
            https_server: https.1,
            https_port: https.2,
            socks_enabled: socks.0,
            socks_server: socks.1,
            socks_port: socks.2,
            bypass_domains,
        });
    }
    Ok(ProxySnapshot::Macos {
        services: snapshots,
    })
}

#[cfg(target_os = "macos")]
fn apply_proxy(
    host: &str,
    port: u16,
    socks_port: Option<u16>,
    bypass_rules: &[String],
) -> Result<(), ProxyError> {
    let services = list_macos_services()?;
    if services.is_empty() {
        return Err(ProxyError::SystemProxy(
            "no active macOS network services found".to_string(),
        ));
    }
    let port_str = port.to_string();
    let socks_port_str = socks_port.map(|p| p.to_string());
    let mut applied_any = false;
    let mut last_err = None;
    for service in services {
        let r1 = run_networksetup(&["-setwebproxy", &service, host, &port_str]);
        let r2 = run_networksetup(&["-setwebproxystate", &service, "on"]);
        let r3 = run_networksetup(&["-setsecurewebproxy", &service, host, &port_str]);
        let r4 = run_networksetup(&["-setsecurewebproxystate", &service, "on"]);
        if let Some(ref sp) = socks_port_str {
            let _ = run_networksetup(&["-setsocksfirewallproxy", &service, host, sp]);
            let _ = run_networksetup(&["-setsocksfirewallproxystate", &service, "on"]);
        } else {
            // Disable any pre-existing SOCKS5 proxy (e.g. Clash/Surge on 127.0.0.1:7890) while
            // Testrix is active, because Chrome on macOS prefers SOCKS over HTTP/HTTPS proxies.
            // The exact previous SOCKS setting is captured and restored on stop/exit.
            let _ = run_networksetup(&["-setsocksfirewallproxystate", &service, "off"]);
        }
        let mut bypass_args = vec!["-setproxybypassdomains".to_string(), service];
        let cleaned_bypass: Vec<String> = bypass_rules
            .iter()
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .collect();
        if cleaned_bypass.is_empty() {
            bypass_args.push("Empty".to_string());
        } else {
            bypass_args.extend(cleaned_bypass);
        }
        let bypass_refs: Vec<&str> = bypass_args.iter().map(String::as_str).collect();
        let r5 = run_networksetup(&bypass_refs);

        if let Err(err) = r1.and(r2).and(r3).and(r4).and(r5) {
            last_err = Some(err);
        } else {
            applied_any = true;
        }
    }
    if applied_any {
        Ok(())
    } else {
        Err(last_err.unwrap_or_else(|| ProxyError::SystemProxy("failed setting macOS proxy".into())))
    }
}

#[cfg(target_os = "macos")]
fn restore_snapshot(snapshot: &ProxySnapshot) -> Result<(), ProxyError> {
    let ProxySnapshot::Macos { services } = snapshot else {
        return Ok(());
    };
    let mut first_err = None;
    for svc in services {
        if svc.http_enabled && !svc.http_server.is_empty() && !svc.http_port.is_empty() {
            let _ = run_networksetup(&["-setwebproxy", &svc.service, &svc.http_server, &svc.http_port]);
            if let Err(err) = run_networksetup(&["-setwebproxystate", &svc.service, "on"]) {
                first_err.get_or_insert(err);
            }
        } else if let Err(err) = run_networksetup(&["-setwebproxystate", &svc.service, "off"]) {
            first_err.get_or_insert(err);
        }

        if svc.https_enabled && !svc.https_server.is_empty() && !svc.https_port.is_empty() {
            let _ = run_networksetup(&[
                "-setsecurewebproxy",
                &svc.service,
                &svc.https_server,
                &svc.https_port,
            ]);
            if let Err(err) = run_networksetup(&["-setsecurewebproxystate", &svc.service, "on"]) {
                first_err.get_or_insert(err);
            }
        } else if let Err(err) = run_networksetup(&["-setsecurewebproxystate", &svc.service, "off"])
        {
            first_err.get_or_insert(err);
        }

        if svc.socks_enabled && !svc.socks_server.is_empty() && !svc.socks_port.is_empty() {
            let _ = run_networksetup(&[
                "-setsocksfirewallproxy",
                &svc.service,
                &svc.socks_server,
                &svc.socks_port,
            ]);
            if let Err(err) =
                run_networksetup(&["-setsocksfirewallproxystate", &svc.service, "on"])
            {
                first_err.get_or_insert(err);
            }
        } else if let Err(err) =
            run_networksetup(&["-setsocksfirewallproxystate", &svc.service, "off"])
        {
            first_err.get_or_insert(err);
        }

        let mut bypass_args = vec!["-setproxybypassdomains".to_string(), svc.service.clone()];
        if svc.bypass_domains.is_empty() {
            bypass_args.push("Empty".to_string());
        } else {
            bypass_args.extend(svc.bypass_domains.iter().cloned());
        }
        let bypass_refs: Vec<&str> = bypass_args.iter().map(String::as_str).collect();
        let _ = run_networksetup(&bypass_refs);
    }
    if let Some(err) = first_err {
        Err(err)
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn list_macos_services() -> Result<Vec<String>, ProxyError> {
    let out = std::process::Command::new("networksetup")
        .arg("-listallnetworkservices")
        .output()
        .map_err(|err| ProxyError::SystemProxy(format!("networksetup failed: {err}")))?;
    if !out.status.success() {
        return Err(ProxyError::SystemProxy(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let services = text
        .lines()
        .skip(1)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('*'))
        .map(str::to_string)
        .collect();
    Ok(services)
}

#[cfg(target_os = "macos")]
fn query_macos_web_proxy(service: &str, flag: &str) -> (bool, String, String) {
    let Ok(out) = std::process::Command::new("networksetup")
        .args([flag, service])
        .output()
    else {
        return (false, String::new(), String::new());
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut enabled = false;
    let mut server = String::new();
    let mut port = String::new();
    for line in text.lines() {
        if let Some(val) = line.strip_prefix("Enabled:") {
            enabled = val.trim().eq_ignore_ascii_case("yes");
        } else if let Some(val) = line.strip_prefix("Server:") {
            server = val.trim().to_string();
        } else if let Some(val) = line.strip_prefix("Port:") {
            port = val.trim().to_string();
        }
    }
    (enabled, server, port)
}

#[cfg(target_os = "macos")]
fn query_macos_bypass_domains(service: &str) -> Vec<String> {
    let Ok(out) = std::process::Command::new("networksetup")
        .args(["-getproxybypassdomains", service])
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    if text.contains("There aren't any bypass domains") {
        return Vec::new();
    }
    text.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(target_os = "macos")]
fn run_networksetup(args: &[&str]) -> Result<(), ProxyError> {
    let out = std::process::Command::new("networksetup")
        .args(args)
        .output()
        .map_err(|err| ProxyError::SystemProxy(format!("networksetup failed: {err}")))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(ProxyError::SystemProxy(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

#[cfg(target_os = "windows")]
const WIN_INET_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";

#[cfg(target_os = "windows")]
fn capture_snapshot() -> Result<ProxySnapshot, ProxyError> {
    let proxy_enable = reg_query_value(WIN_INET_KEY, "ProxyEnable")
        .and_then(|s| s.strip_prefix("0x").and_then(|h| u32::from_str_radix(h, 16).ok()).or_else(|| s.parse::<u32>().ok()));
    let proxy_server = reg_query_value(WIN_INET_KEY, "ProxyServer");
    let proxy_override = reg_query_value(WIN_INET_KEY, "ProxyOverride");
    Ok(ProxySnapshot::Windows {
        proxy_enable,
        proxy_server,
        proxy_override,
    })
}

#[cfg(target_os = "windows")]
fn apply_proxy(
    host: &str,
    port: u16,
    socks_port: Option<u16>,
    bypass_rules: &[String],
) -> Result<(), ProxyError> {
    let server = if let Some(sp) = socks_port {
        format!("http={host}:{port};https={host}:{port};socks={host}:{sp}")
    } else {
        format!("{host}:{port}")
    };
    let mut override_parts: Vec<String> = bypass_rules
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    override_parts.push("<local>".to_string());
    let override_val = override_parts.join(";");

    reg_add_value(WIN_INET_KEY, "ProxyServer", "REG_SZ", &server)?;
    reg_add_value(WIN_INET_KEY, "ProxyOverride", "REG_SZ", &override_val)?;
    reg_add_value(WIN_INET_KEY, "ProxyEnable", "REG_DWORD", "1")?;
    notify_wininet_proxy_changed();
    Ok(())
}

#[cfg(target_os = "windows")]
fn restore_snapshot(snapshot: &ProxySnapshot) -> Result<(), ProxyError> {
    let ProxySnapshot::Windows {
        proxy_enable,
        proxy_server,
        proxy_override,
    } = snapshot
    else {
        return Ok(());
    };

    if let Some(server) = proxy_server {
        let _ = reg_add_value(WIN_INET_KEY, "ProxyServer", "REG_SZ", server);
    } else {
        let _ = reg_delete_value(WIN_INET_KEY, "ProxyServer");
    }
    if let Some(ov) = proxy_override {
        let _ = reg_add_value(WIN_INET_KEY, "ProxyOverride", "REG_SZ", ov);
    } else {
        let _ = reg_delete_value(WIN_INET_KEY, "ProxyOverride");
    }
    let enable_val = proxy_enable.unwrap_or(0).to_string();
    reg_add_value(WIN_INET_KEY, "ProxyEnable", "REG_DWORD", &enable_val)?;
    notify_wininet_proxy_changed();
    Ok(())
}

#[cfg(target_os = "windows")]
fn reg_query_value(key: &str, name: &str) -> Option<String> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("reg")
        .args(["query", key, "/v", name])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with(name) {
            let parts: Vec<&str> = trimmed.splitn(3, |c: char| c.is_whitespace()).collect();
            if parts.len() == 3 {
                return Some(parts[2].trim().to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn reg_add_value(key: &str, name: &str, ty: &str, value: &str) -> Result<(), ProxyError> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("reg")
        .args(["add", key, "/v", name, "/t", ty, "/d", value, "/f"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| ProxyError::SystemProxy(format!("reg add failed: {err}")))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(ProxyError::SystemProxy(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

#[cfg(target_os = "windows")]
fn reg_delete_value(key: &str, name: &str) -> Result<(), ProxyError> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("reg")
        .args(["delete", key, "/v", name, "/f"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| ProxyError::SystemProxy(format!("reg delete failed: {err}")))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(ProxyError::SystemProxy(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

#[cfg(target_os = "windows")]
fn notify_wininet_proxy_changed() {
    use windows_sys::Win32::Networking::WinInet::{
        INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED, InternetSetOptionW,
    };
    // SAFETY: Passing null buffer with length 0 is the documented WinInet refresh call.
    unsafe {
        InternetSetOptionW(std::ptr::null_mut(), INTERNET_OPTION_SETTINGS_CHANGED, std::ptr::null(), 0);
        InternetSetOptionW(std::ptr::null_mut(), INTERNET_OPTION_REFRESH, std::ptr::null(), 0);
    }
}

#[cfg(target_os = "linux")]
fn capture_snapshot() -> Result<ProxySnapshot, ProxyError> {
    Ok(ProxySnapshot::LinuxGnome {
        mode: gsettings_get("org.gnome.system.proxy", "mode")?,
        http_host: gsettings_get("org.gnome.system.proxy.http", "host").unwrap_or_default(),
        http_port: gsettings_get("org.gnome.system.proxy.http", "port").unwrap_or_else(|_| "0".into()),
        https_host: gsettings_get("org.gnome.system.proxy.https", "host").unwrap_or_default(),
        https_port: gsettings_get("org.gnome.system.proxy.https", "port").unwrap_or_else(|_| "0".into()),
        socks_host: gsettings_get("org.gnome.system.proxy.socks", "host").unwrap_or_default(),
        socks_port: gsettings_get("org.gnome.system.proxy.socks", "port").unwrap_or_else(|_| "0".into()),
        ignore_hosts: gsettings_get("org.gnome.system.proxy", "ignore-hosts")
            .unwrap_or_else(|_| "['localhost', '127.0.0.0/8', '::1']".into()),
    })
}

#[cfg(target_os = "linux")]
fn apply_proxy(
    host: &str,
    port: u16,
    socks_port: Option<u16>,
    bypass_rules: &[String],
) -> Result<(), ProxyError> {
    let port_str = port.to_string();
    let ignore_list: Vec<String> = bypass_rules
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| format!("'{}'", s.replace('\'', "")))
        .collect();
    let ignore_hosts = format!("[{}]", ignore_list.join(", "));
    gsettings_set("org.gnome.system.proxy.http", "host", host)?;
    gsettings_set("org.gnome.system.proxy.http", "port", &port_str)?;
    gsettings_set("org.gnome.system.proxy.https", "host", host)?;
    gsettings_set("org.gnome.system.proxy.https", "port", &port_str)?;
    if let Some(sp) = socks_port {
        let _ = gsettings_set("org.gnome.system.proxy.socks", "host", host);
        let _ = gsettings_set("org.gnome.system.proxy.socks", "port", &sp.to_string());
    } else {
        let _ = gsettings_set("org.gnome.system.proxy.socks", "host", "");
        let _ = gsettings_set("org.gnome.system.proxy.socks", "port", "0");
    }
    gsettings_set("org.gnome.system.proxy", "ignore-hosts", &ignore_hosts)?;
    gsettings_set("org.gnome.system.proxy", "mode", "manual")?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn restore_snapshot(snapshot: &ProxySnapshot) -> Result<(), ProxyError> {
    let ProxySnapshot::LinuxGnome {
        mode,
        http_host,
        http_port,
        https_host,
        https_port,
        socks_host,
        socks_port,
        ignore_hosts,
    } = snapshot
    else {
        return Ok(());
    };
    let _ = gsettings_set("org.gnome.system.proxy.http", "host", http_host.trim_matches('\''));
    let _ = gsettings_set("org.gnome.system.proxy.http", "port", http_port);
    let _ = gsettings_set("org.gnome.system.proxy.https", "host", https_host.trim_matches('\''));
    let _ = gsettings_set("org.gnome.system.proxy.https", "port", https_port);
    if !socks_port.is_empty() {
        let _ = gsettings_set("org.gnome.system.proxy.socks", "host", socks_host.trim_matches('\''));
        let _ = gsettings_set("org.gnome.system.proxy.socks", "port", socks_port);
    }
    let _ = gsettings_set("org.gnome.system.proxy", "ignore-hosts", ignore_hosts);
    gsettings_set("org.gnome.system.proxy", "mode", mode.trim_matches('\''))
}

#[cfg(target_os = "linux")]
fn gsettings_get(schema: &str, key: &str) -> Result<String, ProxyError> {
    let out = std::process::Command::new("gsettings")
        .args(["get", schema, key])
        .output()
        .map_err(|err| ProxyError::SystemProxy(format!("gsettings failed: {err}")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(ProxyError::SystemProxy(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

#[cfg(target_os = "linux")]
fn gsettings_set(schema: &str, key: &str, value: &str) -> Result<(), ProxyError> {
    let out = std::process::Command::new("gsettings")
        .args(["set", schema, key, value])
        .output()
        .map_err(|err| ProxyError::SystemProxy(format!("gsettings failed: {err}")))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(ProxyError::SystemProxy(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn capture_snapshot() -> Result<ProxySnapshot, ProxyError> {
    Err(ProxyError::SystemProxy(
        "system proxy configuration is not supported on this OS".to_string(),
    ))
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn apply_proxy(
    _host: &str,
    _port: u16,
    _socks_port: Option<u16>,
    _bypass_rules: &[String],
) -> Result<(), ProxyError> {
    Err(ProxyError::SystemProxy(
        "system proxy configuration is not supported on this OS".to_string(),
    ))
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn restore_snapshot(_snapshot: &ProxySnapshot) -> Result<(), ProxyError> {
    Ok(())
}
