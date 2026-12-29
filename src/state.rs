use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use reqwest::Client;
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tracing::{info, warn};
use uuid::Uuid;

use crate::auth::{now_unix_secs, AccessPasswordManager, InMemoryRateLimiter};
use crate::bili::{BiliClient, BiliCookieStore, BiliResolvedStream};
use crate::config::AppConfig;
use crate::danmaku::DanmakuCache;
use crate::db::DatabaseManager;
use crate::ncm::{CookieStore, NcmClient};
use crate::video::VideoGenerator;

const MAX_CACHE_ENTRIES: usize = 10_000;
const IP_SESSION_TTL_SECS: f64 = 600.0; // 10 minutes
const USER_BINDING_TTL_SECS: f64 = 24.0 * 3600.0; // 24 hours
const AUDIO_URL_CACHE_TTL_SECS: f64 = 180.0; // 3 minutes (well within 20-30m CDN token lifetime)
const MAX_AUDIO_URL_CACHE_ENTRIES: usize = 2_000;
const MAX_BILI_STREAM_CACHE_ENTRIES: usize = 1_000;
const BILI_STREAM_EXPIRY_MARGIN_SECS: f64 = 30.0;
const AUDIO_REMUX_EVICT_GRACE_SECS: u64 = 60;
const MAX_COVER_CACHE_BYTES: usize = 30 * 1024 * 1024; // 30 MB
const MAX_COVER_CACHE_ENTRIES: usize = 300;
const COVER_CACHE_TTL_SECS: f64 = 6.0 * 3600.0; // 6 hours

#[derive(Debug, Clone)]
struct CoverCacheEntry {
    bytes: Bytes,
    content_type: String,
    updated_at: f64,
    last_access_seq: u64,
}

struct CoverCacheInner {
    entries: HashMap<String, CoverCacheEntry>,
    total_bytes: usize,
    access_seq: u64,
}

