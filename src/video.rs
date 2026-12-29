use std::collections::HashMap;
use std::fs;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use image::imageops::FilterType;
use image::{ImageBuffer, Rgb};
use regex::Regex;
use reqwest::Client;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::io::ReaderStream;
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::{is_valid_audio_level, is_valid_gpu_device};

#[derive(Debug, Clone)]
pub struct EncoderConf {
    pub encoder: String,
    pub encoder_args: Vec<String>,
    pub vf_suffix: Option<String>,
    pub pre_args: Vec<String>,
    pub device: Option<String>,
}

#[derive(Debug)]
pub enum VideoError {
    InvalidInput(String),
    Timeout(String),
    Failed(String),
}

impl std::fmt::Display for VideoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VideoError::InvalidInput(s) | VideoError::Timeout(s) | VideoError::Failed(s) => {
                write!(f, "{s}")
            }
        }
    }
}

struct ExecutorStats {
    active_tasks: usize,
    total_submitted: u64,
    last_activity: Instant,
}

pub struct VideoGenerator {
    cache_dir: PathBuf,
    max_cache_size_mb: u64,
    max_workers: usize,
    semaphore: Arc<Semaphore>,
    stats: Mutex<ExecutorStats>,
    flight_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    encoder_cache: Mutex<HashMap<(bool, Option<String>), EncoderConf>>,
}

