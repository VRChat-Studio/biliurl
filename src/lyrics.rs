use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use reqwest::Client;
use serde_json::{json, Map, Value};
use tracing::{info, warn};

use crate::db::{DatabaseManager, DEFAULT_LYRICS_TTL};

/// Match YRC word-by-word lyric lines with LRC translation lines (±1000ms tolerance).
pub fn process_lyrics_matching(yrc_text: &str, tlyric_text: &str) -> Vec<Value> {
    static RE_LRC: OnceLock<Regex> = OnceLock::new();
    static RE_YRC: OnceLock<Regex> = OnceLock::new();
    let re_lrc = RE_LRC.get_or_init(|| Regex::new(r"\[(\d{2}):(\d{2})[.:](\d{2,3})\](.*)").unwrap());
    let re_yrc = RE_YRC.get_or_init(|| Regex::new(r"^\[(\d+),(\d+)\]").unwrap());

    // 1. Parse translation LRC into sorted map: time_ms -> text
    let mut tlyric_map: BTreeMap<i64, String> = BTreeMap::new();
    for line in tlyric_text.split('\n') {
        if let Some(caps) = re_lrc.captures(line) {
            let m: i64 = caps[1].parse().unwrap_or(0);
            let s: i64 = caps[2].parse().unwrap_or(0);
            let ms_raw = &caps[3];
            let text = caps[4].trim();
            if text.is_empty() {
                continue;
            }
            let ms_padded = format!("{ms_raw:0<3}");
            let ms: i64 = ms_padded[..3].parse().unwrap_or(0);
            let total_ms = m * 60_000 + s * 1_000 + ms;
            tlyric_map.insert(total_ms, text.to_string());
        }
    }

    // 2. Parse YRC lines and find nearest translation within <1000ms
    let mut result = Vec::new();
    for line in yrc_text.split('\n') {
        let Some(caps) = re_yrc.captures(line) else {
            continue;
        };
        let Ok(start_time) = caps[1].parse::<i64>() else {
            continue;
        };
        let Ok(duration) = caps[2].parse::<i64>() else {
            continue;
        };

        let mut matched_trans: Option<&str> = None;
        let mut min_diff: i64 = 1000;

        for (&t_time, t_text) in &tlyric_map {
            let diff = (start_time - t_time).abs();
            if diff < min_diff {
                min_diff = diff;
                matched_trans = Some(t_text.as_str());
            }
            if t_time > start_time + 1000 {
                break;
            }
        }

        result.push(json!({
            "time": start_time,
            "duration": duration,
            "raw": line,
            "translation": matched_trans,
        }));
    }

    result
}

