use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use futures_util::stream::{self, StreamExt};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, warn};

use crate::auth::now_unix_secs;
use crate::bili::BiliClient;

/// Each Bilibili protobuf danmaku segment covers 6 minutes (360,000 ms).
const SEGMENT_DURATION_MS: i64 = 360_000;
/// Cap concurrent/total fetched segments (12 segments = 72 minutes of video).
const MAX_SEGMENTS: usize = 12;
/// When duration is unknown, stop after probing this many segments or first empty segment.
const UNKNOWN_DURATION_MAX_SEGMENTS: usize = 6;
const CONCURRENT_SEGMENT_FETCHES: usize = 4;

/// Default VRChat payload limits: compact enough for instant VRCStringDownloader + UdonSharp parsing.
pub const DEFAULT_VRC_MAX_ITEMS: usize = 1_200;
pub const DEFAULT_VRC_MAX_BYTES: usize = 90_000;
pub const DEFAULT_VRC_MAX_PER_SECOND: usize = 6;
const MAX_SINGLE_TEXT_CHARS: usize = 60;

const DANMAKU_CACHE_TTL_SECS: f64 = 1800.0; // 30 minutes
const MAX_DANMAKU_CACHE_ENTRIES: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DanmakuItem {
    /// Video playback timestamp in milliseconds.
    pub time_ms: u32,
    /// Normalized display mode: 1 = scroll (R2L), 4 = bottom fixed, 5 = top fixed.
    pub mode: u8,
    /// Font size (typically 18, 25, or 36).
    pub font_size: u8,
    /// 24-bit RGB color (e.g. 0xFFFFFF).
    pub color: u32,
    /// Bilibili AI quality weight (0..=10; XML fallback defaults to 5).
    pub weight: u8,
    /// Sanitized single-line danmaku text.
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedDanmaku {
    pub cid: i64,
    pub source_format: String,
    pub total_raw: usize,
    pub count: usize,
    /// Compact TSV format for VRChat UdonSharp:
    /// `{time_ms}\t{mode}\t{font_size}\t{HEX_RGB}\t{text}` per line.
    pub tsv: String,
    pub items: Vec<DanmakuItem>,
    pub updated_at: f64,
}

struct DanmakuCacheInner {
    entries: HashMap<i64, (CachedDanmaku, u64)>,
    access_seq: u64,
}

/// Thread-safe LRU cache for parsed Bilibili danmaku keyed by `cid`,
/// with 30-minute TTL and per-`cid` single-flight deduplication.
pub struct DanmakuCache {
    inner: Mutex<DanmakuCacheInner>,
    flight_locks: Mutex<HashMap<i64, Arc<AsyncMutex<()>>>>,
}

impl DanmakuCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(DanmakuCacheInner {
                entries: HashMap::new(),
                access_seq: 0,
            }),
            flight_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, cid: i64) -> Option<CachedDanmaku> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("danmaku cache lock poisoned");
        let expired = inner
            .entries
            .get(&cid)
            .is_some_and(|(e, _)| (now - e.updated_at) > DANMAKU_CACHE_TTL_SECS);
        if expired {
            inner.entries.remove(&cid);
            return None;
        }
        inner.access_seq = inner.access_seq.wrapping_add(1);
        let seq = inner.access_seq;
        let (entry, last_seq) = inner.entries.get_mut(&cid)?;
        *last_seq = seq;
        Some(entry.clone())
    }

    pub fn set(&self, entry: CachedDanmaku) {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("danmaku cache lock poisoned");
        inner
            .entries
            .retain(|_, (e, _)| (now - e.updated_at) <= DANMAKU_CACHE_TTL_SECS);
        while inner.entries.len() >= MAX_DANMAKU_CACHE_ENTRIES {
            let Some(victim) = inner
                .entries
                .iter()
                .min_by_key(|(_, (_, seq))| *seq)
                .map(|(k, _)| *k)
            else {
                break;
            };
            inner.entries.remove(&victim);
        }
        inner.access_seq = inner.access_seq.wrapping_add(1);
        let seq = inner.access_seq;
        inner.entries.insert(entry.cid, (entry, seq));
    }

    pub fn acquire_flight_lock(&self, cid: i64) -> Arc<AsyncMutex<()>> {
        let mut guard = self
            .flight_locks
            .lock()
            .expect("danmaku flight lock poisoned");
        guard
            .entry(cid)
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub fn release_flight_lock(&self, cid: i64, lock: Arc<AsyncMutex<()>>) {
        let mut guard = self
            .flight_locks
            .lock()
            .expect("danmaku flight lock poisoned");
        if let Some(existing) = guard.get(&cid) {
            if Arc::ptr_eq(existing, &lock) && Arc::strong_count(&lock) <= 2 {
                guard.remove(&cid);
            }
        }
    }
}

