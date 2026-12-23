use std::io::Read as _;

use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use testrix_core::{detect_body_language, format_pretty_body};

use crate::model::{CaptureKind, CapturedBody, ContentCategory};

/// Maximum hex dump length rendered in the inspector for binary bodies.
const MAX_HEX_PREVIEW_BYTES: usize = 2048;

/// Decompresses chained HTTP `Content-Encoding` values (`gzip`, `x-gzip`, `deflate`, `br`).
///
/// Caps output at `max_decoded_bytes` to guard against compression bombs while preserving
/// the truncation flag.
pub fn decompress_body(
    raw: &[u8],
    content_encoding: Option<&str>,
    max_decoded_bytes: usize,
) -> (Vec<u8>, bool) {
    let Some(encoding_header) = content_encoding else {
        return (raw.to_vec(), false);
    };
    let encodings: Vec<String> = encoding_header
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "identity")
        .collect();
    if encodings.is_empty() {
        return (raw.to_vec(), false);
    }

    let mut current = raw.to_vec();
    let mut hit_limit = false;

    // HTTP applies encodings left-to-right, so decode in reverse order.
    for enc in encodings.iter().rev() {
        let decoded = match enc.as_str() {
            "gzip" | "x-gzip" => read_bounded(GzDecoder::new(current.as_slice()), max_decoded_bytes),
            "deflate" => match read_bounded(ZlibDecoder::new(current.as_slice()), max_decoded_bytes)
            {
                Ok(pair) => Ok(pair),
                Err(_) => read_bounded(DeflateDecoder::new(current.as_slice()), max_decoded_bytes),
            },
            "br" => read_bounded(
                brotli_decompressor::Decompressor::new(current.as_slice(), 4096),
                max_decoded_bytes,
            ),
            _ => return (current, hit_limit),
        };
        match decoded {
            Ok((bytes, truncated)) => {
                current = bytes;
                if truncated {
                    hit_limit = true;
                }
            }
            Err(_) => {
                // Keep previous bytes when partial stream or malformed encoding prevents decoding.
                return (current, hit_limit);
            }
        }
    }

    (current, hit_limit)
}

fn read_bounded<R: std::io::Read>(mut reader: R, max_bytes: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let limit = max_bytes.saturating_add(1) as u64;
    reader.by_ref().take(limit).read_to_end(&mut out)?;
    let truncated = out.len() > max_bytes;
    if truncated {
        out.truncate(max_bytes);
    }
    Ok((out, truncated))
}

/// Converts captured wire bytes into a display-ready [`CapturedBody`] with decompression,
/// binary detection, and safe JSON pretty-printing.
pub fn parse_captured_body(
    wire_bytes_captured: &[u8],
    total_wire_bytes: usize,
    wire_truncated: bool,
    content_type: Option<&str>,
    content_encoding: Option<&str>,
    max_body_bytes: usize,
) -> CapturedBody {
    let encoding_owned = content_encoding
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if wire_bytes_captured.is_empty() {
        return CapturedBody {
            wire_bytes: total_wire_bytes,
            decoded_bytes: 0,
            truncated: wire_truncated,
            is_binary: false,
            content_encoding: encoding_owned,
            text: String::new(),
            pretty_text: String::new(),
            language: "text".to_string(),
            raw_bytes: Vec::new(),
        };
    }

    let (decoded, decomp_truncated) =
        decompress_body(wire_bytes_captured, encoding_owned.as_deref(), max_body_bytes);
    let truncated = wire_truncated || decomp_truncated;
    let is_binary = looks_binary(&decoded, content_type);

    if is_binary {
        let preview = format_hex_preview(&decoded, MAX_HEX_PREVIEW_BYTES);
        return CapturedBody {
            wire_bytes: total_wire_bytes,
            decoded_bytes: decoded.len(),
            truncated,
            is_binary: true,
            content_encoding: encoding_owned,
            text: preview.clone(),
            pretty_text: preview,
            language: "text".to_string(),
            raw_bytes: decoded,
        };
    }

    let text = String::from_utf8_lossy(&decoded).into_owned();
    let pretty_text = if truncated {
        text.clone()
    } else {
        format_pretty_body(&text, content_type)
    };
    let language = detect_body_language(&pretty_text, content_type).to_string();

    CapturedBody {
        wire_bytes: total_wire_bytes,
        decoded_bytes: decoded.len(),
        truncated,
        is_binary: false,
        content_encoding: encoding_owned,
        text,
        pretty_text,
        language,
        raw_bytes: decoded,
    }
}

