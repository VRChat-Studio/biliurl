use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use regex::Regex;
use reqwest::{Client, RequestBuilder};
use serde_json::{json, Value};
use tracing::{info, warn};
use url::Url;

use crate::config::{
    is_valid_audio_level, DEFAULT_KUGOU_SEARCH_URL, DEFAULT_KUWO_SEARCH_URL, DEFAULT_NCM_REAL_IP,
};
use crate::db::{DatabaseManager, DEFAULT_SONG_INFO_TTL};

const ARTIST_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_ARTIST_ID_CACHE: usize = 256;
const MAX_ARTIST_SONGS_CACHE: usize = 32;
const MAX_ARTIST_ALBUMS_CACHE: usize = 64;
const MAX_ALBUM_SONGS_CACHE: usize = 128;
const ARTIST_CATALOG_PAGE_LIMIT: i64 = 100;
const ARTIST_CATALOG_MAX_SONGS: i64 = 600;

struct SimpleTtlCache<K, V> {
    inner: Mutex<SimpleTtlCacheInner<K, V>>,
    max_entries: usize,
    ttl: Duration,
}

struct SimpleTtlCacheInner<K, V> {
    entries: HashMap<K, (V, Instant, u64)>,
    seq: u64,
}

impl<K: Eq + Hash + Clone, V: Clone> SimpleTtlCache<K, V> {
    fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(SimpleTtlCacheInner {
                entries: HashMap::new(),
                seq: 0,
            }),
            max_entries: max_entries.max(1),
            ttl,
        }
    }

    fn get(&self, key: &K) -> Option<V> {
        let now = Instant::now();
        let mut guard = self.inner.lock().expect("ttl cache lock poisoned");
        let expired = guard
            .entries
            .get(key)
            .is_some_and(|(_, ts, _)| now.duration_since(*ts) > self.ttl);
        if expired {
            guard.entries.remove(key);
            return None;
        }
        guard.seq = guard.seq.wrapping_add(1);
        let seq = guard.seq;
        let entry = guard.entries.get_mut(key)?;
        entry.2 = seq;
        Some(entry.0.clone())
    }

    fn set(&self, key: K, val: V) {
        let now = Instant::now();
        let mut guard = self.inner.lock().expect("ttl cache lock poisoned");
        guard
            .entries
            .retain(|_, (_, ts, _)| now.duration_since(*ts) <= self.ttl);
        if !guard.entries.contains_key(&key) && guard.entries.len() >= self.max_entries {
            if let Some(victim) = guard
                .entries
                .iter()
                .min_by_key(|(_, (_, _, seq))| *seq)
                .map(|(k, _)| k.clone())
            {
                guard.entries.remove(&victim);
            }
        }
        guard.seq = guard.seq.wrapping_add(1);
        let seq = guard.seq;
        guard.entries.insert(key, (val, now, seq));
    }
}

#[derive(Debug, Clone)]
struct ExternalTrackHint {
    title: String,
    artist: String,
    album: String,
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

pub fn ensure_os_pc(cookie: &str) -> String {
    if cookie.to_lowercase().contains("os=pc") {
        cookie.to_string()
    } else {
        format!("{cookie}; os=pc")
    }
}

/// Extract numeric song ID from raw ID or NetEase Music URL.
pub fn extract_song_id_from_url(url_or_id: &str) -> String {
    let raw = url_or_id.trim();
    if raw.is_empty() {
        return String::new();
    }
    if raw.chars().all(|c| c.is_ascii_digit()) {
        return raw.to_string();
    }

    static RE_QUERY_ID: OnceLock<Regex> = OnceLock::new();
    static RE_PATH_ID: OnceLock<Regex> = OnceLock::new();
    let re_q = RE_QUERY_ID.get_or_init(|| Regex::new(r"[?&]id=(\d+)").unwrap());
    let re_p = RE_PATH_ID.get_or_init(|| Regex::new(r"/song/(\d+)").unwrap());

    if let Some(caps) = re_q.captures(raw) {
        if let Some(m) = caps.get(1) {
            return m.as_str().to_string();
        }
    }
    if let Some(caps) = re_p.captures(raw) {
        if let Some(m) = caps.get(1) {
            return m.as_str().to_string();
        }
    }

    if raw.contains("://") || raw.starts_with("music.163.com") {
        let normalized = if raw.starts_with("http") {
            raw.to_string()
        } else {
            format!("https://{raw}")
        }
        .replace("/#/", "/");

        if let Ok(parsed) = Url::parse(&normalized) {
            for (k, v) in parsed.query_pairs() {
                if k == "id" && !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) {
                    return v.into_owned();
                }
            }
        }
    }

    raw.to_string()
}

/// Thread-safe persistent NCM cookie store (`cookie.json` and `cookie-guest.json`).
pub struct CookieStore {
    cookie_file: PathBuf,
    guest_cookie_file: PathBuf,
    cached_cookie: RwLock<Option<String>>,
}

impl CookieStore {
    pub fn new(cookie_file: PathBuf, guest_cookie_file: PathBuf) -> Self {
        Self {
            cookie_file,
            guest_cookie_file,
            cached_cookie: RwLock::new(None),
        }
    }

    pub fn cookie_file(&self) -> &Path {
        &self.cookie_file
    }

    pub fn save_cookie(&self, cookie: &str) -> std::io::Result<()> {
        let mut guard = self.cached_cookie.write().expect("cookie lock poisoned");
        if let Some(parent) = self.cookie_file.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string(&json!({ "cookie": cookie }))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        fs::write(&self.cookie_file, body)?;
        *guard = Some(cookie.to_string());
        info!("Saved NCM cookie to {:?}", self.cookie_file);
        Ok(())
    }

    pub fn load_cookie(&self, use_cache: bool) -> Option<String> {
        if use_cache {
            let guard = self.cached_cookie.read().expect("cookie lock poisoned");
            if let Some(c) = guard.as_ref() {
                return Some(c.clone());
            }
        }

        let mut guard = self.cached_cookie.write().expect("cookie lock poisoned");
        if use_cache {
            if let Some(c) = guard.as_ref() {
                return Some(c.clone());
            }
        }

        if !self.cookie_file.exists() {
            *guard = None;
            return None;
        }

        match fs::read_to_string(&self.cookie_file)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("cookie").and_then(Value::as_str).map(str::to_string))
        {
            Some(c) => {
                *guard = Some(c.clone());
                Some(c)
            }
            None => {
                *guard = None;
                None
            }
        }
    }

    pub fn clear_cookie(&self) {
        let mut guard = self.cached_cookie.write().expect("cookie lock poisoned");
        *guard = None;
        if self.cookie_file.exists() {
            let _ = fs::remove_file(&self.cookie_file);
            info!("Removed NCM cookie file {:?}", self.cookie_file);
        }
    }

    pub fn refresh_cache(&self) -> Option<String> {
        self.load_cookie(false)
    }

    pub fn save_guest_cookie(&self, cookie: &str) -> std::io::Result<()> {
        if let Some(parent) = self.guest_cookie_file.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string(&json!({ "cookie": cookie }))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        fs::write(&self.guest_cookie_file, body)
    }

    pub fn load_guest_cookie(&self) -> Option<String> {
        fs::read_to_string(&self.guest_cookie_file)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("cookie").and_then(Value::as_str).map(str::to_string))
    }
}

pub struct NcmClient {
    http: Client,
    api_base_url: String,
    real_ip: Option<String>,
    kugou_search_url: String,
    kuwo_search_url: String,
    artist_id_cache: SimpleTtlCache<String, Option<(i64, String)>>,
    artist_songs_cache: SimpleTtlCache<i64, Vec<Value>>,
    artist_albums_cache: SimpleTtlCache<i64, Vec<(i64, String)>>,
    album_songs_cache: SimpleTtlCache<i64, Vec<Value>>,
}

impl NcmClient {
    pub fn new(http: Client, api_base_url: String) -> Self {
        Self::with_options(
            http,
            api_base_url,
            Some(DEFAULT_NCM_REAL_IP.to_string()),
            DEFAULT_KUGOU_SEARCH_URL.to_string(),
            DEFAULT_KUWO_SEARCH_URL.to_string(),
        )
    }

