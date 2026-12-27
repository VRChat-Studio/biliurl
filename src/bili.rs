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

const WBI_CACHE_TTL_SECS: f64 = 3600.0;

pub fn bvid_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(BV[0-9A-Za-z]{10})\b").unwrap())
}

pub fn b23_short_url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:https?://)?(?:www\.)?b23\.tv/[0-9A-Za-z]+").unwrap())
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
        }
    }

    fn default_headers(cookies: Option<&HashMap<String, String>>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "User-Agent",
            HeaderValue::from_static(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            ),
        );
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

    pub fn get_mixin_key(orig: &str) -> String {
        let chars: Vec<char> = orig.chars().collect();
        MIXIN_KEY_ENC_TAB
            .iter()
            .filter_map(|&idx| chars.get(idx))
            .take(32)
            .collect()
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
        let query = serializer.finish();

        let mut hasher = Md5::new();
        hasher.update(format!("{query}{mixin_key}").as_bytes());
        let w_rid = hex::encode(hasher.finalize());
        filtered.insert("w_rid".to_string(), w_rid);
        filtered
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
        let url = format!("{}/x/player/pagelist", self.api_base_url);
        let resp = self
            .http
            .get(&url)
            .query(&[("bvid", bvid)])
            .headers(Self::default_headers(cookies))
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

    pub async fn get_video_stream(
        &self,
        bvid: &str,
        cid: &str,
        qn: i32,
        cookies: Option<&HashMap<String, String>>,
    ) -> Result<Value, BiliError> {
        let mut base_params = BTreeMap::new();
        base_params.insert("bvid".to_string(), bvid.to_string());
        base_params.insert("cid".to_string(), cid.to_string());
        base_params.insert("qn".to_string(), qn.to_string());
        base_params.insert("fnval".to_string(), "1".to_string());
        base_params.insert("fnver".to_string(), "0".to_string());
        base_params.insert("fourk".to_string(), "1".to_string());
        base_params.insert("platform".to_string(), "html5".to_string());
        base_params.insert("high_quality".to_string(), "1".to_string());
        base_params.insert("from_client".to_string(), "BROWSER".to_string());

        let req_params = match self.get_wbi_keys(cookies).await {
            Some((img_k, sub_k)) => Self::enc_wbi(&base_params, &img_k, &sub_k),
            None => base_params,
        };

        let url = format!("{}/x/player/wbi/playurl", self.api_base_url);
        let resp = self
            .http
            .get(&url)
            .query(&req_params)
            .headers(Self::default_headers(cookies))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| BiliError::Upstream(e.to_string()))?;
        let data: Value = resp
            .json()
            .await
            .map_err(|e| BiliError::Upstream(e.to_string()))?;

        if data.get("code").and_then(Value::as_i64) != Some(0) {
            let msg = data
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            return Err(BiliError::InvalidFormat(format!("获取视频流失败: {msg}")));
        }

        let video_data = data.get("data").cloned().unwrap_or(Value::Null);
        let mut result = json!({
            "quality": video_data.get("quality").and_then(Value::as_i64).unwrap_or(qn as i64),
            "format": video_data.get("format").and_then(Value::as_str).unwrap_or("mp4"),
            "timelength": video_data.get("timelength").and_then(Value::as_i64).unwrap_or(0),
            "accept_quality": video_data.get("accept_quality").cloned().unwrap_or_else(|| json!([])),
            "accept_description": video_data.get("accept_description").cloned().unwrap_or_else(|| json!([])),
        });

        if let Some(durl_first) = video_data
            .get("durl")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        {
            if let Some(u) = durl_first.get("url").and_then(Value::as_str) {
                result["url"] = json!(u);
                result["backup_urls"] = durl_first
                    .get("backup_url")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                return Ok(result);
            }
        }

        if let Some(dash) = video_data.get("dash") {
            result["dash"] = dash.clone();
            return Ok(result);
        }

        Err(BiliError::InvalidFormat("响应中没有视频流信息".to_string()))
    }

    pub async fn get_play_url(
        &self,
        bvid: &str,
        qn: i32,
        cookies: Option<&HashMap<String, String>>,
    ) -> Result<String, BiliError> {
        let cid = self.get_cid(bvid, cookies).await?;
        let stream_data = self.get_video_stream(bvid, &cid, qn, cookies).await?;
        if let Some(url) = stream_data.get("url").and_then(Value::as_str) {
            return Ok(url.to_string());
        }
        Err(BiliError::InvalidFormat(
            "只支持返回MP4格式的直接播放URL，当前视频返回了DASH格式".to_string(),
        ))
    }

    /// SSRF-safe b23.tv short URL resolver (strictly validates host is `b23.tv` or `www.b23.tv`).
    pub async fn resolve_b23_short_url(&self, short_url: &str) -> Option<String> {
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
            Some(origin) => format!(
                "{}{}",
                origin.trim_end_matches('/'),
                parsed.path()
            ),
            None => normalized,
        };

        let resp = match self
            .no_redirect_http
            .get(&target_url)
            .header("User-Agent", "Mozilla/5.0")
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
        bvid_regex()
            .captures(location)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
    }

    /// Detect whether raw input is a Bilibili video intent and return `(is_bili_intent, Option<bvid>)`.
    pub async fn detect_bvid(&self, raw_input: Option<&str>) -> (bool, Option<String>) {
        let Some(text) = raw_input.map(str::trim).filter(|s| !s.is_empty()) else {
            return (false, None);
        };
        let lower = text.to_lowercase();

        if let Some(caps) = bvid_regex().captures(text) {
            if let Some(m) = caps.get(1) {
                return (true, Some(m.as_str().to_string()));
            }
        }

        if let Some(m) = b23_short_url_regex().find(text) {
            let resolved = self.resolve_b23_short_url(m.as_str()).await;
            return (true, resolved);
        }

        if lower.contains("bilibili.com") || lower.contains("b23.tv") || lower.starts_with("bv") {
            return (true, None);
        }

        (false, None)
    }
}
