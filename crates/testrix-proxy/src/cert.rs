use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType,
};
use rustls::{ServerConfig, pki_types::{CertificateDer, PrivateKeyDer}};
#[cfg(target_os = "windows")]
use sha1::Sha1;
use sha2::{Digest as _, Sha256};
use tracing::debug;

use crate::error::ProxyError;

const CA_CERT_FILE: &str = "ca.pem";
const CA_KEY_FILE: &str = "ca-key.pem";
const CA_COMMON_NAME: &str = "Testrix Local Proxy CA";
const CA_ORG_NAME: &str = "Testrix";
const MAX_LEAF_CACHE_ENTRIES: usize = 512;

/// Status and metadata summary of the local MITM Root CA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaStatus {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub sha256_fingerprint: String,
    pub trusted_in_os: bool,
}

/// Manages the persistent Testrix Root CA and dynamically signs per-host TLS leaf certificates.
pub struct CaManager {
    proxy_dir: PathBuf,
    ca_cert_pem: Mutex<String>,
    ca_cert_der: Mutex<Vec<u8>>,
    ca_key_pem: Mutex<String>,
    leaf_cache: Mutex<LeafCertCache>,
}

struct LeafCertCache {
    map: HashMap<String, Arc<ServerConfig>>,
    order: VecDeque<String>,
}

impl LeafCertCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, host: &str) -> Option<Arc<ServerConfig>> {
        self.map.get(host).cloned()
    }

    fn insert(&mut self, host: String, cfg: Arc<ServerConfig>) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) = self.map.entry(host.clone())
        {
            entry.insert(cfg);
            return;
        }
        while self.order.len() >= MAX_LEAF_CACHE_ENTRIES {
            if let Some(evicted) = self.order.pop_front() {
                self.map.remove(&evicted);
            }
        }
        self.order.push_back(host.clone());
        self.map.insert(host, cfg);
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

impl CaManager {
    /// Loads the persisted Root CA from `proxy_dir`, generating a fresh one if absent.
    pub fn load_or_generate(proxy_dir: PathBuf) -> Result<Self, ProxyError> {
        std::fs::create_dir_all(&proxy_dir).map_err(|source| ProxyError::Io {
            path: proxy_dir.display().to_string(),
            source,
        })?;
        let cert_path = proxy_dir.join(CA_CERT_FILE);
        let key_path = proxy_dir.join(CA_KEY_FILE);

        let (cert_pem, key_pem, cert_der) = if cert_path.is_file() && key_path.is_file() {
            let cert_pem = std::fs::read_to_string(&cert_path).map_err(|source| ProxyError::Io {
                path: cert_path.display().to_string(),
                source,
            })?;
            let key_pem = std::fs::read_to_string(&key_path).map_err(|source| ProxyError::Io {
                path: key_path.display().to_string(),
                source,
            })?;
            // Validate both key and cert parse cleanly; fail with clear error if corrupted.
            let _ = KeyPair::from_pem(&key_pem)
                .map_err(|err| ProxyError::Certificate(format!("invalid CA private key: {err}")))?;
            let der = parse_first_cert_der(&cert_pem)?;
            (cert_pem, key_pem, der)
        } else {
            let (cert_pem, key_pem, der) = generate_root_ca()?;
            write_ca_files(&cert_path, &key_path, &cert_pem, &key_pem)?;
            (cert_pem, key_pem, der)
        };

        Ok(Self {
            proxy_dir,
            ca_cert_pem: Mutex::new(cert_pem),
            ca_cert_der: Mutex::new(cert_der),
            ca_key_pem: Mutex::new(key_pem),
            leaf_cache: Mutex::new(LeafCertCache::new()),
        })
    }

    pub fn cert_path(&self) -> PathBuf {
        self.proxy_dir.join(CA_CERT_FILE)
    }

    pub fn key_path(&self) -> PathBuf {
        self.proxy_dir.join(CA_KEY_FILE)
    }