impl Default for DanmakuCache {
    fn default() -> Self {
        Self::new()
    }
}

// ==================== Protobuf Wire Decoder (DmSegMobileReply) ====================

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val: u64 = 0;
    let mut shift: u32 = 0;
    while *pos < buf.len() {
        let b = buf[*pos];
        *pos += 1;
        if shift < 64 {
            val |= ((b & 0x7F) as u64) << shift;
        }
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
        if shift > 70 {
            return None;
        }
    }
    None
}

fn skip_field(buf: &[u8], pos: &mut usize, wire_type: u64) -> bool {
    match wire_type {
        0 => read_varint(buf, pos).is_some(),
        1 => {
            if *pos + 8 <= buf.len() {
                *pos += 8;
                true
            } else {
                false
            }
        }
        2 => {
            let Some(len) = read_varint(buf, pos) else {
                return false;
            };
            let len = len as usize;
            if *pos + len <= buf.len() {
                *pos += len;
                true
            } else {
                false
            }
        }
        5 => {
            if *pos + 4 <= buf.len() {
                *pos += 4;
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

fn decode_danmaku_elem(buf: &[u8]) -> Option<DanmakuItem> {
    let mut pos = 0usize;
    let mut progress: u32 = 0;
    let mut raw_mode: u64 = 1;
    let mut fontsize: u8 = 25;
    let mut color: u32 = 0xFFFFFF;
    let mut content: Option<String> = None;
    let mut weight: u8 = 5;
    let mut pool: u64 = 0;

    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field_num = tag >> 3;
        let wire_type = tag & 0x07;

        match (field_num, wire_type) {
            (2, 0) => {
                // progress in ms (int32)
                let v = read_varint(buf, &mut pos)?;
                progress = v.min(u32::MAX as u64) as u32;
            }
            (3, 0) => {
                // mode
                raw_mode = read_varint(buf, &mut pos)?;
            }
            (4, 0) => {
                // fontsize
                let v = read_varint(buf, &mut pos)?;
                fontsize = v.clamp(12, 64) as u8;
            }
            (5, 0) => {
                // color (24-bit RGB)
                let v = read_varint(buf, &mut pos)?;
                color = (v as u32) & 0x00FF_FFFF;
            }
            (7, 2) => {
                // content (UTF-8 string)
                let len = read_varint(buf, &mut pos)? as usize;
                if pos + len > buf.len() {
                    return None;
                }
                let slice = &buf[pos..pos + len];
                pos += len;
                content = Some(String::from_utf8_lossy(slice).into_owned());
            }
            (9, 0) => {
                // weight (0..=10)
                let v = read_varint(buf, &mut pos)?;
                weight = v.min(10) as u8;
            }
            (11, 0) => {
                // pool (0=normal, 1=subtitle, 2=special)
                pool = read_varint(buf, &mut pos)?;
            }
            _ => {
                if !skip_field(buf, &mut pos, wire_type) {
                    break;
                }
            }
        }
    }

    // Skip special/code/BAS danmaku pool or unsupported modes (7=advanced, 8=script, 9=BAS)
    if pool == 2 {
        return None;
    }
    let mode = normalize_mode(raw_mode)?;
    let text = sanitize_danmaku_text(content.as_deref()?)?;

    Some(DanmakuItem {
        time_ms: progress,
        mode,
        font_size: fontsize,
        color,
        weight,
        text,
    })
}

/// Decode a Bilibili `DmSegMobileReply` protobuf payload from `/x/v2/dm/web/seg.so`.
pub fn decode_seg_protobuf(buf: &[u8]) -> Vec<DanmakuItem> {
    if buf.is_empty() {
        return Vec::new();
    }
    // Guard against JSON error responses (e.g. `{"code":-352,...}`) accidentally fed as protobuf
    if buf.first() == Some(&b'{') {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut pos = 0usize;

    while pos < buf.len() {
        let Some(tag) = read_varint(buf, &mut pos) else {
            break;
        };
        let field_num = tag >> 3;
        let wire_type = tag & 0x07;

        if field_num == 1 && wire_type == 2 {
            let Some(len) = read_varint(buf, &mut pos) else {
                break;
            };
            let len = len as usize;
            if pos + len > buf.len() {
                break;
            }
            if let Some(item) = decode_danmaku_elem(&buf[pos..pos + len]) {
                out.push(item);
            }
            pos += len;
        } else if !skip_field(buf, &mut pos, wire_type) {
            break;
        }
    }

    out
}

// ==================== Classic XML Decoder (list.so fallback) ====================

fn xml_danmaku_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?s)<d\s+p="([^"]+)"[^>]*>(.*?)</d>"#).unwrap())
}

