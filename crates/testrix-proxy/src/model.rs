use std::{
    net::IpAddr,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::error::ProxyError;

/// Default local bind host for the explicit HTTP/HTTPS proxy.
pub const DEFAULT_BIND_HOST: &str = "127.0.0.1";
/// Default local bind port for the explicit HTTP/HTTPS proxy.
pub const DEFAULT_BIND_PORT: u16 = 8899;
/// Default local bind port for the optional SOCKS5 proxy listener.
pub const DEFAULT_SOCKS_PORT: u16 = 8898;
/// Default maximum captured body bytes per request or response side (2 MB).
pub const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Default maximum number of exchanges kept in memory inside the proxy view.
pub const DEFAULT_MAX_EXCHANGES: usize = 2000;

/// Returns the default directory (`~/.testrix/proxy`) for proxy config, Root CA, and backup state.
pub fn default_proxy_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".testrix")
        .join("proxy")
}

/// Returns default host bypass rules so localhost and SSL-pinned Apple system services stay reachable.
pub fn default_bypass_rules() -> Vec<String> {
    vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
        "*.local".to_string(),
        "*.icloud.com".to_string(),
        "*.apple.com".to_string(),
        "*.mzstatic.com".to_string(),
    ]
}

/// Persistent configuration for the local proxy server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyConfig {
    #[serde(default = "default_bind_host")]
    pub bind_host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_true")]
    pub socks_enabled: bool,
    #[serde(default = "default_socks_port")]
    pub socks_port: u16,
    #[serde(default = "default_bypass_rules")]
    pub bypass_rules: Vec<String>,
    #[serde(default = "default_true")]
    pub verify_upstream_tls: bool,
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: usize,
    #[serde(default)]
    pub auto_system_proxy: bool,
}

fn default_bind_host() -> String {
    DEFAULT_BIND_HOST.to_string()
}

const fn default_port() -> u16 {
    DEFAULT_BIND_PORT
}

const fn default_socks_port() -> u16 {
    DEFAULT_SOCKS_PORT
}

const fn default_true() -> bool {
    true
}

const fn default_max_body_bytes() -> usize {
    DEFAULT_MAX_BODY_BYTES
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            bind_host: default_bind_host(),
            port: default_port(),
            socks_enabled: true,
            socks_port: default_socks_port(),
            bypass_rules: default_bypass_rules(),
            verify_upstream_tls: true,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            auto_system_proxy: false,
        }
    }
}

impl ProxyConfig {
    pub fn config_path(proxy_dir: &Path) -> PathBuf {
        proxy_dir.join("config.yaml")
    }

    pub fn load(proxy_dir: &Path) -> Self {
        let path = Self::config_path(proxy_dir);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        match yaml_serde::from_str::<Self>(&raw) {
            Ok(mut cfg) => {
                if cfg.bind_host.trim().is_empty() {
                    cfg.bind_host = DEFAULT_BIND_HOST.to_string();
                }
                if cfg.max_body_bytes == 0 {
                    cfg.max_body_bytes = DEFAULT_MAX_BODY_BYTES;
                }
                cfg
            }
            Err(err) => {
                warn!(path = %path.display(), error = %err, "failed parsing proxy config; using defaults");
                Self::default()
            }
        }
    }

    pub fn save(&self, proxy_dir: &Path) -> Result<(), ProxyError> {
        std::fs::create_dir_all(proxy_dir).map_err(|source| ProxyError::Io {
            path: proxy_dir.display().to_string(),
            source,
        })?;
        let path = Self::config_path(proxy_dir);
        let yaml = yaml_serde::to_string(self).map_err(|err| ProxyError::Config(err.to_string()))?;
        let tmp_path = path.with_extension("yaml.tmp");
        std::fs::write(&tmp_path, yaml.as_bytes()).map_err(|source| ProxyError::Io {
            path: tmp_path.display().to_string(),
            source,
        })?;
        std::fs::rename(&tmp_path, &path).map_err(|source| {
            let _ = std::fs::remove_file(&tmp_path);
            ProxyError::Io {
                path: path.display().to_string(),
                source,
            }
        })?;
        Ok(())
    }

    pub fn listen_addr_display(&self) -> String {
        format!("{}:{}", self.bind_host.trim(), self.port)
    }
}

