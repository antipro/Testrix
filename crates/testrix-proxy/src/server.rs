use std::{
    collections::HashSet,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::Bytes;
use chrono::Utc;
use http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Version,
    header,
};
use http_body_util::{BodyExt as _, Full, combinators::BoxBody};
use hyper::{
    body::{Body, Frame, Incoming},
    service::service_fn,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_rustls::{LazyConfigAcceptor, TlsConnector};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    cert::CaManager,
    decode::{classify_content, parse_captured_body},
    error::ProxyError,
    model::{
        BypassMatcher, CaptureKind, CapturedBody, CapturedExchange, CapturedHeader,
        ContentCategory, ProcessInfo, ProxyConfig, ProxyEvent,
    },
    process::resolve_client_process,
};

type ProxyBoxBody = BoxBody<Bytes, hyper::Error>;

/// Running instance handle for the local HTTP/HTTPS (and optional SOCKS5) MITM proxy server.
pub struct ProxyHandle {
    local_addr: SocketAddr,
    socks_addr: Option<SocketAddr>,
    cancel: CancellationToken,
    bypass: Arc<RwLock<BypassMatcher>>,
    runtime: Arc<tokio::runtime::Runtime>,
}

impl ProxyHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn socks_addr(&self) -> Option<SocketAddr> {
        self.socks_addr
    }

    pub fn update_bypass_rules(&self, rules: &[String]) {
        *self.bypass.write().expect("bypass lock poisoned") = BypassMatcher::new(rules);
    }

    pub fn stop(&self) {
        self.cancel.cancel();
    }

    pub fn is_running(&self) -> bool {
        !self.cancel.is_cancelled()
    }

    pub fn runtime(&self) -> &Arc<tokio::runtime::Runtime> {
        &self.runtime
    }
}

impl Drop for ProxyHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct SharedState {
    ca: Arc<CaManager>,
    bypass: Arc<RwLock<BypassMatcher>>,
    /// Hosts whose clients rejected MITM TLS (e.g. SSL pinning / custom CA); automatically
    /// switched to raw TCP passthrough on subsequent connections so apps stay connected.
    auto_bypass: RwLock<HashSet<String>>,
    upstream_tls: Arc<ClientConfig>,
    listen_addr: SocketAddr,
    socks_listen_addr: Option<SocketAddr>,
    max_body_bytes: usize,
    next_id: AtomicU64,
    event_tx: mpsc::UnboundedSender<ProxyEvent>,
}

impl SharedState {
    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn emit(&self, event: ProxyEvent) {
        let _ = self.event_tx.send(event);
    }

    fn is_auto_bypassed(&self, host: &str, port: u16) -> bool {
        let key = format!("{}:{port}", host.trim().to_ascii_lowercase());
        self.auto_bypass
            .read()
            .expect("auto_bypass lock poisoned")
            .contains(&key)
    }

    fn mark_auto_bypass(&self, host: &str, port: u16) {
        let key = format!("{}:{port}", host.trim().to_ascii_lowercase());
        let mut set = self.auto_bypass.write().expect("auto_bypass lock poisoned");
        if set.len() < 2048 {
            set.insert(key);
        }
    }

    fn is_self_target(&self, host: &str, port: u16) -> bool {
        let matches_port = port == self.listen_addr.port()
            || self
                .socks_listen_addr
                .is_some_and(|addr| port == addr.port());
        if !matches_port {
            return false;
        }
        let h = host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        if h == "localhost" || h == "127.0.0.1" || h == "::1" {
            return true;
        }
        h == self.listen_addr.ip().to_string().to_ascii_lowercase()
    }
}

/// Starts the MITM proxy server on a dedicated multi-threaded Tokio runtime.
pub fn start_proxy_server(
    config: &ProxyConfig,
    ca: Arc<CaManager>,
    event_tx: mpsc::UnboundedSender<ProxyEvent>,
) -> Result<ProxyHandle, ProxyError> {
    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("testrix-proxy")
            .enable_all()
            .build()
            .map_err(|err| ProxyError::Runtime(err.to_string()))?,
    );

    let bind_addr = format!("{}:{}", config.bind_host.trim(), config.port);
    let listener = runtime.block_on(TcpListener::bind(&bind_addr)).map_err(|err| {
        ProxyError::Bind {
            addr: bind_addr.clone(),
            reason: err.to_string(),
        }
    })?;
    let local_addr = listener.local_addr().map_err(|err| ProxyError::Bind {
        addr: bind_addr,
        reason: err.to_string(),
    })?;

    let socks_listener = if config.socks_enabled {
        let socks_bind = format!("{}:{}", config.bind_host.trim(), config.socks_port);
        let listener = runtime.block_on(TcpListener::bind(&socks_bind)).map_err(|err| {
            ProxyError::Bind {
                addr: socks_bind.clone(),
                reason: err.to_string(),
            }
        })?;
        let addr = listener.local_addr().map_err(|err| ProxyError::Bind {
            addr: socks_bind,
            reason: err.to_string(),
        })?;
        Some((listener, addr))
    } else {
        None
    };
    let socks_addr = socks_listener.as_ref().map(|(_, addr)| *addr);

    let upstream_tls = build_upstream_tls_config(config.verify_upstream_tls)?;
    let bypass = Arc::new(RwLock::new(BypassMatcher::new(&config.bypass_rules)));
    let cancel = CancellationToken::new();

    let shared = Arc::new(SharedState {
        ca,
        bypass: Arc::clone(&bypass),
        auto_bypass: RwLock::new(HashSet::new()),
        upstream_tls,
        listen_addr: local_addr,
        socks_listen_addr: socks_addr,
        max_body_bytes: config.max_body_bytes.max(64 * 1024),
        next_id: AtomicU64::new(1),
        event_tx,
    });

    info!(addr = %local_addr, socks_addr = ?socks_addr, "Testrix MITM proxy started");

    let loop_cancel = cancel.clone();
    let http_shared = Arc::clone(&shared);
    runtime.spawn(async move {
        accept_loop(listener, http_shared, loop_cancel).await;
        info!("Testrix MITM proxy stopped");
    });

    if let Some((s_listener, s_addr)) = socks_listener {
        let socks_cancel = cancel.clone();
        let socks_shared = Arc::clone(&shared);
        runtime.spawn(async move {
            socks5_accept_loop(s_listener, s_addr, socks_shared, socks_cancel).await;
            info!("Testrix SOCKS5 proxy stopped");
        });
    }

    // Listen for OS termination signals (Ctrl+C, SIGTERM, Windows console close/logoff/shutdown)
    // so system proxy settings are restored immediately even on abnormal process termination.
    let sig_cancel = cancel.clone();
    runtime.spawn(async move {
        wait_for_termination_signal(&sig_cancel).await;
    });

    Ok(ProxyHandle {
        local_addr,
        socks_addr,
        cancel,
        bypass,
        runtime,
    })
}

