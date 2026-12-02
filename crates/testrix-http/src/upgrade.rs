//! GitHub Releases upgrade checking, asset downloading, and installer launching.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use quick_xml::Reader;
use quick_xml::events::Event;
use quick_xml::escape::unescape;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

/// GitHub REST API endpoint for the latest Testrix release.
pub const GITHUB_RELEASES_LATEST_API: &str =
    "https://api.github.com/repos/antipro/Testrix/releases/latest";

/// GitHub Atom feed endpoint for Testrix releases (avoids REST API rate limits).
pub const GITHUB_RELEASES_ATOM: &str = "https://github.com/antipro/Testrix/releases.atom";

/// GitHub expanded assets base URL for a release tag (avoids REST API rate limits).
pub const GITHUB_EXPANDED_ASSETS_BASE: &str =
    "https://github.com/antipro/Testrix/releases/expanded_assets";

/// Public GitHub Releases page used as a fallback link.
pub const GITHUB_RELEASES_PAGE: &str = "https://github.com/antipro/Testrix/releases";

/// Metadata for a single downloadable release asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
}

/// Summary of the latest GitHub release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub name: String,
    pub body: String,
    pub html_url: String,
    pub asset: Option<ReleaseAsset>,
}

/// Result of comparing the running version against the latest GitHub release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeCheckResult {
    pub current_version: String,
    pub latest: ReleaseInfo,
    pub has_upgrade: bool,
}

/// Thread-safe download progress tracker shared between the downloader and UI.
#[derive(Debug, Default)]
pub struct DownloadProgressState {
    pub downloaded: AtomicU64,
    pub total: AtomicU64,
}

impl DownloadProgressState {
    /// Creates a new zeroed progress tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `(downloaded_bytes, total_bytes_if_known)`.
    pub fn snapshot(&self) -> (u64, Option<u64>) {
        let downloaded = self.downloaded.load(AtomicOrdering::Relaxed);
        let total = self.total.load(AtomicOrdering::Relaxed);
        (downloaded, (total > 0).then_some(total))
    }
}

#[derive(Debug, Deserialize)]
struct GitHubReleasePayload {
    tag_name: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubAssetPayload>,
}