/// Identifying metadata for the local client process that opened a connection to the proxy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
}

impl ProcessInfo {
    pub fn display_label(&self) -> String {
        if self.name.is_empty() {
            format!("PID {}", self.pid)
        } else {
            format!("{} ({})", self.name, self.pid)
        }
    }

    pub fn group_key(&self) -> String {
        format!("{}:{}", self.pid, self.name)
    }
}

/// Single HTTP header preserving order and duplicate keys (e.g. multiple `Set-Cookie` headers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapturedHeader {
    pub name: String,
    pub value: String,
}

/// How the proxy handled an incoming connection/request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaptureKind {
    Http,
    HttpsMitm,
    TunnelBypass,
    WebSocket,
    TlsError,
}

impl CaptureKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Http => "HTTP",
            Self::HttpsMitm => "HTTPS",
            Self::TunnelBypass => "TUNNEL",
            Self::WebSocket => "WS",
            Self::TlsError => "TLS ERR",
        }
    }
}

/// High-level content category used to classify and filter captured exchanges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ContentCategory {
    Json,
    Xml,
    Html,
    Form,
    Text,
    Script,
    EventStream,
    WebSocket,
    Image,
    Binary,
    Tunnel,
    Other,
}

impl ContentCategory {
    pub const ALL: [Self; 12] = [
        Self::Json,
        Self::Xml,
        Self::Html,
        Self::Form,
        Self::Text,
        Self::Script,
        Self::EventStream,
        Self::WebSocket,
        Self::Image,
        Self::Binary,
        Self::Tunnel,
        Self::Other,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Json => "JSON",
            Self::Xml => "XML",
            Self::Html => "HTML",
            Self::Form => "Form",
            Self::Text => "Text",
            Self::Script => "JS/CSS",
            Self::EventStream => "SSE",
            Self::WebSocket => "WebSocket",
            Self::Image => "Image",
            Self::Binary => "Binary",
            Self::Tunnel => "Tunnel",
            Self::Other => "Other",
        }
    }
}

/// Decoded HTTP body payload stored alongside size/truncation metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapturedBody {
    /// Raw encoded byte count observed on the wire (may exceed captured bytes if truncated).
    pub wire_bytes: usize,
    /// Decoded/decompressed byte count actually retained in memory.
    pub decoded_bytes: usize,
    /// Whether the body exceeded `max_body_bytes` and was truncated during capture.
    pub truncated: bool,
    /// Whether the payload appears to be binary rather than UTF-8 text.
    pub is_binary: bool,
    /// Detected `Content-Encoding` header value if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_encoding: Option<String>,
    /// UTF-8 text representation (or hex preview for binary payloads).
    pub text: String,
    /// Pretty-printed text for syntax-highlighted viewing (e.g. indented JSON).
    pub pretty_text: String,
    /// Highlight language (`"json"`, `"html"`, `"yaml"`, `"javascript"`, `"text"`).
    pub language: String,
    /// Raw captured bytes (kept in memory for base64 HAR export of binary bodies).
    #[serde(default, skip_serializing)]
    pub raw_bytes: Vec<u8>,
}