fn decompress_xml_bytes(raw: &[u8]) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    // Already plain UTF-8 XML
    if raw.starts_with(b"<?xml") || raw.starts_with(b"<i") || raw.starts_with(b"\xef\xbb\xbf<?xml") {
        return Some(String::from_utf8_lossy(raw).into_owned());
    }
    // Try gzip if magic bytes match
    if raw.len() >= 2 && raw[0] == 0x1F && raw[1] == 0x8B {
        let mut s = String::new();
        if GzDecoder::new(raw).read_to_string(&mut s).is_ok() && s.contains("<d ") {
            return Some(s);
        }
    }
    // Bilibili `list.so` normally returns raw RFC-1951 deflate
    {
        let mut s = String::new();
        if DeflateDecoder::new(raw).read_to_string(&mut s).is_ok()
            && (s.contains("<i") || s.contains("<d "))
        {
            return Some(s);
        }
    }
    // Fallback to zlib wrapper
    {
        let mut s = String::new();
        if ZlibDecoder::new(raw).read_to_string(&mut s).is_ok()
            && (s.contains("<i") || s.contains("<d "))
        {
            return Some(s);
        }
    }
    let plain = String::from_utf8_lossy(raw).into_owned();
    if plain.contains("<d ") {
        Some(plain)
    } else {
        None
    }
}

fn unescape_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        if let Some(semi) = rest.find(';') {
            let entity = &rest[..semi];
            let decoded: Option<char> = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                s if s.starts_with("#x") || s.starts_with("#X") => {
                    u32::from_str_radix(&s[2..], 16).ok().and_then(char::from_u32)
                }
                s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
    }
    out.push_str(rest);
    out
}

/// Decode a Bilibili XML danmaku payload (raw deflate, zlib, gzip, or plain UTF-8) from `/x/v1/dm/list.so`.
pub fn decode_list_xml(raw: &[u8]) -> Vec<DanmakuItem> {
    let Some(xml) = decompress_xml_bytes(raw) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for caps in xml_danmaku_regex().captures_iter(&xml) {
        let Some(p_attr) = caps.get(1).map(|m| m.as_str()) else {
            continue;
        };
        let Some(raw_text) = caps.get(2).map(|m| m.as_str()) else {
            continue;
        };

        let parts: Vec<&str> = p_attr.split(',').collect();
        if parts.len() < 4 {
            continue;
        }
        let Ok(time_sec) = parts[0].trim().parse::<f64>() else {
            continue;
        };
        if !time_sec.is_finite() || time_sec < 0.0 {
            continue;
        }
        let Ok(raw_mode) = parts[1].trim().parse::<u64>() else {
            continue;
        };
        let Some(mode) = normalize_mode(raw_mode) else {
            continue;
        };
        let font_size = parts[2]
            .trim()
            .parse::<u64>()
            .unwrap_or(25)
            .clamp(12, 64) as u8;
        let color = (parts[3].trim().parse::<u32>().unwrap_or(0xFFFFFF)) & 0x00FF_FFFF;
        // pool index is 5 when present; skip special pool == 2
        if parts
            .get(5)
            .and_then(|s| s.trim().parse::<u64>().ok())
            .is_some_and(|pool| pool == 2)
        {
            continue;
        }
        let weight = parts
            .get(8)
            .and_then(|s| s.trim().parse::<u8>().ok())
            .unwrap_or(5)
            .min(10);

        let unescaped = unescape_xml_entities(raw_text);
        let Some(text) = sanitize_danmaku_text(&unescaped) else {
            continue;
        };

        out.push(DanmakuItem {
            time_ms: (time_sec * 1000.0).round().min(u32::MAX as f64) as u32,
            mode,
            font_size,
            color,
            weight,
            text,
        });
    }

    out
}