/// 30 MB RAM LRU cover image cache with 6-hour TTL and per-key single-flight deduplication.
/// Supports both NCM `song_id` keys and arbitrary URL keys (e.g., Bilibili `pic_url`).
pub struct CoverCache {
    inner: Mutex<CoverCacheInner>,
    flight_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl CoverCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(CoverCacheInner {
                entries: HashMap::new(),
                total_bytes: 0,
                access_seq: 0,
            }),
            flight_locks: Mutex::new(HashMap::new()),
        }
    }

    fn song_key(song_id: i64) -> String {
        format!("ncm:{song_id}")
    }

    fn prune_expired_locked(inner: &mut CoverCacheInner, now: f64) {
        let mut removed_bytes = 0usize;
        inner.entries.retain(|_, v| {
            let keep = (now - v.updated_at) <= COVER_CACHE_TTL_SECS;
            if !keep {
                removed_bytes = removed_bytes.saturating_add(v.bytes.len());
            }
            keep
        });
        inner.total_bytes = inner.total_bytes.saturating_sub(removed_bytes);
    }

    pub fn get_by_key(&self, key: &str) -> Option<(Bytes, String, f64)> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("cover cache lock poisoned");
        let expired = inner
            .entries
            .get(key)
            .is_some_and(|e| (now - e.updated_at) > COVER_CACHE_TTL_SECS);
        if expired {
            if let Some(old) = inner.entries.remove(key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(old.bytes.len());
            }
            return None;
        }
        inner.access_seq = inner.access_seq.wrapping_add(1);
        let seq = inner.access_seq;
        let entry = inner.entries.get_mut(key)?;
        entry.last_access_seq = seq;
        Some((entry.bytes.clone(), entry.content_type.clone(), entry.updated_at))
    }

    pub fn get(&self, song_id: i64) -> Option<(Bytes, String, f64)> {
        self.get_by_key(&Self::song_key(song_id))
    }

    pub fn set_by_key(&self, key: String, bytes: Bytes, content_type: String) {
        let now = now_unix_secs();
        let new_len = bytes.len();
        let mut inner = self.inner.lock().expect("cover cache lock poisoned");
        Self::prune_expired_locked(&mut inner, now);

        if let Some(old) = inner.entries.remove(&key) {
            inner.total_bytes = inner.total_bytes.saturating_sub(old.bytes.len());
        }
        if new_len > MAX_COVER_CACHE_BYTES {
            return;
        }

        while inner.entries.len() >= MAX_COVER_CACHE_ENTRIES
            || inner.total_bytes.saturating_add(new_len) > MAX_COVER_CACHE_BYTES
        {
            let Some(victim_key) = inner
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_access_seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(victim) = inner.entries.remove(&victim_key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(victim.bytes.len());
            }
        }

        inner.access_seq = inner.access_seq.wrapping_add(1);
        let seq = inner.access_seq;
        inner.entries.insert(
            key,
            CoverCacheEntry {
                bytes,
                content_type,
                updated_at: now,
                last_access_seq: seq,
            },
        );
        inner.total_bytes = inner.total_bytes.saturating_add(new_len);
    }

    pub fn set(&self, song_id: i64, bytes: Bytes, content_type: String) {
        self.set_by_key(Self::song_key(song_id), bytes, content_type);
    }

    pub fn invalidate_by_key(&self, key: &str) {
        let mut inner = self.inner.lock().expect("cover cache lock poisoned");
        if let Some(old) = inner.entries.remove(key) {
            inner.total_bytes = inner.total_bytes.saturating_sub(old.bytes.len());
        }
    }

    pub fn invalidate(&self, song_id: i64) {
        self.invalidate_by_key(&Self::song_key(song_id));
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock().expect("cover cache lock poisoned");
        inner.entries.clear();
        inner.total_bytes = 0;
    }

    pub fn stats(&self) -> (usize, usize) {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("cover cache lock poisoned");
        Self::prune_expired_locked(&mut inner, now);
        (inner.entries.len(), inner.total_bytes)
    }

    pub fn acquire_flight_lock_by_key(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.flight_locks.lock().expect("cover flight lock poisoned");
        guard
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub fn release_flight_lock_by_key(&self, key: &str, lock: Arc<AsyncMutex<()>>) {
        let mut guard = self.flight_locks.lock().expect("cover flight lock poisoned");
        if let Some(existing) = guard.get(key) {
            if Arc::ptr_eq(existing, &lock) && Arc::strong_count(&lock) <= 2 {
                guard.remove(key);
            }
        }
    }

    pub fn acquire_flight_lock(&self, song_id: i64) -> Arc<AsyncMutex<()>> {
        self.acquire_flight_lock_by_key(&Self::song_key(song_id))
    }

    pub fn release_flight_lock(&self, song_id: i64, lock: Arc<AsyncMutex<()>>) {
        self.release_flight_lock_by_key(&Self::song_key(song_id), lock);
    }
}

impl Default for CoverCache {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct CachedAudioUrl {
    pub url: String,
    pub is_flac: bool,
    pub updated_at: f64,
}

pub struct AudioUrlCache {
    entries: Mutex<HashMap<String, CachedAudioUrl>>,
    flight_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl AudioUrlCache {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            flight_locks: Mutex::new(HashMap::new()),
        }
    }

