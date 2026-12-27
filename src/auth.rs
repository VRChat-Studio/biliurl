use std::collections::{HashMap, VecDeque};
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{header, HeaderMap, Uri};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use pbkdf2::pbkdf2_hmac;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tracing::{error, info, warn};

pub const SESSION_COOKIE_NAME: &str = "access_token";
pub const LEGACY_COOKIE_NAME: &str = "access_password";
pub const HASH_PREFIX: &str = "pbkdf2_sha256";
const MAX_ACTIVE_SESSIONS: usize = 2048;

pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn now_unix_secs_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PasswordRecord {
    pub password_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iterations: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub salt_version: Option<String>,
}

pub struct AccessPasswordManager {
    password_file: PathBuf,
    pbkdf2_iterations: u32,
    legacy_salt: String,
    env_password: Option<String>,
    session_ttl_seconds: u64,
    cached_record: Mutex<Option<PasswordRecord>>,
    active_sessions: Mutex<HashMap<String, f64>>,
}

impl AccessPasswordManager {
    pub fn new(
        password_file: PathBuf,
        pbkdf2_iterations: u32,
        legacy_salt: String,
        env_password: Option<String>,
        session_ttl_seconds: u64,
    ) -> Self {
        Self {
            password_file,
            pbkdf2_iterations,
            legacy_salt,
            env_password,
            session_ttl_seconds,
            cached_record: Mutex::new(None),
            active_sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn hash_password(&self, password: &str, iterations: Option<u32>) -> String {
        let iters = iterations.unwrap_or(self.pbkdf2_iterations);
        let mut salt = [0u8; 16];
        OsRng.fill_bytes(&mut salt);
        let mut dk = [0u8; 32];
        pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iters, &mut dk);
        format!(
            "{HASH_PREFIX}${iters}${}${}",
            hex::encode(salt),
            hex::encode(dk)
        )
    }

    pub fn verify_pbkdf2(password: &str, stored_hash: &str) -> bool {
        let parts: Vec<&str> = stored_hash.split('$').collect();
        if parts.len() != 4 || parts[0] != HASH_PREFIX {
            return false;
        }
        let Ok(iters) = parts[1].parse::<u32>() else {
            return false;
        };
        if iters < 10_000 {
            return false;
        }
        let Ok(salt) = hex::decode(parts[2]) else {
            return false;
        };
        if salt.len() < 8 {
            return false;
        }
        let Ok(expected_dk) = hex::decode(parts[3]) else {
            return false;
        };
        if expected_dk.len() != 32 {
            return false;
        }
        let mut dk = [0u8; 32];
        pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iters, &mut dk);
        bool::from(dk.ct_eq(&expected_dk))
    }

    fn verify_legacy_v2(&self, password: &str, stored_hash: &str) -> bool {
        let salted = format!("{}{}", password, self.legacy_salt);
        let digest = Sha256::digest(salted.as_bytes());
        let computed_hex = hex::encode(digest);
        if computed_hex.len() != stored_hash.len() {
            return false;
        }
        bool::from(computed_hex.as_bytes().ct_eq(stored_hash.as_bytes()))
    }

    fn write_record_atomic(&self, record: &PasswordRecord) -> std::io::Result<()> {
        if let Some(parent) = self.password_file.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut tmp_name = self.password_file.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let tmp_path = PathBuf::from(tmp_name);
        let serialized = serde_json::to_string_pretty(record)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        fs::write(&tmp_path, serialized)?;
        fs::rename(&tmp_path, &self.password_file)?;
        Ok(())
    }