// ==================== Sanitization, Downsampling & Compact TSV ====================

fn normalize_mode(raw_mode: u64) -> Option<u8> {
    match raw_mode {
        1..=3 => Some(1), // scrolling right-to-left
        4 => Some(4),     // bottom fixed
        5 => Some(5),     // top fixed
        6 => Some(1),     // reverse scroll normalized to scroll for clean VR rendering
        _ => None,        // skip 7 (advanced positioning), 8 (script), 9 (BAS)
    }
}

fn sanitize_danmaku_text(raw: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(raw.len().min(128));
    let mut prev_space = false;
    for ch in raw.chars() {
        let mapped = match ch {
            '\t' | '\r' | '\n' => ' ',
            // VRChat SDK's VRCJson parser fails with UnableToParse when an unmatched ASCII
            // '{' or '}' appears inside a string within a nested JSON object (e.g. inlineDanmaku).
            // Map to visually equivalent fullwidth braces so VRCJson always parses cleanly.
            '{' => '｛',
            '}' => '｝',
            c if c.is_control() => continue,
            c => c,
        };
        if mapped == ' ' {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(mapped);
            prev_space = false;
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.chars().count() > MAX_SINGLE_TEXT_CHARS {
        let mut truncated: String = trimmed.chars().take(MAX_SINGLE_TEXT_CHARS - 1).collect();
        truncated.push('…');
        Some(truncated)
    } else {
        Some(trimmed.to_string())
    }
}

/// Filter, per-second rate-limit (preferring higher Bilibili `weight` and unique text),
/// proportionally cap to `max_items` & `max_bytes`, and sort chronologically for VRChat playback.
pub fn select_and_format_danmaku(
    raw_items: Vec<DanmakuItem>,
    max_items: usize,
    max_bytes: usize,
    max_per_second: usize,
) -> (Vec<DanmakuItem>, String) {
    if raw_items.is_empty() || max_items == 0 || max_bytes == 0 {
        return (Vec::new(), String::new());
    }

    // 1. Group by 1-second buckets and retain top-weighted unique danmaku per second
    let mut by_sec: HashMap<u32, Vec<DanmakuItem>> = HashMap::new();
    for item in raw_items {
        by_sec.entry(item.time_ms / 1000).or_default().push(item);
    }

    let mut per_sec_filtered: Vec<DanmakuItem> = Vec::new();
    let mut sec_keys: Vec<u32> = by_sec.keys().copied().collect();
    sec_keys.sort_unstable();

    for sec in sec_keys {
        let Some(mut bucket) = by_sec.remove(&sec) else {
            continue;
        };
        // Higher weight first; prefer top/bottom comments slightly on ties; then earlier time_ms
        bucket.sort_by(|a, b| {
            b.weight
                .cmp(&a.weight)
                .then_with(|| a.time_ms.cmp(&b.time_ms))
        });

        let mut seen_texts: HashSet<String> = HashSet::new();
        let mut taken = 0usize;
        for item in bucket {
            if taken >= max_per_second.max(1) {
                break;
            }
            let dedup_key = item.text.to_lowercase();
            if !seen_texts.insert(dedup_key) {
                continue;
            }
            per_sec_filtered.push(item);
            taken += 1;
        }
    }

    // 2. If still above max_items, keep the highest-weight danmaku evenly spread across time buckets
    let mut selected = if per_sec_filtered.len() > max_items {
        // Assign a stable temporal stratum so high-weight messages from every part of the video survive
        let min_t = per_sec_filtered
            .iter()
            .map(|d| d.time_ms)
            .min()
            .unwrap_or(0);
        let max_t = per_sec_filtered
            .iter()
            .map(|d| d.time_ms)
            .max()
            .unwrap_or(min_t);
        let span = (max_t.saturating_sub(min_t)).max(1);
        let num_bins = 24usize.min(max_items);
        let base_quota = (max_items / num_bins).max(1);

        let mut bins: Vec<Vec<DanmakuItem>> = vec![Vec::new(); num_bins];
        for item in per_sec_filtered {
            let rel = (item.time_ms.saturating_sub(min_t)) as u64;
            let idx = ((rel * (num_bins as u64)) / (span as u64 + 1)) as usize;
            bins[idx.min(num_bins - 1)].push(item);
        }

        let mut chosen = Vec::with_capacity(max_items);
        let mut overflow = Vec::new();
        for mut bin in bins {
            bin.sort_by(|a, b| {
                b.weight
                    .cmp(&a.weight)
                    .then_with(|| a.time_ms.cmp(&b.time_ms))
            });
            for (i, item) in bin.into_iter().enumerate() {
                if i < base_quota {
                    chosen.push(item);
                } else {
                    overflow.push(item);
                }
            }
        }
        if chosen.len() < max_items && !overflow.is_empty() {
            overflow.sort_by(|a, b| {
                b.weight
                    .cmp(&a.weight)
                    .then_with(|| a.time_ms.cmp(&b.time_ms))
            });
            let remaining = max_items - chosen.len();
            chosen.extend(overflow.into_iter().take(remaining));
        }
        chosen
    } else {
        per_sec_filtered
    };

    // 3. Final chronological sort
    selected.sort_by(|a, b| a.time_ms.cmp(&b.time_ms).then_with(|| a.mode.cmp(&b.mode)));

    // 4. Serialize compact TSV within `max_bytes`
    let mut final_items = Vec::with_capacity(selected.len());
    let mut tsv = String::with_capacity(max_bytes.min(selected.len().saturating_mul(36)));
    for item in selected {
        let line = format!(
            "{}\t{}\t{}\t{:06X}\t{}",
            item.time_ms, item.mode, item.font_size, item.color, item.text
        );
        let extra = if tsv.is_empty() {
            line.len()
        } else {
            line.len() + 1
        };
        if tsv.len() + extra > max_bytes {
            break;
        }
        if !tsv.is_empty() {
            tsv.push('\n');
        }
        tsv.push_str(&line);
        final_items.push(item);
    }

    (final_items, tsv)
}

// ==================== Upstream Fetch + Cache Orchestration ====================

async fn fetch_single_protobuf_segment(
    client: &BiliClient,
    cid: i64,
    segment_index: usize,
    headers: &reqwest::header::HeaderMap,
) -> Result<Vec<DanmakuItem>, String> {
    let url = format!("{}/x/v2/dm/web/seg.so", client.api_base_url());
    let resp = client
        .http_client()
        .get(&url)
        .query(&[
            ("type", "1".to_string()),
            ("oid", cid.to_string()),
            ("segment_index", segment_index.to_string()),
        ])
        .headers(headers.clone())
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !resp.status().is_success() {
        return Err(format!("seg.so HTTP {}", resp.status()));
    }

    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.first() == Some(&b'{') {
        return Err("seg.so returned JSON error payload".to_string());
    }
    Ok(decode_seg_protobuf(&bytes))
}

async fn fetch_xml_fallback(
    client: &BiliClient,
    cid: i64,
    headers: &reqwest::header::HeaderMap,
) -> Result<Vec<DanmakuItem>, String> {
    let url = format!("{}/x/v1/dm/list.so", client.api_base_url());
    let resp = client
        .http_client()
        .get(&url)
        .query(&[("oid", cid.to_string())])
        .headers(headers.clone())
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !resp.status().is_success() {
        return Err(format!("list.so HTTP {}", resp.status()));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    Ok(decode_list_xml(&bytes))
}

/// Fetch, parse, filter, and cache Bilibili danmaku for `cid`.
/// Primary: Protobuf segmented API (`/x/v2/dm/web/seg.so`).
/// Automatic fallback: Classic XML API (`/x/v1/dm/list.so`).
pub async fn fetch_danmaku_cached(
    cache: &DanmakuCache,
    client: &BiliClient,
    cid: i64,
    duration_ms: i64,
    cookies: Option<&HashMap<String, String>>,
) -> CachedDanmaku {
    if cid <= 0 {
        return CachedDanmaku {
            cid,
            source_format: "empty".to_string(),
            total_raw: 0,
            count: 0,
            tsv: String::new(),
            items: Vec::new(),
            updated_at: now_unix_secs(),
        };
    }

    if let Some(hit) = cache.get(cid) {
        return hit;
    }

    let lock = cache.acquire_flight_lock(cid);
    let result = async {
        let _guard = lock.lock().await;
        if let Some(hit) = cache.get(cid) {
            return hit;
        }

        let headers = client.build_danmaku_headers(cookies).await;
        let mut raw_items: Vec<DanmakuItem> = Vec::new();
        let mut source_format = "empty";
        let mut pb_succeeded = false;

        if duration_ms > 0 {
            let seg_count = (((duration_ms - 1) / SEGMENT_DURATION_MS) + 1)
                .clamp(1, MAX_SEGMENTS as i64) as usize;
            let results: Vec<Result<Vec<DanmakuItem>, String>> = stream::iter(1..=seg_count)
                .map(|idx| {
                    let h = headers.clone();
                    async move { fetch_single_protobuf_segment(client, cid, idx, &h).await }
                })
                .buffer_unordered(CONCURRENT_SEGMENT_FETCHES)
                .collect()
                .await;

            for res in results {
                match res {
                    Ok(mut chunk) => {
                        pb_succeeded = true;
                        raw_items.append(&mut chunk);
                    }
                    Err(e) => {
                        debug!("Bilibili seg.so fetch error for cid={cid}: {e}");
                    }
                }
            }
        } else {
            // Duration unknown: probe sequentially, stop on first empty segment after seg 1
            for idx in 1..=UNKNOWN_DURATION_MAX_SEGMENTS {
                match fetch_single_protobuf_segment(client, cid, idx, &headers).await {
                    Ok(mut chunk) => {
                        pb_succeeded = true;
                        let empty = chunk.is_empty();
                        raw_items.append(&mut chunk);
                        if empty {
                            break;
                        }
                    }
                    Err(e) => {
                        debug!("Bilibili seg.so probe error cid={cid} seg={idx}: {e}");
                        break;
                    }
                }
            }
        }

        if pb_succeeded && !raw_items.is_empty() {
            source_format = "protobuf";
        } else {
            // Automatic fallback to classic XML list.so
            match fetch_xml_fallback(client, cid, &headers).await {
                Ok(xml_items) if !xml_items.is_empty() => {
                    raw_items = xml_items;
                    source_format = "xml";
                }
                Ok(_) => {
                    if pb_succeeded {
                        source_format = "protobuf";
                    }
                }
                Err(e) => {
                    warn!("Bilibili XML danmaku fallback failed for cid={cid}: {e}");
                }
            }
        }

        let total_raw = raw_items.len();
        let (items, tsv) = select_and_format_danmaku(
            raw_items,
            DEFAULT_VRC_MAX_ITEMS,
            DEFAULT_VRC_MAX_BYTES,
            DEFAULT_VRC_MAX_PER_SECOND,
        );
        let count = items.len();
        let entry = CachedDanmaku {
            cid,
            source_format: source_format.to_string(),
            total_raw,
            count,
            tsv,
            items,
            updated_at: now_unix_secs(),
        };

        // Only cache non-empty results or clean empty responses (avoid caching transient failures)
        if source_format != "empty" {
            cache.set(entry.clone());
        }

        entry
    }
    .await;

    cache.release_flight_lock(cid, lock);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn encode_elem(
        progress: u32,
        mode: u64,
        fontsize: u64,
        color: u32,
        content: &str,
        weight: u64,
        pool: u64,
    ) -> Vec<u8> {
        let mut elem = Vec::new();
        // field 2: progress
        encode_varint((2 << 3) | 0, &mut elem);
        encode_varint(progress as u64, &mut elem);
        // field 3: mode
        encode_varint((3 << 3) | 0, &mut elem);
        encode_varint(mode, &mut elem);
        // field 4: fontsize
        encode_varint((4 << 3) | 0, &mut elem);
        encode_varint(fontsize, &mut elem);
        // field 5: color
        encode_varint((5 << 3) | 0, &mut elem);
        encode_varint(color as u64, &mut elem);
        // field 7: content
        encode_varint((7 << 3) | 2, &mut elem);
        encode_varint(content.len() as u64, &mut elem);
        elem.extend_from_slice(content.as_bytes());
        // field 9: weight
        encode_varint((9 << 3) | 0, &mut elem);
        encode_varint(weight, &mut elem);
        // field 11: pool
        encode_varint((11 << 3) | 0, &mut elem);
        encode_varint(pool, &mut elem);

        let mut wrapped = Vec::new();
        encode_varint((1 << 3) | 2, &mut wrapped);
        encode_varint(elem.len() as u64, &mut wrapped);
        wrapped.extend_from_slice(&elem);
        wrapped
    }

    #[test]
    fn test_decode_seg_protobuf_basic_and_filter() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&encode_elem(12345, 1, 25, 0xFFFFFF, "前方高能！", 9, 0));
        payload.extend_from_slice(&encode_elem(23456, 5, 36, 0xFF6699, "空降\t成功\n", 8, 0));
        // mode 7 (advanced) should be skipped
        payload.extend_from_slice(&encode_elem(30000, 7, 25, 0xFFFFFF, "[0,0,\"高级弹幕\"]", 10, 0));
        // pool 2 (special) should be skipped
        payload.extend_from_slice(&encode_elem(31000, 1, 25, 0xFFFFFF, "特殊池弹幕", 10, 2));

        let items = decode_seg_protobuf(&payload);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].time_ms, 12345);
        assert_eq!(items[0].mode, 1);
        assert_eq!(items[0].font_size, 25);
        assert_eq!(items[0].color, 0xFFFFFF);
        assert_eq!(items[0].weight, 9);
        assert_eq!(items[0].text, "前方高能！");

        assert_eq!(items[1].time_ms, 23456);
        assert_eq!(items[1].mode, 5);
        assert_eq!(items[1].color, 0xFF6699);
        assert_eq!(items[1].text, "空降 成功");
    }

    #[test]
    fn test_decode_list_xml_deflate_and_entities() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?><i><d p="1.500,1,25,16777215,1700000000,0,abc,1,9">A &amp; B &lt;3&gt;</d><d p="5.25,4,18,16711680,1700000000,0,def,2,7">底部红字</d><d p="6.0,7,25,16777215,1700000000,2,ghi,3,10">跳过高级</d></i>"#;
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(xml.as_bytes()).unwrap();
        let compressed = enc.finish().unwrap();

        let items = decode_list_xml(&compressed);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].time_ms, 1500);
        assert_eq!(items[0].mode, 1);
        assert_eq!(items[0].text, "A & B <3>");
        assert_eq!(items[0].weight, 9);

        assert_eq!(items[1].time_ms, 5250);
        assert_eq!(items[1].mode, 4);
        assert_eq!(items[1].color, 0xFF0000);
        assert_eq!(items[1].text, "底部红字");
    }

    #[test]
    fn test_select_and_format_danmaku_dedup_and_weight() {
        let raw = vec![
            DanmakuItem {
                time_ms: 1100,
                mode: 1,
                font_size: 25,
                color: 0xFFFFFF,
                weight: 2,
                text: "低权重".to_string(),
            },
            DanmakuItem {
                time_ms: 1200,
                mode: 1,
                font_size: 25,
                color: 0xFFFFFF,
                weight: 9,
                text: "哈哈哈哈".to_string(),
            },
            DanmakuItem {
                time_ms: 1300,
                mode: 1,
                font_size: 25,
                color: 0xFFFFFF,
                weight: 8,
                text: "哈哈哈哈".to_string(), // duplicate within same second
            },
            DanmakuItem {
                time_ms: 1400,
                mode: 5,
                font_size: 25,
                color: 0xFF6699,
                weight: 7,
                text: "顶部弹幕".to_string(),
            },
        ];

        let (selected, tsv) = select_and_format_danmaku(raw, 100, 10_000, 2);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].text, "哈哈哈哈");
        assert_eq!(selected[1].text, "顶部弹幕");
        assert!(tsv.contains("1200\t1\t25\tFFFFFF\t哈哈哈哈"));
        assert!(tsv.contains("1400\t5\t25\tFF6699\t顶部弹幕"));
    }

    #[test]
    fn test_sanitize_danmaku_replaces_ascii_braces_for_vrcjson_safety() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&encode_elem(
            1000,
            1,
            25,
            0xFFFFFF,
            "你们不是懂cs吗{哭",
            9,
            0,
        ));
        payload.extend_from_slice(&encode_elem(
            2000,
            1,
            25,
            0xFFFFFF,
            "笑死}哈哈哈{啊}",
            8,
            0,
        ));

        let items = decode_seg_protobuf(&payload);
        assert_eq!(items.len(), 2);
        assert!(!items[0].text.contains('{'));
        assert!(!items[0].text.contains('}'));
        assert_eq!(items[0].text, "你们不是懂cs吗｛哭");
        assert_eq!(items[1].text, "笑死｝哈哈哈｛啊｝");
    }
}
