use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use testrix_core::{
    AuthConfig, CodegenTarget, EffectiveAuth, HttpMethod, HttpRequestDoc, KeyValueRow,
    PreparedBody, PreparedHeader, PreparedRequest, RawBodyFormat, RequestBody, ResolvedAuth,
    generate_id, generate_request_code,
};

use crate::model::{CapturedExchange, CapturedHeader};

/// Exports captured exchanges as valid HAR 1.2 JSON (with `_process` metadata extension).
pub fn export_har_1_2(entries: &[CapturedExchange]) -> String {
    let har_entries: Vec<Value> = entries.iter().map(exchange_to_har_entry).collect();
    let har = json!({
        "log": {
            "version": "1.2",
            "creator": {
                "name": "Testrix Proxy",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "entries": har_entries,
        }
    });
    serde_json::to_string_pretty(&har).unwrap_or_else(|_| "{}".to_string())
}

fn exchange_to_har_entry(entry: &CapturedExchange) -> Value {
    let req_headers: Vec<Value> = entry
        .request_headers
        .iter()
        .map(header_to_har)
        .collect();
    let resp_headers: Vec<Value> = entry
        .response_headers
        .iter()
        .map(header_to_har)
        .collect();
    let query_string: Vec<Value> = entry
        .query_pairs()
        .into_iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect();

    let post_data = if !entry.request_body.raw_bytes.is_empty() || !entry.request_body.text.is_empty()
    {
        let mime = entry
            .request_content_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let text = if entry.request_body.is_binary {
            BASE64.encode(&entry.request_body.raw_bytes)
        } else {
            entry.request_body.text.clone()
        };
        json!({
            "mimeType": mime,
            "text": text,
        })
    } else {
        Value::Null
    };

    let mut content = json!({
        "size": entry.response_body.decoded_bytes,
        "mimeType": entry.response_content_type.clone().unwrap_or_default(),
        "text": if entry.response_body.is_binary {
            BASE64.encode(&entry.response_body.raw_bytes)
        } else {
            entry.response_body.text.clone()
        },
    });
    if entry.response_body.is_binary
        && let Some(obj) = content.as_object_mut()
    {
        obj.insert("encoding".to_string(), json!("base64"));
    }

    let req_headers_size = estimate_headers_size(&entry.request_headers);
    let resp_headers_size = estimate_headers_size(&entry.response_headers);
    let time_ms = entry.duration_ms.unwrap_or(0) as f64;

    let mut har_request = json!({
        "method": entry.method,
        "url": entry.url,
        "httpVersion": entry.http_version,
        "cookies": [],
        "headers": req_headers,
        "queryString": query_string,
        "headersSize": req_headers_size,
        "bodySize": entry.request_body.wire_bytes,
    });
    if !post_data.is_null()
        && let Some(obj) = har_request.as_object_mut()
    {
        obj.insert("postData".to_string(), post_data);
    }

    let mut result = json!({
        "startedDateTime": entry.started_at.to_rfc3339(),
        "time": time_ms,
        "request": har_request,
        "response": {
            "status": entry.status_code.unwrap_or(0),
            "statusText": entry.reason,
            "httpVersion": entry.http_version,
            "cookies": [],
            "headers": resp_headers,
            "content": content,
            "redirectURL": find_header_value(&entry.response_headers, "location").unwrap_or_default(),
            "headersSize": resp_headers_size,
            "bodySize": entry.response_body.wire_bytes,
        },
        "cache": {},
        "timings": {
            "send": -1,
            "wait": time_ms,
            "receive": 0,
        },
        "_kind": entry.kind.label(),
        "_category": entry.category.label(),
    });
    if let Some(proc_info) = &entry.process
        && let Some(obj) = result.as_object_mut()
    {
        obj.insert(
            "_process".to_string(),
            json!({
                "pid": proc_info.pid,
                "name": proc_info.name,
            }),
        );
    }
    if let Some(err) = &entry.error
        && let Some(obj) = result.as_object_mut()
    {
        obj.insert("_error".to_string(), json!(err));
    }
    result
}

fn header_to_har(h: &CapturedHeader) -> Value {
    json!({
        "name": h.name,
        "value": h.value,
    })
}

fn estimate_headers_size(headers: &[CapturedHeader]) -> usize {
    headers
        .iter()
        .map(|h| h.name.len() + 2 + h.value.len() + 2)
        .sum()
}

fn find_header_value(headers: &[CapturedHeader], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.clone())
}