    pub fn initialize(&self) -> String {
        let mut guard = self.cached_record.lock().expect("password lock poisoned");

        if self.password_file.exists() {
            match fs::read_to_string(&self.password_file)
                .ok()
                .and_then(|s| serde_json::from_str::<PasswordRecord>(&s).ok())
            {
                Some(rec) if !rec.password_hash.is_empty() => {
                    let is_v3 = rec.password_hash.starts_with(&format!("{HASH_PREFIX}$"));
                    let is_v2 = rec.salt_version.as_deref() == Some("v2");
                    if is_v3 || is_v2 {
                        let hash = rec.password_hash.clone();
                        *guard = Some(rec);
                        return hash;
                    }
                }
                _ => {
                    warn!("Failed to read existing password file; re-initializing");
                }
            }
        }

        let (initial_password, source) = match self.env_password.as_deref().map(str::trim) {
            Some(pw) if !pw.is_empty() => (pw.to_string(), "env"),
            _ => (Self::generate_random_password(16), "random_initial"),
        };

        let password_hash = self.hash_password(&initial_password, None);
        let record = PasswordRecord {
            password_hash: password_hash.clone(),
            algorithm: Some("pbkdf2_sha256".to_string()),
            iterations: Some(self.pbkdf2_iterations),
            source: Some(source.to_string()),
            updated_at: Some(now_unix_secs_i64()),
            salt_version: None,
        };

        if let Err(e) = self.write_record_atomic(&record) {
            error!("Failed to write access_password.json: {e}");
        }
        *guard = Some(record);

        if source == "env" {
            info!("Access password initialized from NCM_ACCESS_PASSWORD environment variable");
        } else {
            info!(
                "Initial random access password generated (shown once): {}",
                initial_password
            );
        }

        password_hash
    }

    fn load_record_locked(&self, guard: &mut Option<PasswordRecord>) -> Option<PasswordRecord> {
        if let Some(rec) = guard.as_ref() {
            if !rec.password_hash.is_empty() {
                return Some(rec.clone());
            }
        }

        if self.password_file.exists() {
            if let Ok(content) = fs::read_to_string(&self.password_file) {
                if let Ok(rec) = serde_json::from_str::<PasswordRecord>(&content) {
                    if !rec.password_hash.is_empty() {
                        *guard = Some(rec.clone());
                        return Some(rec);
                    }
                }
            }
        }

        drop(guard.take());
        None
    }

    pub fn load_password_hash(&self) -> String {
        {
            let mut guard = self.cached_record.lock().expect("password lock poisoned");
            if let Some(rec) = self.load_record_locked(&mut guard) {
                return rec.password_hash;
            }
        }
        self.initialize()
    }

    pub fn verify_password(&self, password: &str) -> bool {
        if password.is_empty() {
            return false;
        }

        let record = {
            let mut guard = self.cached_record.lock().expect("password lock poisoned");
            self.load_record_locked(&mut guard)
        };

        let record = match record {
            Some(r) => r,
            None => {
                self.initialize();
                let mut guard = self.cached_record.lock().expect("password lock poisoned");
                match self.load_record_locked(&mut guard) {
                    Some(r) => r,
                    None => return false,
                }
            }
        };

        let stored_hash = &record.password_hash;
        if stored_hash.starts_with(&format!("{HASH_PREFIX}$")) {
            return Self::verify_pbkdf2(password, stored_hash);
        }

        if record.salt_version.as_deref() == Some("v2") && self.verify_legacy_v2(password, stored_hash) {
            let upgraded_hash = self.hash_password(password, None);
            let upgraded_record = PasswordRecord {
                password_hash: upgraded_hash,
                algorithm: Some("pbkdf2_sha256".to_string()),
                iterations: Some(self.pbkdf2_iterations),
                source: Some("migrated_from_v2".to_string()),
                updated_at: Some(now_unix_secs_i64()),
                salt_version: None,
            };
            let mut guard = self.cached_record.lock().expect("password lock poisoned");
            if let Err(e) = self.write_record_atomic(&upgraded_record) {
                warn!("Failed to persist migrated PBKDF2 password hash: {e}");
            } else {
                info!("Legacy v2 password hash automatically upgraded to PBKDF2-HMAC-SHA256");
            }
            *guard = Some(upgraded_record);
            return true;
        }

        false
    }