    pub fn cert_pem(&self) -> String {
        self.ca_cert_pem
            .lock()
            .expect("ca_cert_pem lock poisoned")
            .clone()
    }

    pub fn cert_der(&self) -> Vec<u8> {
        self.ca_cert_der
            .lock()
            .expect("ca_cert_der lock poisoned")
            .clone()
    }

    pub fn sha256_fingerprint(&self) -> String {
        let der = self.cert_der();
        let digest = Sha256::digest(&der);
        digest
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":")
    }

    pub fn status(&self) -> CaStatus {
        let fingerprint = self.sha256_fingerprint();
        let trusted_in_os = is_ca_trusted_in_os(&self.cert_path(), &fingerprint);
        CaStatus {
            cert_path: self.cert_path(),
            key_path: self.key_path(),
            sha256_fingerprint: fingerprint,
            trusted_in_os,
        }
    }

    /// Generates and persists a brand-new Root CA, clearing all cached leaf certificates.
    pub fn regenerate(&self) -> Result<CaStatus, ProxyError> {
        let (cert_pem, key_pem, cert_der) = generate_root_ca()?;
        write_ca_files(&self.cert_path(), &self.key_path(), &cert_pem, &key_pem)?;
        *self.ca_cert_pem.lock().expect("ca_cert_pem lock poisoned") = cert_pem;
        *self.ca_cert_der.lock().expect("ca_cert_der lock poisoned") = cert_der;
        *self.ca_key_pem.lock().expect("ca_key_pem lock poisoned") = key_pem;
        self.leaf_cache.lock().expect("leaf_cache lock poisoned").clear();
        Ok(self.status())
    }

    /// Copies the Root CA PEM certificate to a user-chosen path.
    pub fn export_pem(&self, dest: &Path) -> Result<(), ProxyError> {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|source| ProxyError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        std::fs::write(dest, self.cert_pem().as_bytes()).map_err(|source| ProxyError::Io {
            path: dest.display().to_string(),
            source,
        })
    }

    /// Returns a cached or freshly signed `rustls::ServerConfig` for `host` (DNS name or IP).
    pub fn server_config_for_host(&self, host: &str) -> Result<Arc<ServerConfig>, ProxyError> {
        self.server_config_for_hosts(host, None)
    }

    /// Returns a cached or freshly signed `rustls::ServerConfig` covering `primary_host`
    /// and an optional TLS `ClientHello` SNI hostname (e.g. when a client sends `CONNECT <ip>:443`
    /// with a domain SNI inside `ClientHello`).
    pub fn server_config_for_hosts(
        &self,
        primary_host: &str,
        sni_host: Option<&str>,
    ) -> Result<Arc<ServerConfig>, ProxyError> {
        let normalized = normalize_host_for_san(primary_host);
        let normalized_sni = sni_host
            .map(normalize_host_for_san)
            .filter(|s| !s.is_empty() && s != &normalized);
        let cache_key = match &normalized_sni {
            Some(sni) => format!("{normalized}|{sni}"),
            None => normalized.clone(),
        };

        if let Some(cached) = self
            .leaf_cache
            .lock()
            .expect("leaf_cache lock poisoned")
            .get(&cache_key)
        {
            return Ok(cached);
        }

        let key_pem = self
            .ca_key_pem
            .lock()
            .expect("ca_key_pem lock poisoned")
            .clone();
        let ca_key = KeyPair::from_pem(&key_pem)
            .map_err(|err| ProxyError::Certificate(format!("failed loading CA key: {err}")))?;
        let ca_params = build_root_ca_params()?;
        let issuer = Issuer::new(ca_params, ca_key);

        let mut leaf_params = CertificateParams::default();
        // Keep leaf cert validity within the 398-day maximum enforced by modern browsers & TLS stacks
        // (rcgen's default is 1975-01-01..4096-01-01, which strict clients reject).
        {
            use chrono::Datelike as _;
            let now = chrono::Utc::now();
            let nb = now - chrono::Duration::days(1);
            let na = now + chrono::Duration::days(365);
            leaf_params.not_before =
                rcgen::date_time_ymd(nb.year(), nb.month() as u8, nb.day() as u8);
            leaf_params.not_after =
                rcgen::date_time_ymd(na.year(), na.month() as u8, na.day() as u8);
        }
        let mut dn = DistinguishedName::new();
        dn.push(
            DnType::CommonName,
            normalized_sni.clone().unwrap_or_else(|| normalized.clone()),
        );
        leaf_params.distinguished_name = dn;
        leaf_params.is_ca = IsCa::NoCa;
        leaf_params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

        let mut sans = Vec::new();
        if let Some(sni) = &normalized_sni {
            sans.push(host_to_san(sni)?);
        }
        sans.push(host_to_san(&normalized)?);
        leaf_params.subject_alt_names = sans;

        let leaf_key = KeyPair::generate()
            .map_err(|err| ProxyError::Certificate(format!("failed generating leaf key: {err}")))?;
        let leaf_cert = leaf_params
            .signed_by(&leaf_key, &issuer)
            .map_err(|err| ProxyError::Certificate(format!("failed signing leaf cert: {err}")))?;

        let ca_der = CertificateDer::from(self.cert_der());
        let chain = vec![leaf_cert.der().clone(), ca_der];
        let priv_key_der = PrivateKeyDer::try_from(leaf_key.serialize_der())
            .map_err(|err| ProxyError::Certificate(format!("invalid leaf private key: {err}")))?;

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut server_cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| ProxyError::Certificate(err.to_string()))?
            .with_no_client_auth()
            .with_single_cert(chain, priv_key_der)
            .map_err(|err| ProxyError::Certificate(format!("invalid TLS ServerConfig: {err}")))?;
        server_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

        let arc_cfg = Arc::new(server_cfg);
        self.leaf_cache
            .lock()
            .expect("leaf_cache lock poisoned")
            .insert(cache_key, Arc::clone(&arc_cfg));
        Ok(arc_cfg)
    }

    /// Generates copy-pasteable shell commands for tools that bypass the OS trust store.
    pub fn env_var_snippets(&self, bind_host: &str, port: u16) -> Vec<(&'static str, String)> {
        let cert = self.cert_path().display().to_string();
        let proxy_url = format!("http://{bind_host}:{port}");
        #[cfg(target_os = "windows")]
        {
            vec![
                (
                    "PowerShell (Proxy + CA)",
                    format!(
                        "$env:HTTP_PROXY=\"{proxy_url}\"; $env:HTTPS_PROXY=\"{proxy_url}\"; $env:NODE_EXTRA_CA_CERTS=\"{cert}\"; $env:SSL_CERT_FILE=\"{cert}\"; $env:REQUESTS_CA_BUNDLE=\"{cert}\"; $env:CURL_CA_BUNDLE=\"{cert}\""
                    ),
                ),
                ("Node.js", format!("$env:NODE_EXTRA_CA_CERTS=\"{cert}\"")),
                (
                    "Python / Requests",
                    format!("$env:REQUESTS_CA_BUNDLE=\"{cert}\""),
                ),
                ("curl / Go / OpenSSL", format!("$env:SSL_CERT_FILE=\"{cert}\"")),
                ("Git", format!("git config --global http.sslCAInfo \"{cert}\"")),
            ]
        }
        #[cfg(not(target_os = "windows"))]
        {
            vec![
                (
                    "Shell (Proxy + CA)",
                    format!(
                        "export HTTP_PROXY=\"{proxy_url}\" HTTPS_PROXY=\"{proxy_url}\" NODE_EXTRA_CA_CERTS=\"{cert}\" SSL_CERT_FILE=\"{cert}\" REQUESTS_CA_BUNDLE=\"{cert}\" CURL_CA_BUNDLE=\"{cert}\""
                    ),
                ),
                ("Node.js", format!("export NODE_EXTRA_CA_CERTS=\"{cert}\"")),
                (
                    "Python / Requests",
                    format!("export REQUESTS_CA_BUNDLE=\"{cert}\""),
                ),
                (
                    "curl / Go / OpenSSL",
                    format!("export SSL_CERT_FILE=\"{cert}\" CURL_CA_BUNDLE=\"{cert}\""),
                ),
                (
                    "Git",
                    format!("git config --global http.sslCAInfo \"{cert}\""),
                ),
            ]
        }
    }
}

