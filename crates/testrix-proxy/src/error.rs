use thiserror::Error;

/// Errors produced by the local HTTP/HTTPS MITM proxy subsystem.
#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("proxy runtime error: {0}")]
    Runtime(String),

    #[error("failed to bind proxy listener on {addr}: {reason}")]
    Bind { addr: String, reason: String },

    #[error("certificate error: {0}")]
    Certificate(String),

    #[error("system proxy error: {0}")]
    SystemProxy(String),

    #[error("IO error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("configuration error: {0}")]
    Config(String),
}