    pub fn update_password(&self, new_password: &str) -> bool {
        if new_password.chars().count() < 6 {
            return false;
        }
        let password_hash = self.hash_password(new_password, None);
        let record = PasswordRecord {
            password_hash,
            algorithm: Some("pbkdf2_sha256".to_string()),
            iterations: Some(self.pbkdf2_iterations),
            source: Some("manual_changed".to_string()),
            updated_at: Some(now_unix_secs_i64()),
            salt_version: None,
        };
        {
            let mut guard = self.cached_record.lock().expect("password lock poisoned");
            if let Err(e) = self.write_record_atomic(&record) {
                error!("Failed to update password: {e}");
                return false;
            }
            *guard = Some(record);
        }
        self.revoke_all_sessions();
        info!("Access password updated; all existing sessions revoked");
        true
    }

    pub fn create_session(&self, ttl_override: Option<u64>) -> String {
        let ttl = ttl_override.unwrap_or(self.session_ttl_seconds).max(1) as f64;
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let token = URL_SAFE_NO_PAD.encode(bytes);
        let now = now_unix_secs();

        let mut sessions = self.active_sessions.lock().expect("session lock poisoned");
        Self::prune_sessions_locked(&mut sessions, now);
        sessions.insert(token.clone(), now + ttl);
        if sessions.len() > MAX_ACTIVE_SESSIONS {
            Self::prune_sessions_locked(&mut sessions, now);
        }
        token
    }

    fn prune_sessions_locked(sessions: &mut HashMap<String, f64>, now: f64) {
        sessions.retain(|_, exp| *exp > now);
        if sessions.len() > MAX_ACTIVE_SESSIONS {
            let mut entries: Vec<(String, f64)> =
                sessions.iter().map(|(k, v)| (k.clone(), *v)).collect();
            entries.sort_by(|a, b| a.1.total_cmp(&b.1));
            let excess = sessions.len() - MAX_ACTIVE_SESSIONS;
            for (tok, _) in entries.into_iter().take(excess) {
                sessions.remove(&tok);
            }
        }
    }

    pub fn verify_session(&self, token: Option<&str>) -> bool {
        let Some(tok) = token.filter(|s| !s.is_empty()) else {
            return false;
        };
        let now = now_unix_secs();
        let mut sessions = self.active_sessions.lock().expect("session lock poisoned");
        match sessions.get(tok).copied() {
            Some(exp) if exp > now => true,
            Some(_) => {
                sessions.remove(tok);
                false
            }
            None => false,
        }
    }

    pub fn revoke_session(&self, token: &str) -> bool {
        let mut sessions = self.active_sessions.lock().expect("session lock poisoned");
        sessions.remove(token).is_some()
    }

    pub fn revoke_all_sessions(&self) {
        let mut sessions = self.active_sessions.lock().expect("session lock poisoned");
        sessions.clear();
    }

    pub fn reset_cache(&self) {
        {
            let mut guard = self.cached_record.lock().expect("password lock poisoned");
            *guard = None;
        }
        self.revoke_all_sessions();
    }

    pub fn generate_random_password(length: usize) -> String {
        const ALPHABET: &[u8] =
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let mut rng = OsRng;
        let mut out = String::with_capacity(length);
        let mut buf = [0u8; 1];
        while out.len() < length {
            rng.fill_bytes(&mut buf);
            let idx = (buf[0] as usize) % ALPHABET.len();
            // Rejection sampling to avoid modulo bias (62 * 4 = 248)
            if buf[0] < 248 {
                out.push(ALPHABET[idx] as char);
            }
        }
        out
    }

    pub fn reset_password_file(&self) -> std::io::Result<String> {
        if self.password_file.exists() {
            fs::remove_file(&self.password_file)?;
        }
        self.reset_cache();
        Ok(self.initialize())
    }
}

/// Thread-safe sliding-window in-memory IP rate limiter.
pub struct InMemoryRateLimiter {
    max_keys: usize,
    records: Mutex<HashMap<(String, String), VecDeque<f64>>>,
}

impl InMemoryRateLimiter {
    pub fn new(max_keys: usize) -> Self {
        Self {
            max_keys,
            records: Mutex::new(HashMap::new()),
        }
    }

