//! Runtime-independent upload wire types and HTTP range helpers.

use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const CLAIM_TTL: u64 = 10;
pub const JOB_TTL: u64 = 300;
pub const IDLE_TTL: u64 = 30;
pub const RANGE_TTL: u64 = 15;
pub const MAX_RANGE: usize = 64 * 1024;
pub const FORWARD_CHUNK: usize = 16 * 1024;
/// Largest file size an upload may declare.
///
/// Deliberately large: thumbnails only need a small prefix/tail window, and the
/// renderers decide how much data to pull via range requests, so the broker
/// should not reject legitimate large media. This is only a sanity bound that
/// keeps `Content-Length` and range arithmetic well within `u64` limits.
pub const MAX_FILE_SIZE: u64 = 1 << 40;
pub const AUTH_PROTOCOL: &str = "thumbrella.authorization.";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Start {
    pub size: u64,
    pub filename: Option<String>,
    pub extension: Option<String>,
    pub mime: Option<String>,
    pub etag: Option<String>,
    pub modified: Option<Modified>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Modified {
    Text(String),
    Epoch(u64),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ClientMessage {
    Start(Start),
    Error { message: Option<String> },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerMessage<'a> {
    Ready { url: &'a str, ttl: u64 },
    Range { id: u64, offset: u64, length: usize },
    Error { message: &'a str },
}

pub fn token_from_path(path: &str) -> Option<&str> {
    let mut parts = path.strip_prefix("/upload/")?.split('/');
    let token = parts.next()?;
    if token.len() != 43 || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }
    if parts.next().is_some() && parts.next().is_some() {
        return None;
    }
    Some(token)
}

pub fn redact_url(raw: &str) -> String {
    let Ok(url) = url::Url::parse(raw) else { return raw.to_string() };
    let Some(token) = token_from_path(url.path()) else { return raw.to_string() };
    raw.replacen(&format!("/upload/{token}"), "/upload/redacted", 1)
}

pub fn filename(filename: Option<&str>, extension: Option<&str>) -> Option<String> {
    let extension = extension.or_else(|| {
        filename?.rsplit(['/', '\\']).next()?.rsplit_once('.').map(|(_, ext)| ext)
    });
    let Some(ext) = extension else { return Some("media".into()) };
    let ext = ext.trim_start_matches('.');
    if ext.is_empty() || ext.len() > 32 || !ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }
    Some(format!("media.{}", ext.to_ascii_lowercase()))
}

/// Validate an optional MIME value as `type/subtype[; params]`.
///
/// The essence (`type/subtype`) must be a single slash between two RFC 7230
/// token strings; parameters after `;` are allowed as long as they contain no
/// control characters. This rejects malformed values like `image/png/extra` or
/// `image / png` that would otherwise leak into response headers.
pub fn valid_mime(value: &str) -> bool {
    if value.is_empty() || value.len() > 128 {
        return false;
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let essence = value.split(';').next().unwrap_or("").trim_end();
    let Some((kind, subtype)) = essence.split_once('/') else { return false };
    let token = |s: &str| {
        !s.is_empty()
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+._-^`|~".contains(&b))
    };
    token(kind) && token(subtype)
}

pub fn etag(value: &str) -> Option<String> {
    let value = if value.starts_with('"') || value.starts_with("W/\"") {
        value.to_string()
    } else {
        format!("\"{value}\"")
    };
    let quoted = value.strip_prefix("W/").unwrap_or(&value);
    if value.len() > 512 || value.bytes().any(|b| b < 32 || b == 127)
        || !quoted.starts_with('"') || !quoted.ends_with('"') || quoted.len() < 2
        || quoted[1..quoted.len() - 1].contains('"') || value.contains(',')
    {
        return None;
    }
    Some(value)
}

pub fn modified_epoch(value: &Modified) -> Option<u64> {
    match value {
        Modified::Text(value) => httpdate::parse_http_date(value).ok()?.duration_since(UNIX_EPOCH).ok().map(|v| v.as_secs()),
        Modified::Epoch(epoch) => {
            let seconds = if *epoch >= 100_000_000_000 { epoch / 1000 } else { *epoch };
            format_modified(seconds).map(|_| seconds)
        }
    }
}

pub fn format_modified(epoch: u64) -> Option<String> {
    let time = UNIX_EPOCH.checked_add(Duration::from_secs(epoch))?;
    Some(httpdate::fmt_http_date(time))
}

pub fn parse_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    if end.contains(',') || start.contains(',') { return None; }
    if start.is_empty() {
        let suffix = end.parse::<u64>().ok()?;
        if suffix == 0 || size == 0 { return None; }
        return Some((size.saturating_sub(suffix), size));
    }
    let start = start.parse::<u64>().ok()?;
    let end = if end.is_empty() { size.saturating_sub(1) } else { end.parse::<u64>().ok()?.min(size.saturating_sub(1)) };
    if start >= size || end < start { return None; }
    Some((start, end + 1))
}

pub fn aligned_range(offset: u64, length: usize, size: u64) -> (u64, usize, usize) {
    let page = crate::http_buf::PAGE_SIZE as u64;
    let end = offset.saturating_add(length as u64).min(size);
    let start = offset - offset % page;
    let aligned = (end / page).saturating_add(u64::from(end % page != 0)).saturating_mul(page);
    let aligned = aligned.min(size).min(start.saturating_add(MAX_RANGE as u64));
    let wanted = (end - offset).min(aligned - offset) as usize;
    (start, (aligned - start) as usize, wanted)
}

pub fn not_modified(if_none: Option<&str>, if_modified: Option<&str>, etag: Option<&str>, modified: Option<u64>) -> bool {
    if let Some(value) = if_none {
        if value.split(',').any(|candidate| candidate.trim() == "*") { return true; }
        return etag.is_some_and(|etag| value.split(',').any(|candidate| {
            let candidate = candidate.trim();
            candidate.strip_prefix("W/").unwrap_or(candidate) == etag.strip_prefix("W/").unwrap_or(etag)
        }));
    }
    if_modified.and_then(|v| httpdate::parse_http_date(v).ok()).and_then(|v| v.duration_since(UNIX_EPOCH).ok())
        .zip(modified).is_some_and(|(since, modified)| modified <= since.as_secs())
}

pub fn if_range(value: Option<&str>, etag: Option<&str>, modified: Option<u64>) -> bool {
    let Some(value) = value else { return true };
    if value.starts_with('"') || value.starts_with("W/") {
        return etag.is_some_and(|etag| !etag.starts_with("W/") && !value.starts_with("W/") && etag == value);
    }
    httpdate::parse_http_date(value).ok().and_then(|v| v.duration_since(UNIX_EPOCH).ok())
        .zip(modified).is_some_and(|(since, modified)| modified <= since.as_secs())
}