/// Normalize external lyrics API or local NCM `/lyric` & `/lyric/new` payloads into:
/// `{"code": 200, "data": {"lyrics": {"lrc": ..., "tlyric": ..., "yrc": ..., "ytlrc": ..., "romalrc": ..., "processed": ...}}}`
pub fn normalize_lyrics_payload(raw_data: Value) -> Option<Value> {
    let obj = raw_data.as_object()?;
    if obj.get("code").and_then(Value::as_i64) != Some(200) {
        return None;
    }

    let mut normalized: Map<String, Value>;
    let mut lyrics_obj: Map<String, Value>;

    if let Some(existing_lyrics) = obj
        .get("data")
        .and_then(|d| d.get("lyrics"))
        .and_then(Value::as_object)
    {
        normalized = obj.clone();
        lyrics_obj = existing_lyrics.clone();
    } else {
        lyrics_obj = Map::new();
        for key in ["lrc", "tlyric", "klyric", "romalrc", "yrc", "ytlrc"] {
            if let Some(v) = obj.get(key) {
                if v.is_object() {
                    lyrics_obj.insert(key.to_string(), v.clone());
                }
            }
        }
        normalized = Map::new();
        normalized.insert("code".to_string(), json!(200));
        normalized.insert("data".to_string(), json!({}));
    }

    let yrc_text = lyrics_obj
        .get("yrc")
        .and_then(|y| y.get("lyric"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let tlyric_text = lyrics_obj
        .get("tlyric")
        .and_then(|t| t.get("lyric"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);

    if let (Some(yrc), Some(tlyric)) = (yrc_text, tlyric_text) {
        if !lyrics_obj.contains_key("processed") {
            let processed = process_lyrics_matching(&yrc, &tlyric);
            lyrics_obj.insert("processed".to_string(), Value::Array(processed));
        }
    }

    let data_entry = normalized
        .entry("data".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(data_map) = data_entry.as_object_mut() {
        data_map.insert("lyrics".to_string(), Value::Object(lyrics_obj));
    }

    Some(Value::Object(normalized))
}

#[derive(Debug, Clone)]
pub struct VrcLyricsResult {
    pub ok: bool,
    pub lrc: String,
    pub trans: String,
    pub yrc: String,
    pub ytlrc: String,
    pub roma: String,
    pub error: Option<String>,
}

/// Fetch unified lyrics payload:
/// 1. Check SQLite cache (7-day TTL + non-empty guard)
/// 2. Primary source (`lyrics.0061226.xyz/api/lyric?id=`) with retries & backoff
/// 3. Fallback: try `{NCM_API_BASE_URL}lyric/new?id=` FIRST (for YRC word-by-word lyrics),
///    then fall back to `{NCM_API_BASE_URL}lyric?id=`
pub async fn fetch_lyrics_payload(
    http: &Client,
    db: &DatabaseManager,
    lyrics_primary_url: &str,
    ncm_api_base_url: &str,
    ncm_real_ip: Option<&str>,
    retry_backoff_ms: u64,
    song_id: i64,
    max_retries: usize,
    timeout_secs: u64,
) -> (bool, Option<Value>, Option<String>) {
    if let Some(cached) = db.get_lyrics(song_id, DEFAULT_LYRICS_TTL) {
        info!("Lyrics cache hit for ID: {song_id}");
        return (true, Some(cached), None);
    }

    let mut last_error: Option<String> = None;

    // 1. Primary source
    for attempt in 0..max_retries {
        if attempt > 0 && retry_backoff_ms > 0 {
            let wait_ms = (retry_backoff_ms * (1u64 << (attempt - 1))).min(4000);
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
        match http
            .get(lyrics_primary_url)
            .query(&[("id", song_id.to_string())])
            .timeout(Duration::from_secs(timeout_secs))
            .send()
            .await
        {
            Ok(resp) => match resp.json::<Value>().await {
                Ok(data) => {
                    let code = data.get("code").cloned();
                    if let Some(normalized) = normalize_lyrics_payload(data) {
                        if DatabaseManager::has_non_empty_lyrics(&normalized) {
                            db.save_lyrics(song_id, &normalized);
                            return (true, Some(normalized), None);
                        }
                        last_error = Some("主源歌词内容为空".to_string());
                        break;
                    }
                    last_error = Some(format!("主源返回 code={code:?}"));
                }
                Err(e) => {
                    last_error = Some(format!("主源JSON解析失败: {e}"));
                }
            },
            Err(e) => {
                last_error = Some(format!("主源请求失败: {e}"));
                warn!(
                    "Primary lyrics fetch failed for ID {song_id} (attempt {}/{}): {e}",
                    attempt + 1,
                    max_retries
                );
            }
        }
    }

    // 2a. Local fallback #1: {NCM_API_BASE_URL}lyric/new?id= (provides YRC/ytlrc/romalrc)
    let mut empty_200_fallback: Option<Value> = None;
    let new_url = format!("{ncm_api_base_url}lyric/new");
    let mut new_req = http
        .get(&new_url)
        .query(&[("id", song_id.to_string())])
        .timeout(Duration::from_secs(timeout_secs));
    if let Some(ip) = ncm_real_ip.filter(|s| !s.is_empty()) {
        new_req = new_req.query(&[("realIP", ip)]);
    }
    match new_req.send().await
    {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(local_data) = resp.json::<Value>().await {
                if let Some(normalized) = normalize_lyrics_payload(local_data) {
                    if DatabaseManager::has_non_empty_lyrics(&normalized) {
                        db.save_lyrics(song_id, &normalized);
                        return (true, Some(normalized), None);
                    }
                    empty_200_fallback = Some(normalized);
                }
            }
        }
        Ok(resp) => {
            warn!(
                "Local /lyric/new returned HTTP {} for ID {song_id}, trying /lyric",
                resp.status()
            );
        }
        Err(e) => {
            warn!("Local /lyric/new failed for ID {song_id}: {e}, trying /lyric");
        }
    }

    // 2b. Local fallback #2: {NCM_API_BASE_URL}lyric?id=
    let legacy_url = format!("{ncm_api_base_url}lyric");
    let mut legacy_req = http
        .get(&legacy_url)
        .query(&[("id", song_id.to_string())])
        .timeout(Duration::from_secs(timeout_secs));
    if let Some(ip) = ncm_real_ip.filter(|s| !s.is_empty()) {
        legacy_req = legacy_req.query(&[("realIP", ip)]);
    }
    match legacy_req.send().await
    {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(local_data) => {
                let code = local_data.get("code").cloned();
                if let Some(normalized) = normalize_lyrics_payload(local_data) {
                    if DatabaseManager::has_non_empty_lyrics(&normalized) {
                        db.save_lyrics(song_id, &normalized);
                    }
                    return (true, Some(normalized), None);
                }
                last_error = Some(format!("本地回退源返回 code={code:?}"));
            }
            Err(e) => {
                last_error = Some(format!("本地回退源JSON解析失败: {e}"));
            }
        },
        Ok(resp) => {
            last_error = Some(format!("本地回退源返回 HTTP {}", resp.status()));
        }
        Err(e) => {
            let prev = last_error.unwrap_or_default();
            let combined = if prev.is_empty() {
                format!("本地回退源失败: {e}")
            } else {
                format!("{prev}; 本地回退源失败: {e}")
            };
            last_error = Some(combined);
        }
    }

    if let Some(empty_payload) = empty_200_fallback {
        return (true, Some(empty_payload), None);
    }

    (false, None, last_error)
}

/// Extract guaranteed non-null lyric strings for `/play/vrc`.
pub async fn fetch_lyrics_for_vrc(
    http: &Client,
    db: &DatabaseManager,
    lyrics_primary_url: &str,
    ncm_api_base_url: &str,
    ncm_real_ip: Option<&str>,
    retry_backoff_ms: u64,
    song_id: i64,
) -> VrcLyricsResult {
    let (ok, payload, err) = fetch_lyrics_payload(
        http,
        db,
        lyrics_primary_url,
        ncm_api_base_url,
        ncm_real_ip,
        retry_backoff_ms,
        song_id,
        1,
        4,
    )
    .await;

    if !ok {
        return VrcLyricsResult {
            ok: false,
            lrc: format!("[00:00.00] 歌词加载失败 ID:{song_id}"),
            trans: String::new(),
            yrc: String::new(),
            ytlrc: String::new(),
            roma: String::new(),
            error: err,
        };
    }

    let lyrics_obj = payload
        .as_ref()
        .and_then(|p| p.get("data"))
        .and_then(|d| d.get("lyrics"))
        .and_then(Value::as_object);

    let extract_field = |key: &str| -> String {
        lyrics_obj
            .and_then(|m| m.get(key))
            .and_then(|o| o.get("lyric"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_default()
    };

    let raw_lrc = extract_field("lrc");
    let raw_yrc = extract_field("yrc");
    let final_lrc = if raw_lrc.trim().is_empty() && raw_yrc.trim().is_empty() {
        "暂无歌词".to_string()
    } else {
        raw_lrc
    };

    VrcLyricsResult {
        ok: true,
        lrc: final_lrc,
        trans: extract_field("tlyric"),
        yrc: raw_yrc,
        ytlrc: extract_field("ytlrc"),
        roma: extract_field("romalrc"),
        error: None,
    }
}