fn normalize_host_for_san(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

fn host_to_san(normalized: &str) -> Result<SanType, ProxyError> {
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        Ok(SanType::IpAddress(ip))
    } else {
        let ia5 = normalized.try_into().map_err(|err| {
            ProxyError::Certificate(format!("invalid DNS SAN `{normalized}`: {err}"))
        })?;
        Ok(SanType::DnsName(ia5))
    }
}

/// Builds deterministic CA parameters so reloading `ca-key.pem` recreates the exact same `Issuer`
/// DN and key identifier without requiring `x509-parser`.
fn build_root_ca_params() -> Result<CertificateParams, ProxyError> {
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, CA_COMMON_NAME);
    dn.push(DnType::OrganizationName, CA_ORG_NAME);
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    Ok(params)
}

fn generate_root_ca() -> Result<(String, String, Vec<u8>), ProxyError> {
    let key_pair = KeyPair::generate()
        .map_err(|err| ProxyError::Certificate(format!("failed generating CA key: {err}")))?;
    let mut params = build_root_ca_params()?;
    // 10-year validity for local dev CA.
    let now = rcgen::date_time_ymd(2025, 1, 1);
    let end = rcgen::date_time_ymd(2035, 1, 1);
    params.not_before = now;
    params.not_after = end;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|err| ProxyError::Certificate(format!("failed self-signing CA cert: {err}")))?;
    Ok((cert.pem(), key_pair.serialize_pem(), cert.der().to_vec()))
}