/// Complete record of a single intercepted HTTP/HTTPS/WebSocket/Tunnel exchange.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapturedExchange {
    pub id: u64,
    pub started_at: DateTime<Utc>,
    pub kind: CaptureKind,
    pub method: String,
    pub scheme: String,
    pub host: String,
    pub path: String,
    pub url: String,
    pub http_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<ProcessInfo>,
    pub request_headers: Vec<CapturedHeader>,
    pub request_body: CapturedBody,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    pub reason: String,
    pub response_headers: Vec<CapturedHeader>,
    pub response_body: CapturedBody,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_content_type: Option<String>,
    pub category: ContentCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl CapturedExchange {
    pub fn process_label(&self) -> String {
        self.process
            .as_ref()
            .map(ProcessInfo::display_label)
            .unwrap_or_else(|| "Unknown".to_string())
    }

    pub fn process_name(&self) -> &str {
        self.process
            .as_ref()
            .map(|p| p.name.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown")
    }

    pub fn query_pairs(&self) -> Vec<(String, String)> {
        url::Url::parse(&self.url)
            .ok()
            .map(|u| {
                u.query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Real-time events emitted by a running proxy server toward the desktop UI.
#[derive(Debug, Clone)]
pub enum ProxyEvent {
    ExchangeUpdated(Box<CapturedExchange>),
    Error(String),
}

/// Matches hostnames/IPs against bypass rules (`localhost`, `*.example.com`, `.example.com`,
/// CIDR blocks like `192.168.0.0/16`, or `host:port`).
#[derive(Debug, Clone, Default)]
pub struct BypassMatcher {
    rules: Vec<BypassRule>,
}

#[derive(Debug, Clone)]
enum BypassRule {
    ExactHost {
        host: String,
        port: Option<u16>,
    },
    WildcardSuffix {
        suffix: String,
        port: Option<u16>,
    },
    Cidr {
        network: IpAddr,
        prefix: u8,
    },
}

impl BypassMatcher {
    pub fn new(raw_rules: &[String]) -> Self {
        let mut rules = Vec::new();
        for raw in raw_rules {
            let trimmed = raw.trim().to_ascii_lowercase();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((ip_part, prefix_part)) = trimmed.split_once('/')
                && let Ok(network) = ip_part.trim().parse::<IpAddr>()
                && let Ok(prefix) = prefix_part.trim().parse::<u8>()
            {
                let max_prefix = if network.is_ipv4() { 32 } else { 128 };
                if prefix <= max_prefix {
                    rules.push(BypassRule::Cidr { network, prefix });
                }
                continue;
            }
            let (host_part, port) = split_host_and_optional_port(&trimmed);
            if let Some(suffix) = host_part.strip_prefix("*.") {
                if !suffix.is_empty() {
                    rules.push(BypassRule::WildcardSuffix {
                        suffix: suffix.to_string(),
                        port,
                    });
                }
            } else if let Some(suffix) = host_part.strip_prefix('.') {
                if !suffix.is_empty() {
                    rules.push(BypassRule::WildcardSuffix {
                        suffix: suffix.to_string(),
                        port,
                    });
                }
            } else if !host_part.is_empty() {
                rules.push(BypassRule::ExactHost {
                    host: host_part.to_string(),
                    port,
                });
            }
        }
        Self { rules }
    }

    pub fn should_bypass(&self, host: &str, port: u16) -> bool {
        let clean = host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        let parsed_ip = clean.parse::<IpAddr>().ok();

        for rule in &self.rules {
            match rule {
                BypassRule::ExactHost {
                    host: rule_host,
                    port: rule_port,
                } => {
                    if rule_port.is_none_or(|p| p == port) && clean == *rule_host {
                        return true;
                    }
                }
                BypassRule::WildcardSuffix {
                    suffix,
                    port: rule_port,
                } => {
                    if rule_port.is_none_or(|p| p == port)
                        && (clean == *suffix
                            || clean
                                .strip_suffix(suffix.as_str())
                                .is_some_and(|prefix| prefix.ends_with('.')))
                    {
                        return true;
                    }
                }
                BypassRule::Cidr { network, prefix } => {
                    if let Some(ip) = parsed_ip
                        && ip_in_cidr(ip, *network, *prefix)
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn rules_count(&self) -> usize {
        self.rules.len()
    }
}

fn split_host_and_optional_port(input: &str) -> (&str, Option<u16>) {
    if let Some(rest) = input.strip_prefix('[')
        && let Some((ipv6, after)) = rest.split_once(']')
    {
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok());
        return (ipv6, port);
    }
    if input.matches(':').count() == 1
        && let Some((host, port_str)) = input.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        return (host, Some(port));
    }
    (input, None)
}

fn ip_in_cidr(ip: IpAddr, network: IpAddr, prefix: u8) -> bool {
    match (ip, network) {
        (IpAddr::V4(ip4), IpAddr::V4(net4)) => {
            if prefix == 0 {
                return true;
            }
            let mask = u32::MAX << (32 - u32::from(prefix));
            (u32::from(ip4) & mask) == (u32::from(net4) & mask)
        }
        (IpAddr::V6(ip6), IpAddr::V6(net6)) => {
            if prefix == 0 {
                return true;
            }
            let mask = u128::MAX << (128 - u32::from(prefix));
            (u128::from(ip6) & mask) == (u128::from(net6) & mask)
        }
        _ => false,
    }
}