/// Classifies an exchange into a concise [`ContentCategory`] for sidebar grouping and filters.
pub fn classify_content(
    kind: CaptureKind,
    response_content_type: Option<&str>,
    request_content_type: Option<&str>,
    response_body: &CapturedBody,
) -> ContentCategory {
    match kind {
        CaptureKind::TunnelBypass => return ContentCategory::Tunnel,
        CaptureKind::WebSocket => return ContentCategory::WebSocket,
        CaptureKind::TlsError => return ContentCategory::Other,
        CaptureKind::Http | CaptureKind::HttpsMitm => {}
    }

    let ct = response_content_type
        .or(request_content_type)
        .unwrap_or("")
        .to_ascii_lowercase();

    if ct.contains("event-stream") {
        return ContentCategory::EventStream;
    }
    if ct.starts_with("image/") {
        return ContentCategory::Image;
    }
    if ct.contains("json") || ct.contains("+json") {
        return ContentCategory::Json;
    }
    if ct.contains("xml") || ct.contains("+xml") {
        return ContentCategory::Xml;
    }
    if ct.contains("html") {
        return ContentCategory::Html;
    }
    if ct.contains("x-www-form-urlencoded") || ct.contains("multipart/form-data") {
        return ContentCategory::Form;
    }
    if ct.contains("javascript") || ct.contains("ecmascript") || ct.contains("text/css") {
        return ContentCategory::Script;
    }
    if ct.starts_with("text/") {
        return ContentCategory::Text;
    }
    if ct.contains("octet-stream")
        || ct.contains("protobuf")
        || ct.contains("grpc")
        || ct.starts_with("audio/")
        || ct.starts_with("video/")
        || ct.starts_with("font/")
        || ct.contains("pdf")
        || ct.contains("zip")
    {
        return ContentCategory::Binary;
    }

    if response_body.is_binary {
        ContentCategory::Binary
    } else if response_body.language == "json" {
        ContentCategory::Json
    } else if response_body.language == "html" {
        ContentCategory::Html
    } else if !response_body.text.is_empty() {
        ContentCategory::Text
    } else {
        ContentCategory::Other
    }
}

fn looks_binary(bytes: &[u8], content_type: Option<&str>) -> bool {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    if ct.contains("svg+xml") {
        return false;
    }
    if ct.starts_with("image/")
        || ct.starts_with("audio/")
        || ct.starts_with("video/")
        || ct.starts_with("font/")
        || ct.contains("octet-stream")
        || ct.contains("application/pdf")
        || ct.contains("application/zip")
        || ct.contains("application/wasm")
        || ct.contains("protobuf")
        || ct.contains("application/grpc")
    {
        return true;
    }
    if ct.contains("json")
        || ct.contains("xml")
        || ct.contains("html")
        || ct.starts_with("text/")
        || ct.contains("javascript")
        || ct.contains("x-www-form-urlencoded")
    {
        return false;
    }

    let sample_len = bytes.len().min(512);
    let sample = &bytes[..sample_len];
    if sample.contains(&0) {
        return true;
    }
    std::str::from_utf8(sample).is_err()
}

fn format_hex_preview(bytes: &[u8], max_bytes: usize) -> String {
    let shown = bytes.len().min(max_bytes);
    let mut out = String::new();
    for (i, chunk) in bytes[..shown].chunks(16).enumerate() {
        let offset = i * 16;
        out.push_str(&format!("{offset:08x}  "));
        for j in 0..16 {
            if j < chunk.len() {
                out.push_str(&format!("{:02x} ", chunk[j]));
            } else {
                out.push_str("   ");
            }
            if j == 7 {
                out.push(' ');
            }
        }
        out.push_str(" |");
        for &b in chunk {
            let ch = if (0x20..=0x7e).contains(&b) {
                b as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push_str("|\n");
    }
    if bytes.len() > shown {
        out.push_str(&format!(
            "\n... ({} more bytes omitted from hex preview)",
            bytes.len() - shown
        ));
    }
    out
}