#[derive(Debug, Deserialize)]
struct GitHubAssetPayload {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedVersion {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

fn parse_version(raw: &str) -> Option<ParsedVersion> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if stripped.is_empty() {
        return None;
    }
    let (core, prerelease) = match stripped.split_once('-') {
        Some((c, pre)) => (c, Some(pre.trim().to_string()).filter(|s| !s.is_empty())),
        None => (stripped, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts
        .next()
        .map(|s| s.parse::<u64>())
        .transpose()
        .ok()?
        .unwrap_or(0);
    let patch = parts
        .next()
        .map(|s| s.parse::<u64>())
        .transpose()
        .ok()?
        .unwrap_or(0);

    Some(ParsedVersion {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut a_parts = a.split('.');
    let mut b_parts = b.split('.');
    loop {
        match (a_parts.next(), b_parts.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ap), Some(bp)) => {
                let ord = match (ap.parse::<u64>(), bp.parse::<u64>()) {
                    (Ok(an), Ok(bn)) => an.cmp(&bn),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => ap.cmp(bp),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// Returns `true` when `latest` represents a strictly newer version than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let Some(cur) = parse_version(current) else {
        return false;
    };
    let Some(lat) = parse_version(latest) else {
        return false;
    };

    match (lat.major, lat.minor, lat.patch).cmp(&(cur.major, cur.minor, cur.patch)) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => match (cur.prerelease.as_deref(), lat.prerelease.as_deref()) {
            (Some(_), None) => true,
            (None, Some(_)) | (None, None) => false,
            (Some(cp), Some(lp)) => compare_prerelease(lp, cp) == Ordering::Greater,
        },
    }
}

fn linux_prefers_deb() -> bool {
    Path::new("/etc/debian_version").exists() || Path::new("/usr/bin/dpkg").exists()
}

/// Selects the most appropriate installer asset for the current operating system.
pub fn select_platform_asset(assets: &[ReleaseAsset]) -> Option<ReleaseAsset> {
    select_asset_for_os(assets, std::env::consts::OS, linux_prefers_deb())
}

fn select_asset_for_os(
    assets: &[ReleaseAsset],
    target_os: &str,
    prefer_deb: bool,
) -> Option<ReleaseAsset> {
    let find_ext = |ext: &str| -> Option<ReleaseAsset> {
        assets
            .iter()
            .find(|a| a.name.to_ascii_lowercase().ends_with(ext))
            .cloned()
    };

    match target_os {
        "macos" => find_ext(".dmg"),
        "windows" => find_ext(".msi").or_else(|| find_ext(".exe")),
        "linux" => {
            if prefer_deb {
                find_ext(".deb").or_else(|| find_ext(".rpm"))
            } else {
                find_ext(".rpm").or_else(|| find_ext(".deb"))
            }
        }
        _ => None,
    }
}

fn parse_release_payload(payload: GitHubReleasePayload) -> Option<ReleaseInfo> {
    if payload.draft || payload.prerelease {
        return None;
    }
    let assets: Vec<ReleaseAsset> = payload
        .assets
        .into_iter()
        .map(|a| ReleaseAsset {
            name: a.name,
            download_url: a.browser_download_url,
            size: a.size,
        })
        .collect();
    let asset = select_platform_asset(&assets);
    let html_url = if payload.html_url.trim().is_empty() {
        GITHUB_RELEASES_PAGE.to_string()
    } else {
        payload.html_url
    };
    let name = if payload.name.trim().is_empty() {
        payload.tag_name.clone()
    } else {
        payload.name
    };
    Some(ReleaseInfo {
        tag_name: payload.tag_name,
        name,
        body: payload.body,
        html_url,
        asset,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AtomReleaseEntry {
    tag_name: String,
    title: String,
    html_url: String,
    body: String,
}

fn extract_tag_from_url_or_id(html_url: &str, id: &str, title: &str) -> String {
    if let Some((_, tag)) = html_url.rsplit_once("/releases/tag/") {
        let tag = tag.trim().trim_end_matches('/');
        if !tag.is_empty() {
            return tag.to_string();
        }
    }
    if let Some((_, tag)) = id.rsplit_once('/') {
        let tag = tag.trim();
        if !tag.is_empty() {
            return tag.to_string();
        }
    }
    title.trim().to_string()
}

fn decode_html_entities(input: &str) -> String {
    let mut out = unescape(input)
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| input.to_string());
    if out.contains("&nbsp;") {
        out = out.replace("&nbsp;", " ");
    }
    out
}

fn resolve_general_ref(e: &quick_xml::events::BytesRef<'_>) -> Option<String> {
    let name = e.decode().ok()?;
    Some(decode_html_entities(&format!("&{name};")))
}

/// Converts HTML release notes from GitHub's Atom feed into readable plain text.
fn html_to_plain_text(html: &str) -> String {
    let mut reader = Reader::from_str(html);
    reader.config_mut().check_end_names = false;
    reader.config_mut().trim_text(false);

    let mut out = String::new();
    let mut in_table_cell = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let tag = e.local_name();
                match tag.as_ref() {
                    b"li" => {
                        if !out.ends_with('\n') && !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str("- ");
                    }
                    b"h1" | b"h2" | b"h3" | b"h4" | b"h5" | b"h6" | b"p" | b"tr" => {
                        if !out.ends_with('\n') && !out.is_empty() {
                            out.push('\n');
                        }
                    }
                    b"td" | b"th" => {
                        if in_table_cell && !out.ends_with(' ') && !out.ends_with('\n') {
                            out.push_str("  ");
                        }
                        in_table_cell = true;
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == b"br" {
                    out.push('\n');
                }
            }
            Ok(Event::End(e)) => {
                let tag = e.local_name();
                match tag.as_ref() {
                    b"h1" | b"h2" | b"h3" | b"h4" | b"h5" | b"h6" | b"p" | b"li" | b"ul"
                    | b"ol" | b"tr" | b"table" => {
                        if !out.ends_with('\n') && !out.is_empty() {
                            out.push('\n');
                        }
                        if tag.as_ref() == b"tr" {
                            in_table_cell = false;
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if let Ok(raw) = e.decode() {
                    out.push_str(&decode_html_entities(&raw));
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if let Some(ch) = resolve_general_ref(&e) {
                    out.push_str(&ch);
                }
            }
            Ok(Event::CData(e)) => {
                if let Ok(raw) = std::str::from_utf8(e.as_ref()) {
                    out.push_str(raw);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    // Collapse runs of more than two newlines and trim surrounding whitespace.
    let mut cleaned = String::with_capacity(out.len());
    let mut newline_run = 0usize;
    for ch in out.trim().chars() {
        if ch == '\n' {
            newline_run += 1;
            if newline_run <= 2 {
                cleaned.push(ch);
            }
        } else {
            newline_run = 0;
            cleaned.push(ch);
        }
    }
    cleaned
}

fn extract_atom_link_href(
    e: &quick_xml::events::BytesStart<'_>,
    decoder: quick_xml::Decoder,
) -> Option<(String, bool)> {
    let mut href = None;
    let mut is_alternate = true;
    for attr in e.attributes().flatten() {
        match attr.key.local_name().as_ref() {
            b"href" => {
                href = attr
                    .decoded_and_normalized_value(quick_xml::XmlVersion::default(), decoder)
                    .ok()
                    .map(|s| s.into_owned());
            }
            b"rel" => {
                is_alternate = attr
                    .decoded_and_normalized_value(quick_xml::XmlVersion::default(), decoder)
                    .is_ok_and(|s| s.as_ref() == "alternate");
            }
            _ => {}
        }
    }
    href.map(|h| (h, is_alternate))
}

fn parse_releases_atom(xml: &str) -> Result<AtomReleaseEntry, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    #[derive(Copy, Clone, PartialEq, Eq)]
    enum EntryField {
        None,
        Id,
        Title,
        Content,
    }

    let mut entries = Vec::new();
    let mut in_entry = false;
    let mut field = EntryField::None;
    let mut cur_id = String::new();
    let mut cur_title = String::new();
    let mut cur_link = String::new();
    let mut cur_content = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.local_name();
                if name.as_ref() == b"entry" {
                    in_entry = true;
                    field = EntryField::None;
                    cur_id.clear();
                    cur_title.clear();
                    cur_link.clear();
                    cur_content.clear();
                } else if in_entry {
                    match name.as_ref() {
                        b"id" => field = EntryField::Id,
                        b"title" => field = EntryField::Title,
                        b"content" => field = EntryField::Content,
                        b"link" => {
                            if let Some((h, is_alternate)) =
                                extract_atom_link_href(&e, reader.decoder())
                                && (is_alternate || cur_link.is_empty())
                            {
                                cur_link = h;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                if in_entry
                    && e.local_name().as_ref() == b"link"
                    && let Some((h, is_alternate)) = extract_atom_link_href(&e, reader.decoder())
                    && (is_alternate || cur_link.is_empty())
                {
                    cur_link = h;
                }
            }
            Ok(Event::Text(e)) => {
                if in_entry
                    && field != EntryField::None
                    && let Ok(raw) = e.decode()
                {
                    let decoded = decode_html_entities(&raw);
                    match field {
                        EntryField::Id => cur_id.push_str(&decoded),
                        EntryField::Title => cur_title.push_str(&decoded),
                        EntryField::Content => cur_content.push_str(&decoded),
                        EntryField::None => {}
                    }
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_entry
                    && field != EntryField::None
                    && let Some(decoded) = resolve_general_ref(&e)
                {
                    match field {
                        EntryField::Id => cur_id.push_str(&decoded),
                        EntryField::Title => cur_title.push_str(&decoded),
                        EntryField::Content => cur_content.push_str(&decoded),
                        EntryField::None => {}
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if in_entry
                    && field != EntryField::None
                    && let Ok(raw) = std::str::from_utf8(e.as_ref())
                {
                    match field {
                        EntryField::Id => cur_id.push_str(raw),
                        EntryField::Title => cur_title.push_str(raw),
                        EntryField::Content => cur_content.push_str(raw),
                        EntryField::None => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name();
                if name.as_ref() == b"entry" && in_entry {
                    let tag_name = extract_tag_from_url_or_id(&cur_link, &cur_id, &cur_title);
                    let title = if cur_title.trim().is_empty() {
                        tag_name.clone()
                    } else {
                        cur_title.trim().to_string()
                    };
                    let html_url = if cur_link.trim().is_empty() {
                        GITHUB_RELEASES_PAGE.to_string()
                    } else {
                        cur_link.trim().to_string()
                    };
                    let body = html_to_plain_text(&cur_content);
                    entries.push(AtomReleaseEntry {
                        tag_name,
                        title,
                        html_url,
                        body,
                    });
                    in_entry = false;
                    field = EntryField::None;
                } else if in_entry {
                    match name.as_ref() {
                        b"id" | b"title" | b"content" => field = EntryField::None,
                        _ => {}
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(format!("Invalid GitHub releases Atom XML: {err}")),
            _ => {}
        }
    }

    entries
        .into_iter()
        .find(|entry| parse_version(&entry.tag_name).is_some_and(|v| v.prerelease.is_none()))
        .ok_or_else(|| "No stable GitHub release found in Atom feed".to_string())
}

fn parse_human_size(text: &str) -> Option<u64> {
    let trimmed = text.trim();
    let (num_str, unit_str) = trimmed.split_once(char::is_whitespace)?;
    let value: f64 = num_str.trim().parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let multiplier: f64 = match unit_str.trim().to_ascii_lowercase().as_str() {
        "b" | "byte" | "bytes" => 1.0,
        "kb" => 1_000.0,
        "kib" => 1_024.0,
        "mb" => 1_000.0 * 1_000.0,
        "mib" => 1_024.0 * 1_024.0,
        "gb" => 1_000.0 * 1_000.0 * 1_000.0,
        "gib" => 1_024.0 * 1_024.0 * 1_024.0,
        _ => return None,
    };
    Some((value * multiplier).round() as u64)
}

fn parse_expanded_assets_html(html: &str) -> Vec<ReleaseAsset> {
    let mut reader = Reader::from_str(html);
    reader.config_mut().check_end_names = false;
    reader.config_mut().trim_text(true);

    let mut assets = Vec::new();
    let mut in_li = false;
    let mut in_asset_link = false;
    let mut in_span = false;
    let mut in_relative_time = false;
    let mut current_href: Option<String> = None;
    let mut current_name = String::new();
    let mut current_size: Option<u64> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"li" => {
                    in_li = true;
                    in_asset_link = false;
                    in_span = false;
                    in_relative_time = false;
                    current_href = None;
                    current_name.clear();
                    current_size = None;
                }
                b"a" if in_li => {
                    let href = e.attributes().flatten().find_map(|attr| {
                        (attr.key.local_name().as_ref() == b"href")
                            .then(|| {
                                attr.decoded_and_normalized_value(
                                    quick_xml::XmlVersion::default(),
                                    reader.decoder(),
                                )
                                .ok()
                                .map(|s| s.into_owned())
                            })
                            .flatten()
                    });
                    if let Some(h) = href
                        && h.contains("/releases/download/")
                    {
                        current_href = Some(h);
                        in_asset_link = true;
                        current_name.clear();
                    }
                }
                b"span" if in_li => {
                    in_span = true;
                }
                b"relative-time" if in_li => {
                    in_relative_time = true;
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_li => {
                if let Ok(raw) = e.decode() {
                    let text = decode_html_entities(&raw);
                    if in_asset_link {
                        current_name.push_str(text.trim());
                    } else if in_span && !in_relative_time && current_size.is_none() {
                        current_size = parse_human_size(&text);
                    }
                }
            }
            Ok(Event::GeneralRef(e)) if in_li && in_asset_link => {
                if let Some(ch) = resolve_general_ref(&e) {
                    current_name.push_str(&ch);
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"a" => {
                    in_asset_link = false;
                }
                b"span" => {
                    in_span = false;
                }
                b"relative-time" => {
                    in_relative_time = false;
                }
                b"li" if in_li => {
                    if let Some(href) = current_href.take() {
                        let download_url =
                            if href.starts_with("http://") || href.starts_with("https://") {
                                href.clone()
                            } else {
                                format!("https://github.com{href}")
                            };
                        let name = if current_name.trim().is_empty() {
                            href.rsplit('/').next().unwrap_or_default().to_string()
                        } else {
                            current_name.trim().to_string()
                        };
                        if !name.is_empty() {
                            assets.push(ReleaseAsset {
                                name,
                                download_url,
                                size: current_size.unwrap_or(0),
                            });
                        }
                    }
                    in_li = false;
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    assets
}

/// Checks GitHub Releases for a newer version of Testrix using `releases.atom`
/// and `expanded_assets` (avoiding `api.github.com` unauthenticated rate limits).
pub async fn check_for_upgrade(current_version: &str) -> Result<UpgradeCheckResult, String> {
    check_for_upgrade_from_atom_urls(
        GITHUB_RELEASES_ATOM,
        GITHUB_EXPANDED_ASSETS_BASE,
        current_version,
    )
    .await
}

/// Checks a GitHub Releases Atom feed and `expanded_assets` base URL for a newer version.
pub async fn check_for_upgrade_from_atom_urls(
    atom_url: &str,
    expanded_assets_base_url: &str,
    current_version: &str,
) -> Result<UpgradeCheckResult, String> {
    let client = reqwest::Client::builder()
        .user_agent(format!("Testrix/{current_version}"))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|err| format!("Failed creating HTTP client: {err}"))?;

    let atom_resp = client
        .get(atom_url)
        .header("Accept", "application/atom+xml, application/xml, text/xml")
        .send()
        .await
        .map_err(|err| format!("Failed checking for updates: {err}"))?;

    if !atom_resp.status().is_success() {
        let status = atom_resp.status();
        let body = atom_resp.text().await.unwrap_or_default();
        return Err(format!("GitHub releases feed returned {status}: {body}"));
    }

    let atom_xml = atom_resp
        .text()
        .await
        .map_err(|err| format!("Failed reading GitHub releases feed: {err}"))?;
    let entry = parse_releases_atom(&atom_xml)?;

    let assets_url = format!(
        "{}/{}",
        expanded_assets_base_url.trim_end_matches('/'),
        entry.tag_name
    );
    let assets = match client
        .get(&assets_url)
        .header("Accept", "text/html")
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => match resp.text().await {
            Ok(html) => parse_expanded_assets_html(&html),
            Err(err) => {
                tracing::warn!(error = %err, url = %assets_url, "failed reading expanded_assets response");
                Vec::new()
            }
        },
        Ok(resp) => {
            tracing::warn!(status = %resp.status(), url = %assets_url, "expanded_assets request failed");
            Vec::new()
        }
        Err(err) => {
            tracing::warn!(error = %err, url = %assets_url, "expanded_assets request errored");
            Vec::new()
        }
    };

    let asset = select_platform_asset(&assets);
    let has_upgrade = is_newer_version(current_version, &entry.tag_name);

    Ok(UpgradeCheckResult {
        current_version: current_version.to_string(),
        latest: ReleaseInfo {
            tag_name: entry.tag_name,
            name: entry.title,
            body: entry.body,
            html_url: entry.html_url,
            asset,
        },
        has_upgrade,
    })
}

/// Checks a specific GitHub Releases JSON endpoint for a newer version.
pub async fn check_for_upgrade_from_url(
    api_url: &str,
    current_version: &str,
) -> Result<UpgradeCheckResult, String> {
    let client = reqwest::Client::builder()
        .user_agent(format!("Testrix/{current_version}"))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|err| format!("Failed creating HTTP client: {err}"))?;

    let resp = client
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|err| format!("Failed checking for updates: {err}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("GitHub API returned {status}: {body}"));
    }

    let payload: GitHubReleasePayload = resp
        .json()
        .await
        .map_err(|err| format!("Invalid GitHub release payload: {err}"))?;

    let release = parse_release_payload(payload)
        .ok_or_else(|| "Latest GitHub release is a draft or prerelease".to_string())?;
    let has_upgrade = is_newer_version(current_version, &release.tag_name);

    Ok(UpgradeCheckResult {
        current_version: current_version.to_string(),
        latest: release,
        has_upgrade,
    })
}

/// Downloads a release asset into a temporary updates directory while updating `progress`.
pub async fn download_release_asset(
    url: &str,
    file_name: &str,
    progress: Arc<DownloadProgressState>,
) -> Result<PathBuf, String> {
    let safe_name = Path::new(file_name)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| "Invalid release asset filename".to_string())?;

    let updates_dir = std::env::temp_dir().join("testrix-updates");
    tokio::fs::create_dir_all(&updates_dir)
        .await
        .map_err(|err| format!("Failed creating updates directory: {err}"))?;

    let dest_path = updates_dir.join(safe_name);
    let part_path = updates_dir.join(format!("{safe_name}.part"));

    let client = reqwest::Client::builder()
        .user_agent("Testrix-Updater")
        .build()
        .map_err(|err| format!("Failed creating download client: {err}"))?;

    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|err| format!("Failed downloading update: {err}"))?;

    if !resp.status().is_success() {
        return Err(format!("Download failed with HTTP {}", resp.status()));
    }

    if let Some(len) = resp.content_length() {
        progress.total.store(len, AtomicOrdering::Relaxed);
    }
    progress.downloaded.store(0, AtomicOrdering::Relaxed);

    let mut file = tokio::fs::File::create(&part_path)
        .await
        .map_err(|err| format!("Failed creating installer file: {err}"))?;

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| format!("Failed reading download stream: {err}"))?
    {
        file.write_all(&chunk)
            .await
            .map_err(|err| format!("Failed writing installer file: {err}"))?;
        progress
            .downloaded
            .fetch_add(chunk.len() as u64, AtomicOrdering::Relaxed);
    }

    file.flush()
        .await
        .map_err(|err| format!("Failed flushing installer file: {err}"))?;
    drop(file);

    if dest_path.exists() {
        let _ = tokio::fs::remove_file(&dest_path).await;
    }
    tokio::fs::rename(&part_path, &dest_path)
        .await
        .map_err(|err| format!("Failed finalizing installer file: {err}"))?;

    Ok(dest_path)
}

/// Launches the downloaded installer using the host OS's native mechanism.
pub fn launch_installer(installer_path: &Path) -> Result<(), String> {
    if !installer_path.exists() {
        return Err(format!(
            "Installer file does not exist: {}",
            installer_path.display()
        ));
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(installer_path)
            .spawn()
            .map_err(|err| format!("Failed opening DMG installer: {err}"))?;
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        let is_msi = installer_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("msi"));
        if is_msi {
            std::process::Command::new("msiexec")
                .arg("/i")
                .arg(installer_path)
                .spawn()
                .map_err(|err| format!("Failed starting MSI installer: {err}"))?;
        } else {
            std::process::Command::new(installer_path)
                .spawn()
                .map_err(|err| format!("Failed starting installer executable: {err}"))?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(installer_path)
            .spawn()
            .map_err(|err| format!("Failed opening package installer: {err}"))?;
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = installer_path;
        Err("Automatic installer launch is not supported on this platform".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_including_v_prefix_and_prerelease() {
        assert!(is_newer_version("v0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("v0.1.0-rc.1", "v0.1.0"));
        assert!(is_newer_version("v0.1.0-beta.1", "v0.1.0-beta.2"));
        assert!(!is_newer_version("v0.2.0", "v0.2.0"));
        assert!(!is_newer_version("v0.2.0", "v0.1.9"));
        assert!(!is_newer_version("v0.2.0", "v0.2.0-rc.1"));
    }

    #[test]
    fn selects_expected_asset_per_os() {
        let assets = vec![
            ReleaseAsset {
                name: "Testrix-0.2.0-macos-universal.dmg".to_string(),
                download_url: "https://example.com/mac.dmg".to_string(),
                size: 100,
            },
            ReleaseAsset {
                name: "Testrix-0.2.0-windows-x86_64.msi".to_string(),
                download_url: "https://example.com/win.msi".to_string(),
                size: 200,
            },
            ReleaseAsset {
                name: "Testrix-0.2.0-windows-x86_64.exe".to_string(),
                download_url: "https://example.com/win.exe".to_string(),
                size: 150,
            },
            ReleaseAsset {
                name: "Testrix-0.2.0-linux-amd64.deb".to_string(),
                download_url: "https://example.com/linux.deb".to_string(),
                size: 120,
            },
            ReleaseAsset {
                name: "Testrix-0.2.0-linux-x86_64.rpm".to_string(),
                download_url: "https://example.com/linux.rpm".to_string(),
                size: 130,
            },
        ];

        assert_eq!(
            select_asset_for_os(&assets, "macos", true)
                .unwrap()
                .name,
            "Testrix-0.2.0-macos-universal.dmg"
        );
        assert_eq!(
            select_asset_for_os(&assets, "windows", true)
                .unwrap()
                .name,
            "Testrix-0.2.0-windows-x86_64.msi"
        );
        assert_eq!(
            select_asset_for_os(&assets, "linux", true)
                .unwrap()
                .name,
            "Testrix-0.2.0-linux-amd64.deb"
        );
        assert_eq!(
            select_asset_for_os(&assets, "linux", false)
                .unwrap()
                .name,
            "Testrix-0.2.0-linux-x86_64.rpm"
        );
    }

    #[test]
    fn parses_human_readable_sizes() {
        assert_eq!(parse_human_size("491 Bytes"), Some(491));
        assert_eq!(parse_human_size("12.5 KB"), Some(12_500));
        assert_eq!(parse_human_size("54.7 MB"), Some(54_700_000));
        assert_eq!(parse_human_size("1.5 GiB"), Some(1_610_612_736));
        assert_eq!(parse_human_size("unknown"), None);
    }

    #[test]
    fn parses_releases_atom_and_skips_prerelease() {
        let atom = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Release notes from Testrix</title>
  <entry>
    <id>tag:github.com,2008:Repository/1461602001/v1.2.0-rc.1</id>
    <link rel="alternate" type="text/html" href="https://github.com/antipro/Testrix/releases/tag/v1.2.0-rc.1"/>
    <title>Testrix v1.2.0-rc.1</title>
    <content type="html">&lt;p&gt;Release candidate&lt;/p&gt;</content>
  </entry>
  <entry>
    <id>tag:github.com,2008:Repository/1461602001/v1.1.0</id>
    <link rel="alternate" type="text/html" href="https://github.com/antipro/Testrix/releases/tag/v1.1.0"/>
    <title>Testrix v1.1.0</title>
    <content type="html">&lt;h3&gt;Added&lt;/h3&gt;&lt;ul&gt;&lt;li&gt;Add &lt;code&gt;needs&lt;/code&gt; ordering.&lt;/li&gt;&lt;li&gt;Support &amp;amp; entities.&lt;/li&gt;&lt;/ul&gt;</content>
  </entry>
</feed>"#;

        let entry = parse_releases_atom(atom).expect("should parse stable release");
        assert_eq!(entry.tag_name, "v1.1.0");
        assert_eq!(entry.title, "Testrix v1.1.0");
        assert_eq!(
            entry.html_url,
            "https://github.com/antipro/Testrix/releases/tag/v1.1.0"
        );
        assert!(entry.body.contains("Added"));
        assert!(entry.body.contains("- Add needs ordering."));
        assert!(entry.body.contains("- Support & entities."));
    }

    #[test]
    fn parses_expanded_assets_html_fragment() {
        let html = r#"
<div class="Box">
  <ul>
    <li class="Box-row">
      <div>
        <a href="/antipro/Testrix/releases/download/v1.1.0/Testrix-1.1.0-macos-universal.dmg" rel="nofollow">
          <span class="text-bold">Testrix-1.1.0-macos-universal.dmg</span>
        </a>
      </div>
      <div>
        <span>sha256:abc</span>
        <span>54.7 MB</span>
        <span><relative-time datetime="2026-11-25T04:15:48Z">2026-11-25T04:15:48Z</relative-time></span>
      </div>
    </li>
    <li class="Box-row">
      <div>
        <a href="/antipro/Testrix/releases/download/v1.1.0/Testrix-1.1.0-windows-x86_64.msi" rel="nofollow">
          <span class="text-bold">Testrix-1.1.0-windows-x86_64.msi</span>
        </a>
      </div>
      <div>
        <span>42.1 MB</span>
      </div>
    </li>
    <li class="Box-row">
      <div>
        <a href="/antipro/Testrix/archive/refs/tags/v1.1.0.zip" rel="nofollow">
          <span>Source code (zip)</span>
        </a>
      </div>
    </li>
  </ul>
</div>"#;

        let assets = parse_expanded_assets_html(html);
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[0].name, "Testrix-1.1.0-macos-universal.dmg");
        assert_eq!(
            assets[0].download_url,
            "https://github.com/antipro/Testrix/releases/download/v1.1.0/Testrix-1.1.0-macos-universal.dmg"
        );
        assert_eq!(assets[0].size, 54_700_000);
        assert_eq!(assets[1].name, "Testrix-1.1.0-windows-x86_64.msi");
        assert_eq!(assets[1].size, 42_100_000);
    }

    #[tokio::test]
    async fn check_for_upgrade_from_atom_urls_fetches_atom_and_expanded_assets() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                let (content_type, body) = if path == "/releases.atom" {
                    (
                        "application/atom+xml",
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <id>tag:github.com,2008:Repository/1461602001/v2.0.0</id>
    <link rel="alternate" type="text/html" href="https://github.com/antipro/Testrix/releases/tag/v2.0.0"/>
    <title>Testrix v2.0.0</title>
    <content type="html">&lt;p&gt;Major update&lt;/p&gt;</content>
  </entry>
</feed>"#,
                    )
                } else {
                    (
                        "text/html",
                        r#"<ul>
  <li>
    <a href="/antipro/Testrix/releases/download/v2.0.0/Testrix-2.0.0-macos-universal.dmg"><span>Testrix-2.0.0-macos-universal.dmg</span></a>
    <span>60.0 MB</span>
  </li>
  <li>
    <a href="/antipro/Testrix/releases/download/v2.0.0/Testrix-2.0.0-windows-x86_64.msi"><span>Testrix-2.0.0-windows-x86_64.msi</span></a>
    <span>45.0 MB</span>
  </li>
  <li>
    <a href="/antipro/Testrix/releases/download/v2.0.0/Testrix-2.0.0-linux-amd64.deb"><span>Testrix-2.0.0-linux-amd64.deb</span></a>
    <span>50.0 MB</span>
  </li>
  <li>
    <a href="/antipro/Testrix/releases/download/v2.0.0/Testrix-2.0.0-linux-x86_64.rpm"><span>Testrix-2.0.0-linux-x86_64.rpm</span></a>
    <span>51.0 MB</span>
  </li>
</ul>"#,
                    )
                };

                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let atom_url = format!("http://{addr}/releases.atom");
        let assets_base = format!("http://{addr}/expanded_assets");
        let result = check_for_upgrade_from_atom_urls(&atom_url, &assets_base, "v1.1.0")
            .await
            .unwrap();

        server.await.unwrap();

        assert!(result.has_upgrade);
        assert_eq!(result.latest.tag_name, "v2.0.0");
        assert_eq!(result.latest.name, "Testrix v2.0.0");
        assert_eq!(result.latest.body, "Major update");
        assert_eq!(
            result.latest.html_url,
            "https://github.com/antipro/Testrix/releases/tag/v2.0.0"
        );
        assert!(result.latest.asset.is_some());
    }
}