/// Converts a captured exchange into a Testrix [`HttpRequestDoc`] ready to open or save as YAML.
pub fn exchange_to_request_doc(entry: &CapturedExchange) -> HttpRequestDoc {
    let method = match entry.method.to_ascii_uppercase().as_str() {
        "POST" => HttpMethod::Post,
        "PUT" => HttpMethod::Put,
        "DELETE" => HttpMethod::Delete,
        "PATCH" => HttpMethod::Patch,
        "HEAD" => HttpMethod::Head,
        "OPTIONS" => HttpMethod::Options,
        _ => HttpMethod::Get,
    };

    let (base_url, params) = if let Ok(mut parsed) = url::Url::parse(&entry.url) {
        let params: Vec<KeyValueRow> = parsed
            .query_pairs()
            .map(|(k, v)| KeyValueRow::new(k.into_owned(), v.into_owned()))
            .collect();
        parsed.set_query(None);
        (parsed.to_string(), params)
    } else {
        (entry.url.clone(), Vec::new())
    };

    let name_path = entry
        .path
        .split('?')
        .next()
        .unwrap_or(&entry.path)
        .trim_end_matches('/');
    let short_name = if name_path.is_empty() || name_path == "/" {
        format!("{} {}", entry.method, entry.host)
    } else {
        format!("{} {}", entry.method, name_path)
    };

    let mut doc = HttpRequestDoc::new(generate_id("req"), short_name, method, base_url);
    doc.request.auth = AuthConfig::None;
    doc.request.params = params;
    doc.request.headers = entry
        .request_headers
        .iter()
        .filter(|h| {
            let lower = h.name.to_ascii_lowercase();
            !lower.starts_with(':')
                && lower != "host"
                && lower != "content-length"
                && lower != "connection"
                && lower != "proxy-connection"
                && lower != "transfer-encoding"
                && lower != "keep-alive"
                && lower != "accept-encoding"
        })
        .map(|h| KeyValueRow::new(h.name.clone(), h.value.clone()))
        .collect();

    if !entry.request_body.text.is_empty() && !entry.request_body.is_binary {
        let ct = entry
            .request_content_type
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        if ct.contains("json") || entry.request_body.language == "json" {
            doc.request.body = RequestBody::Json {
                content: entry.request_body.pretty_text.clone(),
            };
        } else if ct.contains("x-www-form-urlencoded") {
            let fields: Vec<KeyValueRow> =
                url::form_urlencoded::parse(entry.request_body.text.as_bytes())
                    .map(|(k, v)| KeyValueRow::new(k.into_owned(), v.into_owned()))
                    .collect();
            doc.request.body = RequestBody::FormUrlEncoded { fields };
        } else {
            let format = if ct.contains("xml") {
                RawBodyFormat::Xml
            } else if ct.contains("html") {
                RawBodyFormat::Html
            } else if ct.contains("javascript") {
                RawBodyFormat::Javascript
            } else {
                RawBodyFormat::Text
            };
            doc.request.body = RequestBody::Raw {
                content: entry.request_body.text.clone(),
                raw_format: format,
            };
        }
    }

    doc
}

/// Generates a cURL command for a captured exchange using Testrix's shared code generator.
pub fn exchange_to_curl(entry: &CapturedExchange) -> String {
    let doc = exchange_to_request_doc(entry);
    let headers: Vec<PreparedHeader> = entry
        .request_headers
        .iter()
        .filter(|h| {
            let lower = h.name.to_ascii_lowercase();
            !lower.starts_with(':')
                && lower != "host"
                && lower != "content-length"
                && lower != "connection"
                && lower != "proxy-connection"
                && lower != "transfer-encoding"
                && lower != "keep-alive"
                && lower != "accept-encoding"
        })
        .map(|h| PreparedHeader {
            name: h.name.clone(),
            value: h.value.clone(),
            secret: false,
        })
        .collect();
    let body = if !entry.request_body.text.is_empty() && !entry.request_body.is_binary {
        let ct = entry
            .request_content_type
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        if ct.contains("x-www-form-urlencoded") {
            let fields: Vec<(String, String)> =
                url::form_urlencoded::parse(entry.request_body.text.as_bytes())
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
            PreparedBody::FormUrlEncoded { fields }
        } else {
            PreparedBody::Text {
                content: entry.request_body.text.clone(),
            }
        }
    } else {
        PreparedBody::None
    };
    let prepared = PreparedRequest {
        request_id: doc.id,
        name: doc.name,
        method: doc.request.method,
        url: entry.url.clone(),
        headers,
        body,
        settings: doc.request.settings,
        resolved_auth: ResolvedAuth {
            effective: EffectiveAuth::None,
            source: None,
            chain: Vec::new(),
        },
        unresolved_variables: Vec::new(),
    };
    generate_request_code(&prepared, CodegenTarget::Curl)
}
