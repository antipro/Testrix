//! Local HTTP/HTTPS MITM proxy server with Root CA management, OS system proxy toggling,
//! client process attribution, content decompression/classification, and HAR/YAML export.

mod cert;
mod decode;
mod error;
mod export;
mod model;
mod process;
mod server;
mod system_proxy;

pub use cert::{CaManager, CaStatus, install_ca_in_os, is_ca_trusted_in_os, remove_ca_from_os};
pub use decode::{classify_content, decompress_body, parse_captured_body};
pub use error::ProxyError;
pub use export::{exchange_to_curl, exchange_to_request_doc, export_har_1_2};
pub use model::{
    BypassMatcher, CaptureKind, CapturedBody, CapturedExchange, CapturedHeader, ContentCategory,
    DEFAULT_BIND_HOST, DEFAULT_BIND_PORT, DEFAULT_MAX_BODY_BYTES, DEFAULT_MAX_EXCHANGES,
    DEFAULT_SOCKS_PORT, ProcessInfo, ProxyConfig, ProxyEvent, default_bypass_rules,
    default_proxy_dir,
};
pub use process::resolve_client_process;
pub use server::{ProxyHandle, start_proxy_server};
pub use system_proxy::{
    SystemProxyManager, install_exit_cleanup_hooks, recover_system_proxy_on_startup,
    restore_global_system_proxy_now,
};
pub use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::sync::Arc;

    use bytes::Bytes;
    use flate2::{Compression, write::GzEncoder};
    use http::{Request, Response, StatusCode, header};
    use http_body_util::{BodyExt as _, Full};
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use rustls::{
        ClientConfig, RootCertStore,
        pki_types::{CertificateDer, ServerName},
    };
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::{TcpListener, TcpStream},
    };
    use tokio_rustls::TlsConnector;

    use super::*;

    #[test]
    fn bypass_matcher_handles_exact_wildcard_port_and_cidr() {
        let matcher = BypassMatcher::new(&[
            "localhost".into(),
            "*.apple.com".into(),
            ".internal".into(),
            "api.pinned.test:8443".into(),
            "192.168.0.0/16".into(),
            "fe80::/10".into(),
        ]);

        assert!(matcher.should_bypass("localhost", 8080));
        assert!(matcher.should_bypass("LOCALHOST", 443));
        assert!(matcher.should_bypass("icloud.apple.com", 443));
        assert!(matcher.should_bypass("apple.com", 443));
        assert!(!matcher.should_bypass("notapple.com", 443));
        assert!(matcher.should_bypass("svc.internal", 443));
        assert!(matcher.should_bypass("api.pinned.test", 8443));
        assert!(!matcher.should_bypass("api.pinned.test", 443));
        assert!(matcher.should_bypass("192.168.12.34", 443));
        assert!(!matcher.should_bypass("10.0.0.1", 443));
        assert!(matcher.should_bypass("[fe80::1]", 443));
    }

    #[test]
    fn ca_persists_reloads_and_signs_verifiable_leaf_certs() {
        let dir = tempfile::TempDir::new().unwrap();
        let ca1 = CaManager::load_or_generate(dir.path().to_path_buf()).unwrap();
        let fp1 = ca1.sha256_fingerprint();
        let ca1_der = ca1.cert_der();

        // Reload from disk and ensure identical fingerprint.
        let ca2 = CaManager::load_or_generate(dir.path().to_path_buf()).unwrap();
        assert_eq!(ca2.sha256_fingerprint(), fp1);

        let leaf_dns = ca2.server_config_for_host("api.example.test").unwrap();
        let leaf_ip = ca2.server_config_for_host("127.0.0.1").unwrap();
        assert!(Arc::ptr_eq(
            &leaf_dns,
            &ca2.server_config_for_host("API.EXAMPLE.TEST").unwrap()
        ));
        assert!(Arc::ptr_eq(
            &leaf_ip,
            &ca2.server_config_for_host("127.0.0.1").unwrap()
        ));

        // Verify a TLS handshake signed by the reloaded CA validates against the original CA cert.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(leaf_dns);

            let srv = tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let mut tls = acceptor.accept(sock).await.unwrap();
                let mut buf = [0u8; 4];
                let _ = tls.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"ping");
            });

            let mut roots = RootCertStore::empty();
            roots.add(CertificateDer::from(ca1_der)).unwrap();
            let client_cfg = ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(client_cfg));
            let tcp = TcpStream::connect(addr).await.unwrap();
            let sni = ServerName::try_from("api.example.test".to_string()).unwrap();
            let mut tls = connector.connect(sni, tcp).await.unwrap();
            tls.write_all(b"ping").await.unwrap();
            srv.await.unwrap();
        });

        // Regenerating rotates fingerprint and clears cache.
        let new_status = ca2.regenerate().unwrap();
        assert_ne!(new_status.sha256_fingerprint, fp1);
    }

    #[test]
    fn decompresses_gzip_detects_binary_and_classifies_content() {
        let json_payload = br#"{"hello":"world","count":42}"#;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(json_payload).unwrap();
        let gz = encoder.finish().unwrap();

        let body = parse_captured_body(
            &gz,
            gz.len(),
            false,
            Some("application/json"),
            Some("gzip"),
            1024 * 1024,
        );
        assert!(!body.is_binary);
        assert!(!body.truncated);
        assert_eq!(body.wire_bytes, gz.len());
        assert_eq!(body.decoded_bytes, json_payload.len());
        assert_eq!(body.language, "json");
        assert!(body.pretty_text.contains("\"hello\": \"world\""));

        let cat = classify_content(
            CaptureKind::HttpsMitm,
            Some("application/json"),
            None,
            &body,
        );
        assert_eq!(cat, ContentCategory::Json);

        let sse_cat = classify_content(
            CaptureKind::HttpsMitm,
            Some("text/event-stream; charset=utf-8"),
            None,
            &CapturedBody::default(),
        );
        assert_eq!(sse_cat, ContentCategory::EventStream);

        let bin = parse_captured_body(
            &[0x89, 0x50, 0x4e, 0x47, 0x00, 0x01],
            6,
            false,
            Some("image/png"),
            None,
            1024,
        );
        assert!(bin.is_binary);
        assert!(bin.text.contains("89 50 4e 47"));
    }

    #[test]
    fn proxy_intercepts_http_and_https_mitm_and_exports_har_and_yaml() {
        let dir = tempfile::TempDir::new().unwrap();
        let ca = Arc::new(CaManager::load_or_generate(dir.path().to_path_buf()).unwrap());
        let ca_der = ca.cert_der();

        let (event_tx, mut event_rx) = unbounded_channel();
        let cfg = ProxyConfig {
            bind_host: "127.0.0.1".into(),
            port: 0,
            socks_enabled: false,
            socks_port: 0,
            bypass_rules: vec!["bypass.local".into()],
            verify_upstream_tls: false,
            max_body_bytes: 1024 * 1024,
            auto_system_proxy: false,
        };
        let proxy = start_proxy_server(&cfg, Arc::clone(&ca), event_tx).unwrap();
        let proxy_addr = proxy.local_addr();

        // Start a local HTTP upstream and HTTPS upstream (using our CA to sign a test cert).
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let upstream_http_addr = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let io = TokioIo::new(sock);
                let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    let resp_json = format!(
                        r#"{{"echo":"{}"}}"#,
                        String::from_utf8_lossy(&body)
                    );
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from(resp_json)))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
            addr
        });

        let upstream_https_addr = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut srv_cfg = (*ca.server_config_for_host("127.0.0.1").unwrap()).clone();
            srv_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(srv_cfg));
            tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let tls = acceptor.accept(sock).await.unwrap();
                let io = TokioIo::new(tls);
                let svc = service_fn(|_req| async move {
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(StatusCode::CREATED)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from_static(br#"{"mitm":true}"#)))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
            addr
        });

        // 1. Plain HTTP request through proxy.
        rt.block_on(async {
            let tcp = TcpStream::connect(proxy_addr).await.unwrap();
            let io = TokioIo::new(tcp);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let req = Request::builder()
                .method("POST")
                .uri(format!("http://{upstream_http_addr}/v1/echo?foo=bar"))
                .header("host", upstream_http_addr.to_string())
                .header("content-type", "text/plain")
                .body(Full::new(Bytes::from_static(b"hi")))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body.as_ref(), br#"{"echo":"hi"}"#);
        });

        // 2. HTTPS CONNECT MITM request through proxy.
        rt.block_on(async {
            let mut tcp = TcpStream::connect(proxy_addr).await.unwrap();
            let connect_req = format!(
                "CONNECT {upstream_https_addr} HTTP/1.1\r\nHost: {upstream_https_addr}\r\n\r\n"
            );
            tcp.write_all(connect_req.as_bytes()).await.unwrap();
            let mut buf = [0u8; 256];
            let n = tcp.read(&mut buf).await.unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));

            let mut roots = RootCertStore::empty();
            roots.add(CertificateDer::from(ca_der)).unwrap();
            let client_cfg = ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(client_cfg));
            let sni = ServerName::try_from("127.0.0.1".to_string()).unwrap();
            let tls = connector.connect(sni, tcp).await.unwrap();
            let io = TokioIo::new(tls);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let req = Request::builder()
                .method("GET")
                .uri("/secure")
                .header("host", upstream_https_addr.to_string())
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            let status = resp.status();
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                status,
                StatusCode::CREATED,
                "unexpected status {status}: {}",
                String::from_utf8_lossy(&body)
            );
            assert_eq!(body.as_ref(), br#"{"mitm":true}"#);
        });

        // 3. Self-loop protection returns 508.
        rt.block_on(async {
            let tcp = TcpStream::connect(proxy_addr).await.unwrap();
            let io = TokioIo::new(tcp);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let req = Request::builder()
                .method("GET")
                .uri(format!("http://{proxy_addr}/loop"))
                .header("host", proxy_addr.to_string())
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::LOOP_DETECTED);
        });

        // Wait briefly for events to flush.
        std::thread::sleep(std::time::Duration::from_millis(120));
        let mut by_id = std::collections::BTreeMap::new();
        while let Ok(ev) = event_rx.try_recv() {
            if let ProxyEvent::ExchangeUpdated(ex) = ev {
                by_id.insert(ex.id, *ex);
            }
        }
        let entries: Vec<CapturedExchange> = by_id.into_values().collect();
        assert!(entries.len() >= 2, "expected HTTP + HTTPS entries, got {entries:?}");

        let http_entry = entries
            .iter()
            .find(|e| e.kind == CaptureKind::Http && e.path == "/v1/echo?foo=bar")
            .expect("HTTP entry captured");
        assert!(http_entry.completed);
        assert_eq!(http_entry.status_code, Some(200));
        assert_eq!(http_entry.request_body.text, "hi");
        assert!(http_entry.response_body.text.contains("echo"));
        assert_eq!(http_entry.category, ContentCategory::Json);

        let mitm_entry = entries
            .iter()
            .find(|e| e.kind == CaptureKind::HttpsMitm && e.path == "/secure")
            .expect("HTTPS MITM entry captured");
        assert!(mitm_entry.completed);
        assert_eq!(mitm_entry.status_code, Some(201));
        assert!(mitm_entry.response_body.text.contains("mitm"));

        // Verify HAR 1.2 export, RequestDoc conversion, and cURL codegen.
        let har_json = export_har_1_2(&entries);
        let har: serde_json::Value = serde_json::from_str(&har_json).unwrap();
        assert_eq!(har["log"]["version"], "1.2");
        assert_eq!(har["log"]["entries"].as_array().unwrap().len(), entries.len());

        let doc = exchange_to_request_doc(http_entry);
        assert_eq!(doc.request.method, testrix_core::HttpMethod::Post);
        assert_eq!(doc.request.params.len(), 1);
        assert_eq!(doc.request.params[0].name, "foo");
        assert_eq!(doc.request.params[0].value, "bar");

        let curl = exchange_to_curl(http_entry);
        assert!(curl.contains("curl"));
        assert!(curl.contains("/v1/echo"));

        proxy.stop();
    }

    #[test]
    fn proxy_supports_http2_mitm_and_bypass_tunnel() {
        let dir = tempfile::TempDir::new().unwrap();
        let ca = Arc::new(CaManager::load_or_generate(dir.path().to_path_buf()).unwrap());
        let ca_der = ca.cert_der();

        let (event_tx, mut event_rx) = unbounded_channel();
        let cfg = ProxyConfig {
            bind_host: "127.0.0.1".into(),
            port: 0,
            socks_enabled: false,
            socks_port: 0,
            bypass_rules: vec!["127.0.0.1:0".into()], // updated below dynamically
            verify_upstream_tls: false,
            max_body_bytes: 1024 * 1024,
            auto_system_proxy: false,
        };
        let proxy = start_proxy_server(&cfg, Arc::clone(&ca), event_tx).unwrap();
        let proxy_addr = proxy.local_addr();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        // Start a real HTTP/2 TLS upstream server.
        let h2_upstream_addr = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut srv_cfg = (*ca.server_config_for_host("127.0.0.1").unwrap()).clone();
            srv_cfg.alpn_protocols = vec![b"h2".to_vec()];
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(srv_cfg));
            tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let tls = acceptor.accept(sock).await.unwrap();
                let io = TokioIo::new(tls);
                let svc = service_fn(|_req: Request<hyper::body::Incoming>| async move {
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from_static(br#"{"proto":"h2"}"#)))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http2::Builder::new(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .serve_connection(io, svc)
                .await;
            });
            addr
        });

        // Start a raw echo server for bypass tunnel test.
        let bypass_addr = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 5];
                let _ = sock.read_exact(&mut buf).await.unwrap();
                sock.write_all(&buf).await.unwrap();
            });
            addr
        });
        proxy.update_bypass_rules(&[format!("127.0.0.1:{}", bypass_addr.port())]);

        // 1. HTTP/2 client -> MITM proxy -> HTTP/2 upstream.
        rt.block_on(async {
            let mut tcp = TcpStream::connect(proxy_addr).await.unwrap();
            let connect_req = format!(
                "CONNECT {h2_upstream_addr} HTTP/1.1\r\nHost: {h2_upstream_addr}\r\n\r\n"
            );
            tcp.write_all(connect_req.as_bytes()).await.unwrap();
            let mut buf = [0u8; 256];
            let n = tcp.read(&mut buf).await.unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));

            let mut roots = RootCertStore::empty();
            roots.add(CertificateDer::from(ca_der)).unwrap();
            let mut client_cfg = ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
            client_cfg.alpn_protocols = vec![b"h2".to_vec()];
            let connector = TlsConnector::from(Arc::new(client_cfg));
            let sni = ServerName::try_from("127.0.0.1".to_string()).unwrap();
            let tls = connector.connect(sni, tcp).await.unwrap();
            assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
            let io = TokioIo::new(tls);
            let (mut sender, conn) =
                hyper::client::conn::http2::handshake(hyper_util::rt::TokioExecutor::new(), io)
                    .await
                    .unwrap();
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let req = Request::builder()
                .method("GET")
                .uri(format!("https://{h2_upstream_addr}/h2-test"))
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body.as_ref(), br#"{"proto":"h2"}"#);
        });

        // 2. Bypassed CONNECT tunnel relays raw TCP without TLS interception.
        rt.block_on(async {
            let mut tcp = TcpStream::connect(proxy_addr).await.unwrap();
            let connect_req =
                format!("CONNECT {bypass_addr} HTTP/1.1\r\nHost: {bypass_addr}\r\n\r\n");
            tcp.write_all(connect_req.as_bytes()).await.unwrap();
            let mut buf = [0u8; 256];
            let n = tcp.read(&mut buf).await.unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));
            tcp.write_all(b"hello").await.unwrap();
            let mut echo = [0u8; 5];
            tcp.read_exact(&mut echo).await.unwrap();
            assert_eq!(&echo, b"hello");
        });

        std::thread::sleep(std::time::Duration::from_millis(120));
        let mut by_id = std::collections::BTreeMap::new();
        while let Ok(ev) = event_rx.try_recv() {
            if let ProxyEvent::ExchangeUpdated(ex) = ev {
                by_id.insert(ex.id, *ex);
            }
        }
        let entries: Vec<CapturedExchange> = by_id.into_values().collect();
        assert!(
            entries
                .iter()
                .any(|e| e.kind == CaptureKind::HttpsMitm && e.http_version == "HTTP/2" && e.path == "/h2-test"),
            "missing HTTP/2 MITM capture in {entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|e| e.kind == CaptureKind::TunnelBypass && e.category == ContentCategory::Tunnel),
            "missing bypass tunnel capture in {entries:?}"
        );

        proxy.stop();
    }

    #[test]
    fn proxy_auto_tunnels_non_tls_and_auto_bypasses_rejected_tls_hosts() {
        let dir = tempfile::TempDir::new().unwrap();
        let ca = Arc::new(CaManager::load_or_generate(dir.path().to_path_buf()).unwrap());
        let (event_tx, mut event_rx) = unbounded_channel();
        let cfg = ProxyConfig {
            bind_host: "127.0.0.1".into(),
            port: 0,
            socks_enabled: false,
            socks_port: 0,
            bypass_rules: vec![], // intentionally empty: no manual rules!
            verify_upstream_tls: false,
            max_body_bytes: 1024 * 1024,
            auto_system_proxy: false,
        };
        let proxy = start_proxy_server(&cfg, Arc::clone(&ca), event_tx).unwrap();
        let proxy_addr = proxy.local_addr();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        // 1. Raw non-TLS server (simulating custom protocol like DingTalk LWP over CONNECT).
        let raw_addr = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8];
                sock.read_exact(&mut buf).await.unwrap();
                sock.write_all(&buf).await.unwrap();
            });
            addr
        });

        rt.block_on(async {
            let mut tcp = TcpStream::connect(proxy_addr).await.unwrap();
            let req = format!("CONNECT {raw_addr} HTTP/1.1\r\nHost: {raw_addr}\r\n\r\n");
            tcp.write_all(req.as_bytes()).await.unwrap();
            let mut resp_buf = [0u8; 128];
            let n = tcp.read(&mut resp_buf).await.unwrap();
            assert!(String::from_utf8_lossy(&resp_buf[..n]).starts_with("HTTP/1.1 200"));
            tcp.write_all(b"LWP-PING").await.unwrap();
            let mut echo = [0u8; 8];
            tcp.read_exact(&mut echo).await.unwrap();
            assert_eq!(&echo, b"LWP-PING");
        });

        // 2. Pinned TLS server: first attempt rejects MITM CA -> auto-bypassed -> second attempt
        // goes straight through raw passthrough!
        let pinned_addr = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4];
                sock.read_exact(&mut buf).await.unwrap();
                sock.write_all(b"PASS").await.unwrap();
            });
            addr
        });

        // First attempt: client uses empty root store so it rejects our MITM cert.
        rt.block_on(async {
            let mut tcp = TcpStream::connect(proxy_addr).await.unwrap();
            let req = format!("CONNECT {pinned_addr} HTTP/1.1\r\nHost: {pinned_addr}\r\n\r\n");
            tcp.write_all(req.as_bytes()).await.unwrap();
            let mut resp_buf = [0u8; 128];
            let n = tcp.read(&mut resp_buf).await.unwrap();
            assert!(String::from_utf8_lossy(&resp_buf[..n]).starts_with("HTTP/1.1 200"));

            let empty_roots = RootCertStore::empty();
            let client_cfg = ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(empty_roots)
            .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(client_cfg));
            let sni = ServerName::try_from("127.0.0.1".to_string()).unwrap();
            assert!(connector.connect(sni, tcp).await.is_err());
        });

        std::thread::sleep(std::time::Duration::from_millis(80));

        // Second attempt to the exact same host:port transparently tunnels raw bytes!
        rt.block_on(async {
            let mut tcp = TcpStream::connect(proxy_addr).await.unwrap();
            let req = format!("CONNECT {pinned_addr} HTTP/1.1\r\nHost: {pinned_addr}\r\n\r\n");
            tcp.write_all(req.as_bytes()).await.unwrap();
            let mut resp_buf = [0u8; 128];
            let n = tcp.read(&mut resp_buf).await.unwrap();
            assert!(String::from_utf8_lossy(&resp_buf[..n]).starts_with("HTTP/1.1 200"));
            tcp.write_all(b"TEST").await.unwrap();
            let mut echo = [0u8; 4];
            tcp.read_exact(&mut echo).await.unwrap();
            assert_eq!(&echo, b"PASS");
        });

        std::thread::sleep(std::time::Duration::from_millis(80));
        let mut saw_tls_err = false;
        let mut saw_tunnel = false;
        while let Ok(ev) = event_rx.try_recv() {
            if let ProxyEvent::ExchangeUpdated(ex) = ev {
                if ex.kind == CaptureKind::TlsError {
                    saw_tls_err = true;
                }
                if ex.kind == CaptureKind::TunnelBypass {
                    saw_tunnel = true;
                }
            }
        }
        assert!(saw_tls_err);
        assert!(saw_tunnel);

        proxy.stop();
    }

    #[test]
    fn extracts_sni_from_real_tls_client_hello_record() {
        let client_cfg = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
        let sni = ServerName::try_from("tls-desktop.dingtalk.com".to_string()).unwrap();
        let mut conn = rustls::ClientConnection::new(Arc::new(client_cfg), sni).unwrap();
        let mut record = Vec::new();
        conn.write_tls(&mut record).unwrap();

        assert_eq!(
            server::extract_sni_from_tls_record(&record).as_deref(),
            Some("tls-desktop.dingtalk.com")
        );
    }

    #[test]
    fn socks5_proxy_intercepts_plain_http_and_https_mitm() {
        let dir = tempfile::TempDir::new().unwrap();
        let ca = Arc::new(CaManager::load_or_generate(dir.path().to_path_buf()).unwrap());
        let ca_der = ca.cert_der();

        let (event_tx, mut event_rx) = unbounded_channel();
        let cfg = ProxyConfig {
            bind_host: "127.0.0.1".into(),
            port: 0,
            socks_enabled: true,
            socks_port: 0,
            bypass_rules: vec![],
            verify_upstream_tls: false,
            max_body_bytes: 1024 * 1024,
            auto_system_proxy: false,
        };
        let proxy = start_proxy_server(&cfg, Arc::clone(&ca), event_tx).unwrap();
        let socks_addr = proxy.socks_addr().expect("SOCKS5 listener enabled");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let http_upstream = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let io = TokioIo::new(sock);
                let svc = service_fn(|_req: Request<hyper::body::Incoming>| async move {
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from_static(br#"{"via":"socks5-http"}"#)))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
            addr
        });

        let https_upstream = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut srv_cfg = (*ca.server_config_for_host("127.0.0.1").unwrap()).clone();
            srv_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(srv_cfg));
            tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let tls = acceptor.accept(sock).await.unwrap();
                let io = TokioIo::new(tls);
                let svc = service_fn(|_req: Request<hyper::body::Incoming>| async move {
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from_static(br#"{"via":"socks5-https"}"#)))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
            addr
        });

        async fn socks5_connect(socks_addr: std::net::SocketAddr, target: std::net::SocketAddr) -> TcpStream {
            let mut s = TcpStream::connect(socks_addr).await.unwrap();
            // Greeting: VER=5, NMETHODS=1, METHOD=0 (No Auth)
            s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
            let mut greet_resp = [0u8; 2];
            s.read_exact(&mut greet_resp).await.unwrap();
            assert_eq!(greet_resp, [0x05, 0x00]);
            // CONNECT IPv4
            let ip = match target.ip() {
                std::net::IpAddr::V4(v4) => v4.octets(),
                _ => panic!("expected IPv4"),
            };
            let port = target.port().to_be_bytes();
            let mut req = [0u8; 10];
            req[0] = 0x05;
            req[1] = 0x01;
            req[2] = 0x00;
            req[3] = 0x01;
            req[4..8].copy_from_slice(&ip);
            req[8..10].copy_from_slice(&port);
            s.write_all(&req).await.unwrap();
            let mut conn_resp = [0u8; 10];
            s.read_exact(&mut conn_resp).await.unwrap();
            assert_eq!(conn_resp[0], 0x05);
            assert_eq!(conn_resp[1], 0x00);
            s
        }

        // 1. Plain HTTP over SOCKS5
        rt.block_on(async {
            let stream = socks5_connect(socks_addr, http_upstream).await;
            let io = TokioIo::new(stream);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let req = Request::builder()
                .method("GET")
                .uri("/s5-http")
                .header("host", http_upstream.to_string())
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body.as_ref(), br#"{"via":"socks5-http"}"#);
        });

        // 2. HTTPS MITM over SOCKS5
        rt.block_on(async {
            let stream = socks5_connect(socks_addr, https_upstream).await;
            let mut roots = RootCertStore::empty();
            roots.add(CertificateDer::from(ca_der)).unwrap();
            let client_cfg = ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(client_cfg));
            let sni = ServerName::try_from("127.0.0.1".to_string()).unwrap();
            let tls = connector.connect(sni, stream).await.unwrap();
            let io = TokioIo::new(tls);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let req = Request::builder()
                .method("GET")
                .uri("/s5-https")
                .header("host", https_upstream.to_string())
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body.as_ref(), br#"{"via":"socks5-https"}"#);
        });

        std::thread::sleep(std::time::Duration::from_millis(120));
        let mut by_id = std::collections::BTreeMap::new();
        while let Ok(ev) = event_rx.try_recv() {
            if let ProxyEvent::ExchangeUpdated(ex) = ev {
                by_id.insert(ex.id, *ex);
            }
        }
        let entries: Vec<CapturedExchange> = by_id.into_values().collect();
        assert!(
            entries.iter().any(|e| e.kind == CaptureKind::Http && e.scheme == "http" && e.path == "/s5-http"),
            "missing SOCKS5 plain HTTP entry in {entries:?}"
        );
        assert!(
            entries.iter().any(|e| e.kind == CaptureKind::HttpsMitm && e.scheme == "https" && e.path == "/s5-https"),
            "missing SOCKS5 HTTPS MITM entry in {entries:?}"
        );

        proxy.stop();
    }
}