fn write_ca_files(
    cert_path: &Path,
    key_path: &Path,
    cert_pem: &str,
    key_pem: &str,
) -> Result<(), ProxyError> {
    std::fs::write(cert_path, cert_pem.as_bytes()).map_err(|source| ProxyError::Io {
        path: cert_path.display().to_string(),
        source,
    })?;
    std::fs::write(key_path, key_pem.as_bytes()).map_err(|source| ProxyError::Io {
        path: key_path.display().to_string(),
        source,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(key_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn parse_first_cert_der(cert_pem: &str) -> Result<Vec<u8>, ProxyError> {
    let mut reader = std::io::Cursor::new(cert_pem.as_bytes());
    let cert = rustls_pemfile::certs(&mut reader)
        .next()
        .ok_or_else(|| ProxyError::Certificate("CA PEM contains no certificate".to_string()))?
        .map_err(|err| ProxyError::Certificate(format!("failed parsing CA PEM: {err}")))?;
    Ok(cert.to_vec())
}

/// Checks whether the Testrix Root CA is currently trusted in the operating system trust store.
pub fn is_ca_trusted_in_os(cert_path: &Path, sha256_fingerprint: &str) -> bool {
    if !cert_path.is_file() {
        return false;
    }

    // Primary check: compare exact DER bytes against the OS native root certificate store.
    // Avoids locale/encoding issues and Windows certutil's SHA-1 vs SHA-256 fingerprint mismatch.
    if let Ok(pem) = std::fs::read_to_string(cert_path)
        && let Ok(target_der) = parse_first_cert_der(&pem)
    {
        let native = rustls_native_certs::load_native_certs();
        let matched = native
            .certs
            .iter()
            .any(|cert| cert.as_ref() == target_der.as_slice());
        debug!(
            native_certs = native.certs.len(),
            native_errors = native.errors.len(),
            matched,
            "checked CA trust against OS native root store"
        );
        if matched {
            return true;
        }
    }

    #[cfg(target_os = "macos")]
    {
        Command::new("security")
            .args(["verify-cert", "-c"])
            .arg(cert_path)
            .output()
            .is_ok_and(|out| out.status.success())
            || Command::new("security")
                .args(["find-certificate", "-c", CA_COMMON_NAME, "-a", "-Z"])
                .output()
                .is_ok_and(|out| {
                    let stdout = String::from_utf8_lossy(&out.stdout).to_ascii_uppercase();
                    let compact_fp = sha256_fingerprint.replace(':', "");
                    out.status.success()
                        && !compact_fp.is_empty()
                        && stdout.contains(&compact_fp)
                })
    }
    #[cfg(target_os = "windows")]
    {
        let _ = sha256_fingerprint;
        let Ok(pem) = std::fs::read_to_string(cert_path) else {
            return false;
        };
        let Ok(target_der) = parse_first_cert_der(&pem) else {
            return false;
        };
        let sha1_hex = sha1_hex_compact(&target_der);
        if sha1_hex.is_empty() {
            return false;
        }
        // Check both CurrentUser\Root and LocalMachine\Root using certutil's SHA-1 thumbprint.
        windows_store_has_sha1(&["-user", "-store", "Root", CA_COMMON_NAME], &sha1_hex)
            || windows_store_has_sha1(&["-store", "Root", CA_COMMON_NAME], &sha1_hex)
            || windows_store_has_sha1(&["-user", "-store", "Root"], &sha1_hex)
            || windows_store_has_sha1(&["-store", "Root"], &sha1_hex)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = sha256_fingerprint;
        Path::new("/usr/local/share/ca-certificates/testrix-proxy-ca.crt").is_file()
            || Path::new("/etc/pki/ca-trust/source/anchors/testrix-proxy-ca.pem").is_file()
    }
}

/// Installs the Root CA into the current user's/system OS trust store (may prompt for OS auth).
pub fn install_ca_in_os(cert_path: &Path) -> Result<String, ProxyError> {
    if !cert_path.is_file() {
        return Err(ProxyError::Certificate(format!(
            "CA certificate file not found: {}",
            cert_path.display()
        )));
    }

    #[cfg(target_os = "macos")]
    {
        let home = dirs::home_dir()
            .ok_or_else(|| ProxyError::Certificate("could not determine home directory".to_string()))?;
        let login_keychain = home.join("Library/Keychains/login.keychain-db");
        let output = Command::new("security")
            .args(["add-trusted-cert", "-r", "trustRoot", "-k"])
            .arg(&login_keychain)
            .arg(cert_path)
            .output()
            .map_err(|err| ProxyError::Certificate(format!("failed running security CLI: {err}")))?;
        if output.status.success() {
            Ok("Installed into macOS login keychain and marked as trusted.".to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(ProxyError::Certificate(format!(
                "macOS keychain install failed: {stderr}"
            )))
        }
    }

    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("certutil");
        cmd.args(["-user", "-addstore", "Root"]).arg(cert_path);
        apply_no_window(&mut cmd);
        let output = cmd
            .output()
            .map_err(|err| ProxyError::Certificate(format!("failed running certutil: {err}")))?;
        let raw_msg = format!(
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .trim()
        .to_string();
        if output.status.success() {
            if let Ok(pem) = std::fs::read_to_string(cert_path)
                && let Ok(der) = parse_first_cert_der(&pem)
            {
                let sha1_hex = sha1_hex_compact(&der);
                if !is_ca_trusted_in_os(cert_path, "") {
                    return Err(ProxyError::Certificate(format!(
                        "certutil exited 0 but certificate (SHA-1: {sha1_hex}) was not detected in Root store. Output: {raw_msg}"
                    )));
                }
            }
            Ok("Installed into Windows Current User Root certificate store.".to_string())
        } else {
            Err(ProxyError::Certificate(format!(
                "Windows certificate install failed: {raw_msg}"
            )))
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let script = if Path::new("/usr/local/share/ca-certificates").is_dir() {
            format!(
                "cp '{}' /usr/local/share/ca-certificates/testrix-proxy-ca.crt && update-ca-certificates",
                cert_path.display()
            )
        } else if Path::new("/etc/pki/ca-trust/source/anchors").is_dir() {
            format!(
                "cp '{}' /etc/pki/ca-trust/source/anchors/testrix-proxy-ca.pem && update-ca-trust",
                cert_path.display()
            )
        } else {
            return Err(ProxyError::Certificate(
                "Unsupported Linux CA directory. Please export the CA PEM and trust it manually."
                    .to_string(),
            ));
        };
        let output = Command::new("pkexec")
            .args(["sh", "-c", &script])
            .output()
            .map_err(|err| {
                ProxyError::Certificate(format!(
                    "failed invoking pkexec to install CA certificate: {err}"
                ))
            })?;
        if output.status.success() {
            Ok("Installed into Linux system trust store.".to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(ProxyError::Certificate(format!(
                "Linux CA install failed: {stderr}"
            )))
        }
    }
}

/// Removes the Testrix Root CA from the OS trust store.
pub fn remove_ca_from_os() -> Result<String, ProxyError> {
    #[cfg(target_os = "macos")]
    {
        let output = Command::new("security")
            .args(["delete-certificate", "-c", CA_COMMON_NAME, "-t"])
            .output()
            .map_err(|err| ProxyError::Certificate(format!("failed running security CLI: {err}")))?;
        if output.status.success() {
            Ok("Removed Testrix CA from macOS keychain.".to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(ProxyError::Certificate(format!(
                "macOS keychain removal failed: {stderr}"
            )))
        }
    }

    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("certutil");
        cmd.args(["-user", "-delstore", "Root", CA_COMMON_NAME]);
        apply_no_window(&mut cmd);
        let output = cmd
            .output()
            .map_err(|err| ProxyError::Certificate(format!("failed running certutil: {err}")))?;
        if output.status.success() {
            Ok("Removed Testrix CA from Windows Root store.".to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(ProxyError::Certificate(format!(
                "Windows certificate removal failed: {stderr}"
            )))
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let script = if Path::new("/usr/local/share/ca-certificates/testrix-proxy-ca.crt").is_file() {
            "rm -f /usr/local/share/ca-certificates/testrix-proxy-ca.crt && update-ca-certificates"
        } else if Path::new("/etc/pki/ca-trust/source/anchors/testrix-proxy-ca.pem").is_file() {
            "rm -f /etc/pki/ca-trust/source/anchors/testrix-proxy-ca.pem && update-ca-trust"
        } else {
            return Ok("Testrix CA is not installed in the system trust store.".to_string());
        };
        let output = Command::new("pkexec")
            .args(["sh", "-c", script])
            .output()
            .map_err(|err| ProxyError::Certificate(format!("failed invoking pkexec: {err}")))?;
        if output.status.success() {
            Ok("Removed Testrix CA from Linux system trust store.".to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(ProxyError::Certificate(format!(
                "Linux CA removal failed: {stderr}"
            )))
        }
    }
}

#[cfg(target_os = "windows")]
fn sha1_hex_compact(der: &[u8]) -> String {
    let digest = Sha1::digest(der);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(target_os = "windows")]
fn windows_store_has_sha1(args: &[&str], sha1_hex: &str) -> bool {
    let mut cmd = Command::new("certutil");
    cmd.args(args);
    apply_no_window(&mut cmd);
    cmd.output().is_ok_and(|out| {
        if !out.status.success() {
            return false;
        }
        let stdout = String::from_utf8_lossy(&out.stdout)
            .replace([' ', ':', '-'], "")
            .to_ascii_lowercase();
        stdout.contains(sha1_hex)
    })
}

#[cfg(target_os = "windows")]
fn apply_no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}
