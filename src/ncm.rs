use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use reqwest::Client;
use serde_json::{json, Value};
use tracing::{info, warn};
use url::Url;

use crate::config::is_valid_audio_level;
use crate::db::{DatabaseManager, DEFAULT_SONG_INFO_TTL};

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
}

impl NcmClient {
    pub fn new(http: Client, api_base_url: String) -> Self {
        let normalized = if api_base_url.ends_with('/') {
            api_base_url
        } else {
            format!("{api_base_url}/")
        };
        Self {
            http,
            api_base_url: normalized,
        }
    }

    pub fn api_base_url(&self) -> &str {
        &self.api_base_url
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
            .http
            .get(&url)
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
            .http
            .get(&url)
            .query(&[("random", ts.as_str())])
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
            .http
            .get(&url)
            .query(&[("key", key), ("qrimg", "true")])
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
            .http
            .get(&url)
            .query(&[("key", key), ("timestamp", ts.as_str())])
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
            .http
            .get(&url)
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
            .http
            .get(&url)
            .query(&[("phone", phone)])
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
            .http
            .get(&verify_url)
            .query(&[("phone", phone), ("captcha", captcha)])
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
            .http
            .post(&login_url)
            .form(&[("phone", phone), ("captcha", captcha)])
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
            .http
            .post(&url)
            .form(&[("phone", phone), ("password", password)])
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
            .http
            .post(&url)
            .query(&[("timestamp", ts.as_str())])
            .form(&[("cookie", c_str.as_str())])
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
            .http
            .post(&url)
            .query(&[("timestamp", ts.as_str())])
            .form(&form)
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
            .http
            .get(&url)
            .query(&[("id", song_id.to_string()), ("timestamp", ts)])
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

    pub async fn search_song(
        &self,
        keywords: &str,
        limit: i64,
        offset: i64,
        search_type: i64,
    ) -> Value {
        let url = format!("{}cloudsearch", self.api_base_url);
        let ts = now_millis().to_string();
        match self
            .http
            .get(&url)
            .query(&[
                ("keywords", keywords.to_string()),
                ("limit", limit.to_string()),
                ("offset", offset.to_string()),
                ("type", search_type.to_string()),
                ("timestamp", ts),
            ])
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

    pub async fn get_song_detail(&self, ids: &str) -> Value {
        let url = format!("{}song/detail", self.api_base_url);
        let ts = now_millis().to_string();
        match self
            .http
            .get(&url)
            .query(&[("ids", ids), ("timestamp", ts.as_str())])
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

        match req.timeout(Duration::from_secs(20)).send().await {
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

        let playlist = playlist_data.get("playlist").cloned().unwrap_or(Value::Null);
        let track_ids: Vec<String> = playlist
            .get("trackIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        item.get("id").and_then(|v| match v {
                            Value::Number(n) => Some(n.to_string()),
                            Value::String(s) if !s.is_empty() => Some(s.clone()),
                            _ => None,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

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
            let ids_str = chunk.join(",");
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

            if let Ok(resp) = req.timeout(Duration::from_secs(20)).send().await {
                if let Ok(batch_data) = resp.json::<Value>().await {
                    if batch_data.get("code").and_then(Value::as_i64) == Some(200) {
                        if let Some(songs) = batch_data.get("songs").and_then(Value::as_array) {
                            all_songs.extend(songs.iter().cloned());
                        }
                    }
                }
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
            let resp = req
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