    fn prune_locked(map: &mut HashMap<String, CachedAudioUrl>, now: f64) {
        map.retain(|_, v| (now - v.updated_at) <= AUDIO_URL_CACHE_TTL_SECS);
        if map.len() > MAX_AUDIO_URL_CACHE_ENTRIES {
            let mut items: Vec<(String, f64)> =
                map.iter().map(|(k, v)| (k.clone(), v.updated_at)).collect();
            items.sort_by(|a, b| a.1.total_cmp(&b.1));
            let excess = map.len() - MAX_AUDIO_URL_CACHE_ENTRIES;
            for (k, _) in items.into_iter().take(excess) {
                map.remove(&k);
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<CachedAudioUrl> {
        let now = now_unix_secs();
        let mut guard = self.entries.lock().expect("audio url cache lock poisoned");
        let entry = guard.get(key)?.clone();
        if (now - entry.updated_at) > AUDIO_URL_CACHE_TTL_SECS {
            guard.remove(key);
            return None;
        }
        Some(entry)
    }

    pub fn set(&self, key: String, url: String, is_flac: bool) {
        let now = now_unix_secs();
        let mut guard = self.entries.lock().expect("audio url cache lock poisoned");
        Self::prune_locked(&mut guard, now);
        guard.insert(
            key,
            CachedAudioUrl {
                url,
                is_flac,
                updated_at: now,
            },
        );
    }

    pub fn invalidate(&self, key: &str) {
        let mut guard = self.entries.lock().expect("audio url cache lock poisoned");
        guard.remove(key);
    }

    pub fn clear(&self) {
        let mut guard = self.entries.lock().expect("audio url cache lock poisoned");
        guard.clear();
    }

    pub fn acquire_flight_lock(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.flight_locks.lock().expect("audio url flight lock poisoned");
        guard
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub fn release_flight_lock(&self, key: &str, lock: Arc<AsyncMutex<()>>) {
        let mut guard = self.flight_locks.lock().expect("audio url flight lock poisoned");
        if let Some(existing) = guard.get(key) {
            // Only remove when map entry + caller's Arc are the sole references (no queued waiters)
            if Arc::ptr_eq(existing, &lock) && Arc::strong_count(&lock) <= 2 {
                guard.remove(key);
            }
        }
    }
}

impl Default for AudioUrlCache {
    fn default() -> Self {
        Self::new()
    }
}

/// In-memory Bilibili resolved MP4 stream cache (`"{bvid}:{cid}:{qn}:{logged_in}" -> BiliResolvedStream`)
/// with max 1,000 entries, per-key single-flight locks, and `expires_at - 30s` safety margin.
pub struct BiliStreamCache {
    entries: Mutex<HashMap<String, BiliResolvedStream>>,
    flight_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl BiliStreamCache {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            flight_locks: Mutex::new(HashMap::new()),
        }
    }

    fn prune_locked(map: &mut HashMap<String, BiliResolvedStream>, now: f64) {
        map.retain(|_, v| now < (v.expires_at - BILI_STREAM_EXPIRY_MARGIN_SECS));
        if map.len() > MAX_BILI_STREAM_CACHE_ENTRIES {
            let mut items: Vec<(String, f64)> =
                map.iter().map(|(k, v)| (k.clone(), v.expires_at)).collect();
            items.sort_by(|a, b| a.1.total_cmp(&b.1));
            let excess = map.len() - MAX_BILI_STREAM_CACHE_ENTRIES;
            for (k, _) in items.into_iter().take(excess) {
                map.remove(&k);
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<BiliResolvedStream> {
        let now = now_unix_secs();
        let mut guard = self.entries.lock().expect("bili stream cache lock poisoned");
        let entry = guard.get(key)?.clone();
        if now >= (entry.expires_at - BILI_STREAM_EXPIRY_MARGIN_SECS) {
            guard.remove(key);
            return None;
        }
        Some(entry)
    }

    pub fn set(&self, key: String, stream: BiliResolvedStream) {
        let now = now_unix_secs();
        let mut guard = self.entries.lock().expect("bili stream cache lock poisoned");
        Self::prune_locked(&mut guard, now);
        guard.insert(key, stream);
    }

    pub fn invalidate(&self, key: &str) {
        let mut guard = self.entries.lock().expect("bili stream cache lock poisoned");
        guard.remove(key);
    }

    pub fn clear(&self) {
        let mut guard = self.entries.lock().expect("bili stream cache lock poisoned");
        guard.clear();
    }

    pub fn acquire_flight_lock(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self
            .flight_locks
            .lock()
            .expect("bili stream flight lock poisoned");
        guard
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub fn release_flight_lock(&self, key: &str, lock: Arc<AsyncMutex<()>>) {
        let mut guard = self
            .flight_locks
            .lock()
            .expect("bili stream flight lock poisoned");
        if let Some(existing) = guard.get(key) {
            if Arc::ptr_eq(existing, &lock) && Arc::strong_count(&lock) <= 2 {
                guard.remove(key);
            }
        }
    }
}

impl Default for BiliStreamCache {
    fn default() -> Self {
        Self::new()
    }
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(p);
        }
    }
}

/// Lossless FLAC -> MP4 (`-c:a copy -movflags +faststart`) disk cache with global concurrency
/// semaphore, per-key single-flight locks, drop-safe temp cleanup, and LRU eviction.
pub struct AudioRemuxCache {
    cache_dir: PathBuf,
    max_size_mb: u64,
    semaphore: Arc<Semaphore>,
    flight_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl AudioRemuxCache {
    pub fn new(cache_dir: PathBuf, max_size_mb: u64, max_workers: usize) -> Self {
        let _ = fs::create_dir_all(&cache_dir);
        // Clean up any leftover `.tmp.mp4` files from a prior hard crash
        if let Ok(entries) = fs::read_dir(&cache_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".tmp.mp4"))
                {
                    let _ = fs::remove_file(p);
                }
            }
        }
        Self {
            cache_dir,
            max_size_mb: max_size_mb.max(64),
            semaphore: Arc::new(Semaphore::new(max_workers.max(1))),
            flight_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_valid_key(key: &str) -> bool {
        let Some((id_part, lvl_part)) = key.split_once('_') else {
            return false;
        };
        !id_part.is_empty()
            && id_part.len() <= 20
            && id_part.chars().all(|c| c.is_ascii_digit())
            && !lvl_part.is_empty()
            && lvl_part.len() <= 20
            && lvl_part.chars().all(|c| c.is_ascii_lowercase())
    }

    pub fn parse_key(key: &str) -> Option<(i64, String)> {
        if !Self::is_valid_key(key) {
            return None;
        }
        let (id_part, lvl_part) = key.split_once('_')?;
        let id = id_part.parse::<i64>().ok()?;
        Some((id, lvl_part.to_string()))
    }

    fn cache_path(&self, key: &str) -> PathBuf {
        self.cache_dir.join(format!("{key}.mp4"))
    }

    pub fn get_cached(&self, key: &str) -> Option<PathBuf> {
        if !Self::is_valid_key(key) {
            return None;
        }
        let path = self.cache_path(key);
        let meta = fs::metadata(&path).ok()?;
        if !meta.is_file() || meta.len() < 16 * 1024 {
            return None;
        }
        // Only touch mtime if stale (>60s) to avoid write-opening the file on every Range request
        let needs_touch = meta
            .modified()
            .ok()
            .and_then(|m| SystemTime::now().duration_since(m).ok())
            .is_none_or(|age| age.as_secs() >= AUDIO_REMUX_EVICT_GRACE_SECS);
        if needs_touch {
            if let Ok(f) = fs::OpenOptions::new().write(true).open(&path) {
                let _ = f.set_modified(SystemTime::now());
            }
        }
        Some(path)
    }

    fn acquire_flight_lock(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.flight_locks.lock().expect("audio remux lock poisoned");
        guard
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    fn release_flight_lock(&self, key: &str, lock: Arc<AsyncMutex<()>>) {
        let mut guard = self.flight_locks.lock().expect("audio remux lock poisoned");
        if let Some(existing) = guard.get(key) {
            if Arc::ptr_eq(existing, &lock) && Arc::strong_count(&lock) <= 2 {
                guard.remove(key);
            }
        }
    }

    fn enforce_quota(&self, keep: Option<&Path>) {
        let limit_bytes = self.max_size_mb * 1024 * 1024;
        let Ok(entries) = fs::read_dir(&self.cache_dir) else {
            return;
        };
        let now = SystemTime::now();
        let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total_bytes: u64 = 0;
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // Never count or delete in-flight `.tmp.mp4` remux outputs!
            if name.ends_with(".tmp.mp4") || !name.ends_with(".mp4") {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                let len = meta.len();
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                total_bytes = total_bytes.saturating_add(len);
                files.push((p, len, mtime));
            }
        }
        if total_bytes <= limit_bytes {
            return;
        }
        files.sort_by_key(|(_, _, mtime)| *mtime);
        for (p, len, mtime) in files {
            if total_bytes <= limit_bytes {
                break;
            }
            if keep.is_some_and(|k| k == p) {
                continue;
            }
            // Protect recently-accessed files within grace window from mid-redirect eviction
            if let Ok(age) = now.duration_since(mtime) {
                if age.as_secs() < AUDIO_REMUX_EVICT_GRACE_SECS {
                    continue;
                }
            }
            if fs::remove_file(&p).is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
            }
        }
    }

    pub async fn get_or_remux_flac_to_mp4(&self, key: &str, source_url: &str) -> Option<PathBuf> {
        if !Self::is_valid_key(key) {
            return None;
        }
        if let Some(hit) = self.get_cached(key) {
            return Some(hit);
        }

        let lock = self.acquire_flight_lock(key);
        let result = async {
            let _guard = lock.lock().await;

            if let Some(hit) = self.get_cached(key) {
                return Some(hit);
            }

            // Cap concurrent ffmpeg remux processes to protect low-RAM VPS
            let _permit = match tokio::time::timeout(
                Duration::from_secs(20),
                self.semaphore.clone().acquire_owned(),
            )
            .await
            {
                Ok(Ok(p)) => p,
                _ => {
                    warn!("FLAC-in-MP4 remux skipped for {key}: worker queue busy");
                    return None;
                }
            };

            let _ = fs::create_dir_all(&self.cache_dir);
            let final_path = self.cache_path(key);
            let tmp_path = self
                .cache_dir
                .join(format!("{key}.{}.tmp.mp4", Uuid::new_v4().simple()));
            let mut tmp_guard = TempFileGuard::new(tmp_path.clone());

            let ffmpeg_bin = VideoGenerator::ffmpeg_path();
            let mut cmd = Command::new(&ffmpeg_bin);
            cmd.args([
                "-y",
                "-v",
                "error",
                "-user_agent",
                "Mozilla/5.0",
                "-i",
                source_url,
                "-vn",
                "-c:a",
                "copy",
                "-strict",
                "-2",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
            ])
            .arg(&tmp_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
            for key_env in ["LD_PRELOAD", "CONDA_PREFIX", "CONDA_DEFAULT_ENV"] {
                cmd.env_remove(key_env);
            }

            let status = tokio::time::timeout(Duration::from_secs(25), cmd.output()).await;

            match status {
                Ok(Ok(out)) if out.status.success() => {
                    let valid_size = fs::metadata(&tmp_path)
                        .map(|m| m.is_file() && m.len() >= 16 * 1024)
                        .unwrap_or(false);
                    if valid_size && fs::rename(&tmp_path, &final_path).is_ok() {
                        tmp_guard.disarm();
                        info!("Remuxed lossless FLAC-in-MP4 cache ready: {key}");
                        self.enforce_quota(Some(&final_path));
                        return Some(final_path);
                    }
                    warn!("FLAC-in-MP4 remux produced invalid file for {key}");
                    None
                }
                Ok(Ok(out)) => {
                    let err_msg = String::from_utf8_lossy(&out.stderr);
                    warn!("FLAC-in-MP4 remux failed for {key}: {}", err_msg.trim());
                    None
                }
                Ok(Err(e)) => {
                    warn!("Failed to spawn ffmpeg for FLAC-in-MP4 remux ({key}): {e}");
                    None
                }
                Err(_) => {
                    warn!("FLAC-in-MP4 remux timed out for {key}");
                    None
                }
            }
        }
        .await;

        self.release_flight_lock(key, lock);
        result
    }
}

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
    pub audio_urls: AudioUrlCache,
    pub bili_streams: BiliStreamCache,
    pub audio_remux: AudioRemuxCache,
    pub cover_cache: CoverCache,
    pub danmaku_cache: DanmakuCache,
    pub vrc_rooms: Arc<crate::vrc_room::VrcRoomManager>,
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
        let vrc_rooms = Arc::new(crate::vrc_room::VrcRoomManager::new(&db));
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
        let ncm_client = NcmClient::with_options(
            http.clone(),
            config.ncm_api_base_url.clone(),
            config.ncm_real_ip.clone(),
            config.kugou_search_url.clone(),
            config.kuwo_search_url.clone(),
        );
        let bili_cookies = BiliCookieStore::new(config.bili_cookie_file());
        let bili_client = BiliClient::new(
            http.clone(),
            config.bili_api_base_url.clone(),
            config.bili_passport_base_url.clone(),
            config.b23_test_origin.clone(),
        );
        let audio_remux = AudioRemuxCache::new(
            config.audio_cache_dir(),
            config.audio_cache_max_size_mb,
            config.audio_remux_max_workers,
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
            audio_urls: AudioUrlCache::new(),
            bili_streams: BiliStreamCache::new(),
            audio_remux,
            cover_cache: CoverCache::new(),
            danmaku_cache: DanmakuCache::new(),
            vrc_rooms,
            video_gen,
        }))
    }
}