async fn wait_for_termination_signal(cancel: &CancellationToken) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::signal::ctrl_c() => {
                warn!("received SIGINT; restoring OS system proxy before exit");
            }
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                warn!("received SIGTERM; restoring OS system proxy before exit");
            }
            _ = async {
                if let Some(ref mut s) = sighup {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                warn!("received SIGHUP; restoring OS system proxy before exit");
            }
        }
        cancel.cancel();
        let _ = crate::system_proxy::restore_global_system_proxy_now();
        std::process::exit(0);
    }

    #[cfg(windows)]
    {
        use tokio::signal::windows;
        let mut ctrl_close = windows::ctrl_close().ok();
        let mut ctrl_logoff = windows::ctrl_logoff().ok();
        let mut ctrl_shutdown = windows::ctrl_shutdown().ok();
        let mut ctrl_break = windows::ctrl_break().ok();
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::signal::ctrl_c() => {
                warn!("received Ctrl+C; restoring OS system proxy before exit");
            }
            _ = async {
                if let Some(ref mut s) = ctrl_close {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                warn!("received console close; restoring OS system proxy before exit");
            }
            _ = async {
                if let Some(ref mut s) = ctrl_logoff {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                warn!("received Windows logoff; restoring OS system proxy before exit");
            }
            _ = async {
                if let Some(ref mut s) = ctrl_shutdown {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                warn!("received Windows shutdown; restoring OS system proxy before exit");
            }
            _ = async {
                if let Some(ref mut s) = ctrl_break {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                warn!("received Ctrl+Break; restoring OS system proxy before exit");
            }
        }
        cancel.cancel();
        let _ = crate::system_proxy::restore_global_system_proxy_now();
        std::process::exit(0);
    }

    #[cfg(not(any(unix, windows)))]
    {
        cancel.cancelled().await;
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<SharedState>, cancel: CancellationToken) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer_addr)) => {
                        let _ = stream.set_nodelay(true);
                        let shared = Arc::clone(&shared);
                        let conn_cancel = cancel.clone();
                        tokio::spawn(async move {
                            let proc_info = lookup_process_with_timeout(peer_addr, shared.listen_addr).await;
                            let io = TokioIo::new(stream);
                            let svc_shared = Arc::clone(&shared);
                            let svc_proc = proc_info.clone();
                            let svc = service_fn(move |req: Request<Incoming>| {
                                handle_proxy_entry(
                                    req,
                                    Arc::clone(&svc_shared),
                                    svc_proc.clone(),
                                )
                            });
                            let conn = hyper::server::conn::http1::Builder::new()
                                .preserve_header_case(true)
                                .title_case_headers(true)
                                .serve_connection(io, svc)
                                .with_upgrades();
                            tokio::select! {
                                _ = conn_cancel.cancelled() => {}
                                res = conn => {
                                    if let Err(err) = res {
                                        let msg = err.to_string();
                                        if !msg.contains("connection closed") && !msg.contains("incomplete message") {
                                            debug!(peer = %peer_addr, error = %msg, "proxy client HTTP/1 connection ended");
                                        }
                                    }
                                }
                            }
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "proxy accept error");
                        shared.emit(ProxyEvent::Error(format!("Accept error: {err}")));
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

async fn lookup_process_with_timeout(
    peer_addr: SocketAddr,
    listen_addr: SocketAddr,
) -> Option<ProcessInfo> {
    let task = tokio::task::spawn_blocking(move || resolve_client_process(peer_addr, listen_addr));
    match tokio::time::timeout(Duration::from_millis(180), task).await {
        Ok(Ok(info)) => info,
        _ => None,
    }
}

async fn handle_proxy_entry(
    req: Request<Incoming>,
    shared: Arc<SharedState>,
    process: Option<ProcessInfo>,
) -> Result<Response<ProxyBoxBody>, hyper::Error> {
    if req.method() == Method::CONNECT {
        return Ok(handle_connect(req, shared, process).await);
    }
    handle_http_request(req, shared, process, None, CaptureKind::Http).await
}

async fn handle_http_request(
    req: Request<Incoming>,
    shared: Arc<SharedState>,
    process: Option<ProcessInfo>,
    tls_authority: Option<(String, u16)>,
    default_kind: CaptureKind,
) -> Result<Response<ProxyBoxBody>, hyper::Error> {

    let started = Instant::now();
    let started_at = Utc::now();
    let id = shared.alloc_id();

    let (scheme, host, port, path, full_url) =
        resolve_target(&req, tls_authority.as_ref(), default_kind);

    if shared.is_self_target(&host, port) {
        return Ok(simple_text_response(
            StatusCode::LOOP_DETECTED,
            "Testrix Proxy: refusing to proxy back into itself (loop detected).",
        ));
    }

    let is_ws_upgrade = is_websocket_upgrade(req.headers());
    let method_str = req.method().as_str().to_string();
    let http_version = format_version(req.version());
    let req_headers_raw = capture_headers(req.headers());
    let req_ct = header_string(req.headers(), header::CONTENT_TYPE);
    let req_ce = header_string(req.headers(), header::CONTENT_ENCODING);

    let kind = if is_ws_upgrade {
        CaptureKind::WebSocket
    } else {
        default_kind
    };

    let exchange = Arc::new(Mutex::new(CapturedExchange {
        id,
        started_at,
        kind,
        method: method_str.clone(),
        scheme: scheme.clone(),
        host: if (scheme == "https" && port == 443) || (scheme == "http" && port == 80) {
            host.clone()
        } else {
            format!("{host}:{port}")
        },
        path: path.clone(),
        url: full_url.clone(),
        http_version: http_version.clone(),
        process: process.clone(),
        request_headers: req_headers_raw,
        request_body: CapturedBody::default(),
        request_content_type: req_ct.clone(),
        status_code: None,
        reason: String::new(),
        response_headers: Vec::new(),
        response_body: CapturedBody::default(),
        response_content_type: None,
        category: if is_ws_upgrade {
            ContentCategory::WebSocket
        } else {
            ContentCategory::Other
        },
        duration_ms: None,
        completed: false,
        error: None,
    }));

    // Handle WebSocket upgrade separately so raw upgraded frames flow bidirectionally.
    if is_ws_upgrade {
        return Ok(
            handle_websocket_upgrade(req, shared, exchange, &scheme, &host, port, &path, started)
                .await,
        );
    }

    let (parts, incoming_body) = req.into_parts();
    let max_bytes = shared.max_body_bytes;
    let req_ex = Arc::clone(&exchange);
    let req_shared = Arc::clone(&shared);
    let tapped_req_body = TapBody::new(incoming_body, max_bytes, move |captured, total, trunc| {
        let parsed = parse_captured_body(
            &captured,
            total,
            trunc,
            req_ct.as_deref(),
            req_ce.as_deref(),
            max_bytes,
        );
        let snap = {
            let mut ex = req_ex.lock().expect("exchange lock poisoned");
            ex.request_body = parsed;
            ex.clone()
        };
        req_shared.emit(ProxyEvent::ExchangeUpdated(Box::new(snap)));
    });

    let mut upstream_req_builder = Request::builder().method(parts.method).uri(
        if path.starts_with('/') {
            path.clone()
        } else {
            format!("/{path}")
        },
    );
    if let Some(headers) = upstream_req_builder.headers_mut() {
        copy_upstream_headers(&parts.headers, headers);
        if !headers.contains_key(header::HOST) {
            let host_val = if (scheme == "https" && port == 443) || (scheme == "http" && port == 80)
            {
                host.clone()
            } else {
                format!("{host}:{port}")
            };
            if let Ok(hv) = HeaderValue::from_str(&host_val) {
                headers.insert(header::HOST, hv);
            }
        }
    }
    let upstream_req = match upstream_req_builder.body(tapped_req_body) {
        Ok(r) => r,
        Err(err) => {
            let msg = format!("Invalid upstream request: {err}");
            finish_error(&exchange, &shared, &msg, started);
            return Ok(simple_text_response(StatusCode::BAD_REQUEST, &msg));
        }
    };

    // Emit initial pending entry so in-flight requests appear immediately.
    shared.emit(ProxyEvent::ExchangeUpdated(Box::new(
        exchange.lock().expect("exchange lock poisoned").clone(),
    )));

    let upstream_resp = match send_upstream(&shared, &scheme, &host, port, upstream_req).await {
        Ok(resp) => resp,
        Err(err) => {
            let msg = format!("Upstream error ({host}:{port}): {err}");
            warn!(
                method = %method_str,
                url = %full_url,
                process = ?process.as_ref().map(|p| (&p.name, p.pid)),
                error = %err,
                "proxy upstream request failed"
            );
            finish_error(&exchange, &shared, &msg, started);
            return Ok(simple_text_response(StatusCode::BAD_GATEWAY, &msg));
        }
    };

    let (resp_parts, resp_body) = upstream_resp.into_parts();
    let status = resp_parts.status;
    let reason = status.canonical_reason().unwrap_or("").to_string();
    let resp_headers_raw = capture_headers(&resp_parts.headers);
    let resp_ct = header_string(&resp_parts.headers, header::CONTENT_TYPE);
    let resp_ce = header_string(&resp_parts.headers, header::CONTENT_ENCODING);
    let resp_http_ver = format_version(resp_parts.version);

    let initial_snap = {
        let mut ex = exchange.lock().expect("exchange lock poisoned");
        ex.status_code = Some(status.as_u16());
        ex.reason = reason;
        ex.http_version = resp_http_ver;
        ex.response_headers = resp_headers_raw;
        ex.response_content_type = resp_ct.clone();
        ex.category = classify_content(
            ex.kind,
            ex.response_content_type.as_deref(),
            ex.request_content_type.as_deref(),
            &ex.response_body,
        );
        ex.duration_ms = Some(started.elapsed().as_millis() as u64);
        ex.clone()
    };
    shared.emit(ProxyEvent::ExchangeUpdated(Box::new(initial_snap)));

    let resp_ex = Arc::clone(&exchange);
    let resp_shared = Arc::clone(&shared);
    let tapped_resp = TapBody::new(resp_body, max_bytes, move |captured, total, trunc| {
        let parsed = parse_captured_body(
            &captured,
            total,
            trunc,
            resp_ct.as_deref(),
            resp_ce.as_deref(),
            max_bytes,
        );
        let snap = {
            let mut ex = resp_ex.lock().expect("exchange lock poisoned");
            ex.response_body = parsed;
            ex.category = classify_content(
                ex.kind,
                ex.response_content_type.as_deref(),
                ex.request_content_type.as_deref(),
                &ex.response_body,
            );
            ex.duration_ms = Some(started.elapsed().as_millis() as u64);
            ex.completed = true;
            ex.clone()
        };
        resp_shared.emit(ProxyEvent::ExchangeUpdated(Box::new(snap)));
    });

    let mut client_resp = Response::builder().status(status).version(resp_parts.version);
    if let Some(headers) = client_resp.headers_mut() {
        copy_response_headers(&resp_parts.headers, headers);
    }

    Ok(client_resp
        .body(tapped_resp.boxed())
        .unwrap_or_else(|_| simple_text_response(StatusCode::INTERNAL_SERVER_ERROR, "response build error")))
}

async fn handle_connect(
    req: Request<Incoming>,
    shared: Arc<SharedState>,
    process: Option<ProcessInfo>,
) -> Response<ProxyBoxBody> {
    let authority = req.uri().authority().map(|a| a.to_string()).unwrap_or_default();
    let Some((host, port)) = parse_authority(&authority, 443) else {
        return simple_text_response(StatusCode::BAD_REQUEST, "Invalid CONNECT authority");
    };

    if shared.is_self_target(&host, port) {
        return simple_text_response(
            StatusCode::LOOP_DETECTED,
            "Testrix Proxy: refusing CONNECT tunnel to itself.",
        );
    }

    let bypassed = shared
        .bypass
        .read()
        .expect("bypass lock poisoned")
        .should_bypass(&host, port)
        || shared.is_auto_bypassed(&host, port);

    debug!(
        host = %host,
        port,
        bypassed,
        process = ?process.as_ref().map(|p| (&p.name, p.pid)),
        "proxy CONNECT received"
    );

    tokio::spawn(async move {
        match hyper::upgrade::on(req).await {
            Ok(upgraded) => {
                let client_io = TokioIo::new(upgraded);
                if bypassed {
                    tunnel_passthrough(client_io, shared, process, host, port).await;
                } else {
                    mitm_tls_tunnel(client_io, shared, process, host, port).await;
                }
            }
            Err(err) => {
                debug!(host = %host, port, error = %err, "CONNECT upgrade failed");
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .body(full_body(Bytes::new()))
        .expect("valid 200 CONNECT response")
}

async fn tunnel_passthrough<S>(
    mut client_io: S,
    shared: Arc<SharedState>,
    process: Option<ProcessInfo>,
    host: String,
    port: u16,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let started = Instant::now();
    let started_at = Utc::now();
    let id = shared.alloc_id();
    let target = format!("{host}:{port}");
    let url = format!("https://{target}");

    let exchange = Arc::new(Mutex::new(CapturedExchange {
        id,
        started_at,
        kind: CaptureKind::TunnelBypass,
        method: "CONNECT".to_string(),
        scheme: "https".to_string(),
        host: target.clone(),
        path: String::new(),
        url,
        http_version: "HTTP/1.1".to_string(),
        process,
        request_headers: Vec::new(),
        request_body: CapturedBody::default(),
        request_content_type: None,
        status_code: Some(200),
        reason: "Tunnel Established".to_string(),
        response_headers: Vec::new(),
        response_body: CapturedBody::default(),
        response_content_type: None,
        category: ContentCategory::Tunnel,
        duration_ms: None,
        completed: false,
        error: None,
    }));

    shared.emit(ProxyEvent::ExchangeUpdated(Box::new(
        exchange.lock().expect("exchange lock poisoned").clone(),
    )));

    match TcpStream::connect(&target).await {
        Ok(mut upstream) => {
            let _ = upstream.set_nodelay(true);
            let res = tokio::io::copy_bidirectional(&mut client_io, &mut upstream).await;
            let snap = {
                let mut ex = exchange.lock().expect("exchange lock poisoned");
                if let Ok((up_bytes, down_bytes)) = res {
                    ex.request_body.wire_bytes = up_bytes as usize;
                    ex.response_body.wire_bytes = down_bytes as usize;
                } else if let Err(err) = res {
                    ex.error = Some(err.to_string());
                }
                ex.duration_ms = Some(started.elapsed().as_millis() as u64);
                ex.completed = true;
                ex.clone()
            };
            shared.emit(ProxyEvent::ExchangeUpdated(Box::new(snap)));
        }
        Err(err) => {
            finish_error(&exchange, &shared, &format!("Tunnel connect failed: {err}"), started);
        }
    }
}

async fn socks5_accept_loop(
    listener: TcpListener,
    listen_addr: SocketAddr,
    shared: Arc<SharedState>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer_addr)) => {
                        let _ = stream.set_nodelay(true);
                        let shared = Arc::clone(&shared);
                        tokio::spawn(async move {
                            let proc_info = lookup_process_with_timeout(peer_addr, listen_addr).await;
                            if let Err(err) = handle_socks5_client(stream, shared, proc_info).await {
                                debug!(peer = %peer_addr, error = %err, "SOCKS5 client connection ended");
                            }
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "SOCKS5 accept error");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

/// Minimal RFC 1928 SOCKS5 handler (`No Auth`, `CONNECT` for IPv4/domain/IPv6).
/// Routes decrypted HTTPS through the MITM pipeline, plain HTTP through `handle_http_request`,
/// and arbitrary binary TCP through transparent passthrough.
async fn handle_socks5_client(
    mut stream: TcpStream,
    shared: Arc<SharedState>,
    process: Option<ProcessInfo>,
) -> std::io::Result<()> {
    // 1. Greeting: [VER, NMETHODS, METHODS...]
    let mut header = [0u8; 2];
    stream.read_exact(&mut header).await?;
    if header[0] != 0x05 {
        return Ok(());
    }
    let mut methods = vec![0u8; header[1] as usize];
    stream.read_exact(&mut methods).await?;
    if !methods.contains(&0x00) {
        stream.write_all(&[0x05, 0xFF]).await?;
        return Ok(());
    }
    stream.write_all(&[0x05, 0x00]).await?;

    // 2. Request: [VER, CMD, RSV, ATYP, DST.ADDR, DST.PORT]
    let mut req_hdr = [0u8; 4];
    stream.read_exact(&mut req_hdr).await?;
    if req_hdr[0] != 0x05 {
        return Ok(());
    }
    let cmd = req_hdr[1];
    let atyp = req_hdr[3];
    let host = match atyp {
        0x01 => {
            let mut ip = [0u8; 4];
            stream.read_exact(&mut ip).await?;
            std::net::Ipv4Addr::from(ip).to_string()
        }
        0x03 => {
            let mut len_buf = [0u8; 1];
            stream.read_exact(&mut len_buf).await?;
            let mut domain = vec![0u8; len_buf[0] as usize];
            stream.read_exact(&mut domain).await?;
            String::from_utf8_lossy(&domain).into_owned()
        }
        0x04 => {
            let mut ip = [0u8; 16];
            stream.read_exact(&mut ip).await?;
            format!("[{}]", std::net::Ipv6Addr::from(ip))
        }
        _ => {
            // Address type not supported (0x08).
            let _ = stream
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Ok(());
        }
    };
    let mut port_buf = [0u8; 2];
    stream.read_exact(&mut port_buf).await?;
    let port = u16::from_be_bytes(port_buf);

    if cmd != 0x01 {
        // Command not supported (0x07).
        let _ = stream
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Ok(());
    }

    if shared.is_self_target(&host, port) {
        // Connection not allowed by ruleset (0x02).
        let _ = stream
            .write_all(&[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Ok(());
    }

    let bypassed = shared
        .bypass
        .read()
        .expect("bypass lock poisoned")
        .should_bypass(&host, port)
        || shared.is_auto_bypassed(&host, port);

    debug!(
        host = %host,
        port,
        bypassed,
        process = ?process.as_ref().map(|p| (&p.name, p.pid)),
        "SOCKS5 CONNECT received"
    );

    // Reply success (0x00) with dummy bound address so the client starts sending its protocol.
    stream
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await?;

    if bypassed {
        tunnel_passthrough(stream, shared, process, host, port).await;
    } else {
        mitm_tls_tunnel(stream, shared, process, host, port).await;
    }
    Ok(())
}

async fn mitm_tls_tunnel<S>(
    mut client_io: S,
    shared: Arc<SharedState>,
    process: Option<ProcessInfo>,
    host: String,
    port: u16,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // 1. Peek the 5-byte TLS record header to detect non-TLS protocols (e.g. DingTalk LWP,
    // raw TCP, MQTT, custom binary protocols tunneled over CONNECT :443).
    let mut hdr = [0u8; 5];
    let mut read_len = 0usize;
    while read_len < 5 {
        match tokio::time::timeout(Duration::from_secs(5), client_io.read(&mut hdr[read_len..]))
            .await
        {
            Ok(Ok(0)) => {
                if read_len == 0 {
                    return;
                }
                // Short non-TLS payload; replay and tunnel as-is.
                let prefixed = PrefixedStream::new(client_io, hdr[..read_len].to_vec());
                tunnel_passthrough(prefixed, shared, process, host, port).await;
                return;
            }
            Ok(Ok(n)) => {
                read_len += n;
                if read_len >= 3 && !looks_like_tls_client_hello(&hdr[..read_len]) {
                    break;
                }
            }
            Ok(Err(err)) => {
                debug!(host = %host, port, error = %err, "CONNECT tunnel closed before first byte");
                return;
            }
            Err(_) => {
                debug!(host = %host, port, "CONNECT tunnel timed out waiting for ClientHello");
                return;
            }
        }
    }

    if read_len < 5 || !looks_like_tls_client_hello(&hdr[..read_len]) {
        let prefixed = PrefixedStream::new(client_io, hdr[..read_len].to_vec());
        if looks_like_http_request(&hdr[..read_len]) {
            debug!(
                host = %host,
                port,
                process = ?process.as_ref().map(|p| (&p.name, p.pid)),
                "plain HTTP over tunnel; capturing via HTTP/1 handler"
            );
            let io = TokioIo::new(prefixed);
            let authority = Some((host.clone(), port));
            let svc = service_fn(move |req: Request<Incoming>| {
                handle_http_request(
                    req,
                    Arc::clone(&shared),
                    process.clone(),
                    authority.clone(),
                    CaptureKind::Http,
                )
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .preserve_header_case(true)
                .title_case_headers(true)
                .serve_connection(io, svc)
                .with_upgrades()
                .await;
            return;
        }
        info!(
            host = %host,
            port,
            first_bytes = ?&hdr[..read_len],
            process = ?process.as_ref().map(|p| (&p.name, p.pid)),
            "non-TLS protocol over CONNECT; transparently tunneling"
        );
        tunnel_passthrough(prefixed, shared, process, host, port).await;
        return;
    }

    // Read the complete first TLS record (ClientHello) so we can inspect SNI before committing
    // to MITM. If the SNI is already in bypass or auto_bypass, we can replay the untouched
    // ClientHello straight into a raw TCP passthrough tunnel!
    let record_len = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
    let mut hello_buf = Vec::with_capacity(5 + record_len.min(16_384));
    hello_buf.extend_from_slice(&hdr);
    if record_len > 0 && record_len <= 16_384 {
        let mut payload = vec![0u8; record_len];
        match tokio::time::timeout(Duration::from_secs(5), client_io.read_exact(&mut payload)).await
        {
            Ok(Ok(_)) => hello_buf.extend_from_slice(&payload),
            Ok(Err(err)) => {
                debug!(host = %host, port, error = %err, "CONNECT tunnel closed mid-ClientHello");
                return;
            }
            Err(_) => {
                debug!(host = %host, port, "CONNECT tunnel timed out reading ClientHello body");
                return;
            }
        }
    }

    if let Some(peeked_sni) = extract_sni_from_tls_record(&hello_buf) {
        let sni_bypassed = shared
            .bypass
            .read()
            .expect("bypass lock poisoned")
            .should_bypass(&peeked_sni, port)
            || shared.is_auto_bypassed(&peeked_sni, port);
        if sni_bypassed {
            debug!(
                host = %host,
                sni = %peeked_sni,
                port,
                process = ?process.as_ref().map(|p| (&p.name, p.pid)),
                "SNI matched bypass/auto-bypass; tunneling untouched ClientHello"
            );
            let prefixed = PrefixedStream::new(client_io, hello_buf);
            tunnel_passthrough(prefixed, shared, process, host, port).await;
            return;
        }
    }

    let prefixed = PrefixedStream::new(client_io, hello_buf);

    // 2. Inspect TLS ClientHello to extract real SNI (crucial when client connects to an IP
    // like `CONNECT 124.239.14.175:443` while validating a domain SNI inside ClientHello).
    let start_handshake =
        match LazyConfigAcceptor::new(rustls::server::Acceptor::default(), prefixed).await {
            Ok(start) => start,
            Err(err) => {
                warn!(
                    host = %host,
                    port,
                    process = ?process.as_ref().map(|p| (&p.name, p.pid)),
                    error = %err,
                    "failed reading TLS ClientHello; auto-bypassing host for retries"
                );
                shared.mark_auto_bypass(&host, port);
                emit_tls_error(
                    &shared,
                    process,
                    &host,
                    port,
                    &format!("TLS ClientHello error (auto-switched to passthrough on retry): {err}"),
                );
                return;
            }
        };

    let sni_host = start_handshake
        .client_hello()
        .server_name()
        .map(str::to_string);

    let server_cfg = match shared.ca.server_config_for_hosts(&host, sni_host.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => {
            emit_tls_error(&shared, process, &host, port, &err.to_string());
            return;
        }
    };

    let tls_stream = match start_handshake.into_stream(server_cfg).await {
        Ok(s) => s,
        Err(err) => {
            // Client rejected our MITM certificate (SSL pinning or custom built-in CA).
            // Automatically mark host:port for raw TCP passthrough so the client's immediate
            // retry succeeds transparently without manual bypass rules.
            shared.mark_auto_bypass(&host, port);
            if let Some(sni) = &sni_host {
                shared.mark_auto_bypass(sni, port);
            }
            warn!(
                host = %host,
                sni = ?sni_host,
                port,
                process = ?process.as_ref().map(|p| (&p.name, p.pid)),
                error = %err,
                "MITM TLS handshake rejected; auto-switched host to passthrough for retries"
            );
            emit_tls_error(
                &shared,
                process,
                &host,
                port,
                &format!(
                    "TLS handshake rejected by client (SSL pinning / custom CA) — auto-switched to passthrough for retries: {err}"
                ),
            );
            return;
        }
    };

    let negotiated_h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
    let io = TokioIo::new(tls_stream);
    let authority_host = sni_host.unwrap_or(host);
    let authority = Some((authority_host.clone(), port));

    let svc = service_fn(move |req: Request<Incoming>| {
        handle_http_request(
            req,
            Arc::clone(&shared),
            process.clone(),
            authority.clone(),
            CaptureKind::HttpsMitm,
        )
    });

    let res = if negotiated_h2 {
        hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(io, svc)
            .await
    } else {
        hyper::server::conn::http1::Builder::new()
            .preserve_header_case(true)
            .title_case_headers(true)
            .serve_connection(io, svc)
            .with_upgrades()
            .await
    };

    if let Err(err) = res {
        let msg = err.to_string();
        if !msg.contains("connection closed") && !msg.contains("incomplete message") {
            debug!(host = %authority_host, port, error = %msg, "MITM client connection ended");
        }
    }
}

fn looks_like_tls_client_hello(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && bytes[0] == 0x16 && bytes[1] == 0x03 && bytes[2] <= 0x04
}

fn looks_like_http_request(bytes: &[u8]) -> bool {
    const METHODS: &[&[u8]] = &[
        b"GET ",
        b"POST ",
        b"PUT ",
        b"DELET",
        b"HEAD ",
        b"OPTIO",
        b"PATCH",
    ];
    METHODS.iter().any(|m| bytes.starts_with(m))
}

/// Extracts the RFC 6066 SNI hostname from a raw TLS Handshake (`ClientHello`) record
/// without consuming or mutating the record bytes.
pub(crate) fn extract_sni_from_tls_record(record: &[u8]) -> Option<String> {
    if record.len() < 5 || !looks_like_tls_client_hello(record) {
        return None;
    }
    let rec_len = u16::from_be_bytes([record[3], record[4]]) as usize;
    let body = record.get(5..5 + rec_len)?;
    // Handshake header: 1 byte type (0x01 = ClientHello) + 3 bytes length.
    if body.len() < 4 || body[0] != 0x01 {
        return None;
    }
    let mut pos = 4usize;
    // Legacy version (2) + Random (32)
    pos = pos.checked_add(34)?;
    // Session ID (1-byte length + bytes)
    let sid_len = *body.get(pos)? as usize;
    pos = pos.checked_add(1 + sid_len)?;
    // Cipher suites (2-byte length + bytes)
    let cs_len = u16::from_be_bytes([*body.get(pos)?, *body.get(pos + 1)?]) as usize;
    pos = pos.checked_add(2 + cs_len)?;
    // Compression methods (1-byte length + bytes)
    let cm_len = *body.get(pos)? as usize;
    pos = pos.checked_add(1 + cm_len)?;
    // Extensions (2-byte total length)
    let ext_total = u16::from_be_bytes([*body.get(pos)?, *body.get(pos + 1)?]) as usize;
    pos = pos.checked_add(2)?;
    let ext_end = pos.checked_add(ext_total)?.min(body.len());

    while pos + 4 <= ext_end {
        let ext_type = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let ext_len = u16::from_be_bytes([body[pos + 2], body[pos + 3]]) as usize;
        pos += 4;
        let ext_data = body.get(pos..pos.checked_add(ext_len)?)?;
        pos += ext_len;

        if ext_type == 0x0000 && ext_data.len() >= 5 {
            // ServerNameList: 2-byte list length, then entries (1-byte type, 2-byte len, bytes).
            let list_len = u16::from_be_bytes([ext_data[0], ext_data[1]]) as usize;
            let mut spos = 2usize;
            let send = (2 + list_len).min(ext_data.len());
            while spos + 3 <= send {
                let name_type = ext_data[spos];
                let name_len =
                    u16::from_be_bytes([ext_data[spos + 1], ext_data[spos + 2]]) as usize;
                spos += 3;
                let name_bytes = ext_data.get(spos..spos.checked_add(name_len)?)?;
                spos += name_len;
                if name_type == 0x00 {
                    return std::str::from_utf8(name_bytes).ok().map(str::to_string);
                }
            }
        }
    }
    None
}

/// Async stream wrapper that replays already-peeked prefix bytes before reading from `inner`.
struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    fn new(inner: S, prefix: Vec<u8>) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pos < self.prefix.len() {
            let remaining = &self.prefix[self.pos..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.pos += to_copy;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn emit_tls_error(
    shared: &SharedState,
    process: Option<ProcessInfo>,
    host: &str,
    port: u16,
    message: &str,
) {
    let target = if port == 443 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    let ex = CapturedExchange {
        id: shared.alloc_id(),
        started_at: Utc::now(),
        kind: CaptureKind::TlsError,
        method: "CONNECT".to_string(),
        scheme: "https".to_string(),
        host: target.clone(),
        path: String::new(),
        url: format!("https://{target}"),
        http_version: "TLS".to_string(),
        process,
        request_headers: Vec::new(),
        request_body: CapturedBody::default(),
        request_content_type: None,
        status_code: None,
        reason: "TLS Error".to_string(),
        response_headers: Vec::new(),
        response_body: CapturedBody::default(),
        response_content_type: None,
        category: ContentCategory::Other,
        duration_ms: Some(0),
        completed: true,
        error: Some(message.to_string()),
    };
    shared.emit(ProxyEvent::ExchangeUpdated(Box::new(ex)));
}

#[allow(clippy::too_many_arguments)]
async fn handle_websocket_upgrade(
    mut req: Request<Incoming>,
    shared: Arc<SharedState>,
    exchange: Arc<Mutex<CapturedExchange>>,
    scheme: &str,
    host: &str,
    port: u16,
    path: &str,
    started: Instant,
) -> Response<ProxyBoxBody> {
    let target = format!("{host}:{port}");
    let tcp = match TcpStream::connect(&target).await {
        Ok(s) => s,
        Err(err) => {
            let msg = format!("WebSocket upstream connect failed: {err}");
            finish_error(&exchange, &shared, &msg, started);
            return simple_text_response(StatusCode::BAD_GATEWAY, &msg);
        }
    };
    let _ = tcp.set_nodelay(true);

    let client_on_upgrade = hyper::upgrade::on(&mut req);
    let (parts, _body) = req.into_parts();
    let req_headers = parts.headers.clone();
    let mut upstream_builder = Request::builder()
        .method(parts.method)
        .uri(if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        });
    if let Some(h) = upstream_builder.headers_mut() {
        for (name, val) in &req_headers {
            let lower = name.as_str().to_ascii_lowercase();
            if lower != "proxy-connection" && lower != "proxy-authorization" {
                h.append(name.clone(), val.clone());
            }
        }
    }
    let upstream_req = match upstream_builder.body(full_body(Bytes::new())) {
        Ok(r) => r,
        Err(err) => {
            let msg = format!("Invalid WebSocket upgrade request: {err}");
            finish_error(&exchange, &shared, &msg, started);
            return simple_text_response(StatusCode::BAD_REQUEST, &msg);
        }
    };

    let mut resp = if scheme == "https" {
        // Force HTTP/1.1 ALPN for WebSocket upgrades.
        let mut h1_cfg = (*shared.upstream_tls).clone();
        h1_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let connector = TlsConnector::from(Arc::new(h1_cfg));
        let server_name = match parse_server_name(host) {
            Ok(sn) => sn,
            Err(err) => {
                finish_error(&exchange, &shared, &err, started);
                return simple_text_response(StatusCode::BAD_GATEWAY, &err);
            }
        };
        let tls_stream = match connector.connect(server_name, tcp).await {
            Ok(s) => s,
            Err(err) => {
                let msg = format!("WebSocket TLS connect failed: {err}");
                finish_error(&exchange, &shared, &msg, started);
                return simple_text_response(StatusCode::BAD_GATEWAY, &msg);
            }
        };
        match handshake_and_send_h1(tls_stream, upstream_req).await {
            Ok(r) => r,
            Err(err) => {
                let msg = format!("WebSocket handshake failed: {err}");
                finish_error(&exchange, &shared, &msg, started);
                return simple_text_response(StatusCode::BAD_GATEWAY, &msg);
            }
        }
    } else {
        match handshake_and_send_h1(tcp, upstream_req).await {
            Ok(r) => r,
            Err(err) => {
                let msg = format!("WebSocket handshake failed: {err}");
                finish_error(&exchange, &shared, &msg, started);
                return simple_text_response(StatusCode::BAD_GATEWAY, &msg);
            }
        }
    };

    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let snap = {
        let mut ex = exchange.lock().expect("exchange lock poisoned");
        ex.status_code = Some(status.as_u16());
        ex.reason = status.canonical_reason().unwrap_or("").to_string();
        ex.response_headers = capture_headers(&resp_headers);
        ex.duration_ms = Some(started.elapsed().as_millis() as u64);
        if status != StatusCode::SWITCHING_PROTOCOLS {
            ex.completed = true;
        }
        ex.clone()
    };
    shared.emit(ProxyEvent::ExchangeUpdated(Box::new(snap)));

    if status == StatusCode::SWITCHING_PROTOCOLS {
        let upstream_on_upgrade = hyper::upgrade::on(&mut resp);
        let ws_ex = Arc::clone(&exchange);
        let ws_shared = Arc::clone(&shared);
        tokio::spawn(async move {
            match tokio::try_join!(client_on_upgrade, upstream_on_upgrade) {
                Ok((client_up, upstream_up)) => {
                    let mut c_io = TokioIo::new(client_up);
                    let mut u_io = TokioIo::new(upstream_up);
                    let res = tokio::io::copy_bidirectional(&mut c_io, &mut u_io).await;
                    let snap = {
                        let mut ex = ws_ex.lock().expect("exchange lock poisoned");
                        if let Ok((up_bytes, down_bytes)) = res {
                            ex.request_body.wire_bytes = up_bytes as usize;
                            ex.response_body.wire_bytes = down_bytes as usize;
                        } else if let Err(err) = res {
                            ex.error = Some(err.to_string());
                        }
                        ex.duration_ms = Some(started.elapsed().as_millis() as u64);
                        ex.completed = true;
                        ex.clone()
                    };
                    ws_shared.emit(ProxyEvent::ExchangeUpdated(Box::new(snap)));
                }
                Err(err) => {
                    finish_error(&ws_ex, &ws_shared, &format!("WebSocket upgrade failed: {err}"), started);
                }
            }
        });
    }

    let mut out = Response::builder().status(status);
    if let Some(h) = out.headers_mut() {
        *h = resp_headers;
    }
    out.body(full_body(Bytes::new()))
        .unwrap_or_else(|_| simple_text_response(StatusCode::BAD_GATEWAY, "ws response error"))
}

async fn send_upstream<B>(
    shared: &SharedState,
    scheme: &str,
    host: &str,
    port: u16,
    req: Request<B>,
) -> Result<Response<Incoming>, String>
where
    B: Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let target = format!("{host}:{port}");
    let tcp = TcpStream::connect(&target)
        .await
        .map_err(|err| format!("TCP connect failed: {err}"))?;
    let _ = tcp.set_nodelay(true);

    if scheme.eq_ignore_ascii_case("https") {
        let connector = TlsConnector::from(Arc::clone(&shared.upstream_tls));
        let server_name = parse_server_name(host)?;
        let tls_stream = connector
            .connect(server_name, tcp)
            .await
            .map_err(|err| format!("TLS connect failed: {err}"))?;
        let is_h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
        if is_h2 {
            // HTTP/2 requires an absolute URI (scheme + authority) and forbids connection-specific Host mismatches.
            let mut req = req;
            let pq = req
                .uri()
                .path_and_query()
                .map(|p| p.as_str().to_string())
                .unwrap_or_else(|| "/".to_string());
            let authority = if port == 443 {
                host.to_string()
            } else {
                format!("{host}:{port}")
            };
            if let Ok(full_uri) = format!("https://{authority}{pq}").parse::<http::Uri>() {
                *req.uri_mut() = full_uri;
                req.headers_mut().remove(header::HOST);
            }
            let io = TokioIo::new(tls_stream);
            let (mut sender, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
                .await
                .map_err(|err| format!("HTTP/2 handshake failed: {err}"))?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            sender
                .send_request(req)
                .await
                .map_err(|err| format!("HTTP/2 request failed: {err}"))
        } else {
            handshake_and_send_h1(tls_stream, req).await
        }
    } else {
        handshake_and_send_h1(tcp, req).await
    }
}

async fn handshake_and_send_h1<S, B>(stream: S, req: Request<B>) -> Result<Response<Incoming>, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .preserve_header_case(true)
        .title_case_headers(true)
        .handshake(io)
        .await
        .map_err(|err| format!("HTTP/1 handshake failed: {err}"))?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    sender
        .send_request(req)
        .await
        .map_err(|err| format!("HTTP/1 request failed: {err}"))
}

fn parse_server_name(host: &str) -> Result<ServerName<'static>, String> {
    let clean = host.trim().trim_start_matches('[').trim_end_matches(']');
    ServerName::try_from(clean.to_string()).map_err(|err| format!("invalid SNI `{clean}`: {err}"))
}

fn build_upstream_tls_config(verify_tls: bool) -> Result<Arc<ClientConfig>, ProxyError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = if verify_tls {
        let mut root_store = RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = root_store.add(cert);
        }
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| ProxyError::Certificate(err.to_string()))?
            .with_root_certificates(root_store)
            .with_no_client_auth()
    } else {
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| ProxyError::Certificate(err.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyCertVerifier))
            .with_no_client_auth()
    };
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

#[derive(Debug)]
struct AcceptAnyCertVerifier;

impl ServerCertVerifier for AcceptAnyCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Streaming `hyper::body::Body` wrapper that forwards bytes immediately while tapping up to
/// `max_bytes` for recording. Fires `on_complete` once when the stream ends or is dropped.
struct TapBody<B, F>
where
    F: FnOnce(Vec<u8>, usize, bool) + Send + 'static,
{
    inner: B,
    captured: Vec<u8>,
    total_bytes: usize,
    max_bytes: usize,
    truncated: bool,
    on_complete: Option<F>,
}

impl<B, F> TapBody<B, F>
where
    F: FnOnce(Vec<u8>, usize, bool) + Send + 'static,
{
    fn new(inner: B, max_bytes: usize, on_complete: F) -> Self {
        Self {
            inner,
            captured: Vec::new(),
            total_bytes: 0,
            max_bytes,
            truncated: false,
            on_complete: Some(on_complete),
        }
    }

    fn finish(&mut self) {
        if let Some(cb) = self.on_complete.take() {
            let bytes = std::mem::take(&mut self.captured);
            cb(bytes, self.total_bytes, self.truncated);
        }
    }
}

impl<B, F> Body for TapBody<B, F>
where
    B: Body<Data = Bytes> + Unpin,
    F: FnOnce(Vec<u8>, usize, bool) + Send + Unpin + 'static,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    self.total_bytes = self.total_bytes.saturating_add(data.len());
                    let remaining = self.max_bytes.saturating_sub(self.captured.len());
                    if remaining > 0 {
                        let take = data.len().min(remaining);
                        self.captured.extend_from_slice(&data[..take]);
                        if take < data.len() {
                            self.truncated = true;
                        }
                    } else if !data.is_empty() {
                        self.truncated = true;
                    }
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(err))) => {
                self.finish();
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                self.finish();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

impl<B, F> Drop for TapBody<B, F>
where
    F: FnOnce(Vec<u8>, usize, bool) + Send + 'static,
{
    fn drop(&mut self) {
        self.finish();
    }
}

fn finish_error(
    exchange: &Arc<Mutex<CapturedExchange>>,
    shared: &SharedState,
    msg: &str,
    started: Instant,
) {
    let snap = {
        let mut ex = exchange.lock().expect("exchange lock poisoned");
        ex.error = Some(msg.to_string());
        ex.reason = "Error".to_string();
        ex.duration_ms = Some(started.elapsed().as_millis() as u64);
        ex.completed = true;
        ex.clone()
    };
    shared.emit(ProxyEvent::ExchangeUpdated(Box::new(snap)));
}

fn resolve_target(
    req: &Request<Incoming>,
    tls_authority: Option<&(String, u16)>,
    default_kind: CaptureKind,
) -> (String, String, u16, String, String) {
    if let Some((host, port)) = tls_authority {
        let scheme = if default_kind == CaptureKind::Http {
            "http"
        } else {
            "https"
        };
        let default_port = if scheme == "http" { 80 } else { 443 };
        let path = req
            .uri()
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());
        let url = if *port == default_port {
            format!("{scheme}://{host}{path}")
        } else {
            format!("{scheme}://{host}:{port}{path}")
        };
        return (scheme.to_string(), host.clone(), *port, path, url);
    }

    let uri = req.uri();
    let scheme = uri.scheme_str().unwrap_or("http").to_ascii_lowercase();
    let default_port = if scheme == "https" { 443 } else { 80 };
    let authority = uri
        .authority()
        .map(|a| a.to_string())
        .or_else(|| header_string(req.headers(), header::HOST))
        .unwrap_or_default();
    let (host, port) = parse_authority(&authority, default_port)
        .unwrap_or_else(|| (authority.clone(), default_port));
    let path = uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let host_display = if port == default_port {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let url = format!("{scheme}://{host_display}{path}");
    (scheme, host, port, path, url)
}

fn parse_authority(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (ipv6, after) = rest.split_once(']')?;
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        return Some((format!("[{ipv6}]"), port));
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        return Some((host.to_string(), port));
    }
    Some((trimmed.to_string(), default_port))
}

fn copy_upstream_headers(src: &HeaderMap, dst: &mut HeaderMap) {
    for (name, val) in src {
        if is_hop_by_hop(name) || name.as_str().starts_with(':') {
            continue;
        }
        dst.append(name.clone(), val.clone());
    }
}

fn copy_response_headers(src: &HeaderMap, dst: &mut HeaderMap) {
    for (name, val) in src {
        if is_hop_by_hop(name) || name == header::CONTENT_LENGTH {
            // Let hyper compute accurate Content-Length / chunked framing for forwarded stream.
            continue;
        }
        dst.append(name.clone(), val.clone());
    }
    if let Some(cl) = src.get(header::CONTENT_LENGTH) {
        dst.insert(header::CONTENT_LENGTH, cl.clone());
    }
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str().to_ascii_lowercase().as_str(),
        "proxy-connection"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "connection"
            | "keep-alive"
            | "transfer-encoding"
    )
}

fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
}

fn capture_headers(headers: &HeaderMap) -> Vec<CapturedHeader> {
    headers
        .iter()
        .map(|(name, value)| CapturedHeader {
            name: name.as_str().to_string(),
            value: value.to_str().unwrap_or("<binary>").to_string(),
        })
        .collect()
}

fn header_string(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn format_version(ver: Version) -> String {
    match ver {
        Version::HTTP_09 => "HTTP/0.9",
        Version::HTTP_10 => "HTTP/1.0",
        Version::HTTP_11 => "HTTP/1.1",
        Version::HTTP_2 => "HTTP/2",
        Version::HTTP_3 => "HTTP/3",
        _ => "HTTP",
    }
    .to_string()
}

fn full_body(bytes: Bytes) -> ProxyBoxBody {
    Full::new(bytes).map_err(|never| match never {}).boxed()
}

fn simple_text_response(status: StatusCode, msg: &str) -> Response<ProxyBoxBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(full_body(Bytes::from(msg.to_string())))
        .unwrap_or_else(|_| Response::new(full_body(Bytes::new())))
}