    pub fn with_options(
        http: Client,
        api_base_url: String,
        real_ip: Option<String>,
        kugou_search_url: String,
        kuwo_search_url: String,
    ) -> Self {
        let normalized = if api_base_url.ends_with('/') {
            api_base_url
        } else {
            format!("{api_base_url}/")
        };
        let cleaned_ip = real_ip
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            http,
            api_base_url: normalized,
            real_ip: cleaned_ip,
            kugou_search_url: kugou_search_url.trim().to_string(),
            kuwo_search_url: kuwo_search_url.trim().to_string(),
            artist_id_cache: SimpleTtlCache::new(MAX_ARTIST_ID_CACHE, ARTIST_CACHE_TTL),
            artist_songs_cache: SimpleTtlCache::new(MAX_ARTIST_SONGS_CACHE, ARTIST_CACHE_TTL),
            artist_albums_cache: SimpleTtlCache::new(MAX_ARTIST_ALBUMS_CACHE, ARTIST_CACHE_TTL),
            album_songs_cache: SimpleTtlCache::new(MAX_ALBUM_SONGS_CACHE, ARTIST_CACHE_TTL),
        }
    }

    pub fn api_base_url(&self) -> &str {
        &self.api_base_url
    }

    pub fn real_ip(&self) -> Option<&str> {
        self.real_ip.as_deref()
    }

    fn with_real_ip(&self, req: RequestBuilder) -> RequestBuilder {
        if let Some(ip) = self.real_ip.as_deref() {
            req.query(&[("realIP", ip)])
        } else {
            req
        }
    }

    /// Return NetEase song status code (`privilege.st` preferred, fallback `st`, default 0).
    /// Negative values (e.g. `-200` no copyright, `-100` region blocked, `-1` unavailable) indicate grey tracks.
    pub fn song_status_code(song: &Value) -> i64 {
        song.get("privilege")
            .and_then(|p| p.get("st"))
            .and_then(Value::as_i64)
            .or_else(|| song.get("st").and_then(Value::as_i64))
            .unwrap_or(0)
    }

    /// Determine whether a song is copyright-grey / requires unblock.
    pub fn is_grey_song(song: &Value) -> bool {
        if Self::song_status_code(song) < 0 {
            return true;
        }
        song.get("noCopyrightRcmd").is_some_and(|v| !v.is_null())
    }

    pub async fn check_api_connection(&self) -> bool {
        match self
            .http
            .get(&self.api_base_url)
            .timeout(Duration::from_secs(5))
            .send()
            .await
        {
            Ok(resp) => {
                info!(
                    "NCM API service reachable at {} (status {})",
                    self.api_base_url,
                    resp.status()
                );
                true
            }
            Err(e) => {
                warn!("Cannot connect to NCM API at {}: {}", self.api_base_url, e);
                false
            }
        }
    }

    pub async fn init_session(&self, cookies: &CookieStore) -> Option<String> {
        let existing = cookies.load_cookie(true);
        if let Some(ref cookie) = existing {
            match self.check_user_account(cookie).await {
                Ok(account_data) => {
                    let code = account_data.get("code").and_then(Value::as_i64);
                    let has_account = account_data
                        .get("account")
                        .is_some_and(|a| a.is_object() && !a.as_object().unwrap().is_empty());
                    if code == Some(200) && has_account {
                        let nickname = account_data
                            .get("profile")
                            .and_then(|p| p.get("nickname"))
                            .and_then(Value::as_str)
                            .unwrap_or("未知");
                        let uid = account_data
                            .get("account")
                            .and_then(|a| a.get("id"))
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "未知".to_string());
                        info!("Current NCM identity: {nickname} (UID: {uid})");
                        return Some(cookie.clone());
                    }
                    warn!(
                        "Existing NCM cookie is expired or has no active account (code={code:?}); attempting guest login"
                    );
                }
                Err(e) => {
                    // Never overwrite a saved VIP cookie.json on transient startup/network errors!
                    warn!("NCM account verification failed transiently ({e}); preserving existing cookie");
                    return Some(cookie.clone());
                }
            }
        }

        match self.guest_login(cookies).await {
            Ok(guest_cookie) => {
                let _ = cookies.save_cookie(&guest_cookie);
                info!("Logged in as NCM guest");
                Some(guest_cookie)
            }
            Err(e) => {
                warn!("Guest login failed: {e}");
                existing
            }
        }
    }

    pub async fn guest_login(&self, cookies: &CookieStore) -> Result<String, String> {
        let url = format!("{}register/anonimous", self.api_base_url);
        let resp = self
            .with_real_ip(self.http.get(&url))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("Network error: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("API returned HTTP {}", resp.status()));
        }

        let data: Value = resp
            .json()
            .await
            .map_err(|e| format!("Invalid JSON response: {e}"))?;

        if data.get("code").and_then(Value::as_i64) == Some(400) {
            if let Some(existing) = cookies.load_guest_cookie() {
                return Ok(existing);
            }
            let msg = data
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("无");
            return Err(format!("Guest login failed (code 400): {msg}"));
        }

        if let Some(cookie) = data.get("cookie").and_then(Value::as_str) {
            let _ = cookies.save_guest_cookie(cookie);
            return Ok(cookie.to_string());
        }

        Err("Guest login response missing cookie field".to_string())
    }

    pub async fn get_qr_key(&self) -> Result<String, String> {
        let url = format!("{}login/qr/key", self.api_base_url);
        let ts = now_millis().to_string();
        let resp = self
            .with_real_ip(self.http.get(&url).query(&[("random", ts.as_str())]))
            .header("Cache-Control", "no-cache, no-store")
            .header("Pragma", "no-cache")
            .header("User-Agent", format!("Mozilla/5.0 NetEase-MusicBox/{ts}"))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let data: Value = resp.json().await.map_err(|e| e.to_string())?;
        data.get("data")
            .and_then(|d| d.get("unikey"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "Missing unikey in response".to_string())
    }

    pub async fn get_qr_code(&self, key: &str) -> Result<String, String> {
        let url = format!("{}login/qr/create", self.api_base_url);
        let resp = self
            .with_real_ip(
                self.http
                    .get(&url)
                    .query(&[("key", key), ("qrimg", "true")]),
            )
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let data: Value = resp.json().await.map_err(|e| e.to_string())?;
        data.get("data")
            .and_then(|d| d.get("qrimg"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "Missing qrimg in response".to_string())
    }

    pub async fn check_qr_status(&self, key: &str) -> Value {
        let url = format!("{}login/qr/check", self.api_base_url);
        let ts = now_millis().to_string();
        match self
            .with_real_ip(
                self.http
                    .get(&url)
                    .query(&[("key", key), ("timestamp", ts.as_str())]),
            )
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(resp) => resp
                .json::<Value>()
                .await
                .unwrap_or_else(|e| json!({"code": -1, "message": e.to_string()})),
            Err(e) => json!({"code": -1, "message": e.to_string()}),
        }
    }

    pub async fn logout(&self, cookies: &CookieStore) -> Value {
        let url = format!("{}logout", self.api_base_url);
        let result = match self
            .with_real_ip(self.http.get(&url))
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(resp) => resp.json::<Value>().await.unwrap_or_else(|e| {
                json!({"code": 200, "message": format!("本地 Cookie 已清除（上游响应异常: {e}）")})
            }),
            Err(e) => {
                json!({"code": 200, "message": format!("本地 Cookie 已清除（上游响应异常: {e}）")})
            }
        };
        // Always clear local cookie & memory cache (matching Python finally block)
        cookies.clear_cookie();
        result
    }

    pub async fn send_sms(&self, phone: &str) -> Value {
        let url = format!("{}captcha/sent", self.api_base_url);
        match self
            .with_real_ip(self.http.get(&url).query(&[("phone", phone)]))
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(resp) => resp
                .json::<Value>()
                .await
                .unwrap_or_else(|e| json!({"code": -1, "message": e.to_string()})),
            Err(e) => json!({"code": -1, "message": e.to_string()}),
        }
    }

    pub async fn verify_sms(&self, phone: &str, captcha: &str) -> Value {
        let verify_url = format!("{}captcha/verify", self.api_base_url);
        let verify_resp = match self
            .with_real_ip(
                self.http
                    .get(&verify_url)
                    .query(&[("phone", phone), ("captcha", captcha)]),
            )
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => return json!({"code": -1, "message": e.to_string()}),
        };

        let verify_data = verify_resp
            .json::<Value>()
            .await
            .unwrap_or_else(|_| json!({"code": -1}));
        if verify_data.get("code").and_then(Value::as_i64) != Some(200) {
            let code = verify_data
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            return json!({"code": code, "message": "验证码错误或登录失败"});
        }

        let login_url = format!("{}login/cellphone", self.api_base_url);
        match self
            .with_real_ip(
                self.http
                    .post(&login_url)
                    .form(&[("phone", phone), ("captcha", captcha)]),
            )
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) => r
                .json::<Value>()
                .await
                .unwrap_or_else(|e| json!({"code": -1, "message": e.to_string()})),
            Err(e) => json!({"code": -1, "message": e.to_string()}),
        }
    }

    pub async fn phone_password_login(&self, phone: &str, password: &str) -> Value {
        let url = format!("{}login/cellphone", self.api_base_url);
        match self
            .with_real_ip(
                self.http
                    .post(&url)
                    .form(&[("phone", phone), ("password", password)]),
            )
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) => r
                .json::<Value>()
                .await
                .unwrap_or_else(|e| json!({"code": -1, "message": e.to_string()})),
            Err(e) => json!({"code": -1, "message": e.to_string()}),
        }
    }

    pub async fn check_user_account(&self, cookie: &str) -> Result<Value, String> {
        if cookie.is_empty() {
            return Err("empty cookie".to_string());
        }
        let url = format!("{}user/account", self.api_base_url);
        let ts = now_millis().to_string();
        let c_str = ensure_os_pc(cookie);
        let resp = self
            .with_real_ip(
                self.http
                    .post(&url)
                    .query(&[("timestamp", ts.as_str())])
                    .form(&[("cookie", c_str.as_str())]),
            )
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("request error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.json::<Value>()
            .await
            .map_err(|e| format!("json error: {e}"))
    }

    pub async fn get_user_account(&self, cookie: &str) -> Option<Value> {
        let data = self.check_user_account(cookie).await.ok()?;
        let has_account = data
            .get("account")
            .is_some_and(|a| a.is_object() && !a.as_object().unwrap().is_empty());
        if data.get("code").and_then(Value::as_i64) == Some(200) && has_account {
            Some(data)
        } else {
            None
        }
    }

    fn sanitize_audio_url(raw: &str) -> Option<String> {
        let cleaned = raw.trim().replace("&amp;", "&");
        if cleaned.is_empty() || cleaned.contains("1325645003.mp3") {
            None
        } else {
            Some(cleaned)
        }
    }

    /// Detect NetEase VIP/paid-album 30s/36s/45s free-trial clips via `freeTrialInfo`,
    /// `/jd-musicrep-ts/` trial CDN path, `freeTrialPrivilege.cannotListenReason`, or unpaid
    /// paid-album short-duration previews without falsely flagging legitimate short VIP songs.
    fn is_free_trial(song_info: &Value, raw_url: Option<&str>) -> bool {
        match song_info.get("freeTrialInfo") {
            Some(Value::Object(map)) if !map.is_empty() => return true,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("null") {
                    return true;
                }
            }
            _ => {}
        }

        if let Some(u) = raw_url {
            if u.contains("/jd-musicrep-ts/") {
                return true;
            }
        }

        let fee = song_info.get("fee").and_then(Value::as_i64).unwrap_or(0);
        let payed = song_info.get("payed").and_then(Value::as_i64).unwrap_or(0);
        let duration_ms = song_info.get("time").and_then(Value::as_i64).unwrap_or(0);

        if payed == 0
            && song_info
                .get("freeTrialPrivilege")
                .and_then(|p| p.get("cannotListenReason"))
                .and_then(Value::as_i64)
                .is_some_and(|reason| reason != 0)
        {
            return true;
        }

        // Paid digital album preview (fee == 4, unpaid, <= 45s)
        if fee == 4 && payed == 0 && duration_ms > 0 && duration_ms <= 45_000 {
            return true;
        }

        false
    }

    async fn fetch_song_url_v1(
        &self,
        song_id: i64,
        level: &str,
        unblock: bool,
        cookie: Option<&str>,
    ) -> Result<Value, String> {
        let mut form: Vec<(String, String)> = vec![
            ("id".to_string(), song_id.to_string()),
            ("level".to_string(), level.to_string()),
            (
                "unblock".to_string(),
                if unblock { "true" } else { "false" }.to_string(),
            ),
        ];
        if let Some(c) = cookie.filter(|s| !s.is_empty()) {
            form.push(("cookie".to_string(), ensure_os_pc(c)));
        }

        let ts = now_millis().to_string();
        let url = format!("{}song/url/v1", self.api_base_url);
        let resp = self
            .with_real_ip(
                self.http
                    .post(&url)
                    .query(&[("timestamp", ts.as_str())])
                    .form(&form),
            )
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        resp.json::<Value>().await.map_err(|e| e.to_string())
    }

    async fn try_grey_song_api(&self, song_id: i64) -> Option<(String, String)> {
        let ts = now_millis().to_string();
        let url = format!("{}song/url/match", self.api_base_url);
        let resp = self
            .with_real_ip(
                self.http
                    .get(&url)
                    .query(&[("id", song_id.to_string()), ("timestamp", ts)]),
            )
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .ok()?;
        let data: Value = resp.json().await.ok()?;
        if data.get("code").and_then(Value::as_i64) != Some(200) {
            return None;
        }
        match data.get("data") {
            Some(Value::String(s)) => {
                let cleaned = Self::sanitize_audio_url(s)?;
                if cleaned.contains("/jd-musicrep-ts/") {
                    return None;
                }
                Some((cleaned, "grey_unlocked".to_string()))
            }
            Some(Value::Object(map)) => {
                let u = map.get("url").and_then(Value::as_str)?;
                let cleaned = Self::sanitize_audio_url(u)?;
                if cleaned.contains("/jd-musicrep-ts/") {
                    return None;
                }
                let lvl = map
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("grey_unlocked");
                Some((cleaned, lvl.to_string()))
            }
            _ => None,
        }
    }

    fn json_id_matches(val: Option<&Value>, expected: i64) -> bool {
        match val {
            Some(Value::Number(n)) => n.as_i64() == Some(expected),
            Some(Value::String(s)) => s.trim().parse::<i64>().ok() == Some(expected),
            _ => false,
        }
    }

    /// Fetch download URL with dirty-read ID check, VIP 30s/36s trial detection, grey placeholder detection,
    /// `song/url/v1?unblock=true` retry, and `song/url/match` fallback.
    pub async fn get_download_url(
        &self,
        song_id: i64,
        level: &str,
        unblock: bool,
        cookie: Option<String>,
    ) -> Value {
        if !is_valid_audio_level(level) {
            return json!({"success": false, "error": format!("无效的音质等级: {level}")});
        }

        let mut data = match self
            .fetch_song_url_v1(song_id, level, unblock, cookie.as_deref())
            .await
        {
            Ok(d) => d,
            Err(e) => return json!({"success": false, "error": e}),
        };

        let mut download_url: Option<String> = None;
        let mut fallback_trial_url: Option<String> = None;
        let mut fallback_trial_info: Option<Value> = None;
        let mut song_info = Value::Object(serde_json::Map::new());

        if let Some(first) = data
            .get("data")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .cloned()
        {
            song_info = first.clone();
            let raw_url = first
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if !Self::json_id_matches(first.get("id"), song_id) {
                warn!("Dirty-read ID mismatch: requested {song_id}, got {:?}", first.get("id"));
                download_url = None;
            } else if let Some(u) = raw_url {
                if u.contains("1325645003.mp3") {
                    warn!("Detected grey placeholder URL (1325645003.mp3) for song {song_id}");
                    download_url = None;
                } else if Self::is_free_trial(&first, Some(u)) {
                    warn!("Detected VIP free-trial URL for song {song_id}; triggering unblock");
                    fallback_trial_url = Self::sanitize_audio_url(u);
                    fallback_trial_info = Some(first.clone());
                    download_url = None;
                } else {
                    download_url = Self::sanitize_audio_url(u);
                }
            }
        }

        if download_url.is_none() && (!unblock || cookie.is_some()) {
            if let Ok(rd) = self.fetch_song_url_v1(song_id, level, true, None).await {
                data = rd;
                if let Some(first_retry) = data
                    .get("data")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .cloned()
                {
                    song_info = first_retry.clone();
                    let retry_url = first_retry
                        .get("url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if Self::json_id_matches(first_retry.get("id"), song_id)
                        && !Self::is_free_trial(&first_retry, retry_url)
                    {
                        download_url = retry_url.and_then(Self::sanitize_audio_url);
                    }
                }
            }
        }

        if let Some(url) = download_url {
            let lvl = song_info
                .get("level")
                .and_then(Value::as_str)
                .unwrap_or("未知");
            return json!({
                "success": true,
                "level": lvl,
                "url": url,
                "raw": song_info,
            });
        }

        if let Some((grey_url, grey_level)) = self.try_grey_song_api(song_id).await {
            return json!({
                "success": true,
                "level": grey_level,
                "url": grey_url,
                "raw": {"source": "grey_api"},
                "is_grey_unlocked": true,
            });
        }

        if let Some(trial_url) = fallback_trial_url {
            warn!("All unblock sources failed for VIP song {song_id}; falling back to trial preview");
            let info = fallback_trial_info.unwrap_or(song_info);
            let lvl = info
                .get("level")
                .and_then(Value::as_str)
                .unwrap_or("standard");
            return json!({
                "success": true,
                "level": lvl,
                "url": trial_url,
                "raw": info,
                "is_trial": true,
            });
        }

        json!({
            "success": false,
            "data": data,
            "error": "获取失败或ID不匹配",
        })
    }

    async fn search_cloudsearch_raw(
        &self,
        keywords: &str,
        limit: i64,
        offset: i64,
        search_type: i64,
    ) -> Value {
        let url = format!("{}cloudsearch", self.api_base_url);
        let ts = now_millis().to_string();
        match self
            .with_real_ip(self.http.get(&url).query(&[
                ("keywords", keywords.to_string()),
                ("limit", limit.to_string()),
                ("offset", offset.to_string()),
                ("type", search_type.to_string()),
                ("timestamp", ts),
            ]))
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(resp) => resp
                .json::<Value>()
                .await
                .unwrap_or_else(|e| json!({"code": 500, "message": e.to_string()})),
            Err(e) => json!({"code": 500, "message": e.to_string()}),
        }
    }

    async fn search_artists_raw(
        &self,
        keywords: &str,
        limit: i64,
    ) -> Vec<(i64, String, Vec<String>, i64)> {
        let data = self.search_cloudsearch_raw(keywords, limit, 0, 100).await;
        if data.get("code").and_then(Value::as_i64) != Some(200) {
            return Vec::new();
        }
        data.get("result")
            .and_then(|r| r.get("artists"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        let id = a.get("id").and_then(Value::as_i64)?;
                        let name = a.get("name").and_then(Value::as_str)?.trim().to_string();
                        if name.is_empty() {
                            return None;
                        }
                        let aliases = a
                            .get("alias")
                            .and_then(Value::as_array)
                            .map(|al| {
                                al.iter()
                                    .filter_map(Value::as_str)
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect()
                            })
                            .unwrap_or_default();
                        let music_size = a.get("musicSize").and_then(Value::as_i64).unwrap_or(0);
                        Some((id, name, aliases, music_size))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn resolve_artist_by_name(&self, artist_name: &str) -> Option<(i64, String)> {
        let norm_target = normalize_match_text(artist_name);
        if norm_target.is_empty() {
            return None;
        }
        if let Some(cached) = self.artist_id_cache.get(&norm_target) {
            return cached;
        }

        let artists = self.search_artists_raw(artist_name, 5).await;
        let trimmed_target = artist_name.trim().to_lowercase();
        let matched = artists
            .iter()
            .find(|(_, name, aliases, _)| {
                name.trim().to_lowercase() == trimmed_target
                    || aliases
                        .iter()
                        .any(|al| al.trim().to_lowercase() == trimmed_target)
            })
            .or_else(|| {
                artists.iter().find(|(_, name, aliases, _)| {
                    normalize_match_text(name) == norm_target
                        || aliases
                            .iter()
                            .any(|al| normalize_match_text(al) == norm_target)
                })
            })
            .or_else(|| {
                artists.iter().find(|(_, name, aliases, _)| {
                    let nn = normalize_match_text(name);
                    (!nn.is_empty() && (nn.contains(&norm_target) || norm_target.contains(&nn)))
                        || aliases.iter().any(|al| {
                            let na = normalize_match_text(al);
                            !na.is_empty()
                                && (na.contains(&norm_target) || norm_target.contains(&na))
                        })
                })
            })
            .map(|(id, name, _, _)| (*id, name.clone()));

        self.artist_id_cache.set(norm_target, matched.clone());
        matched
    }

    async fn fetch_artist_albums(&self, artist_id: i64) -> Vec<(i64, String)> {
        if let Some(cached) = self.artist_albums_cache.get(&artist_id) {
            return cached;
        }
        let url = format!("{}artist/album", self.api_base_url);
        let ts = now_millis().to_string();
        let albums = match self
            .with_real_ip(self.http.get(&url).query(&[
                ("id", artist_id.to_string()),
                ("limit", "100".to_string()),
                ("timestamp", ts),
            ]))
            .timeout(Duration::from_secs(6))
            .send()
            .await
        {
            Ok(resp) => match resp.json::<Value>().await {
                Ok(data) if data.get("code").and_then(Value::as_i64) == Some(200) => data
                    .get("hotAlbums")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|a| {
                                let id = a.get("id").and_then(Value::as_i64)?;
                                let name = a.get("name").and_then(Value::as_str)?.trim().to_string();
                                Some((id, name))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                _ => Vec::new(),
            },
            Err(_) => Vec::new(),
        };
        if !albums.is_empty() {
            self.artist_albums_cache.set(artist_id, albums.clone());
        }
        albums
    }

    async fn fetch_album_songs(&self, album_id: i64) -> Vec<Value> {
        if let Some(cached) = self.album_songs_cache.get(&album_id) {
            return cached;
        }
        let url = format!("{}album", self.api_base_url);
        let ts = now_millis().to_string();
        let songs = match self
            .with_real_ip(
                self.http
                    .get(&url)
                    .query(&[("id", album_id.to_string()), ("timestamp", ts)]),
            )
            .timeout(Duration::from_secs(6))
            .send()
            .await
        {
            Ok(resp) => match resp.json::<Value>().await {
                Ok(data) if data.get("code").and_then(Value::as_i64) == Some(200) => data
                    .get("songs")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                _ => Vec::new(),
            },
            Err(_) => Vec::new(),
        };
        if !songs.is_empty() {
            self.album_songs_cache.set(album_id, songs.clone());
        }
        songs
    }

    async fn fetch_artist_songs_page(&self, artist_id: i64, offset: i64) -> Option<(Vec<Value>, i64, bool)> {
        let url = format!("{}artist/songs", self.api_base_url);
        let ts = now_millis().to_string();
        let resp = self
            .with_real_ip(self.http.get(&url).query(&[
                ("id", artist_id.to_string()),
                ("order", "hot".to_string()),
                ("limit", ARTIST_CATALOG_PAGE_LIMIT.to_string()),
                ("offset", offset.to_string()),
                ("timestamp", ts),
            ]))
            .timeout(Duration::from_secs(6))
            .send()
            .await
            .ok()?;
        let data: Value = resp.json().await.ok()?;
        if data.get("code").and_then(Value::as_i64) != Some(200) {
            return None;
        }
        let songs = data
            .get("songs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let total = data
            .get("total")
            .and_then(Value::as_i64)
            .unwrap_or(songs.len() as i64);
        let more = data.get("more").and_then(Value::as_bool).unwrap_or(false);
        Some((songs, total, more))
    }

    async fn fetch_artist_songs_catalog(&self, artist_id: i64) -> Vec<Value> {
        if let Some(cached) = self.artist_songs_cache.get(&artist_id) {
            return cached;
        }

        let Some((first_page, total, more)) = self.fetch_artist_songs_page(artist_id, 0).await else {
            return Vec::new();
        };

        let mut all_songs = first_page;
        let capped_total = total.min(ARTIST_CATALOG_MAX_SONGS);
        if more && capped_total > ARTIST_CATALOG_PAGE_LIMIT {
            let mut offsets = Vec::new();
            let mut off = ARTIST_CATALOG_PAGE_LIMIT;
            while off < capped_total {
                offsets.push(off);
                off += ARTIST_CATALOG_PAGE_LIMIT;
            }
            let futs = offsets
                .into_iter()
                .map(|o| self.fetch_artist_songs_page(artist_id, o));
            for page_opt in join_all(futs).await {
                if let Some((songs, _, _)) = page_opt {
                    all_songs.extend(songs);
                }
            }
        }

        let mut seen_ids = HashSet::new();
        all_songs.retain(|s| {
            s.get("id")
                .and_then(Value::as_i64)
                .is_some_and(|id| seen_ids.insert(id))
        });

        if !all_songs.is_empty() {
            self.artist_songs_cache.set(artist_id, all_songs.clone());
        }
        all_songs
    }

    async fn fetch_kugou_hints(&self, keywords: &str) -> Vec<ExternalTrackHint> {
        if self.kugou_search_url.is_empty() {
            return Vec::new();
        }
        let resp = match self
            .http
            .get(&self.kugou_search_url)
            .query(&[
                ("format", "json"),
                ("keyword", keywords),
                ("page", "1"),
                ("pagesize", "5"),
            ])
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            )
            .timeout(Duration::from_millis(2500))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            _ => return Vec::new(),
        };

        let Ok(data) = resp.json::<Value>().await else {
            return Vec::new();
        };
        data.get("data")
            .and_then(|d| d.get("info"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let title = item
                            .get("songname")
                            .or_else(|| item.get("songname_original"))
                            .and_then(Value::as_str)?
                            .trim()
                            .to_string();
                        let artist = item
                            .get("singername")
                            .and_then(Value::as_str)?
                            .trim()
                            .to_string();
                        let album = item
                            .get("album_name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if title.is_empty() || artist.is_empty() {
                            None
                        } else {
                            Some(ExternalTrackHint {
                                title,
                                artist,
                                album,
                            })
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn fetch_kuwo_hints(&self, keywords: &str) -> Vec<ExternalTrackHint> {
        if self.kuwo_search_url.is_empty() {
            return Vec::new();
        }
        let resp = match self
            .http
            .get(&self.kuwo_search_url)
            .query(&[
                ("all", keywords),
                ("ft", "music"),
                ("rformat", "json"),
                ("encoding", "utf8"),
                ("rn", "5"),
                ("pn", "0"),
            ])
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            )
            .timeout(Duration::from_millis(2500))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            _ => return Vec::new(),
        };

        let Ok(body) = resp.text().await else {
            return Vec::new();
        };
        parse_kuwo_search_response(&body)
    }

    async fn fetch_external_hints(&self, keywords: &str) -> Vec<ExternalTrackHint> {
        let kugou = self.fetch_kugou_hints(keywords).await;
        if !kugou.is_empty() {
            return kugou;
        }
        self.fetch_kuwo_hints(keywords).await
    }

    async fn resolve_track_via_ncm_catalog(
        &self,
        artist_id: i64,
        title_query: &str,
        album_hint: &str,
        allow_alt_versions: bool,
    ) -> Option<Value> {
        // Fast path: if album hint matches an album of this artist, query /album directly.
        if !album_hint.is_empty() {
            let norm_album = normalize_album_text(album_hint);
            if !norm_album.is_empty() {
                let albums = self.fetch_artist_albums(artist_id).await;
                if let Some((album_id, _)) = albums.iter().find(|(_, name)| {
                    let na = normalize_album_text(name);
                    !na.is_empty() && (na == norm_album || na.contains(&norm_album) || norm_album.contains(&na))
                }) {
                    let album_songs = self.fetch_album_songs(*album_id).await;
                    if let Some(best) = pick_best_matching_song(
                        &album_songs,
                        title_query,
                        album_hint,
                        allow_alt_versions,
                    ) {
                        return Some(best);
                    }
                }
            }
        }

        // Full artist hot catalog (cached 30 min in RAM)
        let catalog = self.fetch_artist_songs_catalog(artist_id).await;
        pick_best_matching_song(&catalog, title_query, album_hint, allow_alt_versions)
    }

    /// Search NetEase songs. For `search_type == 1`, automatically supplements hidden copyright-grey
    /// originals via NCM `/cloudsearch?type=100` -> `/artist/songs` & `/album` and Kugou/Kuwo reverse lookup.
    pub async fn search_song(
        &self,
        keywords: &str,
        limit: i64,
        offset: i64,
        search_type: i64,
    ) -> Value {
        let trimmed = keywords.trim();
        if search_type != 1 || trimmed.is_empty() {
            return self
                .search_cloudsearch_raw(keywords, limit, offset, search_type)
                .await;
        }
        self.search_song_with_grey_completion(trimmed, limit, offset)
            .await
    }

    async fn search_song_with_grey_completion(
        &self,
        keywords: &str,
        limit: i64,
        offset: i64,
    ) -> Value {
        let norm_kw = normalize_match_text(keywords);
        let query_wants_alt = is_alt_or_live_text(keywords);
        let max_results = limit.max(1) as usize;

        if offset > 0 {
            let (base_res, artist_opt) = tokio::join!(
                self.search_cloudsearch_raw(keywords, limit, offset, 1),
                self.resolve_artist_by_name(keywords),
            );
            if let Some((artist_id, artist_name)) = artist_opt {
                if normalize_match_text(&artist_name) == norm_kw {
                    let catalog = self.fetch_artist_songs_catalog(artist_id).await;
                    let ranked = rank_artist_grey_songs(&catalog, artist_id, &[], query_wants_alt);
                    if !ranked.is_empty() {
                        let start = offset as usize;
                        let page_grey: Vec<Value> =
                            ranked.into_iter().skip(start).take(max_results).collect();
                        if !page_grey.is_empty() {
                            return merge_songs_into_search_result(base_res, page_grey, max_results);
                        }
                    }
                }
            }
            return base_res;
        }

        let (base_res, artists, ext_hints) = tokio::join!(
            self.search_cloudsearch_raw(keywords, limit, 0, 1),
            self.search_artists_raw(keywords, 3),
            self.fetch_external_hints(keywords),
        );

        let base_songs: Vec<Value> = base_res
            .get("result")
            .and_then(|r| r.get("songs"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut injected: Vec<Value> = Vec::new();
        let mut injected_ids: HashSet<i64> = HashSet::new();

        // 1. Pure artist query (e.g., "周杰伦", "Jay Chou")
        // Guard against tiny fake indie accounts whose artist name happens to be a famous song title
        // (e.g., artist named "稻香" or "起风了"): if external search #1 is a song titled == query by
        // a DIFFERENT artist, treat the query as a song search, not a pure artist search.
        let ext_top_is_song_by_other_artist = |artist_name: &str| -> bool {
            ext_hints.first().is_some_and(|h| {
                let primary = extract_primary_artist(&h.artist);
                normalize_core_title(&h.title) == norm_kw
                    && !artist_names_match(&primary, artist_name)
            })
        };
        let ext_confirms_artist = |artist_name: &str| -> bool {
            ext_hints.iter().take(2).any(|h| {
                let primary = extract_primary_artist(&h.artist);
                artist_names_match(&primary, artist_name)
            })
        };

        if let Some((artist_id, artist_name, _, music_size)) =
            artists.iter().find(|(_, name, aliases, _)| {
                normalize_match_text(name) == norm_kw
                    || aliases
                        .iter()
                        .any(|al| normalize_match_text(al) == norm_kw)
            })
        {
            let looks_like_real_artist_query = !ext_top_is_song_by_other_artist(artist_name)
                && (ext_confirms_artist(artist_name) || *music_size == 0 || *music_size >= 10);
            if looks_like_real_artist_query {
                let catalog = self.fetch_artist_songs_catalog(*artist_id).await;
                let ranked =
                    rank_artist_grey_songs(&catalog, *artist_id, &ext_hints, query_wants_alt);
                for song in ranked.into_iter().take(max_results) {
                    if let Some(id) = song.get("id").and_then(Value::as_i64) {
                        if injected_ids.insert(id) {
                            injected.push(song);
                        }
                    }
                }
                if !injected.is_empty() {
                    return merge_songs_into_search_result(base_res, injected, max_results);
                }
            }
        }

        // 2. Artist + Song query (e.g., "周杰伦 晴天", "晴天 周杰伦")
        if let Some((artist_id, artist_name, song_query)) =
            detect_artist_plus_song_query(keywords, &artists)
        {
            let already_present = base_songs.iter().any(|s| {
                song_matches_artist(s, Some(artist_id), &artist_name)
                    && song_title_strongly_matches(s, &song_query)
                    && (query_wants_alt || !is_song_alt_or_live(s))
            });
            if !already_present {
                let matching_album_hint = ext_hints
                    .iter()
                    .find(|h| {
                        let primary = extract_primary_artist(&h.artist);
                        artist_names_match(&primary, &artist_name)
                            && titles_overlap(&h.title, &song_query)
                    })
                    .map(|h| h.album.as_str())
                    .unwrap_or("");

                if let Some(best) = self
                    .resolve_track_via_ncm_catalog(
                        artist_id,
                        &song_query,
                        matching_album_hint,
                        query_wants_alt,
                    )
                    .await
                {
                    if let Some(id) = best.get("id").and_then(Value::as_i64) {
                        if injected_ids.insert(id) {
                            injected.push(best);
                        }
                    }
                }

                // Also collect up to 2 additional matching tracks from cached catalog when limit > 1
                if max_results > 1 {
                    let catalog = self.fetch_artist_songs_catalog(artist_id).await;
                    let extra = collect_matching_songs(
                        &catalog,
                        &song_query,
                        matching_album_hint,
                        query_wants_alt,
                        3,
                    );
                    for s in extra {
                        if injected.len() >= 3 {
                            break;
                        }
                        if let Some(id) = s.get("id").and_then(Value::as_i64) {
                            if injected_ids.insert(id) {
                                injected.push(s);
                            }
                        }
                    }
                }
            }
        }

        // 3. Bare song name / external reverse-lookup via Kugou (or Kuwo fallback)
        // Only resolves originals whose (title, primary_artist) are missing from NCM results.
        // Stop promptly once we recover the primary grey original to keep search latency fast.
        let mut tried_pairs: HashSet<(String, String)> = HashSet::new();
        for hint in ext_hints.iter().take(3) {
            if !injected.is_empty() {
                break;
            }
            if !query_wants_alt && is_alt_or_live_text(&hint.title) {
                continue;
            }
            let primary_artist = extract_primary_artist(&hint.artist);
            let norm_title = normalize_core_title(&hint.title);
            let norm_artist = normalize_match_text(&primary_artist);
            if norm_title.is_empty() || norm_artist.is_empty() {
                continue;
            }
            if !tried_pairs.insert((norm_title.clone(), norm_artist.clone())) {
                continue;
            }

            // Ensure hint is actually relevant to the user's keywords
            if !hint_relevant_to_query(&hint.title, &primary_artist, keywords) {
                continue;
            }

            // Strict artist match so imposter accounts like "周杰伦." do not mask real originals.
            let already_in_base = base_songs.iter().any(|s| {
                song_matches_artist_strict(s, None, &primary_artist)
                    && song_title_strongly_matches(s, &hint.title)
                    && (query_wants_alt || !is_song_alt_or_live(s))
            });
            let already_in_injected = injected.iter().any(|s| {
                song_matches_artist_strict(s, None, &primary_artist)
                    && song_title_strongly_matches(s, &hint.title)
            });
            if already_in_base || already_in_injected {
                continue;
            }

            if let Some((artist_id, _)) = self.resolve_artist_by_name(&primary_artist).await {
                // Re-check against base_songs using exact resolved NCM artist_id too
                let already_by_id = base_songs.iter().any(|s| {
                    song_matches_artist_strict(s, Some(artist_id), &primary_artist)
                        && song_title_strongly_matches(s, &hint.title)
                        && (query_wants_alt || !is_song_alt_or_live(s))
                });
                if already_by_id {
                    continue;
                }
                if let Some(found) = self
                    .resolve_track_via_ncm_catalog(
                        artist_id,
                        &hint.title,
                        &hint.album,
                        query_wants_alt,
                    )
                    .await
                {
                    if let Some(id) = found.get("id").and_then(Value::as_i64) {
                        if injected_ids.insert(id) {
                            let found_name = found
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            info!(
                                "Grey-song completion matched NCM id={id} ({found_name} - {primary_artist}) for query '{keywords}'"
                            );
                            injected.push(found);
                        }
                    }
                }
            }
        }

        if injected.is_empty() {
            return base_res;
        }
        merge_songs_into_search_result(base_res, injected, max_results)
    }

    pub async fn get_song_detail(&self, ids: &str) -> Value {
        let url = format!("{}song/detail", self.api_base_url);
        let ts = now_millis().to_string();
        match self
            .with_real_ip(
                self.http
                    .get(&url)
                    .query(&[("ids", ids), ("timestamp", ts.as_str())]),
            )
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(resp) => resp
                .json::<Value>()
                .await
                .unwrap_or_else(|e| json!({"code": 500, "message": e.to_string()})),
            Err(e) => json!({"code": 500, "message": e.to_string()}),
        }
    }

    pub async fn get_song_detail_cached(
        &self,
        db: &DatabaseManager,
        song_id: i64,
    ) -> Option<Value> {
        if let Some(cached) = db.get_song_info(song_id, DEFAULT_SONG_INFO_TTL) {
            return Some(cached);
        }
        let detail = self.get_song_detail(&song_id.to_string()).await;
        if detail.get("code").and_then(Value::as_i64) == Some(200)
            && detail
                .get("songs")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        {
            db.save_song_info(song_id, &detail);
        }
        Some(detail)
    }

    pub async fn get_playlist_detail(&self, playlist_id: &str, cookie: Option<&str>) -> Value {
        let url = format!("{}playlist/detail", self.api_base_url);
        let ts = now_millis().to_string();
        let req = match cookie.filter(|s| !s.is_empty()) {
            Some(c) => self
                .http
                .post(&url)
                .query(&[("id", playlist_id), ("timestamp", ts.as_str())])
                .form(&[("cookie", c)]),
            None => self
                .http
                .get(&url)
                .query(&[("id", playlist_id), ("timestamp", ts.as_str())]),
        };

        match self
            .with_real_ip(req)
            .timeout(Duration::from_secs(20))
            .send()
            .await
        {
            Ok(resp) if !resp.status().is_success() => {
                json!({"code": 502, "message": "获取歌单详情失败"})
            }
            Ok(resp) => resp
                .json::<Value>()
                .await
                .unwrap_or_else(|e| json!({"code": 500, "message": e.to_string()})),
            Err(e) => json!({"code": 500, "message": e.to_string()}),
        }
    }

    pub async fn get_playlist_tracks(&self, playlist_id: &str, cookie: Option<&str>) -> Value {
        let playlist_data = self.get_playlist_detail(playlist_id, cookie).await;
        if playlist_data.get("code").and_then(Value::as_i64) != Some(200) {
            return playlist_data;
        }

        let playlist = &playlist_data["playlist"];
        let invalid = || json!({"code": 502, "message": "歌单曲目获取不完整，请重试"});
        let Some(ids) = playlist.get("trackIds").and_then(Value::as_array) else {
            return invalid();
        };
        if let Some(count) = playlist.get("trackCount") {
            if count.as_u64() != Some(ids.len() as u64) {
                return invalid();
            }
        }
        let mut track_ids = Vec::with_capacity(ids.len());
        for entry in ids {
            let id = &entry["id"];
            let Some(id) = id
                .as_i64()
                .or_else(|| id.as_str()?.parse::<i64>().ok())
                .filter(|&id| id > 0)
            else {
                return invalid();
            };
            track_ids.push(id);
        }

        let creator_name = playlist
            .get("creator")
            .and_then(|c| c.get("nickname"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("未知");

        let playlist_info = json!({
            "id": playlist.get("id").cloned().unwrap_or(Value::Null),
            "name": playlist.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("未知歌单"),
            "creator": creator_name,
            "coverImgUrl": playlist.get("coverImgUrl").and_then(Value::as_str).unwrap_or(""),
            "playCount": playlist.get("playCount").and_then(Value::as_i64).unwrap_or(0),
            "trackCount": playlist.get("trackCount").and_then(Value::as_i64).unwrap_or(track_ids.len() as i64),
        });

        if track_ids.is_empty() {
            return json!({
                "code": 200,
                "playlist_info": playlist_info,
                "songs": [],
                "total": 0,
            });
        }

        let mut all_songs: Vec<Value> = Vec::new();
        for chunk in track_ids.chunks(1000) {
            let ids_str = chunk.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
            let url = format!("{}song/detail", self.api_base_url);
            let ts = now_millis().to_string();
            let req = match cookie.filter(|s| !s.is_empty()) {
                Some(c) => self
                    .http
                    .post(&url)
                    .query(&[("ids", ids_str.as_str()), ("timestamp", ts.as_str())])
                    .form(&[("cookie", c)]),
                None => self
                    .http
                    .get(&url)
                    .query(&[("ids", ids_str.as_str()), ("timestamp", ts.as_str())]),
            };

            let Ok(resp) = self
                .with_real_ip(req)
                .timeout(Duration::from_secs(20))
                .send()
                .await
            else {
                return invalid();
            };
            if !resp.status().is_success() {
                return invalid();
            }
            let Ok(batch) = resp.json::<Value>().await else {
                return invalid();
            };
            let Some(songs) = batch.get("songs").and_then(Value::as_array) else {
                return invalid();
            };
            if batch["code"] != 200 || songs.len() != chunk.len() {
                return invalid();
            }
            // A successful HTTP response can still omit or reorder tracks.
            let mut by_id: HashMap<i64, Vec<&Value>> = HashMap::new();
            for song in songs {
                let Some(id) = song.get("id").and_then(Value::as_i64) else {
                    return invalid();
                };
                by_id.entry(id).or_default().push(song);
            }
            for id in chunk {
                let Some(song) = by_id.get_mut(id).and_then(Vec::pop) else {
                    return invalid();
                };
                all_songs.push(song.clone());
            }
        }

        let total = all_songs.len();
        json!({
            "code": 200,
            "playlist_info": playlist_info,
            "songs": all_songs,
            "total": total,
        })
    }

    pub async fn get_mv_url(&self, mv_id: i64) -> Result<Value, String> {
        self.get_mv_url_with_cookie(mv_id, None).await
    }

    pub async fn get_mv_url_with_cookie(
        &self,
        mv_id: i64,
        cookie: Option<&str>,
    ) -> Result<Value, String> {
        async fn fetch_once(
            client: &NcmClient,
            mv_id: i64,
            resolution: Option<&str>,
            cookie: Option<&str>,
        ) -> Result<Value, String> {
            let url = format!("{}mv/url", client.api_base_url);
            let ts = now_millis().to_string();
            let id_str = mv_id.to_string();
            let mut query: Vec<(&str, &str)> = vec![("id", &id_str), ("timestamp", &ts)];
            if let Some(r) = resolution {
                query.push(("r", r));
            }
            let req = match cookie.filter(|s| !s.is_empty()) {
                Some(c) => client
                    .http
                    .post(&url)
                    .query(&query)
                    .form(&[("cookie", ensure_os_pc(c))]),
                None => client.http.get(&url).query(&query),
            };
            let resp = client
                .with_real_ip(req)
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .map_err(|e| e.to_string())?;
            resp.json::<Value>().await.map_err(|e| e.to_string())
        }

        fn has_valid_mv_url(val: &Value) -> bool {
            let outer_ok = val.get("code").and_then(Value::as_i64) == Some(200);
            let inner = val.get("data");
            let inner_code = inner.and_then(|d| d.get("code")).and_then(Value::as_i64);
            let inner_ok = inner_code.is_none() || inner_code == Some(200);
            let has_url = inner
                .and_then(|d| d.get("url"))
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            outer_ok && inner_ok && has_url
        }

        if let Ok(hd_res) = fetch_once(self, mv_id, Some("1080"), cookie).await {
            if has_valid_mv_url(&hd_res) {
                return Ok(hd_res);
            }
        }

        fetch_once(self, mv_id, None, cookie).await
    }
}

fn normalize_match_text(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && !is_ignorable_punct(*c))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn is_ignorable_punct(c: char) -> bool {
    matches!(
        c,
        '-' | '_'
            | '·'
            | '.'
            | ','
            | '，'
            | '。'
            | '、'
            | '/'
            | '\\'
            | '\''
            | '"'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '!'
            | '！'
            | '?'
            | '？'
            | ':'
            | '：'
            | '('
            | ')'
            | '（'
            | '）'
            | '['
            | ']'
            | '【'
            | '】'
            | '《'
            | '》'
            | '~'
            | '～'
            | '&'
    )
}

fn strip_parenthetical_suffix(s: &str) -> String {
    static RE_PAREN: OnceLock<Regex> = OnceLock::new();
    let re = RE_PAREN.get_or_init(|| Regex::new(r"[(（\[【].*?[)）\]】]").unwrap());
    re.replace_all(s, "").trim().to_string()
}

fn normalize_core_title(s: &str) -> String {
    let stripped = strip_parenthetical_suffix(s);
    let norm = normalize_match_text(&stripped);
    if norm.is_empty() {
        normalize_match_text(s)
    } else {
        norm
    }
}

fn normalize_album_text(s: &str) -> String {
    let replaced = s
        .replace("十二月", "12月")
        .replace("十一月", "11月")
        .replace("十月", "10月")
        .replace("蕭", "萧")
        .replace("葉", "叶")
        .replace("倫", "伦")
        .replace("傑", "杰")
        .replace("歲", "岁")
        .replace("愛", "爱");
    normalize_match_text(&replaced)
}

fn is_alt_or_live_text(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "live",
        "演唱会",
        "巡回",
        "现场",
        "翻唱",
        "翻自",
        "cover",
        "dj",
        "remix",
        "伴奏",
        "纯音乐",
        "钢琴版",
        "女声版",
        "男声版",
        "童声版",
        "吉他版",
        "3d环绕",
        "精选",
        "合辑",
        "合集",
        "颁奖",
        "金曲",
        "串烧",
    ];
    KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn is_song_alt_or_live(song: &Value) -> bool {
    let name = song.get("name").and_then(Value::as_str).unwrap_or("");
    let album = song
        .get("al")
        .and_then(|a| a.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    is_alt_or_live_text(name) || is_alt_or_live_text(album)
}

fn extract_primary_artist(raw: &str) -> String {
    let first = raw
        .split(|c| matches!(c, '、' | '/' | ',' | '，' | '&' | ';'))
        .next()
        .unwrap_or(raw)
        .trim();
    first.to_string()
}

fn artist_names_match(a: &str, b: &str) -> bool {
    let na = normalize_match_text(a);
    let nb = normalize_match_text(b);
    !na.is_empty() && !nb.is_empty() && (na == nb || na.contains(&nb) || nb.contains(&na))
}

fn song_matches_artist(song: &Value, expected_id: Option<i64>, expected_name: &str) -> bool {
    let Some(arr) = song.get("ar").and_then(Value::as_array) else {
        return false;
    };
    arr.iter().any(|ar| {
        if let Some(eid) = expected_id {
            if ar.get("id").and_then(Value::as_i64) == Some(eid) {
                return true;
            }
        }
        ar.get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| artist_names_match(n, expected_name))
    })
}

/// Strict artist matcher used to verify whether a base NCM result is truly by the authentic artist
/// (prevents imposter accounts like "周杰伦." with trailing dots from masking real originals).
fn song_matches_artist_strict(
    song: &Value,
    expected_id: Option<i64>,
    expected_name: &str,
) -> bool {
    let Some(arr) = song.get("ar").and_then(Value::as_array) else {
        return false;
    };
    let target = expected_name.trim().to_lowercase();
    arr.iter().any(|ar| {
        if let Some(eid) = expected_id {
            if ar.get("id").and_then(Value::as_i64) == Some(eid) {
                return true;
            }
            // If we know the exact NCM artist ID and this entry carries a different ID, reject imposters
            if ar.get("id").and_then(Value::as_i64).is_some() {
                return false;
            }
        }
        ar.get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| n.trim().to_lowercase() == target)
    })
}

fn titles_overlap(a: &str, b: &str) -> bool {
    let na = normalize_core_title(a);
    let nb = normalize_core_title(b);
    !na.is_empty() && !nb.is_empty() && (na == nb || na.contains(&nb) || nb.contains(&na))
}

fn song_title_strongly_matches(song: &Value, query: &str) -> bool {
    let title = song.get("name").and_then(Value::as_str).unwrap_or("");
    let nt_full = normalize_match_text(title);
    let nt_core = normalize_core_title(title);
    let nq_full = normalize_match_text(query);
    let nq_core = normalize_core_title(query);
    if nq_core.is_empty() {
        return false;
    }
    nt_full == nq_full
        || nt_core == nq_core
        || nt_core.starts_with(&nq_core)
        || nq_core.starts_with(&nt_core)
}

fn hint_relevant_to_query(title: &str, primary_artist: &str, query: &str) -> bool {
    let nq = normalize_match_text(query);
    let nt = normalize_core_title(title);
    let na = normalize_match_text(primary_artist);
    if nq.is_empty() || nt.is_empty() {
        return false;
    }
    if nt.contains(&nq) || nq.contains(&nt) {
        return true;
    }
    if !na.is_empty() && (nq.contains(&na) || na.contains(&nq)) {
        return true;
    }
    // Check whitespace tokens of query against title + artist
    let combined = format!("{nt}{na}");
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(normalize_match_text)
        .filter(|t| !t.is_empty())
        .collect();
    !tokens.is_empty() && tokens.iter().all(|t| combined.contains(t))
}

fn detect_artist_plus_song_query(
    keywords: &str,
    artists: &[(i64, String, Vec<String>, i64)],
) -> Option<(i64, String, String)> {
    let lower_kw = keywords.to_lowercase();
    for (id, name, aliases, _) in artists {
        let mut candidates: Vec<&str> = vec![name.as_str()];
        for al in aliases {
            candidates.push(al.as_str());
        }
        for cand in candidates {
            let trimmed_cand = cand.trim();
            if trimmed_cand.chars().count() < 2 {
                continue;
            }
            let lower_cand = trimmed_cand.to_lowercase();
            if let Some(pos) = lower_kw.find(&lower_cand) {
                let mut rest = String::new();
                rest.push_str(&lower_kw[..pos]);
                rest.push(' ');
                rest.push_str(&lower_kw[pos + lower_cand.len()..]);
                let song_part = rest.trim().to_string();
                if !song_part.is_empty() && normalize_match_text(&song_part) != normalize_match_text(name) {
                    return Some((*id, name.clone(), song_part));
                }
            }
        }
    }
    None
}

fn score_song_match(
    song: &Value,
    title_query: &str,
    album_hint: &str,
    allow_alt_versions: bool,
) -> Option<i64> {
    let name = song.get("name").and_then(Value::as_str).unwrap_or("");
    let album = song
        .get("al")
        .and_then(|a| a.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let nt_full = normalize_match_text(name);
    let nt_core = normalize_core_title(name);
    let nq_full = normalize_match_text(title_query);
    let nq_core = normalize_core_title(title_query);
    if nq_core.is_empty() || nt_core.is_empty() {
        return None;
    }

    let mut score: i64 = if nt_full == nq_full {
        1000
    } else if nt_core == nq_core {
        920
    } else if nt_core.starts_with(&nq_core) {
        700
    } else if nt_core.contains(&nq_core) {
        550
    } else {
        return None;
    };

    if !album_hint.is_empty() {
        let na = normalize_album_text(album);
        let nh = normalize_album_text(album_hint);
        if !na.is_empty() && !nh.is_empty() {
            if na == nh {
                score += 250;
            } else if na.contains(&nh) || nh.contains(&na) {
                score += 140;
            }
        }
    }

    if !allow_alt_versions {
        if is_alt_or_live_text(name) {
            score -= 350;
        }
        if is_alt_or_live_text(album) {
            score -= 220;
        }
    }

    // Prefer tracks with cover art and reasonable popularity
    if song
        .get("al")
        .and_then(|a| a.get("picUrl"))
        .and_then(Value::as_str)
        .is_some_and(|u| !u.is_empty())
    {
        score += 30;
    }
    let pop = song.get("pop").and_then(Value::as_i64).unwrap_or(0);
    score += pop.clamp(0, 100) / 2;

    Some(score)
}

fn pick_best_matching_song(
    songs: &[Value],
    title_query: &str,
    album_hint: &str,
    allow_alt_versions: bool,
) -> Option<Value> {
    songs
        .iter()
        .filter_map(|s| {
            let sc = score_song_match(s, title_query, album_hint, allow_alt_versions)?;
            Some((sc, s))
        })
        .max_by_key(|(sc, _)| *sc)
        .map(|(_, s)| s.clone())
}

fn collect_matching_songs(
    songs: &[Value],
    title_query: &str,
    album_hint: &str,
    allow_alt_versions: bool,
    max_items: usize,
) -> Vec<Value> {
    let mut scored: Vec<(i64, &Value)> = songs
        .iter()
        .filter_map(|s| {
            let sc = score_song_match(s, title_query, album_hint, allow_alt_versions)?;
            Some((sc, s))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));

    let mut out = Vec::new();
    let mut seen_titles = HashSet::new();
    for (_, s) in scored {
        if out.len() >= max_items {
            break;
        }
        let name = s.get("name").and_then(Value::as_str).unwrap_or("");
        let dedup_key = if allow_alt_versions {
            normalize_match_text(name)
        } else {
            normalize_core_title(name)
        };
        if seen_titles.insert(dedup_key) {
            out.push(s.clone());
        }
    }
    out
}

fn rank_artist_grey_songs(
    catalog: &[Value],
    artist_id: i64,
    ext_hints: &[ExternalTrackHint],
    allow_alt_versions: bool,
) -> Vec<Value> {
    let boosted_titles: Vec<String> = ext_hints
        .iter()
        .map(|h| normalize_core_title(&h.title))
        .filter(|t| !t.is_empty())
        .collect();

    let mut scored: Vec<(i64, usize, &Value)> = Vec::new();
    for (idx, song) in catalog.iter().enumerate() {
        if !NcmClient::is_grey_song(song) {
            continue;
        }
        let is_primary_artist = song
            .get("ar")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|a| a.get("id"))
            .and_then(Value::as_i64)
            == Some(artist_id);
        let name = song.get("name").and_then(Value::as_str).unwrap_or("");
        let album = song
            .get("al")
            .and_then(|a| a.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let nt_core = normalize_core_title(name);

        let mut score: i64 = (catalog.len().saturating_sub(idx)) as i64;
        if is_primary_artist {
            score += 200;
        }
        if let Some(pos) = boosted_titles.iter().position(|bt| *bt == nt_core) {
            score += 1000 - (pos as i64) * 50;
        }
        if !allow_alt_versions {
            if is_alt_or_live_text(name) {
                score -= 600;
            }
            if is_alt_or_live_text(album) {
                score -= 400;
            }
        }
        let pop = song.get("pop").and_then(Value::as_i64).unwrap_or(0);
        score += pop * 2;
        scored.push((score, idx, song));
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut out = Vec::new();
    let mut seen_titles = HashSet::new();
    for (_, _, song) in scored {
        let name = song.get("name").and_then(Value::as_str).unwrap_or("");
        let key = normalize_core_title(name);
        if key.is_empty() || seen_titles.insert(key) {
            out.push(song.clone());
        }
    }
    out
}

fn merge_songs_into_search_result(
    mut base_res: Value,
    injected: Vec<Value>,
    max_results: usize,
) -> Value {
    let base_songs: Vec<Value> = base_res
        .get("result")
        .and_then(|r| r.get("songs"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut merged: Vec<Value> = Vec::with_capacity(max_results);
    let mut seen_ids: HashSet<i64> = HashSet::new();

    for s in injected.into_iter().chain(base_songs.into_iter()) {
        if merged.len() >= max_results {
            break;
        }
        if let Some(id) = s.get("id").and_then(Value::as_i64) {
            if seen_ids.insert(id) {
                merged.push(s);
            }
        } else {
            merged.push(s);
        }
    }

    let count = merged.len() as i64;
    if base_res.get("code").and_then(Value::as_i64) != Some(200) {
        return json!({
            "code": 200,
            "result": {
                "songs": merged,
                "songCount": count,
            }
        });
    }

    if let Some(obj) = base_res.as_object_mut() {
        let res = obj
            .entry("result".to_string())
            .or_insert_with(|| json!({}));
        if let Some(res_obj) = res.as_object_mut() {
            let prev_count = res_obj
                .get("songCount")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            res_obj.insert("songs".to_string(), Value::Array(merged));
            res_obj.insert("songCount".to_string(), json!(prev_count.max(count)));
        }
    }
    base_res
}

fn decode_basic_html_entities(raw: &str) -> String {
    raw.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("\\'", "'")
        .trim()
        .to_string()
}

/// Parse Kuwo `search.kuwo.cn/r.s` response (supports both strict JSON and Kuwo's single-quoted JS format).
fn parse_kuwo_search_response(body: &str) -> Vec<ExternalTrackHint> {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(arr) = val.get("abslist").and_then(Value::as_array) {
            return arr
                .iter()
                .filter_map(|item| {
                    let title = decode_basic_html_entities(
                        item.get("SONGNAME")
                            .or_else(|| item.get("NAME"))
                            .and_then(Value::as_str)?,
                    );
                    let artist =
                        decode_basic_html_entities(item.get("ARTIST").and_then(Value::as_str)?);
                    let album = decode_basic_html_entities(
                        item.get("ALBUM").and_then(Value::as_str).unwrap_or(""),
                    );
                    if title.is_empty() || artist.is_empty() {
                        None
                    } else {
                        Some(ExternalTrackHint {
                            title,
                            artist,
                            album,
                        })
                    }
                })
                .collect();
        }
    }

    static RE_ITEM: OnceLock<Regex> = OnceLock::new();
    static RE_SONG: OnceLock<Regex> = OnceLock::new();
    static RE_ARTIST: OnceLock<Regex> = OnceLock::new();
    static RE_ALBUM: OnceLock<Regex> = OnceLock::new();

    let Some(abs_idx) = body.find("abslist") else {
        return Vec::new();
    };
    let slice = &body[abs_idx..];
    let re_item = RE_ITEM.get_or_init(|| Regex::new(r"\{[^{}]*\}").unwrap());
    let re_song = RE_SONG
        .get_or_init(|| Regex::new(r#"['"](?:SONGNAME|NAME)['"]\s*:\s*['"]((?:\\.|[^'"])*)['"]"#).unwrap());
    let re_artist = RE_ARTIST
        .get_or_init(|| Regex::new(r#"['"]ARTIST['"]\s*:\s*['"]((?:\\.|[^'"])*)['"]"#).unwrap());
    let re_album = RE_ALBUM
        .get_or_init(|| Regex::new(r#"['"]ALBUM['"]\s*:\s*['"]((?:\\.|[^'"])*)['"]"#).unwrap());

    let mut out = Vec::new();
    for m in re_item.find_iter(slice).take(5) {
        let block = m.as_str();
        let Some(song_cap) = re_song.captures(block).and_then(|c| c.get(1)) else {
            continue;
        };
        let Some(artist_cap) = re_artist.captures(block).and_then(|c| c.get(1)) else {
            continue;
        };
        let title = decode_basic_html_entities(song_cap.as_str());
        let artist = decode_basic_html_entities(artist_cap.as_str());
        let album = re_album
            .captures(block)
            .and_then(|c| c.get(1))
            .map(|x| decode_basic_html_entities(x.as_str()))
            .unwrap_or_default();
        if !title.is_empty() && !artist.is_empty() {
            out.push(ExternalTrackHint {
                title,
                artist,
                album,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_album_chinese_numerals_and_traditional() {
        assert_eq!(normalize_album_text("十一月的萧邦"), normalize_album_text("11月的萧邦"));
        assert_eq!(normalize_album_text("葉惠美"), normalize_album_text("叶惠美"));
    }

    #[test]
    fn test_parse_kuwo_single_quoted_response() {
        let raw = "{'HIT':'3593','abslist':[{'ALBUM':'叶惠美','ARTIST':'周杰伦','SONGNAME':'晴天'},{'ALBUM':'','ARTIST':'Jay&nbsp;Chou','SONGNAME':'夜曲'}]}";
        let hints = parse_kuwo_search_response(raw);
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].title, "晴天");
        assert_eq!(hints[0].artist, "周杰伦");
        assert_eq!(hints[0].album, "叶惠美");
        assert_eq!(hints[1].artist, "Jay Chou");
    }

    #[test]
    fn test_is_grey_song_detection() {
        assert!(NcmClient::is_grey_song(&json!({"id": 186016, "st": -1, "privilege": {"st": -200}})));
        assert!(NcmClient::is_grey_song(&json!({"id": 1, "st": 0, "noCopyrightRcmd": {"type": 1}})));
        assert!(!NcmClient::is_grey_song(&json!({"id": 2, "st": 0, "privilege": {"st": 0}})));
    }
}