    pub fn allow(&self, scope: &str, key: &str, limit: usize, window_seconds: u64) -> bool {
        let now = now_unix_secs();
        let cutoff = now - (window_seconds as f64);
        let bucket_key = (scope.to_string(), key.to_string());

        let mut records = self.records.lock().expect("rate limiter lock poisoned");
        if records.len() > self.max_keys {
            records.retain(|_, dq| {
                while dq.front().is_some_and(|&t| t <= cutoff) {
                    dq.pop_front();
                }
                !dq.is_empty()
            });
            if records.len() > self.max_keys {
                let excess = records.len() - self.max_keys;
                let keys_to_remove: Vec<_> = records.keys().take(excess).cloned().collect();
                for k in keys_to_remove {
                    records.remove(&k);
                }
            }
        }

        let dq = records.entry(bucket_key).or_default();
        while dq.front().is_some_and(|&t| t <= cutoff) {
            dq.pop_front();
        }
        if dq.len() >= limit {
            return false;
        }
        dq.push_back(now);
        true
    }

    pub fn reset(&self) {
        let mut records = self.records.lock().expect("rate limiter lock poisoned");
        records.clear();
    }
}

/// Extract client IP from Cloudflare / X-Forwarded-For / socket address.
pub fn get_real_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    if let Some(cf) = headers
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return cf.chars().take(64).collect();
    }
    if let Some(xff) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return xff.chars().take(64).collect();
    }
    if let Some(addr) = peer {
        return addr.ip().to_string();
    }
    "unknown".to_string()
}

pub fn is_cookie_secure(headers: &HeaderMap, uri: &Uri, cfg_value: &str) -> bool {
    match cfg_value {
        "1" | "true" | "yes" => return true,
        "0" | "false" | "no" => return false,
        _ => {}
    }
    let forwarded_https = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    forwarded_https || uri.scheme_str() == Some("https")
}

/// Extract session token from Authorization Bearer, query params (`access_token`/`access_hash`), or cookies.
pub fn extract_session_token(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if auth.len() > 7 && auth[..7].eq_ignore_ascii_case("bearer ") {
            let tok = auth[7..].trim();
            if !tok.is_empty() {
                return Some(tok.to_string());
            }
        }
    }

    if let Some(query) = uri.query() {
        let mut access_token: Option<String> = None;
        let mut access_hash: Option<String> = None;
        for (k, v) in form_urlencoded::parse(query.as_bytes()) {
            let val = v.trim();
            if val.is_empty() {
                continue;
            }
            if k == "access_token" && access_token.is_none() {
                access_token = Some(val.to_string());
            } else if k == "access_hash" && access_hash.is_none() {
                access_hash = Some(val.to_string());
            }
        }
        if let Some(tok) = access_token.or(access_hash) {
            return Some(tok);
        }
    }

    let mut session_cookie: Option<String> = None;
    let mut legacy_cookie: Option<String> = None;
    for cookie_hdr in headers.get_all(header::COOKIE) {
        if let Ok(cookie_str) = cookie_hdr.to_str() {
            for part in cookie_str.split(';') {
                if let Some((k, v)) = part.split_once('=') {
                    let key = k.trim();
                    let val = v.trim();
                    if val.is_empty() {
                        continue;
                    }
                    if key == SESSION_COOKIE_NAME && session_cookie.is_none() {
                        session_cookie = Some(val.to_string());
                    } else if key == LEGACY_COOKIE_NAME && legacy_cookie.is_none() {
                        legacy_cookie = Some(val.to_string());
                    }
                }
            }
        }
    }
    session_cookie.or(legacy_cookie)
}

pub fn build_session_cookie_header(token: &str, max_age: u64, secure: bool) -> String {
    let mut s = format!(
        "{SESSION_COOKIE_NAME}={token}; Max-Age={max_age}; Path=/; HttpOnly; SameSite=Lax"
    );
    if secure {
        s.push_str("; Secure");
    }
    s
}

pub fn build_delete_cookie_header(name: &str) -> String {
    format!("{name}=; Max-Age=0; Path=/; HttpOnly; SameSite=Lax")
}