impl VideoGenerator {
    pub fn new(cache_dir: PathBuf, max_cache_size_mb: u64, max_workers: usize) -> Self {
        let workers = max_workers.max(1);
        Self {
            cache_dir,
            max_cache_size_mb: max_cache_size_mb.max(1),
            max_workers: workers,
            semaphore: Arc::new(Semaphore::new(workers)),
            stats: Mutex::new(ExecutorStats {
                active_tasks: 0,
                total_submitted: 0,
                last_activity: Instant::now(),
            }),
            flight_locks: Mutex::new(HashMap::new()),
            encoder_cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    pub fn max_cache_size_mb(&self) -> u64 {
        self.max_cache_size_mb
    }

    pub fn get_executor_status(&self) -> Value {
        let guard = self.stats.lock().expect("stats lock poisoned");
        let idle = (guard.last_activity.elapsed().as_secs_f64() * 100.0).round() / 100.0;
        json!({
            "max_workers": self.max_workers,
            "active_tasks": guard.active_tasks,
            "total_submitted": guard.total_submitted,
            "idle_seconds": idle,
        })
    }

    pub fn get_cache_info(&self) -> Value {
        if !self.cache_dir.exists() {
            return json!({
                "exists": false,
                "files": 0,
                "size_mb": 0,
                "quota_mb": self.max_cache_size_mb,
            });
        }
        let mut count = 0usize;
        let mut total_bytes = 0u64;
        if let Ok(entries) = fs::read_dir(&self.cache_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("mp4") {
                    count += 1;
                    total_bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
        }
        let size_mb = ((total_bytes as f64 / 1024.0 / 1024.0) * 100.0).round() / 100.0;
        json!({
            "exists": true,
            "files": count,
            "size_mb": size_mb,
            "quota_mb": self.max_cache_size_mb,
        })
    }

    pub fn clear_cache(&self) -> Result<Value, String> {
        if !self.cache_dir.exists() {
            return Ok(json!({"success": true, "message": "缓存目录不存在"}));
        }
        let mut count = 0usize;
        let mut total_bytes = 0u64;
        if let Ok(entries) = fs::read_dir(&self.cache_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("mp4") {
                    count += 1;
                    total_bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
        }
        fs::remove_dir_all(&self.cache_dir).map_err(|e| e.to_string())?;
        fs::create_dir_all(&self.cache_dir).map_err(|e| e.to_string())?;
        Ok(json!({
            "success": true,
            "message": format!("已清理 {} 个缓存文件，释放 {:.2} MB 空间", count, total_bytes as f64 / 1024.0 / 1024.0),
        }))
    }

    pub fn get_cache_key(song_id: i64, level: &str, with_lyrics: bool) -> Result<String, VideoError> {
        if !is_valid_audio_level(level) {
            return Err(VideoError::InvalidInput(format!("无效的音质等级: {level}")));
        }
        let suffix = if with_lyrics { "lyrics" } else { "simple" };
        Ok(format!("{song_id}_{level}_{suffix}"))
    }

    pub fn get_cached_video(
        &self,
        song_id: i64,
        level: &str,
        with_lyrics: bool,
    ) -> Result<Option<PathBuf>, VideoError> {
        let _ = fs::create_dir_all(&self.cache_dir);
        let key = Self::get_cache_key(song_id, level, with_lyrics)?;
        let cache_path = self.cache_dir.join(format!("{key}.mp4"));

        if cache_path.exists() {
            let size = fs::metadata(&cache_path).map(|m| m.len()).unwrap_or(0);
            if size > 1024 * 1024 {
                // Touch file modification time for LRU tracking
                if let Ok(f) = fs::OpenOptions::new().write(true).open(&cache_path) {
                    let _ = f.set_modified(SystemTime::now());
                }
                return Ok(Some(cache_path));
            }
            warn!("Corrupted/small cached video ({size} bytes), removing");
            let _ = fs::remove_file(&cache_path);
        }
        Ok(None)
    }

    pub fn enforce_cache_quota(&self, keep_path: Option<&Path>) {
        let max_bytes = self.max_cache_size_mb * 1024 * 1024;
        if !self.cache_dir.is_dir() {
            return;
        }
        let keep_canon = keep_path.and_then(|p| fs::canonicalize(p).ok());
        let now = SystemTime::now();
        let mut entries: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut total_size: u64 = 0;

        let Ok(read_dir) = fs::read_dir(&self.cache_dir) else {
            return;
        };
        for entry in read_dir.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if ext == "tmp" {
                if now.duration_since(mtime).unwrap_or_default() > Duration::from_secs(3600) {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if ext != "mp4" {
                continue;
            }
            let size = meta.len();
            total_size += size;
            entries.push((mtime, size, path));
        }

        if total_size <= max_bytes {
            return;
        }

        entries.sort_by_key(|(mtime, _, _)| *mtime);
        for (_, size, path) in entries {
            if total_size <= max_bytes {
                break;
            }
            if let Some(ref keep) = keep_canon {
                if fs::canonicalize(&path).ok().as_ref() == Some(keep) {
                    continue;
                }
            }
            if fs::remove_file(&path).is_ok() {
                total_size = total_size.saturating_sub(size);
                info!("Evicted LRU video cache entry: {:?}", path.file_name());
            }
        }
    }

    /// Escape path for FFmpeg `subtitles='...'` filter (Windows drive colons + special chars).
    pub fn escape_ffmpeg_subtitles_path(path: &str) -> String {
        path.replace('\\', "/")
            .replace(':', "\\:")
            .replace('\'', "\\'")
            .replace(',', "\\,")
            .replace('[', "\\[")
            .replace(']', "\\]")
    }

    pub fn parse_lrc(lrc_text: &str) -> Vec<(f64, String)> {
        if lrc_text.is_empty() {
            return Vec::new();
        }
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| Regex::new(r"\[(\d{2}):(\d{2})[\.:,](\d{2,3})\](.*)").unwrap());

        let mut lyrics = Vec::new();
        for line in lrc_text.split('\n') {
            if let Some(caps) = re.captures(line) {
                let m: f64 = caps[1].parse().unwrap_or(0.0);
                let s: f64 = caps[2].parse().unwrap_or(0.0);
                let ms_raw = &caps[3];
                let text = caps[4].trim();
                if text.is_empty() {
                    continue;
                }
                let ms_padded = format!("{ms_raw:0<3}");
                let ms: f64 = ms_padded[..3].parse().unwrap_or(0.0);
                let total_secs = m * 60.0 + s + ms / 1000.0;
                lyrics.push((total_secs, text.to_string()));
            }
        }
        lyrics
    }

    fn seconds_to_srt_time(seconds: f64) -> String {
        let total = seconds.max(0.0);
        let hours = (total / 3600.0).floor() as u64;
        let minutes = ((total % 3600.0) / 60.0).floor() as u64;
        let secs = (total % 60.0).floor() as u64;
        let millis = ((total % 1.0) * 1000.0) as u64;
        format!("{hours:02}:{minutes:02}:{secs:02},{millis:03}")
    }

    pub fn generate_lyrics_srt(
        lyrics: &[(f64, String)],
        translation_lyrics: Option<&[(f64, String)]>,
    ) -> String {
        if lyrics.is_empty() {
            return String::new();
        }

        let mut srt_lines = Vec::new();
        for (i, (time_sec, text)) in lyrics.iter().enumerate() {
            let end_time_sec = if i + 1 < lyrics.len() {
                lyrics[i + 1].0
            } else {
                time_sec + 5.0
            };
            let start_str = Self::seconds_to_srt_time(*time_sec);
            let end_str = Self::seconds_to_srt_time(end_time_sec);

            let translation = translation_lyrics.and_then(|tlist| {
                tlist
                    .iter()
                    .find(|(t_time, _)| (time_sec - t_time).abs() < 1.0)
                    .map(|(_, t_text)| t_text.as_str())
            });

            let full_text = match translation {
                Some(t) => format!("{text}\n{t}"),
                None => text.clone(),
            };
            srt_lines.push(format!("{}", i + 1));
            srt_lines.push(format!("{start_str} --> {end_str}"));
            srt_lines.push(full_text);
            srt_lines.push(String::new());
        }
        srt_lines.join("\n")
    }

    pub(crate) fn ffmpeg_path() -> &'static str {
        if cfg!(target_os = "linux") && Path::new("/usr/bin/ffmpeg").exists() {
            "/usr/bin/ffmpeg"
        } else {
            "ffmpeg"
        }
    }

    fn software_encoder_conf() -> EncoderConf {
        EncoderConf {
            encoder: "libx264".to_string(),
            encoder_args: vec![
                "-preset".to_string(),
                "fast".to_string(),
                "-crf".to_string(),
                "23".to_string(),
            ],
            vf_suffix: None,
            pre_args: Vec::new(),
            device: None,
        }
    }

    fn select_encoder(&self, use_gpu: bool, gpu_device: Option<&str>) -> Result<EncoderConf, VideoError> {
        let validated_device = match gpu_device.filter(|s| !s.is_empty()) {
            Some(d) if is_valid_gpu_device(d) => Some(d.to_string()),
            Some(d) => return Err(VideoError::InvalidInput(format!("非法的 GPU 设备路径: {d}"))),
            None => None,
        };
        if !use_gpu {
            return Ok(Self::software_encoder_conf());
        }

        let cache_key = (use_gpu, validated_device.clone());
        {
            let guard = self.encoder_cache.lock().expect("encoder cache lock poisoned");
            if let Some(conf) = guard.get(&cache_key) {
                return Ok(conf.clone());
            }
        }

        let probed = Self::probe_encoder(validated_device.as_deref());
        {
            let mut guard = self.encoder_cache.lock().expect("encoder cache lock poisoned");
            guard.insert(cache_key, probed.clone());
        }
        Ok(probed)
    }

    fn probe_encoder(gpu_device: Option<&str>) -> EncoderConf {
        if cfg!(target_os = "macos") {
            return EncoderConf {
                encoder: "h264_videotoolbox".to_string(),
                encoder_args: vec!["-b:v".to_string(), "4M".to_string()],
                vf_suffix: None,
                pre_args: Vec::new(),
                device: None,
            };
        }

        if cfg!(target_os = "windows") {
            return EncoderConf {
                encoder: "h264_nvenc".to_string(),
                encoder_args: vec!["-b:v".to_string(), "4M".to_string()],
                vf_suffix: None,
                pre_args: Vec::new(),
                device: None,
            };
        }

        if cfg!(target_os = "linux") {
            let mut device = gpu_device.unwrap_or("/dev/dri/renderD128").to_string();
            if !Path::new(&device).exists() {
                let mut found = None;
                for i in 128..132 {
                    let alt = format!("/dev/dri/renderD{i}");
                    if Path::new(&alt).exists() {
                        found = Some(alt);
                        break;
                    }
                }
                match found {
                    Some(d) => device = d,
                    None => return Self::software_encoder_conf(),
                }
            }

            let drivers = [
                "/usr/lib/x86_64-linux-gnu/dri/iHD_drv_video.so",
                "/usr/lib/x86_64-linux-gnu/dri/i965_drv_video.so",
            ];
            if !drivers.iter().any(|p| Path::new(p).exists()) {
                return Self::software_encoder_conf();
            }

            let mut cmd = std::process::Command::new(Self::ffmpeg_path());
            for (k, _) in std::env::vars() {
                if k.contains("CONDA") || k.contains("LD_PRELOAD") {
                    cmd.env_remove(&k);
                }
            }
            cmd.env("LIBVA_DRIVER_NAME", "iHD")
                .env("LIBVA_DRM_DEVICE", &device)
                .env("LIBVA_DRIVERS_PATH", "/usr/lib/x86_64-linux-gnu/dri")
                .args([
                    "-init_hw_device",
                    &format!("vaapi=va:{device}"),
                    "-f",
                    "lavfi",
                    "-i",
                    "nullsrc",
                    "-t",
                    "0.001",
                    "-f",
                    "null",
                    "-",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            if matches!(cmd.status(), Ok(st) if st.success()) {
                return EncoderConf {
                    encoder: "h264_vaapi".to_string(),
                    encoder_args: vec!["-compression_level".to_string(), "2".to_string()],
                    vf_suffix: Some("format=nv12,hwupload=extra_hw_frames=64".to_string()),
                    pre_args: vec![
                        "-init_hw_device".to_string(),
                        format!("vaapi=va:{device}"),
                        "-filter_hw_device".to_string(),
                        "va".to_string(),
                    ],
                    device: Some(device),
                };
            }
        }

        Self::software_encoder_conf()
    }

    fn get_flight_lock(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.flight_locks.lock().expect("flight lock poisoned");
        guard
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    async fn download_audio_and_cover(
        http: &Client,
        audio_url: &str,
        cover_url: &str,
        temp_dir: &Path,
        cover_size: (u32, u32),
    ) -> Result<(PathBuf, PathBuf), VideoError> {
        let audio_path = temp_dir.join("audio.mp3");
        let resp = http
            .get(audio_url)
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            )
            .header("Accept", "*/*")
            .header("Accept-Encoding", "identity")
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| VideoError::Failed(format!("下载音频失败: {e}")))?;

        if !resp.status().is_success() {
            return Err(VideoError::Failed(format!(
                "下载音频返回 HTTP {}",
                resp.status()
            )));
        }

        let mut file = tokio::fs::File::create(&audio_path)
            .await
            .map_err(|e| VideoError::Failed(e.to_string()))?;
        let mut stream = resp.bytes_stream();
        let mut total_audio_bytes: u64 = 0;
        while let Some(chunk) = stream.next().await {
            let data = chunk.map_err(|e| VideoError::Failed(e.to_string()))?;
            total_audio_bytes += data.len() as u64;
            file.write_all(&data)
                .await
                .map_err(|e| VideoError::Failed(e.to_string()))?;
        }
        file.flush()
            .await
            .map_err(|e| VideoError::Failed(e.to_string()))?;

        if total_audio_bytes < 10_240 {
            return Err(VideoError::Failed(format!(
                "音频文件大小异常: {total_audio_bytes} bytes"
            )));
        }

        let cover_resp = http
            .get(cover_url)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| VideoError::Failed(format!("下载封面失败: {e}")))?;
        if !cover_resp.status().is_success() {
            return Err(VideoError::Failed(format!(
                "下载封面返回 HTTP {}",
                cover_resp.status()
            )));
        }
        let cover_bytes = cover_resp
            .bytes()
            .await
            .map_err(|e| VideoError::Failed(e.to_string()))?;

        let cover_resized = temp_dir.join("cover_resized.jpg");
        let cover_resized_clone = cover_resized.clone();
        tokio::task::spawn_blocking(move || -> Result<(), VideoError> {
            let dyn_img = image::load_from_memory(&cover_bytes)
                .map_err(|e| VideoError::Failed(format!("封面解码失败: {e}")))?;
            let rgba = dyn_img.to_rgba8();
            let (w, h) = rgba.dimensions();
            let mut rgb_img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::new(w, h);
            for (x, y, px) in rgba.enumerate_pixels() {
                let a = px[3] as u32;
                let inv = 255 - a;
                let r = ((px[0] as u32 * a + 255 * inv) / 255) as u8;
                let g = ((px[1] as u32 * a + 255 * inv) / 255) as u8;
                let b = ((px[2] as u32 * a + 255 * inv) / 255) as u8;
                rgb_img.put_pixel(x, y, Rgb([r, g, b]));
            }
            let resized = image::DynamicImage::ImageRgb8(rgb_img).resize_exact(
                cover_size.0,
                cover_size.1,
                FilterType::Lanczos3,
            );
            resized
                .save_with_format(&cover_resized_clone, image::ImageFormat::Jpeg)
                .map_err(|e| VideoError::Failed(format!("保存缩放封面失败: {e}")))?;
            Ok(())
        })
        .await
        .map_err(|e| VideoError::Failed(e.to_string()))??;

        Ok((audio_path, cover_resized))
    }

    async fn run_ffmpeg(
        args: &[String],
        use_gpu: bool,
        enc_conf: &EncoderConf,
        gpu_device: Option<&str>,
        timeout_secs: u64,
    ) -> Result<(), VideoError> {
        let mut cmd = Command::new(Self::ffmpeg_path());
        cmd.kill_on_drop(true);
        for (k, _) in std::env::vars() {
            if k.contains("CONDA") || k.contains("LD_PRELOAD") {
                cmd.env_remove(&k);
            }
        }
        if use_gpu && enc_conf.encoder == "h264_vaapi" {
            cmd.env("LIBVA_DRIVER_NAME", "iHD");
            cmd.env(
                "LIBVA_DRM_DEVICE",
                enc_conf
                    .device
                    .as_deref()
                    .or(gpu_device)
                    .unwrap_or("/dev/dri/renderD128"),
            );
            cmd.env("LIBVA_DRIVERS_PATH", "/usr/lib/x86_64-linux-gnu/dri");
        }

        cmd.args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = cmd
            .spawn()
            .map_err(|e| VideoError::Failed(format!("启动 FFmpeg 失败: {e}")))?;

        match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output()).await
        {
            Ok(Ok(output)) => {
                if output.status.success() {
                    Ok(())
                } else {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    Err(VideoError::Failed(format!("FFmpeg执行失败: {stderr}")))
                }
            }
            Ok(Err(e)) => Err(VideoError::Failed(format!("FFmpeg执行异常: {e}"))),
            Err(_) => Err(VideoError::Timeout(format!(
                "FFmpeg 执行超时（超过 {timeout_secs} 秒），已强制终止子进程"
            ))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn generate_video(
        &self,
        http: &Client,
        audio_url: &str,
        cover_url: &str,
        lyrics_lrc: &str,
        translation_lrc: Option<&str>,
        use_gpu: bool,
        threads: Option<usize>,
        gpu_device: Option<&str>,
        song_id: i64,
        level: &str,
        ffmpeg_timeout: u64,
    ) -> Result<PathBuf, VideoError> {
        let lyrics_parsed = Self::parse_lrc(lyrics_lrc);
        let trans_parsed = translation_lrc.map(Self::parse_lrc);
        let srt_content = Self::generate_lyrics_srt(&lyrics_parsed, trans_parsed.as_deref());
        if srt_content.trim().is_empty() {
            return self
                .generate_video_simple(
                    http,
                    audio_url,
                    cover_url,
                    None,
                    use_gpu,
                    threads,
                    gpu_device,
                    song_id,
                    level,
                    270,
                )
                .await;
        }

        self.generate_internal(
            http,
            audio_url,
            cover_url,
            Some(&srt_content),
            None,
            use_gpu,
            threads,
            gpu_device,
            song_id,
            level,
            ffmpeg_timeout,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn generate_video_simple(
        &self,
        http: &Client,
        audio_url: &str,
        cover_url: &str,
        duration_seconds: Option<f64>,
        use_gpu: bool,
        threads: Option<usize>,
        gpu_device: Option<&str>,
        song_id: i64,
        level: &str,
        ffmpeg_timeout: u64,
    ) -> Result<PathBuf, VideoError> {
        self.generate_internal(
            http,
            audio_url,
            cover_url,
            None,
            duration_seconds,
            use_gpu,
            threads,
            gpu_device,
            song_id,
            level,
            ffmpeg_timeout,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn generate_internal(
        &self,
        http: &Client,
        audio_url: &str,
        cover_url: &str,
        srt_content: Option<&str>,
        duration_seconds: Option<f64>,
        use_gpu: bool,
        threads: Option<usize>,
        gpu_device: Option<&str>,
        song_id: i64,
        level: &str,
        ffmpeg_timeout: u64,
    ) -> Result<PathBuf, VideoError> {
        let with_lyrics = srt_content.is_some();
        let cache_key = Self::get_cache_key(song_id, level, with_lyrics)?;
        let enc_conf = self.select_encoder(use_gpu, gpu_device)?;

        let flight = self.get_flight_lock(&cache_key);
        let _flight_guard = flight.lock().await;

        if let Some(cached) = self.get_cached_video(song_id, level, with_lyrics)? {
            return Ok(cached);
        }

        let _permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| VideoError::Failed("视频生成器已关闭".to_string()))?;

        {
            let mut st = self.stats.lock().expect("stats lock poisoned");
            st.active_tasks += 1;
            st.total_submitted += 1;
            st.last_activity = Instant::now();
        }

        let work_result = async {
            fs::create_dir_all(&self.cache_dir).map_err(|e| VideoError::Failed(e.to_string()))?;
            let unique_id = &Uuid::new_v4().simple().to_string()[..8];
            let final_path = self.cache_dir.join(format!("{cache_key}.mp4"));
            let tmp_output = self.cache_dir.join(format!("{cache_key}_{unique_id}.tmp"));
            let temp_dir = tempfile::Builder::new()
                .prefix(&format!("ncm_temp_{unique_id}_"))
                .tempdir()
                .map_err(|e| VideoError::Failed(e.to_string()))?;

            let cover_size = if with_lyrics {
                (1080, 1080)
            } else {
                (1920, 1080)
            };

            let (audio_path, cover_resized) =
                Self::download_audio_and_cover(http, audio_url, cover_url, temp_dir.path(), cover_size)
                    .await?;

            let mut vf_chain = String::from(
                "scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2:black",
            );

            if let Some(srt) = srt_content {
                let srt_path = temp_dir.path().join("lyrics.srt");
                fs::write(&srt_path, srt)
                    .map_err(|e| VideoError::Failed(format!("字幕文件写入失败: {e}")))?;
                let escaped_srt = Self::escape_ffmpeg_subtitles_path(&srt_path.to_string_lossy());
                vf_chain.push_str(&format!(",subtitles='{escaped_srt}'"));
            }

            if let Some(ref suffix) = enc_conf.vf_suffix {
                vf_chain.push(',');
                vf_chain.push_str(suffix);
            }

            let thread_count = threads
                .filter(|&t| t > 0)
                .unwrap_or_else(|| {
                    std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(2)
                })
                .to_string();

            let mut args: Vec<String> = vec!["-threads".to_string(), thread_count];
            args.extend(enc_conf.pre_args.clone());
            args.extend([
                "-loop".to_string(),
                "1".to_string(),
                "-framerate".to_string(),
                "25".to_string(),
                "-i".to_string(),
                cover_resized.to_string_lossy().into_owned(),
                "-i".to_string(),
                audio_path.to_string_lossy().into_owned(),
                "-vf".to_string(),
                vf_chain,
                "-c:v".to_string(),
                enc_conf.encoder.clone(),
            ]);
            args.extend(enc_conf.encoder_args.clone());
            args.extend([
                "-c:a".to_string(),
                "aac".to_string(),
                "-b:a".to_string(),
                "192k".to_string(),
                "-ar".to_string(),
                "44100".to_string(),
            ]);

            if enc_conf.encoder != "h264_qsv" && enc_conf.encoder != "h264_vaapi" {
                args.extend(["-pix_fmt".to_string(), "yuv420p".to_string()]);
            }

            if let Some(dur) = duration_seconds {
                args.extend(["-t".to_string(), dur.to_string()]);
            }

            args.extend([
                "-shortest".to_string(),
                "-fflags".to_string(),
                "+shortest".to_string(),
                "-max_interleave_delta".to_string(),
                "0".to_string(),
                "-vsync".to_string(),
                "cfr".to_string(),
                "-async".to_string(),
                "1".to_string(),
                "-movflags".to_string(),
                "+faststart".to_string(),
                "-f".to_string(),
                "mp4".to_string(),
                "-y".to_string(),
                tmp_output.to_string_lossy().into_owned(),
            ]);

            let run_res = Self::run_ffmpeg(&args, use_gpu, &enc_conf, gpu_device, ffmpeg_timeout).await;
            if let Err(e) = run_res {
                let _ = fs::remove_file(&tmp_output);
                return Err(e);
            }

            fs::rename(&tmp_output, &final_path)
                .map_err(|e| VideoError::Failed(format!("原子替换缓存文件失败: {e}")))?;
            self.enforce_cache_quota(Some(&final_path));
            Ok(final_path)
        }
        .await;

        {
            let mut st = self.stats.lock().expect("stats lock poisoned");
            st.active_tasks = st.active_tasks.saturating_sub(1);
            st.last_activity = Instant::now();
        }

        work_result
    }
}

/// Serve a local file with full HTTP Range (`206 Partial Content`) support.
pub async fn serve_file_with_range(
    path: &Path,
    filename: &str,
    content_type: &str,
    range_header: Option<&str>,
) -> Response {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let file_size = match file.metadata().await {
        Ok(m) => m.len(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("video/mp4")),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );

    let encoded_name: String = form_urlencoded::byte_serialize(filename.as_bytes()).collect();
    let fallback_name: String = filename
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') { c } else { '_' })
        .collect();
    if let Ok(cd) = HeaderValue::from_str(&format!(
        "attachment; filename=\"{fallback_name}\"; filename*=UTF-8''{encoded_name}"
    )) {
        headers.insert(header::CONTENT_DISPOSITION, cd);
    }

    if let Some(range_str) = range_header {
        if let Some((start, end)) = parse_byte_range(range_str, file_size) {
            let chunk_len = end - start + 1;
            if file.seek(SeekFrom::Start(start)).await.is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            let limited = file.take(chunk_len);
            let stream = ReaderStream::new(limited);

            headers.insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&chunk_len.to_string()).unwrap(),
            );
            headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes {start}-{end}/{file_size}")).unwrap(),
            );
            return (StatusCode::PARTIAL_CONTENT, headers, Body::from_stream(stream)).into_response();
        } else {
            headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{file_size}")).unwrap(),
            );
            return (StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response();
        }
    }

    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&file_size.to_string()).unwrap(),
    );
    let stream = ReaderStream::new(file);
    (StatusCode::OK, headers, Body::from_stream(stream)).into_response()
}

/// Serve a local audio file inline with full HTTP Range (`206 Partial Content`) and `HEAD` support.
pub async fn serve_inline_audio_with_range(
    path: &Path,
    filename: &str,
    content_type: &str,
    range_header: Option<&str>,
    head_only: bool,
) -> Response {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let meta = match file.metadata().await {
        Ok(m) => m,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let file_size = meta.len();
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("audio/mp4")),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    if let Ok(etag) = HeaderValue::from_str(&format!("\"{file_size}-{mtime_secs}\"")) {
        headers.insert(header::ETAG, etag);
    }

    let fallback_name: String = filename
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    if let Ok(cd) = HeaderValue::from_str(&format!("inline; filename=\"{fallback_name}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, cd);
    }

    // Per RFC 9110 §14.2, HEAD ignores Range and returns 200 with full Content-Length
    if head_only {
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&file_size.to_string()).unwrap(),
        );
        return (StatusCode::OK, headers, Body::empty()).into_response();
    }

    if let Some(range_str) = range_header {
        if let Some((start, end)) = parse_byte_range(range_str, file_size) {
            let chunk_len = end - start + 1;
            headers.insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&chunk_len.to_string()).unwrap(),
            );
            headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes {start}-{end}/{file_size}")).unwrap(),
            );
            if file.seek(SeekFrom::Start(start)).await.is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            let limited = file.take(chunk_len);
            let stream = ReaderStream::new(limited);
            return (StatusCode::PARTIAL_CONTENT, headers, Body::from_stream(stream)).into_response();
        } else {
            headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{file_size}")).unwrap(),
            );
            return (StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response();
        }
    }

    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&file_size.to_string()).unwrap(),
    );
    let stream = ReaderStream::new(file);
    (StatusCode::OK, headers, Body::from_stream(stream)).into_response()
}

