use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use image::{ImageFormat, Luma};
use md5::{Digest, Md5};
use qrcode::QrCode;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderValue, COOKIE, LOCATION, SET_COOKIE};
use reqwest::redirect::Policy;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{info, warn};
use url::Url;

use crate::auth::{now_unix_secs, now_unix_secs_i64};

/// Exact 64-element Bilibili WBI mixin key permutation table.
pub const MIXIN_KEY_ENC_TAB: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35,
    27, 43, 5, 49, 33, 9, 42, 19, 29, 28, 14, 39, 12, 38, 41, 13,
    37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4,
    22, 25, 54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

pub const BILI_MODERN_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

const WBI_CACHE_TTL_SECS: f64 = 3600.0;
const BUVID_CACHE_TTL_SECS: f64 = 24.0 * 3600.0;
const BILI_STREAM_FALLBACK_TTL_SECS: f64 = 15.0 * 60.0;
const BILI_STREAM_MAX_TTL_SECS: f64 = 20.0 * 60.0;

pub fn bvid_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(BV[0-9A-Za-z]{10})\b").unwrap())
}

pub fn avid_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bav(\d{1,12})\b").unwrap())
}

pub fn bili_page_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)[?&]p=(\d{1,4})\b").unwrap())
}

pub fn b23_short_url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:https?://)?(?:www\.)?b23\.tv/[0-9A-Za-z]+").unwrap())
}

fn html_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>").unwrap())
}

/// Extract multi-part page number (`?p=N` or `&p=N`) from a Bilibili URL or input string. Defaults to 1.
pub fn extract_bili_page(raw_input: &str) -> i32 {
    bili_page_regex()
        .captures(raw_input)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i32>().ok())
        .filter(|&p| p >= 1)
        .unwrap_or(1)
}

/// Normalize protocol-relative (`//...`) and insecure `http://` Bilibili image URLs to `https://`.
pub fn normalize_bili_pic_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("//") {
        return format!("https:{trimmed}");
    }
    if let Some(rest) = trimmed.strip_prefix("http://") {
        let lower = rest.to_ascii_lowercase();
        if !lower.starts_with("127.0.0.1") && !lower.starts_with("localhost") {
            return format!("https://{rest}");
        }
    }
    trimmed.to_string()
}

/// Strip HTML tags (e.g. `<em class="keyword">...</em>`) and decode common HTML entities.
pub fn strip_html_tags_and_entities(raw: &str) -> String {
    let no_tags = html_tag_regex().replace_all(raw, "");
    no_tags
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

/// Parse Bilibili duration strings (`"MM:SS"`, `"HH:MM:SS"`, or plain seconds) into milliseconds.
pub fn parse_bili_duration_ms(raw: &str) -> i64 {
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    let mut total_secs: i64 = 0;
    let mut any = false;
    for part in s.split(':') {
        let Ok(val) = part.trim().parse::<i64>() else {
            return 0;
        };
        total_secs = total_secs.saturating_mul(60).saturating_add(val.max(0));
        any = true;
    }
    if any {
        total_secs.saturating_mul(1000)
    } else {
        0
    }
}

/// Extract CDN stream expiration timestamp from Bilibili `deadline` query param (clamped to <= 20 min).
pub fn extract_stream_expires_at(url_str: &str) -> f64 {
    let now = now_unix_secs();
    let max_exp = now + BILI_STREAM_MAX_TTL_SECS;
    let fallback_exp = now + BILI_STREAM_FALLBACK_TTL_SECS;

    if let Ok(parsed) = Url::parse(url_str) {
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("deadline") {
                if let Ok(ts) = v.trim().parse::<f64>() {
                    if ts > now + 30.0 {
                        return ts.min(max_exp);
                    }
                }
            }
        }
    }
    fallback_exp
}

const DEFAULT_FAST_UPOS_MIRROR: &str = "upos-sz-mirrorali.bilivideo.com";

fn is_slow_overseas_or_pcdn_bili_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    if h.ends_with(".mcdn.bilivideo.cn") || h.contains("akamaized.net") {
        return true;
    }
    if h.ends_with(".bilivideo.com") {
        let label = h.split('.').next().unwrap_or("");
        // Overseas mirrors assigned to non-CN servers (e.g. upos-sz-mirrorcosov, mirroraliov, mirrorhwov)
        if label.ends_with("ov") || label.contains("mirrorakam") {
            return true;
        }
    }
    false
}

fn is_preferred_direct_upos_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h.starts_with("upos-")
        && h.ends_with(".bilivideo.com")
        && !is_slow_overseas_or_pcdn_bili_host(&h)
}

/// Optimize a Bilibili `durl[0]` stream URL when the backend runs on an overseas VPS:
/// 1. Prefer an existing non-overseas `upos-*.bilivideo.com` URL from `[url, backup_url...]`.
/// 2. Otherwise rewrite overseas (`*ov.bilivideo.com`), Akamai, or PCDN (`*.mcdn.bilivideo.cn`)
///    hosts to a fast BGP UPOS mirror (`BILI_UPOS_MIRROR`, default `upos-sz-mirrorali.bilivideo.com`).
///    Bilibili's `upsig` signs only the path + `uparams`, not the CDN hostname.
fn select_optimal_durl_stream_url(durl_first: &Value) -> Option<String> {
    let primary = durl_first
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    let mut candidates: Vec<&str> = Vec::with_capacity(4);
    candidates.push(primary);
    if let Some(backups) = durl_first.get("backup_url").and_then(Value::as_array) {
        for b in backups {
            if let Some(s) = b.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                candidates.push(s);
            }
        }
    }

    let mirror_override = std::env::var("BILI_UPOS_MIRROR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if matches!(
        mirror_override.as_deref().map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("off" | "none" | "disable")
    ) {
        return Some(primary.to_string());
    }

    // 1. If Bilibili already gave a fast non-overseas UPOS URL in primary or backup_url, use it
    for &cand in &candidates {
        if let Ok(parsed) = Url::parse(cand) {
            if let Some(host) = parsed.host_str() {
                if is_preferred_direct_upos_host(host) {
                    return Some(cand.to_string());
                }
            }
        }
    }

    // 2. Rewrite slow overseas/PCDN Bilibili CDN hosts to fast BGP UPOS mirror
    let target_host = mirror_override
        .as_deref()
        .unwrap_or(DEFAULT_FAST_UPOS_MIRROR);
    if let Ok(mut parsed) = Url::parse(primary) {
        if let Some(host) = parsed.host_str() {
            if is_slow_overseas_or_pcdn_bili_host(host) && parsed.path().contains("/upgcxcode/") {
                let old_host = host.to_string();
                if parsed.set_host(Some(target_host)).is_ok() {
                    info!("Rewrote slow Bilibili CDN host {old_host} -> {target_host}");
                    return Some(parsed.to_string());
                }
            }
        }
    }

    Some(primary.to_string())
}

