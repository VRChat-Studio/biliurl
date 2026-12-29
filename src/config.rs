use std::env;
use std::path::PathBuf;
use std::sync::OnceLock;
use regex::Regex;

/// Allowed audio quality levels (whitelist to prevent path traversal / injection).
pub const ALLOWED_AUDIO_LEVELS: &[&str] = &[
    "standard",
    "higher",
    "exhigh",
    "lossless",
    "hires",
    "jyeffect",
    "sky",
    "jymaster",
];

pub const DEFAULT_PBKDF2_ITERATIONS: u32 = 200_000;
pub const LEGACY_ACCESS_PASSWORD_SALT: &str = "ncm_secure_salt_2024";
pub const DEFAULT_BILI_QUALITY: i32 = 64;
pub const DEFAULT_LYRICS_PRIMARY_URL: &str = "https://lyrics.0061226.xyz/api/lyric";
pub const DEFAULT_BILI_API_BASE_URL: &str = "https://api.bilibili.com";
pub const DEFAULT_BILI_PASSPORT_BASE_URL: &str = "https://passport.bilibili.com";
pub const DEFAULT_NCM_REAL_IP: &str = "116.25.146.177";
pub const DEFAULT_KUGOU_SEARCH_URL: &str = "http://mobilecdn.kugou.com/api/v3/search/song";
pub const DEFAULT_KUWO_SEARCH_URL: &str = "http://search.kuwo.cn/r.s";

pub fn gpu_device_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/dev/dri/renderD\d+$").expect("valid GPU_DEVICE_PATTERN"))
}

pub fn is_valid_audio_level(level: &str) -> bool {
    ALLOWED_AUDIO_LEVELS.contains(&level)
}

pub fn is_valid_gpu_device(device: &str) -> bool {
    gpu_device_regex().is_match(device)
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub host: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub dev_mode: bool,
    pub ncm_cookie_secure: String,
    pub ncm_api_base_url: String,
    pub ncm_real_ip: Option<String>,
    pub kugou_search_url: String,
    pub kuwo_search_url: String,
    pub lyrics_primary_url: String,
    pub lyrics_retry_backoff_ms: u64,
    pub bili_api_base_url: String,
    pub bili_passport_base_url: String,
    /// Optional test-only redirect target for b23.tv resolution (only used after validating host is b23.tv).
    pub b23_test_origin: Option<String>,
    pub ncm_access_password: Option<String>,
    pub pbkdf2_iterations: u32,
    pub legacy_access_password_salt: String,
    pub session_ttl_seconds: u64,
    pub video_cache_max_size_mb: u64,
    pub audio_cache_max_size_mb: u64,
    pub video_max_workers: usize,
    pub audio_remux_max_workers: usize,
    pub enable_video_synthesis: bool,
}

impl AppConfig {
    pub fn from_env() -> Self {
        let host = env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
        let port = env::var("PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(7997);

        let data_dir = env::var("DATA_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let dev_mode = matches!(
            env::var("DEV_MODE")
                .unwrap_or_else(|_| "false".to_string())
                .trim()
                .to_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        );

        let ncm_cookie_secure = env::var("NCM_COOKIE_SECURE")
            .unwrap_or_default()
            .trim()
            .to_lowercase();

        let raw_api_base = env::var("NCM_API_BASE_URL")
            .unwrap_or_else(|_| "http://localhost:3002/".to_string())
            .trim()
            .to_string();
        let ncm_api_base_url = if raw_api_base.ends_with('/') {
            raw_api_base
        } else {
            format!("{raw_api_base}/")
        };

        let ncm_real_ip = match env::var("NCM_REAL_IP") {
            Ok(v) => {
                let trimmed = v.trim();
                if trimmed.is_empty()
                    || matches!(
                        trimmed.to_ascii_lowercase().as_str(),
                        "0" | "false" | "off" | "none"
                    )
                {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            Err(_) => Some(DEFAULT_NCM_REAL_IP.to_string()),
        };

        let kugou_search_url = env::var("KUGOU_SEARCH_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| DEFAULT_KUGOU_SEARCH_URL.to_string());

        let kuwo_search_url = env::var("KUWO_SEARCH_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| DEFAULT_KUWO_SEARCH_URL.to_string());

        let lyrics_primary_url = env::var("LYRICS_PRIMARY_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_LYRICS_PRIMARY_URL.to_string());

        let bili_api_base_url = env::var("BILI_API_BASE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim_end_matches('/').to_string())
            .unwrap_or_else(|| DEFAULT_BILI_API_BASE_URL.to_string());

        let bili_passport_base_url = env::var("BILI_PASSPORT_BASE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim_end_matches('/').to_string())
            .unwrap_or_else(|| DEFAULT_BILI_PASSPORT_BASE_URL.to_string());

        let ncm_access_password = env::var("NCM_ACCESS_PASSWORD")
            .ok()
            .filter(|s| !s.trim().is_empty());

        let session_ttl_seconds = env::var("SESSION_TTL_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(30 * 24 * 60 * 60);

        let video_cache_max_size_mb = env::var("VIDEO_CACHE_MAX_SIZE_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(2048);

        let audio_cache_max_size_mb = env::var("AUDIO_CACHE_MAX_SIZE_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(2048);

        let default_workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 2);
        let video_max_workers = env::var("VIDEO_MAX_WORKERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(default_workers)
            .max(1);

        let audio_remux_max_workers = env::var("AUDIO_REMUX_MAX_WORKERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(2)
            .max(1);

        let enable_video_synthesis = !matches!(
            env::var("ENABLE_VIDEO_SYNTHESIS")
                .unwrap_or_else(|_| "true".to_string())
                .trim()
                .to_lowercase()
                .as_str(),
            "0" | "false" | "no" | "off"
        );

        let lyrics_retry_backoff_ms = env::var("LYRICS_RETRY_BACKOFF_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(800);

        Self {
            host,
            port,
            data_dir,
            dev_mode,
            ncm_cookie_secure,
            ncm_api_base_url,
            ncm_real_ip,
            kugou_search_url,
            kuwo_search_url,
            lyrics_primary_url,
            lyrics_retry_backoff_ms,
            bili_api_base_url,
            bili_passport_base_url,
            b23_test_origin: None,
            ncm_access_password,
            pbkdf2_iterations: DEFAULT_PBKDF2_ITERATIONS,
            legacy_access_password_salt: LEGACY_ACCESS_PASSWORD_SALT.to_string(),
            session_ttl_seconds,
            video_cache_max_size_mb,
            audio_cache_max_size_mb,
            video_max_workers,
            audio_remux_max_workers,
            enable_video_synthesis,
        }
    }

    pub fn cookie_file(&self) -> PathBuf {
        self.data_dir.join("cookie.json")
    }

    pub fn guest_cookie_file(&self) -> PathBuf {
        self.data_dir.join("cookie-guest.json")
    }

    pub fn access_password_file(&self) -> PathBuf {
        self.data_dir.join("access_password.json")
    }

    pub fn bili_cookie_file(&self) -> PathBuf {
        self.data_dir.join("bili_cookie.json")
    }

    pub fn cache_db_file(&self) -> PathBuf {
        self.data_dir.join("cache.db")
    }

    pub fn video_cache_dir(&self) -> PathBuf {
        self.data_dir.join("video_cache")
    }

    pub fn audio_cache_dir(&self) -> PathBuf {
        self.data_dir.join("audio_cache")
    }
}