fn parse_byte_range(range_header: &str, file_size: u64) -> Option<(u64, u64)> {
    if file_size == 0 {
        return None;
    }
    let trimmed = range_header.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bytes=") {
        return None;
    }
    let range_spec = &trimmed[6..];
    let first_range = range_spec.split(',').next()?.trim();
    let (start_s, end_s) = first_range.split_once('-')?;

    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = file_size.saturating_sub(suffix);
        return Some((start, file_size - 1));
    }

    let start: u64 = start_s.parse().ok()?;
    if start >= file_size {
        return None;
    }
    let end = if end_s.is_empty() {
        file_size - 1
    } else {
        end_s.parse::<u64>().ok()?.min(file_size - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;
    use tempfile::TempDir;

    #[test]
    fn test_lrc_to_srt_with_translation() {
        let lrc = "[00:01.50]Hello world\n[00:05.00]Second line";
        let trans = "[00:01.60]你好世界\n[00:05.00]第二行";
        let parsed = VideoGenerator::parse_lrc(lrc);
        let parsed_t = VideoGenerator::parse_lrc(trans);
        assert_eq!(parsed.len(), 2);
        let srt = VideoGenerator::generate_lyrics_srt(&parsed, Some(&parsed_t));
        assert!(srt.contains("00:00:01,500 --> 00:00:05,000"));
        assert!(srt.contains("Hello world\n你好世界"));
        assert!(srt.contains("00:00:05,000 --> 00:00:10,000"));
        assert!(srt.contains("Second line\n第二行"));
    }

    #[test]
    fn test_escape_ffmpeg_subtitles_path_special_chars() {
        let escaped = VideoGenerator::escape_ffmpeg_subtitles_path(r"C:\Users\a'b,c[1]\lyrics.srt");
        assert_eq!(escaped, r"C\:/Users/a\'b\,c\[1\]/lyrics.srt");
    }

    #[test]
    fn test_lru_cache_quota_eviction() {
        let tmp = TempDir::new().unwrap();
        let gen = VideoGenerator::new(tmp.path().to_path_buf(), 1, 2); // 1 MB quota
        let old_file = tmp.path().join("1_standard_lyrics.mp4");
        let new_file = tmp.path().join("2_standard_lyrics.mp4");
        let payload = vec![0u8; 700 * 1024]; // 700 KB each -> 1.4 MB total > 1 MB
        fs::write(&old_file, &payload).unwrap();
        sleep(Duration::from_millis(25));
        fs::write(&new_file, &payload).unwrap();

        gen.enforce_cache_quota(Some(&new_file));
        assert!(!old_file.exists(), "oldest cache file should be evicted");
        assert!(new_file.exists(), "kept/newest cache file should remain");
    }
}