#[derive(Debug)]
pub enum BiliError {
    InvalidFormat(String),
    Upstream(String),
}

impl std::fmt::Display for BiliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BiliError::InvalidFormat(msg) | BiliError::Upstream(msg) => write!(f, "{msg}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BiliTarget {
    pub bvid: Option<String>,
    pub aid: Option<i64>,
    pub page: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BiliPageInfo {
    pub page: i32,
    pub cid: i64,
    pub part: String,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BiliVideoInfo {
    pub bvid: String,
    pub aid: i64,
    pub title: String,
    pub artist: String,
    pub pic_url: String,
    pub duration_ms: i64,
    pub default_page: i32,
    pub pages: Vec<BiliPageInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BiliSearchItem {
    pub bvid: String,
    pub aid: i64,
    pub title: String,
    pub artist: String,
    pub pic_url: String,
    pub duration_ms: i64,
    pub play: i64,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BiliResolvedStream {
    pub url: String,
    pub quality: i64,
    pub needs_proxy: bool,
    pub expires_at: f64,
}

/// Thread-safe persistent Bilibili cookie store (`bili_cookie.json`).
pub struct BiliCookieStore {
    cookie_file: PathBuf,
    cached: RwLock<Option<HashMap<String, String>>>,
}

impl BiliCookieStore {
    pub fn new(cookie_file: PathBuf) -> Self {
        Self {
            cookie_file,
            cached: RwLock::new(None),
        }
    }

    pub fn save_cookie(&self, cookies: &HashMap<String, String>) -> std::io::Result<()> {
        let mut guard = self.cached.write().expect("bili cookie lock poisoned");
        if let Some(parent) = self.cookie_file.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(cookies)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        fs::write(&self.cookie_file, body)?;
        *guard = Some(cookies.clone());
        info!("Saved Bilibili cookies to {:?}", self.cookie_file);
        Ok(())
    }

    pub fn load_cookie(&self, use_cache: bool) -> Option<HashMap<String, String>> {
        if use_cache {
            let guard = self.cached.read().expect("bili cookie lock poisoned");
            if let Some(c) = guard.as_ref() {
                return Some(c.clone());
            }
        }

        let mut guard = self.cached.write().expect("bili cookie lock poisoned");
        if !self.cookie_file.exists() {
            *guard = None;
            return None;
        }
        match fs::read_to_string(&self.cookie_file)
            .ok()
            .and_then(|s| serde_json::from_str::<HashMap<String, String>>(&s).ok())
        {
            Some(map) => {
                *guard = Some(map.clone());
                Some(map)
            }
            None => {
                *guard = None;
                None
            }
        }
    }

    pub fn clear_cookie(&self) {
        let mut guard = self.cached.write().expect("bili cookie lock poisoned");
        *guard = None;
        if self.cookie_file.exists() {
            let _ = fs::remove_file(&self.cookie_file);
            info!("Cleared Bilibili cookies");
        }
    }

    pub fn cookie_header(cookies: &HashMap<String, String>) -> String {
        cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

pub struct BiliPollResult {
    pub code: i64,
    pub message: String,
    pub cookies: Option<HashMap<String, String>>,
}

pub struct BiliClient {
    http: Client,
    no_redirect_http: Client,
    api_base_url: String,
    passport_base_url: String,
    b23_test_origin: Option<String>,
    wbi_keys: Mutex<Option<(String, String, f64)>>,
    buvid_cache: Mutex<Option<(String, String, f64)>>,
}

impl BiliClient {
    pub fn new(
        http: Client,
        api_base_url: String,
        passport_base_url: String,
        b23_test_origin: Option<String>,
    ) -> Self {
        let no_redirect_http = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .expect("build no_redirect_http");

        Self {
            http,
            no_redirect_http,
            api_base_url: api_base_url.trim_end_matches('/').to_string(),
            passport_base_url: passport_base_url.trim_end_matches('/').to_string(),
            b23_test_origin,
            wbi_keys: Mutex::new(None),
            buvid_cache: Mutex::new(None),
        }
    }

    pub fn api_base_url(&self) -> &str {
        &self.api_base_url
    }

    pub fn http_client(&self) -> &Client {
        &self.http
    }

    /// Build request headers with Referer, User-Agent, and merged buvid/user cookies for danmaku endpoints.
    pub async fn build_danmaku_headers(
        &self,
        cookies: Option<&HashMap<String, String>>,
    ) -> HeaderMap {
        let merged = self.ensure_buvid_cookies(cookies).await;
        let mut headers = Self::default_headers(Some(&merged));
        headers.insert("Accept", HeaderValue::from_static("*/*"));
        headers
    }

    fn default_headers(cookies: Option<&HashMap<String, String>>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "User-Agent",
            HeaderValue::from_static(BILI_MODERN_USER_AGENT),
        );
        headers.insert(
            "Sec-Ch-Ua",
            HeaderValue::from_static(
                "\"Chromium\";v=\"134\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"134\"",
            ),
        );
        headers.insert("Sec-Ch-Ua-Mobile", HeaderValue::from_static("?0"));
        headers.insert(
            "Sec-Ch-Ua-Platform",
            HeaderValue::from_static("\"Windows\""),
        );
        headers.insert("Sec-Fetch-Site", HeaderValue::from_static("same-site"));
        headers.insert("Sec-Fetch-Mode", HeaderValue::from_static("cors"));
        headers.insert("Sec-Fetch-Dest", HeaderValue::from_static("empty"));
        headers.insert(
            "Accept",
            HeaderValue::from_static("application/json, text/plain, */*"),
        );
        headers.insert(
            "Accept-Language",
            HeaderValue::from_static("zh-CN,zh;q=0.9,en;q=0.8"),
        );
        headers.insert(
            "Origin",
            HeaderValue::from_static("https://www.bilibili.com"),
        );
        headers.insert(
            "Referer",
            HeaderValue::from_static("https://www.bilibili.com/"),
        );
        if let Some(map) = cookies.filter(|m| !m.is_empty()) {
            let cookie_str = BiliCookieStore::cookie_header(map);
            if let Ok(hv) = HeaderValue::from_str(&cookie_str) {
                headers.insert(COOKIE, hv);
            }
        }
        headers
    }

    fn has_sessdata(cookies: Option<&HashMap<String, String>>) -> bool {
        cookies
            .and_then(|c| c.get("SESSDATA"))
            .is_some_and(|s| !s.trim().is_empty())
    }

    fn invalidate_anti_risk_caches(&self) {
        {
            let mut guard = self.wbi_keys.lock().expect("wbi lock poisoned");
            *guard = None;
        }
        {
            let mut guard = self.buvid_cache.lock().expect("buvid lock poisoned");
            *guard = None;
        }
    }

    /// Bootstrap guest fingerprint cookies (`buvid3`, `buvid4`) via `/x/frontend/finger/spi`
    /// with a 24-hour cache, merging without overwriting any user session cookies.
    pub async fn ensure_buvid_cookies(
        &self,
        user_cookies: Option<&HashMap<String, String>>,
    ) -> HashMap<String, String> {
        let mut merged = user_cookies.cloned().unwrap_or_default();
        let has_b3 = merged
            .get("buvid3")
            .is_some_and(|s| !s.trim().is_empty());
        let has_b4 = merged
            .get("buvid4")
            .is_some_and(|s| !s.trim().is_empty());
        if has_b3 && has_b4 {
            return merged;
        }

        let now = now_unix_secs();
        let cached_pair = {
            let guard = self.buvid_cache.lock().expect("buvid lock poisoned");
            guard.as_ref().and_then(|(b3, b4, ts)| {
                if (now - *ts) < BUVID_CACHE_TTL_SECS {
                    Some((b3.clone(), b4.clone()))
                } else {
                    None
                }
            })
        };

        let fetched_pair = if let Some(pair) = cached_pair {
            Some(pair)
        } else {
            let url = format!("{}/x/frontend/finger/spi", self.api_base_url);
            match self
                .http
                .get(&url)
                .headers(Self::default_headers(Some(&merged)))
                .timeout(Duration::from_secs(8))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
                    Ok(data) => {
                        let b3 = data
                            .get("data")
                            .and_then(|d| d.get("b_3"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        let b4 = data
                            .get("data")
                            .and_then(|d| d.get("b_4"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if !b3.is_empty() || !b4.is_empty() {
                            let mut guard =
                                self.buvid_cache.lock().expect("buvid lock poisoned");
                            *guard = Some((b3.clone(), b4.clone(), now_unix_secs()));
                            Some((b3, b4))
                        } else {
                            None
                        }
                    }
                    Err(_) => None,
                },
                _ => None,
            }
        };

        if let Some((b3, b4)) = fetched_pair {
            if !has_b3 && !b3.is_empty() {
                merged.insert("buvid3".to_string(), b3);
            }
            if !has_b4 && !b4.is_empty() {
                merged.insert("buvid4".to_string(), b4);
            }
        }
        merged
    }

    pub fn get_mixin_key(orig: &str) -> String {
        let chars: Vec<char> = orig.chars().collect();
        MIXIN_KEY_ENC_TAB
            .iter()
            .filter_map(|&idx| chars.get(idx))
            .take(32)
            .collect()
    }

    /// Append modern anti-risk-control `dm_*` and `web_location` parameters for WBI endpoints.
    pub fn append_dm_params(params: &mut BTreeMap<String, String>) {
        params
            .entry("dm_img_list".to_string())
            .or_insert_with(|| "[]".to_string());
        params
            .entry("dm_img_str".to_string())
            .or_insert_with(|| "V2ViR0wgMS4wIChPcGVuR0wgRVMgMi4wIENocm9taXVtKQ".to_string());
        params.entry("dm_cover_img_str".to_string()).or_insert_with(|| {
            "QU5HTEUgKE5WSURJQSwgTlZJRElBIEdlRm9yY2UgUlRYIDQwNjAgRGlyZWN0M0QxMSB2c181XzAgcHNfNV8wLCBEM0QxMSlHb29nbGUgSW5jLiAoTlZJRElBKQ".to_string()
        });
        params
            .entry("dm_img_inter".to_string())
            .or_insert_with(|| r#"{"ds":[],"wh":[0,0,0],"of":[0,0,0]}"#.to_string());
        params
            .entry("web_location".to_string())
            .or_insert_with(|| "1550101".to_string());
    }

    /// Sign query parameters with Bilibili WBI (`wts` + `w_rid`).
    pub fn enc_wbi(
        params: &BTreeMap<String, String>,
        img_key: &str,
        sub_key: &str,
    ) -> BTreeMap<String, String> {
        let mixin_key = Self::get_mixin_key(&format!("{img_key}{sub_key}"));
        let curr_time = now_unix_secs_i64().to_string();

        let mut signed = params.clone();
        signed.insert("wts".to_string(), curr_time);

        let mut filtered: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in signed {
            let clean_v: String = v
                .chars()
                .filter(|c| !matches!(c, '!' | '\'' | '(' | ')' | '*'))
                .collect();
            filtered.insert(k, clean_v);
        }

        let mut serializer = form_urlencoded::Serializer::new(String::new());
        for (k, v) in &filtered {
            serializer.append_pair(k, v);
        }
        // Bilibili WBI follows JS encodeURIComponent (spaces encoded as %20, not +).
        let query = serializer.finish().replace('+', "%20");

        let mut hasher = Md5::new();
        hasher.update(format!("{query}{mixin_key}").as_bytes());
        let w_rid = hex::encode(hasher.finalize());
        filtered.insert("w_rid".to_string(), w_rid);
        filtered
    }

    fn encode_wbi_query(params: &BTreeMap<String, String>) -> String {
        let mut serializer = form_urlencoded::Serializer::new(String::new());
        for (k, v) in params {
            serializer.append_pair(k, v);
        }
        serializer.finish().replace('+', "%20")
    }

    /// Send a WBI-signed GET request with `buvid3`/`buvid4` bootstrap, `dm_*` parameters,
    /// and automatic single retry on risk-control code `-352` or HTTP `412`.
    async fn send_wbi_get(
        &self,
        path: &str,
        base_params: &BTreeMap<String, String>,
        user_cookies: Option<&HashMap<String, String>>,
        timeout_secs: u64,
    ) -> Result<Value, BiliError> {
        let base_url = format!("{}{}", self.api_base_url, path);

        for attempt in 0..2 {
            let cookies = self.ensure_buvid_cookies(user_cookies).await;
            let mut params = base_params.clone();
            Self::append_dm_params(&mut params);

            let req_params = match self.get_wbi_keys(Some(&cookies)).await {
                Some((img_k, sub_k)) => Self::enc_wbi(&params, &img_k, &sub_k),
                None => params,
            };

            let encoded_qs = Self::encode_wbi_query(&req_params);
            let full_url = if encoded_qs.is_empty() {
                base_url.clone()
            } else {
                format!("{base_url}?{encoded_qs}")
            };

            let resp = self
                .http
                .get(&full_url)
                .headers(Self::default_headers(Some(&cookies)))
                .timeout(Duration::from_secs(timeout_secs))
                .send()
                .await
                .map_err(|e| BiliError::Upstream(e.to_string()))?;

            if resp.status() == reqwest::StatusCode::PRECONDITION_FAILED {
                if attempt == 0 {
                    warn!("Bilibili WBI endpoint {path} returned HTTP 412, refreshing WBI/buvid caches and retrying once");
                    self.invalidate_anti_risk_caches();
                    continue;
                }
                return Err(BiliError::Upstream("B站触发风控 (HTTP 412)".to_string()));
            }

            let data: Value = resp
                .json()
                .await
                .map_err(|e| BiliError::Upstream(e.to_string()))?;

            if data.get("code").and_then(Value::as_i64) == Some(-352) && attempt == 0 {
                warn!("Bilibili WBI endpoint {path} returned code -352, refreshing WBI/buvid caches and retrying once");
                self.invalidate_anti_risk_caches();
                continue;
            }

            return Ok(data);
        }

        Err(BiliError::Upstream("B站请求重试失败".to_string()))
    }

    pub async fn get_qr_code(&self) -> Result<(String, String), String> {
        let url = format!(
            "{}/x/passport-login/web/qrcode/generate",
            self.passport_base_url
        );
        let resp = self
            .http
            .get(&url)
            .headers(Self::default_headers(None))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let data: Value = resp.json().await.map_err(|e| e.to_string())?;
        if data.get("code").and_then(Value::as_i64) == Some(0) {
            let qr_url = data
                .get("data")
                .and_then(|d| d.get("url"))
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing url".to_string())?;
            let qr_key = data
                .get("data")
                .and_then(|d| d.get("qrcode_key"))
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing qrcode_key".to_string())?;
            return Ok((qr_url.to_string(), qr_key.to_string()));
        }
        let msg = data
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("未知错误");
        Err(format!("获取二维码失败: {msg}"))
    }

    /// Render a QR code URL as a base64-encoded PNG image.
    pub fn render_qr_png_base64(qr_url: &str) -> Result<String, String> {
        let code = QrCode::new(qr_url.as_bytes()).map_err(|e| e.to_string())?;
        let img = code
            .render::<Luma<u8>>()
            .quiet_zone(true)
            .min_dimensions(200, 200)
            .build();
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageLuma8(img)
            .write_to(&mut cursor, ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok(STANDARD.encode(cursor.into_inner()))
    }

    pub async fn poll_qr_status(&self, qr_key: &str) -> Result<BiliPollResult, String> {
        let url = format!(
            "{}/x/passport-login/web/qrcode/poll",
            self.passport_base_url
        );
        let resp = self
            .http
            .get(&url)
            .query(&[("qrcode_key", qr_key)])
            .headers(Self::default_headers(None))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| e.to_string())?;

        // Extract Set-Cookie headers before consuming body
        let mut extracted_cookies: HashMap<String, String> = HashMap::new();
        for hv in resp.headers().get_all(SET_COOKIE) {
            if let Ok(s) = hv.to_str() {
                if let Some(kv) = s.split(';').next() {
                    if let Some((k, v)) = kv.split_once('=') {
                        let key = k.trim();
                        if !key.is_empty() {
                            extracted_cookies.insert(key.to_string(), v.trim().to_string());
                        }
                    }
                }
            }
        }

        let data: Value = resp.json().await.map_err(|e| e.to_string())?;
        let code = data
            .get("data")
            .and_then(|d| d.get("code"))
            .and_then(Value::as_i64)
            .ok_or_else(|| "Missing code in poll response".to_string())?;

        let message = match code {
            86101 => "等待扫码",
            86090 => "已扫码，等待确认",
            86038 => "二维码已失效",
            0 => "登录成功",
            _ => "未知状态",
        }
        .to_string();

        let cookies = if code == 0 {
            Some(extracted_cookies)
        } else {
            None
        };

        Ok(BiliPollResult {
            code,
            message,
            cookies,
        })
    }

    pub async fn get_login_info(&self, cookies: &HashMap<String, String>) -> Value {
        let url = format!("{}/x/web-interface/nav", self.api_base_url);
        let resp = match self
            .http
            .get(&url)
            .headers(Self::default_headers(Some(cookies)))
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => return json!({"logged_in": false, "error": e.to_string()}),
        };

        let data: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => return json!({"logged_in": false, "error": e.to_string()}),
        };

        if data.get("code").and_then(Value::as_i64) == Some(0) {
            let user_data = data.get("data").cloned().unwrap_or(Value::Null);
            return json!({
                "logged_in": user_data.get("isLogin").and_then(Value::as_bool).unwrap_or(false),
                "mid": user_data.get("mid").and_then(Value::as_i64).unwrap_or(0),
                "uname": user_data.get("uname").and_then(Value::as_str).unwrap_or(""),
                "face": user_data.get("face").and_then(Value::as_str).unwrap_or(""),
                "vip_status": user_data.get("vipStatus").and_then(Value::as_i64).unwrap_or(0),
                "level": user_data.get("level_info").and_then(|l| l.get("current_level")).and_then(Value::as_i64).unwrap_or(0),
            });
        }

        json!({"logged_in": false, "message": "未登录"})
    }

    async fn get_wbi_keys(
        &self,
        cookies: Option<&HashMap<String, String>>,
    ) -> Option<(String, String)> {
        let now = now_unix_secs();
        {
            let guard = self.wbi_keys.lock().expect("wbi lock poisoned");
            if let Some((img_k, sub_k, ts)) = guard.as_ref() {
                if (now - *ts) < WBI_CACHE_TTL_SECS {
                    return Some((img_k.clone(), sub_k.clone()));
                }
            }
        }

        let url = format!("{}/x/web-interface/nav", self.api_base_url);
        let resp = self
            .http
            .get(&url)
            .headers(Self::default_headers(cookies))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()?;
        let data: Value = resp.json().await.ok()?;
        let wbi_img = data.get("data")?.get("wbi_img")?;
        let img_url = wbi_img.get("img_url")?.as_str()?;
        let sub_url = wbi_img.get("sub_url")?.as_str()?;

        let img_key = img_url.rsplit('/').next()?.split('.').next()?;
        let sub_key = sub_url.rsplit('/').next()?.split('.').next()?;
        if img_key.is_empty() || sub_key.is_empty() {
            return None;
        }

        let pair = (img_key.to_string(), sub_key.to_string());
        {
            let mut guard = self.wbi_keys.lock().expect("wbi lock poisoned");
            *guard = Some((pair.0.clone(), pair.1.clone(), now_unix_secs()));
        }
        Some(pair)
    }

    pub async fn get_cid(
        &self,
        bvid: &str,
        cookies: Option<&HashMap<String, String>>,
    ) -> Result<String, BiliError> {
        let merged = self.ensure_buvid_cookies(cookies).await;
        let url = format!("{}/x/player/pagelist", self.api_base_url);
        let resp = self
            .http
            .get(&url)
            .query(&[("bvid", bvid)])
            .headers(Self::default_headers(Some(&merged)))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| BiliError::Upstream(e.to_string()))?;
        let data: Value = resp
            .json()
            .await
            .map_err(|e| BiliError::Upstream(e.to_string()))?;

        if data.get("code").and_then(Value::as_i64) == Some(0) {
            if let Some(cid_val) = data
                .get("data")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|item| item.get("cid"))
            {
                let cid = match cid_val {
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.clone(),
                    _ => String::new(),
                };
                if !cid.is_empty() {
                    return Ok(cid);
                }
            }
        }
        let msg = data
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("未知错误");
        Err(BiliError::InvalidFormat(format!("获取cid失败: {msg}")))
    }

    fn build_playurl_params(
        bvid: &str,
        cid: &str,
        qn: i32,
        is_guest: bool,
        html5: bool,
    ) -> BTreeMap<String, String> {
        let mut params = BTreeMap::new();
        params.insert("bvid".to_string(), bvid.to_string());
        params.insert("cid".to_string(), cid.to_string());
        params.insert("qn".to_string(), qn.to_string());
        params.insert("fnval".to_string(), "1".to_string());
        params.insert("fnver".to_string(), "0".to_string());
        params.insert("fourk".to_string(), "1".to_string());
        params.insert("high_quality".to_string(), "1".to_string());
        params.insert("from_client".to_string(), "BROWSER".to_string());
        if html5 {
            params.insert("platform".to_string(), "html5".to_string());
        }
        if is_guest {
            params.insert("try_look".to_string(), "1".to_string());
        }
        params
    }

    /// Resolve a VRChat/AVPro-compatible single-file MP4 stream URL for `(bvid, cid)`.
    /// 1. First tries `platform=html5&high_quality=1` (direct playback without Referer, `needs_proxy = false`).
    /// 2. Falls back to standard `fnval=1` without `platform=html5` (`needs_proxy = true`, requires Bilibili Referer).
    /// Sets `try_look=1` automatically whenever `SESSDATA` is absent.
    pub async fn get_play_url_for_cid(
        &self,
        bvid: &str,
        cid: i64,
        qn: i32,
        cookies: Option<&HashMap<String, String>>,
    ) -> Result<BiliResolvedStream, BiliError> {
        let is_guest = !Self::has_sessdata(cookies);
        let effective_qn = if qn > 0 { qn } else { 80 };
        let cid_str = cid.to_string();

        let mut saw_dash = false;
        let mut first_err: Option<BiliError> = None;

        // 1. Primary attempt: html5 MP4 (no Referer needed -> direct 302)
        let html5_params = Self::build_playurl_params(bvid, &cid_str, effective_qn, is_guest, true);
        match self
            .send_wbi_get("/x/player/wbi/playurl", &html5_params, cookies, 15)
            .await
        {
            Ok(data) if data.get("code").and_then(Value::as_i64) == Some(0) => {
                let video_data = data.get("data").cloned().unwrap_or(Value::Null);
                if let Some(u) = video_data
                    .get("durl")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(select_optimal_durl_stream_url)
                {
                    let quality = video_data
                        .get("quality")
                        .and_then(Value::as_i64)
                        .unwrap_or(effective_qn as i64);
                    let expires_at = extract_stream_expires_at(&u);
                    return Ok(BiliResolvedStream {
                        url: u,
                        quality,
                        needs_proxy: false,
                        expires_at,
                    });
                }
                if video_data.get("dash").is_some() {
                    saw_dash = true;
                }
            }
            Ok(data) => {
                let msg = data
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                first_err = Some(BiliError::InvalidFormat(format!("获取视频流失败: {msg}")));
            }
            Err(e) => {
                first_err = Some(e);
            }
        }

        // 2. Fallback attempt: standard MP4 without platform=html5 (requires Referer proxy)
        let fallback_params =
            Self::build_playurl_params(bvid, &cid_str, effective_qn, is_guest, false);
        match self
            .send_wbi_get("/x/player/wbi/playurl", &fallback_params, cookies, 15)
            .await
        {
            Ok(data) if data.get("code").and_then(Value::as_i64) == Some(0) => {
                let video_data = data.get("data").cloned().unwrap_or(Value::Null);
                if let Some(u) = video_data
                    .get("durl")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(select_optimal_durl_stream_url)
                {
                    let quality = video_data
                        .get("quality")
                        .and_then(Value::as_i64)
                        .unwrap_or(effective_qn as i64);
                    let expires_at = extract_stream_expires_at(&u);
                    return Ok(BiliResolvedStream {
                        url: u,
                        quality,
                        needs_proxy: true,
                        expires_at,
                    });
                }
                if video_data.get("dash").is_some() {
                    saw_dash = true;
                }
            }
            Ok(data) => {
                let msg = data
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                return Err(BiliError::InvalidFormat(format!("获取视频流失败: {msg}")));
            }
            Err(e) => {
                return Err(first_err.unwrap_or(e));
            }
        }

        if saw_dash {
            return Err(BiliError::InvalidFormat(
                "只支持返回MP4格式的直接播放URL，当前视频返回了DASH格式".to_string(),
            ));
        }

        Err(first_err.unwrap_or_else(|| {
            BiliError::InvalidFormat("响应中没有视频流信息".to_string())
        }))
    }

    pub async fn get_video_stream(
        &self,
        bvid: &str,
        cid: &str,
        qn: i32,
        cookies: Option<&HashMap<String, String>>,
    ) -> Result<Value, BiliError> {
        let is_guest = !Self::has_sessdata(cookies);
        let effective_qn = if qn > 0 { qn } else { 80 };

        for (html5, needs_proxy) in [(true, false), (false, true)] {
            let base_params =
                Self::build_playurl_params(bvid, cid, effective_qn, is_guest, html5);
            let data = match self
                .send_wbi_get("/x/player/wbi/playurl", &base_params, cookies, 15)
                .await
            {
                Ok(d) => d,
                Err(e) => {
                    if html5 {
                        continue;
                    }
                    return Err(e);
                }
            };

            if data.get("code").and_then(Value::as_i64) != Some(0) {
                if html5 {
                    continue;
                }
                let msg = data
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                return Err(BiliError::InvalidFormat(format!("获取视频流失败: {msg}")));
            }

            let video_data = data.get("data").cloned().unwrap_or(Value::Null);
            let mut result = json!({
                "quality": video_data.get("quality").and_then(Value::as_i64).unwrap_or(effective_qn as i64),
                "format": video_data.get("format").and_then(Value::as_str).unwrap_or("mp4"),
                "timelength": video_data.get("timelength").and_then(Value::as_i64).unwrap_or(0),
                "accept_quality": video_data.get("accept_quality").cloned().unwrap_or_else(|| json!([])),
                "accept_description": video_data.get("accept_description").cloned().unwrap_or_else(|| json!([])),
                "needs_proxy": needs_proxy,
            });

            if let Some(durl_first) = video_data
                .get("durl")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
            {
                if let Some(u) = select_optimal_durl_stream_url(durl_first) {
                    result["expires_at"] = json!(extract_stream_expires_at(&u));
                    result["url"] = json!(u);
                    result["backup_urls"] = durl_first
                        .get("backup_url")
                        .cloned()
                        .unwrap_or_else(|| json!([]));
                    return Ok(result);
                }
            }

            if !html5 {
                if let Some(dash) = video_data.get("dash") {
                    result["dash"] = dash.clone();
                    return Ok(result);
                }
            }
        }

        Err(BiliError::InvalidFormat("响应中没有视频流信息".to_string()))
    }

    pub async fn get_play_url(
        &self,
        bvid: &str,
        qn: i32,
        cookies: Option<&HashMap<String, String>>,
    ) -> Result<String, BiliError> {
        let cid_str = self.get_cid(bvid, cookies).await?;
        let cid = cid_str
            .parse::<i64>()
            .map_err(|_| BiliError::InvalidFormat("无效的视频 CID".to_string()))?;
        let stream = self.get_play_url_for_cid(bvid, cid, qn, cookies).await?;
        Ok(stream.url)
    }

    /// Fetch rich Bilibili video metadata (title, UP owner, cover, duration, and all multi-P pages)
    /// via `/x/web-interface/wbi/view` with fallback to `/x/web-interface/view`.
    pub async fn get_video_info(
        &self,
        target: &BiliTarget,
        cookies: Option<&HashMap<String, String>>,
    ) -> Result<BiliVideoInfo, BiliError> {
        let mut base_params = BTreeMap::new();
        if let Some(ref bvid) = target.bvid {
            base_params.insert("bvid".to_string(), bvid.clone());
        } else if let Some(aid) = target.aid {
            base_params.insert("aid".to_string(), aid.to_string());
        } else {
            return Err(BiliError::InvalidFormat("缺少有效的 BV 号或 AV 号".to_string()));
        }

        let mut data_opt = match self
            .send_wbi_get("/x/web-interface/wbi/view", &base_params, cookies, 10)
            .await
        {
            Ok(d) if d.get("code").and_then(Value::as_i64) == Some(0) => Some(d),
            _ => None,
        };

        if data_opt.is_none() {
            let merged = self.ensure_buvid_cookies(cookies).await;
            let fallback_url = format!("{}/x/web-interface/view", self.api_base_url);
            let resp = self
                .http
                .get(&fallback_url)
                .query(&base_params)
                .headers(Self::default_headers(Some(&merged)))
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .map_err(|e| BiliError::Upstream(e.to_string()))?;
            let fallback_data: Value = resp
                .json()
                .await
                .map_err(|e| BiliError::Upstream(e.to_string()))?;
            data_opt = Some(fallback_data);
        }

        let data = data_opt.ok_or_else(|| BiliError::Upstream("获取视频信息失败".to_string()))?;
        if data.get("code").and_then(Value::as_i64) != Some(0) {
            let msg = data
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            return Err(BiliError::InvalidFormat(format!("获取视频信息失败: {msg}")));
        }

        let Some(v) = data.get("data") else {
            return Err(BiliError::InvalidFormat("视频信息为空".to_string()));
        };

        let bvid = v
            .get("bvid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| target.bvid.clone())
            .ok_or_else(|| BiliError::InvalidFormat("响应缺少 BV 号".to_string()))?;
        let aid = v
            .get("aid")
            .and_then(Value::as_i64)
            .or(target.aid)
            .unwrap_or(0);
        let title = v
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("B站视频")
            .to_string();
        let artist = v
            .get("owner")
            .and_then(|o| o.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("未知UP主")
            .to_string();
        let pic_url = v
            .get("pic")
            .and_then(Value::as_str)
            .map(normalize_bili_pic_url)
            .unwrap_or_default();
        let duration_ms = v
            .get("duration")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0)
            .saturating_mul(1000);

        let mut pages: Vec<BiliPageInfo> = v
            .get("pages")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .enumerate()
                    .filter_map(|(idx, p)| {
                        let cid = p.get("cid").and_then(Value::as_i64)?;
                        let page_num = p
                            .get("page")
                            .and_then(Value::as_i64)
                            .map(|n| n as i32)
                            .unwrap_or((idx + 1) as i32);
                        let part = p
                            .get("part")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or("")
                            .to_string();
                        let p_dur = p
                            .get("duration")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .max(0)
                            .saturating_mul(1000);
                        Some(BiliPageInfo {
                            page: page_num,
                            cid,
                            part,
                            duration_ms: p_dur,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        if pages.is_empty() {
            if let Some(cid) = v.get("cid").and_then(Value::as_i64) {
                pages.push(BiliPageInfo {
                    page: 1,
                    cid,
                    part: title.clone(),
                    duration_ms,
                });
            }
        }

        let max_page = pages.len().max(1) as i32;
        let default_page = target.page.clamp(1, max_page);

        Ok(BiliVideoInfo {
            bvid,
            aid,
            title,
            artist,
            pic_url,
            duration_ms,
            default_page,
            pages,
        })
    }

    /// Search Bilibili videos via WBI-signed `/x/web-interface/wbi/search/type` with guest buvid + `dm_*` params.
    pub async fn search_videos(
        &self,
        keywords: &str,
        page: i32,
        page_size: i32,
        cookies: Option<&HashMap<String, String>>,
    ) -> Result<Vec<BiliSearchItem>, BiliError> {
        let kw = keywords.trim();
        if kw.is_empty() {
            return Ok(Vec::new());
        }

        let mut base_params = BTreeMap::new();
        base_params.insert("search_type".to_string(), "video".to_string());
        base_params.insert("keyword".to_string(), kw.to_string());
        base_params.insert("page".to_string(), page.max(1).to_string());
        base_params.insert("page_size".to_string(), page_size.clamp(1, 30).to_string());

        let data = self
            .send_wbi_get("/x/web-interface/wbi/search/type", &base_params, cookies, 12)
            .await?;

        if data.get("code").and_then(Value::as_i64) != Some(0) {
            let msg = data
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            return Err(BiliError::Upstream(format!("B站搜索失败: {msg}")));
        }

        let items = data
            .get("data")
            .and_then(|d| d.get("result"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let bvid = item
                            .get("bvid")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?
                            .to_string();
                        let aid = item.get("aid").and_then(Value::as_i64).unwrap_or(0);
                        let raw_title = item
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let title = strip_html_tags_and_entities(raw_title);
                        let artist = item
                            .get("author")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("未知UP主")
                            .to_string();
                        let pic_url = item
                            .get("pic")
                            .and_then(Value::as_str)
                            .map(normalize_bili_pic_url)
                            .unwrap_or_default();
                        let duration_ms = match item.get("duration") {
                            Some(Value::String(s)) => parse_bili_duration_ms(s),
                            Some(Value::Number(n)) => {
                                n.as_i64().unwrap_or(0).max(0).saturating_mul(1000)
                            }
                            _ => 0,
                        };
                        let play = match item.get("play") {
                            Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
                            Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
                            _ => 0,
                        };
                        let description = item
                            .get("description")
                            .and_then(Value::as_str)
                            .map(strip_html_tags_and_entities)
                            .unwrap_or_default();

                        Some(BiliSearchItem {
                            bvid,
                            aid,
                            title,
                            artist,
                            pic_url,
                            duration_ms,
                            play,
                            description,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(items)
    }

    /// SSRF-safe `b23.tv` short URL resolver (strictly validates host is `b23.tv` or `www.b23.tv`).
    /// Preserves `?p=N` from the redirected `Location` header and supports both `BV...` and `av...` targets.
    pub async fn resolve_b23_short_url(&self, short_url: &str) -> Option<BiliTarget> {
        let normalized = if short_url.to_lowercase().starts_with("http://")
            || short_url.to_lowercase().starts_with("https://")
        {
            short_url.to_string()
        } else {
            format!("https://{short_url}")
        };

        let parsed = Url::parse(&normalized).ok()?;
        let host = parsed.host_str()?.to_lowercase();
        if host != "b23.tv" && host != "www.b23.tv" {
            return None;
        }

        let target_url = match self.b23_test_origin.as_deref() {
            Some(origin) => {
                if let Some(q) = parsed.query() {
                    format!("{}{}?{q}", origin.trim_end_matches('/'), parsed.path())
                } else {
                    format!("{}{}", origin.trim_end_matches('/'), parsed.path())
                }
            }
            None => normalized,
        };

        let resp = match self
            .no_redirect_http
            .get(&target_url)
            .header("User-Agent", BILI_MODERN_USER_AGENT)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                warn!("Failed to resolve b23.tv short URL: {e}");
                return None;
            }
        };

        let location = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())?;

        let loc_page = extract_bili_page(location);
        let fallback_page = extract_bili_page(short_url);
        let page = if loc_page > 1 { loc_page } else { fallback_page };

        if let Some(bv) = bvid_regex()
            .captures(location)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
        {
            return Some(BiliTarget {
                bvid: Some(bv),
                aid: None,
                page,
            });
        }

        if let Some(aid) = avid_regex()
            .captures(location)
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<i64>().ok())
        {
            return Some(BiliTarget {
                bvid: None,
                aid: Some(aid),
                page,
            });
        }

        None
    }

    /// Detect whether raw input targets a Bilibili video (`BV...`, `av...`, `bilibili.com`, or `b23.tv`)
    /// and return `(is_bili_intent, Option<BiliTarget>)` preserving `?p=N`.
    pub async fn detect_bili_target(&self, raw_input: Option<&str>) -> (bool, Option<BiliTarget>) {
        let Some(text) = raw_input.map(str::trim).filter(|s| !s.is_empty()) else {
            return (false, None);
        };
        let lower = text.to_lowercase();
        let page = extract_bili_page(text);

        if let Some(caps) = bvid_regex().captures(text) {
            if let Some(m) = caps.get(1) {
                return (
                    true,
                    Some(BiliTarget {
                        bvid: Some(m.as_str().to_string()),
                        aid: None,
                        page,
                    }),
                );
            }
        }

        if let Some(caps) = avid_regex().captures(text) {
            if let Some(aid) = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<i64>().ok())
            {
                return (
                    true,
                    Some(BiliTarget {
                        bvid: None,
                        aid: Some(aid),
                        page,
                    }),
                );
            }
        }

        if let Some(m) = b23_short_url_regex().find(text) {
            let resolved = self.resolve_b23_short_url(m.as_str()).await.map(|mut t| {
                if t.page <= 1 && page > 1 {
                    t.page = page;
                }
                t
            });
            return (true, resolved);
        }

        if lower.contains("bilibili.com") || lower.contains("b23.tv") || lower.starts_with("bv") {
            return (true, None);
        }

        (false, None)
    }

    /// Detect whether raw input is a Bilibili video intent and return `(is_bili_intent, Option<bvid>)`.
    pub async fn detect_bvid(&self, raw_input: Option<&str>) -> (bool, Option<String>) {
        let (is_bili, target) = self.detect_bili_target(raw_input).await;
        (is_bili, target.and_then(|t| t.bvid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_select_optimal_durl_rewrites_overseas_mirror_and_prefers_direct_backup() {
        let ov_only = json!({
            "url": "https://upos-sz-mirrorcosov.bilivideo.com/upgcxcode/51/21/25757352151/25757352151_qe1-1-192.mp4?e=abc&os=cosovbv",
            "backup_url": [
                "https://upos-hz-mirrorakam.akamaized.net/upgcxcode/51/21/25757352151/25757352151_qe1-1-192.mp4?e=abc"
            ]
        });
        let got = select_optimal_durl_stream_url(&ov_only).unwrap();
        assert!(
            got.starts_with("https://upos-sz-mirrorali.bilivideo.com/upgcxcode/51/21/25757352151/"),
            "got: {got}"
        );

        let with_direct_backup = json!({
            "url": "https://xy123x45x67x89xy.mcdn.bilivideo.cn/upgcxcode/1/2/3.mp4?e=abc",
            "backup_url": [
                "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/1/2/3.mp4?e=abc"
            ]
        });
        let got2 = select_optimal_durl_stream_url(&with_direct_backup).unwrap();
        assert_eq!(
            got2,
            "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/1/2/3.mp4?e=abc"
        );

        let mock_local = json!({
            "url": "http://127.0.0.1:9999/mock/video.mp4"
        });
        assert_eq!(
            select_optimal_durl_stream_url(&mock_local).unwrap(),
            "http://127.0.0.1:9999/mock/video.mp4"
        );
    }
}
