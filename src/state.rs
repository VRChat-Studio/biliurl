use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Client;

use crate::auth::{now_unix_secs, AccessPasswordManager, InMemoryRateLimiter};
use crate::bili::{BiliClient, BiliCookieStore};
use crate::config::AppConfig;
use crate::db::DatabaseManager;
use crate::ncm::{CookieStore, NcmClient};
use crate::video::VideoGenerator;

const MAX_CACHE_ENTRIES: usize = 10_000;
const IP_SESSION_TTL_SECS: f64 = 600.0; // 10 minutes
const USER_BINDING_TTL_SECS: f64 = 24.0 * 3600.0; // 24 hours

#[derive(Debug, Clone)]
pub struct IpSessionEntry {
    pub song_id: i64,
    pub updated_at: f64,
}

#[derive(Debug, Clone)]
pub struct UserBindingEntry {
    pub song_id: String,
    pub mv: bool,
    pub updated_at: f64,
}

pub struct IpSessionCache {
    entries: Mutex<HashMap<String, IpSessionEntry>>,
}

impl IpSessionCache {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn prune_locked(map: &mut HashMap<String, IpSessionEntry>, now: f64) {
        map.retain(|_, v| (now - v.updated_at) <= IP_SESSION_TTL_SECS);
        if map.len() > MAX_CACHE_ENTRIES {
            let mut items: Vec<(String, f64)> =
                map.iter().map(|(k, v)| (k.clone(), v.updated_at)).collect();
            items.sort_by(|a, b| a.1.total_cmp(&b.1));
            let excess = map.len() - MAX_CACHE_ENTRIES;
            for (k, _) in items.into_iter().take(excess) {
                map.remove(&k);
            }
        }
    }

    pub fn set(&self, client_ip: &str, song_id: i64) {
        let now = now_unix_secs();
        let mut guard = self.entries.lock().expect("ip session lock poisoned");
        Self::prune_locked(&mut guard, now);
        guard.insert(
            client_ip.to_string(),
            IpSessionEntry {
                song_id,
                updated_at: now,
            },
        );
    }

    pub fn get(&self, client_ip: &str) -> Option<i64> {
        let now = now_unix_secs();
        let mut guard = self.entries.lock().expect("ip session lock poisoned");
        let entry = guard.get(client_ip)?.clone();
        if (now - entry.updated_at) > IP_SESSION_TTL_SECS {
            guard.remove(client_ip);
            return None;
        }
        Some(entry.song_id)
    }

    pub fn clear(&self, client_ip: &str) {
        let mut guard = self.entries.lock().expect("ip session lock poisoned");
        guard.remove(client_ip);
    }

    pub fn clear_all(&self) {
        let mut guard = self.entries.lock().expect("ip session lock poisoned");
        guard.clear();
    }

    pub fn contains(&self, client_ip: &str) -> bool {
        self.get(client_ip).is_some()
    }
}

impl Default for IpSessionCache {
    fn default() -> Self {
        Self::new()
    }
}

pub struct UserBindingCache {
    entries: Mutex<HashMap<String, UserBindingEntry>>,
}

impl UserBindingCache {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn prune_locked(map: &mut HashMap<String, UserBindingEntry>, now: f64) {
        map.retain(|_, v| (now - v.updated_at) <= USER_BINDING_TTL_SECS);
        if map.len() > MAX_CACHE_ENTRIES {
            let mut items: Vec<(String, f64)> =
                map.iter().map(|(k, v)| (k.clone(), v.updated_at)).collect();
            items.sort_by(|a, b| a.1.total_cmp(&b.1));
            let excess = map.len() - MAX_CACHE_ENTRIES;
            for (k, _) in items.into_iter().take(excess) {
                map.remove(&k);
            }
        }
    }

    pub fn set(&self, user: &str, song_id: String, mv: bool) {
        let now = now_unix_secs();
        let mut guard = self.entries.lock().expect("user binding lock poisoned");
        Self::prune_locked(&mut guard, now);
        guard.insert(
            user.to_string(),
            UserBindingEntry {
                song_id,
                mv,
                updated_at: now,
            },
        );
    }

    pub fn get(&self, user: &str) -> Option<UserBindingEntry> {
        let now = now_unix_secs();
        let mut guard = self.entries.lock().expect("user binding lock poisoned");
        let entry = guard.get(user)?.clone();
        if (now - entry.updated_at) > USER_BINDING_TTL_SECS {
            guard.remove(user);
            return None;
        }
        Some(entry)
    }

    pub fn delete(&self, user: &str) -> bool {
        let mut guard = self.entries.lock().expect("user binding lock poisoned");
        guard.remove(user).is_some()
    }

    pub fn clear_all(&self) {
        let mut guard = self.entries.lock().expect("user binding lock poisoned");
        guard.clear();
    }
}

impl Default for UserBindingCache {
    fn default() -> Self {
        Self::new()
    }
}

pub struct AppState {
    pub config: AppConfig,
    pub http: Client,
    pub db: DatabaseManager,
    pub auth: AccessPasswordManager,
    pub rate_limiter: InMemoryRateLimiter,
    pub ncm_cookies: CookieStore,
    pub ncm_client: NcmClient,
    pub bili_cookies: BiliCookieStore,
    pub bili_client: BiliClient,
    pub ip_sessions: IpSessionCache,
    pub user_bindings: UserBindingCache,
    pub video_gen: VideoGenerator,
}

impl AppState {
    pub fn new(config: AppConfig) -> Result<Arc<Self>, Box<dyn std::error::Error + Send + Sync>> {
        std::fs::create_dir_all(&config.data_dir)?;

        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?;

        let db = DatabaseManager::new(config.cache_db_file())?;
        let auth = AccessPasswordManager::new(
            config.access_password_file(),
            config.pbkdf2_iterations,
            config.legacy_access_password_salt.clone(),
            config.ncm_access_password.clone(),
            config.session_ttl_seconds,
        );
        auth.initialize();

        let rate_limiter = InMemoryRateLimiter::new(MAX_CACHE_ENTRIES);
        let ncm_cookies = CookieStore::new(config.cookie_file(), config.guest_cookie_file());
        let ncm_client = NcmClient::new(http.clone(), config.ncm_api_base_url.clone());
        let bili_cookies = BiliCookieStore::new(config.bili_cookie_file());
        let bili_client = BiliClient::new(
            http.clone(),
            config.bili_api_base_url.clone(),
            config.bili_passport_base_url.clone(),
            config.b23_test_origin.clone(),
        );
        let video_gen = VideoGenerator::new(
            config.video_cache_dir(),
            config.video_cache_max_size_mb,
            config.video_max_workers,
        );

        Ok(Arc::new(Self {
            config,
            http,
            db,
            auth,
            rate_limiter,
            ncm_cookies,
            ncm_client,
            bili_cookies,
            bili_client,
            ip_sessions: IpSessionCache::new(),
            user_bindings: UserBindingCache::new(),
            video_gen,
        }))
    }
}
