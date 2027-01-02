use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequest, Multipart, Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use bytes::Bytes;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::warn;
use url::Url;

use crate::assets::{serve_static, DEV_INTERFACE_HTML, INDEX_HTML};
use crate::auth::{
    build_delete_cookie_header, build_session_cookie_header, extract_session_token, get_real_ip,
    is_cookie_secure, now_unix_secs_i64, LEGACY_COOKIE_NAME, SESSION_COOKIE_NAME,
};
use crate::bili::{BiliError, BiliResolvedStream, BiliTarget, BiliVideoInfo, BILI_MODERN_USER_AGENT};
use crate::config::{is_valid_audio_level, is_valid_gpu_device, ALLOWED_AUDIO_LEVELS};
use crate::danmaku::{fetch_danmaku_cached, CachedDanmaku};
use crate::lyrics::{fetch_lyrics_for_vrc, fetch_lyrics_payload};
use crate::ncm::{extract_song_id_from_url, NcmClient};
use crate::state::{AppState, AudioRemuxCache};
use crate::video::{serve_file_with_range, serve_inline_audio_with_range, VideoError};
use crate::vrc_room::{
    AddMode, PrefetchHint, QueueTrack, VrcAction, VrcRoomError, VrcRoomManager, VrcRoomSnapshot,
};

/// VRChat / mobile / media player User-Agent substrings.
const PLAYER_UA_KEYWORDS: &[&str] = &[
    "nsplayer",
    "wmfsdk",
    "lavf",
    "libav",
    "altstream",
    "unityvideo",
    "exoplayer",
    "androidxmedia3",
    "avpro",
    "vlc",
    "stagefright",
    "ffmpeg",
    "yt-dlp",
    "gstreamer",
    "mpv",
    "applecoremedia",
];

/// Query keys indicating signed/expiring URLs where `_t` cache-buster must NOT be appended.
const SIGNATURE_QUERY_KEYS: &[&str] = &[
    "sign",
    "sig",
    "signature",
    "token",
    "expires",
    "expire",
    "exp",
    "deadline",
    "trid",
    "st",
    "auth_key",
    "wssecret",
    "wstime",
    "x-amz-signature",
    "x-oss-signature",
    "x-cos-signature",
    "vkey",
    "hdnts",
    "hmac",
    "vuutv",
    "key",
    "k",
    "e",
    "h",
];

pub fn build_router(state: Arc<AppState>) -> Router {
    let mut router = Router::new()
        // Core UI & meta
        .route("/", get(root))
        .route("/dev/interface", get(dev_interface))
        .route("/dev/interface/", get(dev_interface))
        .route("/static/{*path}", get(serve_static))
        .route("/api", get(api_info))
        .route("/favicon.ico", get(favicon))
        // Auth lifecycle
        .route("/auth/verify", post(auth_verify))
        .route("/auth/logout", post(auth_logout))
        .route("/auth/change-password", post(auth_change_password))
        .route("/auth/check", get(auth_check))
        // Admin NCM routes
        .route("/login/qr/key", get(ncm_qr_key))
        .route("/login/qr/create", get(ncm_qr_create))
        .route("/login/qr/check", get(ncm_qr_check))
        .route("/user/info", get(ncm_user_info))
        .route("/logout", post(ncm_logout))
        .route("/login/sms/send", post(ncm_sms_send))
        .route("/login/sms/verify", post(ncm_sms_verify))
        .route("/login/password", post(ncm_password_login))
        .route("/cookie/import", post(ncm_cookie_import))
        .route("/cookie/refresh", get(ncm_cookie_refresh))
        // Admin Bili routes
        .route("/bili/login/qr", get(bili_login_qr))
        .route("/bili/login/poll", get(bili_login_poll))
        .route("/bili/login/info", get(bili_login_info))
        .route("/bili/login", delete(bili_logout))
        // VRChat routes
        .route("/play/vrc", get(play_vrc_main).head(play_vrc_main))
        .route("/play/vrc/cover", get(play_vrc_cover))
        .route(
            "/play/vrc/audio/{file}",
            get(play_vrc_cached_audio).head(play_vrc_cached_audio),
        )
        // Public Bilibili Search & Video Info routes
        .route("/api/bili/search", get(api_bili_search))
        .route("/api/bili/info", get(api_bili_info))
        .route("/api/bili/danmaku", get(api_bili_danmaku))
        // Public VRC 4-Digit Room + 256 Hidden Comm Slots + 4,096 Global Media Pool routes
        .route("/vrc/r/{room_id}", get(vrc_claim_room))
        .route("/vrc/s/{slot}/p/{phase}", get(vrc_poll_slot))
        .route("/vrc/s/{slot}/x/{action}", get(vrc_action_slot))
        .route(
            "/vrc/g/s/{slot}",
            get(vrc_global_audio_slot).head(vrc_global_audio_slot),
        )
        .route(
            "/vrc/g/bili_stream/{slot}",
            get(vrc_global_bili_stream_slot).head(vrc_global_bili_stream_slot),
        )
        .route("/vrc/g/c/{slot}", get(vrc_global_cover_slot))
        // Web API routes for VRC Rooms & Persistent Queues
        .route("/api/vrc/rooms", post(api_vrc_create_room))
        .route(
            "/api/vrc/rooms/{room_id}",
            get(api_vrc_get_room).delete(api_vrc_delete_room),
        )
        .route("/api/vrc/rooms/{room_id}/reopen", post(api_vrc_reopen_room))
        .route(
            "/api/vrc/rooms/{room_id}/bind_user",
            post(api_vrc_bind_user),
        )
        .route(
            "/api/vrc/rooms/{room_id}/audio_level",
            post(api_vrc_set_audio_level),
        )
        .route(
            "/api/vrc/rooms/{room_id}/queue/add",
            post(api_vrc_queue_add),
        )
        .route(
            "/api/vrc/rooms/{room_id}/queue/import_playlist",
            post(api_vrc_queue_import_playlist),
        )
        .route(
            "/api/vrc/rooms/{room_id}/queue/remove",
            post(api_vrc_queue_remove),
        )
        .route(
            "/api/vrc/rooms/{room_id}/queue/move",
            post(api_vrc_queue_move),
        )
        .route(
            "/api/vrc/rooms/{room_id}/queue/jump",
            post(api_vrc_queue_jump),
        )
        .route(
            "/api/vrc/rooms/{room_id}/queue/control",
            post(api_vrc_queue_control),
        )
        .route(
            "/api/vrc/rooms/{room_id}/action",
            post(api_vrc_queue_control),
        )
        .route("/api/vrc/pool/status", get(api_vrc_pool_status))
        // Music & streaming routes
        .route("/resolve", get(resolve_song))
        .route("/song/detail", get(song_detail))
        .route("/playlist/detail", get(playlist_detail))
        .route("/playlist/tracks", get(playlist_tracks))
        .route("/play", get(play_redirect))
        .route("/play/direct", get(play_direct))
        .route("/stream", get(stream_audio_proxy).head(stream_audio_proxy))
        .route("/lyric", get(get_lyric))
        .route("/search", get(search_song))
        .route("/vrcsearch", get(vrc_search_song))
        // Video & admin routes
        .route("/video", get(generate_video_route).head(generate_video_route))
        .route("/video/cache/info", get(video_cache_info))
        .route("/video/cache/clear", post(video_cache_clear))
        .route("/threadpool/status", get(threadpool_status))
        .route(
            "/api/user_binding",
            post(set_user_binding)
                .get(get_user_binding)
                .delete(delete_user_binding),
        );

    if state.config.dev_mode {
        router = router.route("/docs", get(dev_docs));
    }

    router.with_state(state)
}

// ==================== Helpers & Custom Deserializers ====================

fn json_resp(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn error_detail(status: StatusCode, detail: impl Into<String>) -> Response {
    json_resp(status, json!({ "detail": detail.into() }))
}

fn validate_level(level: &str) -> Result<(), Response> {
    if is_valid_audio_level(level) {
        Ok(())
    } else {
        let mut allowed: Vec<&str> = ALLOWED_AUDIO_LEVELS.to_vec();
        allowed.sort_unstable();
        Err(error_detail(
            StatusCode::BAD_REQUEST,
            format!(
                "无效的音质等级 '{}'，允许值: {}",
                level,
                allowed.join(", ")
            ),
        ))
    }
}

fn validate_gpu_device(gpu_device: Option<&str>) -> Result<Option<String>, Response> {
    match gpu_device {
        None | Some("") => Ok(None),
        Some(d) if is_valid_gpu_device(d) => Ok(Some(d.to_string())),
        Some(_) => Err(error_detail(
            StatusCode::BAD_REQUEST,
            "非法的 gpu_device 参数，必须符合 /dev/dri/renderD<数字>",
        )),
    }
}

fn verify_access_session(state: &AppState, headers: &HeaderMap, uri: &Uri) -> bool {
    let token = extract_session_token(headers, uri);
    state.auth.verify_session(token.as_deref())
}

fn require_admin(state: &AppState, headers: &HeaderMap, uri: &Uri) -> Result<String, Response> {
    let token = extract_session_token(headers, uri);
    match token {
        Some(tok) if state.auth.verify_session(Some(&tok)) => Ok(tok),
        _ => Err(error_detail(StatusCode::UNAUTHORIZED, "未授权，请先登录")),
    }
}

fn peer_from_req(req: &Request) -> Option<SocketAddr> {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0)
}

fn append_cache_buster_if_safe(url_str: &str) -> String {
    if url_str.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = Url::parse(url_str) {
        for (k, _) in parsed.query_pairs() {
            let lower = k.to_lowercase();
            if SIGNATURE_QUERY_KEYS.contains(&lower.as_str()) {
                return url_str.to_string();
            }
        }
    }
    let sep = if url_str.contains('?') { '&' } else { '?' };
    format!("{url_str}{sep}_t={}", now_unix_secs_i64())
}

fn is_flac_audio_url(url_str: &str) -> bool {
    let path_only = url_str.split('?').next().unwrap_or(url_str);
    path_only.to_ascii_lowercase().ends_with(".flac")
}

fn is_flac_audio_response(audio_res: &Value, raw_url: &str) -> bool {
    if is_flac_audio_url(raw_url) {
        return true;
    }
    if let Some(raw) = audio_res.get("raw") {
        for key in ["type", "encodeType"] {
            if raw
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("flac"))
            {
                return true;
            }
        }
    }
    false
}

fn is_safe_host_header(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')
        })
}

fn build_public_url(headers: &HeaderMap, path: &str) -> String {
    // Only trust the primary Host header (never spoofable X-Forwarded-Host) and validate strictly
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| is_safe_host_header(h));
    let Some(host) = host else {
        return path.to_string();
    };
    let is_https = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|p| p.split(',').next())
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("https"))
        || headers
            .get("cf-visitor")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("https"));
    let scheme = if is_https { "https" } else { "http" };
    format!("{scheme}://{host}{path}")
}

fn build_public_audio_cache_url(headers: &HeaderMap, remux_key: &str) -> String {
    let path = format!("/play/vrc/audio/{remux_key}.mp4");
    build_public_url(headers, &path)
}

/// Resolve and cache an audio URL with single-flight deduplication so concurrent VRChat clients
/// in the same instance share a single NCM/unblock lookup.
async fn resolve_cached_audio_for_vrc(
    state: &AppState,
    song_id: i64,
    level: &str,
    unblock: bool,
) -> Option<(String, bool, String)> {
    let cache_key = format!("{song_id}:{level}:{unblock}");
    if let Some(hit) = state.audio_urls.get(&cache_key) {
        return Some((hit.url, hit.is_flac, cache_key));
    }

    let lock = state.audio_urls.acquire_flight_lock(&cache_key);
    let resolved = async {
        let _guard = lock.lock().await;
        if let Some(hit) = state.audio_urls.get(&cache_key) {
            return Some((hit.url, hit.is_flac, cache_key.clone()));
        }

        let cookie = state.ncm_cookies.load_cookie(true);
        let audio_res = state
            .ncm_client
            .get_download_url(song_id, level, unblock, cookie)
            .await;
        let is_trial = audio_res
            .get("is_trial")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        audio_res
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|raw_url| {
                let is_flac = is_flac_audio_response(&audio_res, raw_url);
                let final_url = if raw_url.contains("music.126.net/") {
                    raw_url.to_string()
                } else {
                    append_cache_buster_if_safe(raw_url)
                };
                if !is_trial {
                    state
                        .audio_urls
                        .set(cache_key.clone(), final_url.clone(), is_flac);
                }
                (final_url, is_flac, cache_key.clone())
            })
    }
    .await;

    state.audio_urls.release_flight_lock(&cache_key, lock);
    resolved
}

/// Resolve and cache a NetEase Cloud Music MV MP4 URL with single-flight deduplication,
/// reusing `state.audio_urls` (3-minute TTL) under key `"mv:{mv_id}"`.
async fn resolve_cached_mv_url_for_vrc(state: &AppState, mv_id: i64) -> Option<String> {
    if mv_id <= 0 {
        return None;
    }
    let cache_key = format!("mv:{mv_id}");
    if let Some(hit) = state.audio_urls.get(&cache_key) {
        return Some(hit.url);
    }

    let lock = state.audio_urls.acquire_flight_lock(&cache_key);
    let resolved = async {
        let _guard = lock.lock().await;
        if let Some(hit) = state.audio_urls.get(&cache_key) {
            return Some(hit.url);
        }

        let cookie = state.ncm_cookies.load_cookie(true);
        let mv_data = state
            .ncm_client
            .get_mv_url_with_cookie(mv_id, cookie.as_deref())
            .await
            .ok()?;

        if mv_data.get("code").and_then(Value::as_i64) != Some(200) {
            return None;
        }
        let mv_inner = mv_data.get("data")?;
        if let Some(inner_code) = mv_inner.get("code").and_then(Value::as_i64) {
            if inner_code != 200 {
                return None;
            }
        }
        let raw_url = mv_inner
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let final_url = raw_url.replace("&amp;", "&");
        state
            .audio_urls
            .set(cache_key.clone(), final_url.clone(), false);
        Some(final_url)
    }
    .await;

    state.audio_urls.release_flight_lock(&cache_key, lock);
    resolved
}

/// Resolve and cache a Bilibili MP4 stream URL with single-flight deduplication across concurrent VRChat clients.
async fn resolve_cached_bili_stream(
    state: &AppState,
    bvid: &str,
    cid: i64,
    qn: i32,
) -> Result<(BiliResolvedStream, String), BiliError> {
    let cookies = state.bili_cookies.load_cookie(true);
    let logged_in = cookies
        .as_ref()
        .and_then(|c| c.get("SESSDATA"))
        .is_some_and(|s| !s.trim().is_empty());

    let effective_cid = if cid > 0 {
        cid
    } else {
        let cid_str = state.bili_client.get_cid(bvid, cookies.as_ref()).await?;
        cid_str
            .parse::<i64>()
            .map_err(|_| BiliError::InvalidFormat("无效的视频 CID".to_string()))?
    };

    let effective_qn = if qn > 0 { qn } else { 80 };
    let cache_key = format!("{bvid}:{effective_cid}:{effective_qn}:{logged_in}");

    if let Some(hit) = state.bili_streams.get(&cache_key) {
        return Ok((hit, cache_key));
    }

    let lock = state.bili_streams.acquire_flight_lock(&cache_key);
    let resolved = async {
        let _guard = lock.lock().await;
        if let Some(hit) = state.bili_streams.get(&cache_key) {
            return Ok((hit, cache_key.clone()));
        }

        let stream = state
            .bili_client
            .get_play_url_for_cid(bvid, effective_cid, effective_qn, cookies.as_ref())
            .await?;
        state.bili_streams.set(cache_key.clone(), stream.clone());
        Ok((stream, cache_key.clone()))
    }
    .await;

    state.bili_streams.release_flight_lock(&cache_key, lock);
    resolved
}

fn redirect_with_headers(status: StatusCode, location: &str, extra_headers: &[(&str, &str)]) -> Response {
    let mut headers = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(location) {
        headers.insert(header::LOCATION, hv);
    }
    for (k, v) in extra_headers {
        if let (Ok(name), Ok(val)) = (
            header::HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            headers.insert(name, val);
        }
    }
    (status, headers).into_response()
}

/// Parse body fields supporting `application/json`, `application/x-www-form-urlencoded`, AND `multipart/form-data`.
/// Never falls back to URL query parameters.
async fn extract_body_fields(
    req: Request,
    state: &Arc<AppState>,
) -> Result<HashMap<String, String>, Response> {
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();

    if content_type.contains("multipart/form-data") {
        let mut mp = Multipart::from_request(req, state)
            .await
            .map_err(|_| error_detail(StatusCode::BAD_REQUEST, "无效的表单请求体"))?;
        let mut map = HashMap::new();
        while let Ok(Some(field)) = mp.next_field().await {
            if let Some(name) = field.name().map(str::to_string) {
                if let Ok(text) = field.text().await {
                    map.insert(name, text);
                }
            }
        }
        return Ok(map);
    }

    let bytes = axum::body::to_bytes(req.into_body(), 2 * 1024 * 1024)
        .await
        .map_err(|_| error_detail(StatusCode::BAD_REQUEST, "无效的请求体"))?;

    if bytes.is_empty() {
        return Ok(HashMap::new());
    }

    if content_type.contains("application/json") {
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|_| error_detail(StatusCode::BAD_REQUEST, "无效的 JSON 请求体"))?;
        let Some(obj) = parsed.as_object() else {
            return Ok(HashMap::new());
        };
        let mut map = HashMap::new();
        for (k, v) in obj {
            match v {
                Value::Null => {}
                Value::String(s) => {
                    map.insert(k.clone(), s.clone());
                }
                other => {
                    map.insert(k.clone(), other.to_string());
                }
            }
        }
        return Ok(map);
    }

    // Default: application/x-www-form-urlencoded (or fallback JSON if valid)
    if content_type.contains("application/x-www-form-urlencoded") || content_type.is_empty() {
        // Check if body looks like JSON when content-type is omitted
        if content_type.is_empty() && bytes.first() == Some(&b'{') {
            if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&bytes) {
                let mut map = HashMap::new();
                for (k, v) in obj {
                    if let Value::String(s) = v {
                        map.insert(k, s);
                    } else if !v.is_null() {
                        map.insert(k, v.to_string());
                    }
                }
                return Ok(map);
            }
        }
        let mut map = HashMap::new();
        for (k, v) in form_urlencoded::parse(&bytes) {
            map.insert(k.into_owned(), v.into_owned());
        }
        return Ok(map);
    }

    // Any other content-type: attempt form parse gracefully
    let mut map = HashMap::new();
    for (k, v) in form_urlencoded::parse(&bytes) {
        map.insert(k.into_owned(), v.into_owned());
    }
    Ok(map)
}

mod flex_serde {
    use serde::{self, Deserialize, Deserializer};

    pub fn de_bool_false<'de, D>(deserializer: D) -> Result<bool, D::Error>
    where
        D: Deserializer<'de>,
    {
        de_bool_with_default(deserializer, false)
    }

    pub fn de_bool_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
    where
        D: Deserializer<'de>,
    {
        de_bool_with_default(deserializer, true)
    }

    fn de_bool_with_default<'de, D>(deserializer: D, default: bool) -> Result<bool, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt = Option::<String>::deserialize(deserializer)?;
        match opt.as_deref().map(str::trim).map(str::to_lowercase).as_deref() {
            None | Some("") => Ok(default),
            Some("1" | "true" | "yes" | "on") => Ok(true),
            Some("0" | "false" | "no" | "off") => Ok(false),
            Some(other) => Err(serde::de::Error::custom(format!("invalid boolean: {other}"))),
        }
    }

    pub fn de_opt_usize<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt = Option::<String>::deserialize(deserializer)?;
        match opt.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some(s) => s
                .parse::<usize>()
                .map(Some)
                .map_err(serde::de::Error::custom),
        }
    }

    pub fn de_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt = Option::<String>::deserialize(deserializer)?;
        match opt.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some(s) => s
                .parse::<i64>()
                .map(Some)
                .map_err(serde::de::Error::custom),
        }
    }

    pub fn default_standard() -> String {
        "standard".to_string()
    }

    pub fn default_true() -> bool {
        true
    }

    pub fn default_qn() -> i32 {
        64
    }

    pub fn default_search_limit() -> i64 {
        10
    }
}

// ==================== Core UI & Info Routes ====================

async fn root() -> Response {
    Html(INDEX_HTML).into_response()
}

async fn dev_interface() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, must-revalidate"),
    );
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(header::EXPIRES, HeaderValue::from_static("0"));
    (StatusCode::OK, headers, Html(DEV_INTERFACE_HTML)).into_response()
}

async fn api_info(State(state): State<Arc<AppState>>) -> Response {
    if state.config.dev_mode {
        json_resp(
            StatusCode::OK,
            json!({
                "message": "NCM API Service is running",
                "docs": "/docs",
                "video_synthesis_enabled": state.config.enable_video_synthesis,
            }),
        )
    } else {
        json_resp(
            StatusCode::OK,
            json!({
                "message": "NCM API Service is running",
                "video_synthesis_enabled": state.config.enable_video_synthesis,
            }),
        )
    }
}

async fn dev_docs() -> Response {
    Html("<html><body><h1>NCM API Service (Dev Mode)</h1></body></html>").into_response()
}

async fn favicon() -> StatusCode {
    StatusCode::NO_CONTENT
}

// ==================== Auth Lifecycle Routes ====================

async fn auth_verify(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let uri = req.uri().clone();
    let client_ip = get_real_ip(&headers, peer_from_req(&req));

    if !state.rate_limiter.allow("auth_verify", &client_ip, 10, 60) {
        return json_resp(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"code": 429, "message": "尝试过于频繁，请稍后再试"}),
        );
    }

    let body = match extract_body_fields(req, &state).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let password = body
        .get("password")
        .map(|s| s.trim())
        .unwrap_or("");
    if password.is_empty() {
        return json_resp(
            StatusCode::BAD_REQUEST,
            json!({"code": 400, "message": "请输入密码"}),
        );
    }

    let auth_state = state.clone();
    let pw_owned = password.to_string();
    let is_valid = tokio::task::spawn_blocking(move || auth_state.auth.verify_password(&pw_owned))
        .await
        .unwrap_or(false);

    if !is_valid {
        return json_resp(
            StatusCode::UNAUTHORIZED,
            json!({"code": 401, "message": "密码错误"}),
        );
    }

    let token = state.auth.create_session(None);
    let secure = is_cookie_secure(&headers, &uri, &state.config.ncm_cookie_secure);
    let set_session = build_session_cookie_header(&token, state.config.session_ttl_seconds, secure);
    let del_legacy = build_delete_cookie_header(LEGACY_COOKIE_NAME);

    let mut resp_headers = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&set_session) {
        resp_headers.append(header::SET_COOKIE, hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&del_legacy) {
        resp_headers.append(header::SET_COOKIE, hv);
    }

    (
        StatusCode::OK,
        resp_headers,
        Json(json!({
            "code": 200,
            "message": "验证成功",
            "token": token,
        })),
    )
        .into_response()
}

async fn auth_logout(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if let Some(tok) = extract_session_token(&headers, &uri) {
        state.auth.revoke_session(&tok);
    }

    let mut resp_headers = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&build_delete_cookie_header(SESSION_COOKIE_NAME)) {
        resp_headers.append(header::SET_COOKIE, hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&build_delete_cookie_header(LEGACY_COOKIE_NAME)) {
        resp_headers.append(header::SET_COOKIE, hv);
    }

    (
        StatusCode::OK,
        resp_headers,
        Json(json!({"code": 200, "message": "已退出登录"})),
    )
        .into_response()
}

async fn auth_change_password(State(state): State<Arc<AppState>>, req: Request) -> Response {
    if let Err(resp) = require_admin(&state, req.headers(), req.uri()) {
        return resp;
    }
    let headers = req.headers().clone();
    let client_ip = get_real_ip(&headers, peer_from_req(&req));

    if !state
        .rate_limiter
        .allow("auth_change_password", &client_ip, 5, 60)
    {
        return json_resp(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"code": 429, "message": "请求过于频繁，请稍后再试"}),
        );
    }

    let body = match extract_body_fields(req, &state).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let current_password = body
        .get("current_password")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let new_password = body
        .get("new_password")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let state_clone = state.clone();
    let cur_clone = current_password.clone();
    let is_valid = tokio::task::spawn_blocking(move || state_clone.auth.verify_password(&cur_clone))
        .await
        .unwrap_or(false);

    if !is_valid {
        return json_resp(
            StatusCode::FORBIDDEN,
            json!({"code": 403, "message": "当前密码错误"}),
        );
    }

    if new_password.chars().count() < 6 {
        return json_resp(
            StatusCode::BAD_REQUEST,
            json!({"code": 400, "message": "新密码长度至少6位"}),
        );
    }

    let state_clone2 = state.clone();
    let updated = tokio::task::spawn_blocking(move || state_clone2.auth.update_password(&new_password))
        .await
        .unwrap_or(false);

    if !updated {
        return json_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"code": 500, "message": "密码修改失败"}),
        );
    }

    let mut resp_headers = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&build_delete_cookie_header(SESSION_COOKIE_NAME)) {
        resp_headers.append(header::SET_COOKIE, hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&build_delete_cookie_header(LEGACY_COOKIE_NAME)) {
        resp_headers.append(header::SET_COOKIE, hv);
    }

    (
        StatusCode::OK,
        resp_headers,
        Json(json!({
            "code": 200,
            "message": "密码修改成功，请使用新密码重新登录",
        })),
    )
        .into_response()
}

async fn auth_check(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if verify_access_session(&state, &headers, &uri) {
        json_resp(
            StatusCode::OK,
            json!({"code": 200, "message": "已授权", "authorized": true, "authenticated": true}),
        )
    } else {
        json_resp(
            StatusCode::UNAUTHORIZED,
            json!({"code": 401, "message": "未授权", "authorized": false, "authenticated": false}),
        )
    }
}

// ==================== Admin NCM Account Routes ====================

async fn ncm_qr_key(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    match state.ncm_client.get_qr_key().await {
        Ok(key) => json_resp(StatusCode::OK, json!({"code": 200, "unikey": key})),
        Err(e) => error_detail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct QrKeyQuery {
    key: String,
}

async fn ncm_qr_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<QrKeyQuery>,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    match state.ncm_client.get_qr_code(&q.key).await {
        Ok(qrimg) => json_resp(StatusCode::OK, json!({"code": 200, "qrimg": qrimg})),
        Err(e) => error_detail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn ncm_qr_check(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<QrKeyQuery>,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    let data = state.ncm_client.check_qr_status(&q.key).await;
    if data.get("code").and_then(Value::as_i64) == Some(803) {
        let cookie = data
            .get("cookie")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(ref c) = cookie {
            let _ = state.ncm_cookies.save_cookie(c);
            let _ = state.ncm_cookies.refresh_cache();
            state.audio_urls.clear();
        }
        let mut sanitized = match data {
            Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        sanitized.remove("cookie");
        sanitized.insert("has_cookie".to_string(), json!(cookie.is_some()));
        return json_resp(StatusCode::OK, Value::Object(sanitized));
    }
    json_resp(StatusCode::OK, data)
}

async fn ncm_user_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    let Some(cookie) = state.ncm_cookies.load_cookie(true) else {
        return error_detail(StatusCode::UNAUTHORIZED, "未登录");
    };
    match state.ncm_client.get_user_account(&cookie).await {
        Some(data) => json_resp(StatusCode::OK, data),
        None => error_detail(StatusCode::UNAUTHORIZED, "未登录或 Cookie 已失效"),
    }
}

async fn ncm_logout(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    let result = state.ncm_client.logout(&state.ncm_cookies).await;
    state.audio_urls.clear();
    json_resp(StatusCode::OK, result)
}

async fn ncm_sms_send(State(state): State<Arc<AppState>>, req: Request) -> Response {
    if let Err(resp) = require_admin(&state, req.headers(), req.uri()) {
        return resp;
    }
    let client_ip = get_real_ip(req.headers(), peer_from_req(&req));
    if !state.rate_limiter.allow("sms_send", &client_ip, 3, 60) {
        return json_resp(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"code": 429, "message": "短信发送过于频繁，请稍后再试"}),
        );
    }

    let body = match extract_body_fields(req, &state).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let phone = body.get("phone").map(|s| s.trim()).unwrap_or("");
    if phone.is_empty() {
        return error_detail(StatusCode::BAD_REQUEST, "必须通过请求体提供 phone");
    }

    let result = state.ncm_client.send_sms(phone).await;
    json_resp(StatusCode::OK, result)
}

async fn ncm_sms_verify(State(state): State<Arc<AppState>>, req: Request) -> Response {
    if let Err(resp) = require_admin(&state, req.headers(), req.uri()) {
        return resp;
    }
    let body = match extract_body_fields(req, &state).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let phone = body.get("phone").map(|s| s.trim()).unwrap_or("");
    let captcha = body.get("captcha").map(|s| s.trim()).unwrap_or("");
    if phone.is_empty() || captcha.is_empty() {
        return error_detail(StatusCode::BAD_REQUEST, "必须通过请求体提供 phone 与 captcha");
    }

    let mut result = state.ncm_client.verify_sms(phone, captcha).await;
    if result.get("code").and_then(Value::as_i64) == Some(200) {
        if let Some(cookie) = result
            .get("cookie")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let _ = state.ncm_cookies.save_cookie(cookie);
            let _ = state.ncm_cookies.refresh_cache();
            state.audio_urls.clear();
            return json_resp(
                StatusCode::OK,
                json!({"code": 200, "message": "登录成功", "has_cookie": true}),
            );
        }
    }
    if let Some(obj) = result.as_object_mut() {
        obj.remove("cookie");
    }
    json_resp(StatusCode::OK, result)
}

async fn ncm_password_login(State(state): State<Arc<AppState>>, req: Request) -> Response {
    if let Err(resp) = require_admin(&state, req.headers(), req.uri()) {
        return resp;
    }
    let body = match extract_body_fields(req, &state).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let phone = body.get("phone").map(|s| s.trim()).unwrap_or("");
    let password = body.get("password").map(|s| s.trim()).unwrap_or("");
    if phone.is_empty() || password.is_empty() {
        return error_detail(
            StatusCode::BAD_REQUEST,
            "必须通过请求体提供 phone 与 password",
        );
    }

    let mut result = state.ncm_client.phone_password_login(phone, password).await;
    if result.get("code").and_then(Value::as_i64) == Some(200) {
        if let Some(cookie) = result
            .get("cookie")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let _ = state.ncm_cookies.save_cookie(cookie);
            let _ = state.ncm_cookies.refresh_cache();
            state.audio_urls.clear();
            return json_resp(
                StatusCode::OK,
                json!({"code": 200, "message": "登录成功", "has_cookie": true}),
            );
        }
    }
    if let Some(obj) = result.as_object_mut() {
        obj.remove("cookie");
    }
    json_resp(StatusCode::OK, result)
}

async fn ncm_cookie_import(State(state): State<Arc<AppState>>, req: Request) -> Response {
    if let Err(resp) = require_admin(&state, req.headers(), req.uri()) {
        return resp;
    }

    // Explicitly reject cookies passed in URL query string
    if let Some(q) = req.uri().query() {
        for (k, _) in form_urlencoded::parse(q.as_bytes()) {
            if k == "cookie" {
                return error_detail(StatusCode::BAD_REQUEST, "禁止通过 URL Query 传递 Cookie");
            }
        }
    }

    let body = match extract_body_fields(req, &state).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let cookie = body.get("cookie").map(|s| s.trim()).unwrap_or("");
    if cookie.len() < 10 {
        return error_detail(StatusCode::BAD_REQUEST, "Cookie 格式不正确");
    }

    if let Err(e) = state.ncm_cookies.save_cookie(cookie) {
        return error_detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let _ = state.ncm_cookies.refresh_cache();
    state.audio_urls.clear();
    json_resp(
        StatusCode::OK,
        json!({"code": 200, "message": "Cookie 导入成功", "has_cookie": true}),
    )
}

async fn ncm_cookie_refresh(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    match state.ncm_cookies.refresh_cache() {
        Some(_) => {
            state.audio_urls.clear();
            json_resp(
                StatusCode::OK,
                json!({"code": 200, "message": "Cookie 刷新成功", "has_cookie": true}),
            )
        }
        None => json_resp(
            StatusCode::NOT_FOUND,
            json!({"code": 404, "message": "未找到 Cookie", "has_cookie": false}),
        ),
    }
}

// ==================== Admin Bilibili Routes ====================

async fn bili_login_qr(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    match state.bili_client.get_qr_code().await {
        Ok((qr_url, qr_key)) => {
            let qr_url_clone = qr_url.clone();
            let img_b64 = tokio::task::spawn_blocking(move || {
                crate::bili::BiliClient::render_qr_png_base64(&qr_url_clone).ok()
            })
            .await
            .ok()
            .flatten();

            let mut resp = json!({
                "code": 200,
                "qr_url": qr_url,
                "qr_key": qr_key,
            });
            if let Some(b64) = img_b64 {
                resp["qr_img"] = json!(format!("data:image/png;base64,{b64}"));
            }
            json_resp(StatusCode::OK, resp)
        }
        Err(e) => error_detail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct BiliPollQuery {
    qr_key: String,
}

async fn bili_login_poll(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<BiliPollQuery>,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    match state.bili_client.poll_qr_status(&q.qr_key).await {
        Ok(res) => {
            if res.code == 0 {
                if let Some(ref cookies) = res.cookies {
                    let _ = state.bili_cookies.save_cookie(cookies);
                    state.bili_streams.clear();
                }
            }
            json_resp(
                StatusCode::OK,
                json!({"code": res.code, "message": res.message}),
            )
        }
        Err(e) => error_detail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn bili_login_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    let Some(cookies) = state.bili_cookies.load_cookie(true) else {
        return json_resp(
            StatusCode::OK,
            json!({"code": 401, "logged_in": false, "message": "未登录"}),
        );
    };
    let info = state.bili_client.get_login_info(&cookies).await;
    let mut map = match info {
        Value::Object(m) => m,
        _ => serde_json::Map::new(),
    };
    map.insert("code".to_string(), json!(200));
    json_resp(StatusCode::OK, Value::Object(map))
}

async fn bili_logout(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    state.bili_cookies.clear_cookie();
    state.bili_streams.clear();
    json_resp(StatusCode::OK, json!({"code": 200, "message": "已退出登录"}))
}

// ==================== Public Bilibili Search & Video Info Routes ====================

#[derive(Deserialize)]
struct BiliSearchQuery {
    keywords: String,
    #[serde(default = "default_bili_search_page")]
    page: i32,
    #[serde(default = "default_bili_search_limit")]
    limit: i32,
}

fn default_bili_search_page() -> i32 {
    1
}

fn default_bili_search_limit() -> i32 {
    10
}

async fn api_bili_search(
    State(state): State<Arc<AppState>>,
    Query(q): Query<BiliSearchQuery>,
) -> Response {
    let kw = q.keywords.trim();
    if kw.is_empty() {
        return json_resp(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "detail": "请提供搜索关键词", "videos": []}),
        );
    }
    let cookies = state.bili_cookies.load_cookie(true);
    match state
        .bili_client
        .search_videos(kw, q.page.max(1), q.limit.clamp(1, 30), cookies.as_ref())
        .await
    {
        Ok(videos) => json_resp(StatusCode::OK, json!({"ok": true, "videos": videos})),
        Err(BiliError::InvalidFormat(msg)) => json_resp(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "detail": msg, "videos": []}),
        ),
        Err(BiliError::Upstream(msg)) => json_resp(
            StatusCode::BAD_GATEWAY,
            json!({"ok": false, "detail": msg, "videos": []}),
        ),
    }
}

#[derive(Deserialize)]
struct BiliInfoQuery {
    q: String,
}

async fn api_bili_info(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BiliInfoQuery>,
) -> Response {
    let raw = query.q.trim();
    if raw.is_empty() {
        return json_resp(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "detail": "请提供 BV 号、AV 号或 B站视频链接"}),
        );
    }
    let (_, target_opt) = state.bili_client.detect_bili_target(Some(raw)).await;
    let Some(target) = target_opt else {
        return json_resp(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "detail": "无效的 B站 BV/AV 号或视频链接"}),
        );
    };

    let cookies = state.bili_cookies.load_cookie(true);
    match state
        .bili_client
        .get_video_info(&target, cookies.as_ref())
        .await
    {
        Ok(video) => json_resp(StatusCode::OK, json!({"ok": true, "video": video})),
        Err(BiliError::InvalidFormat(msg)) => json_resp(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "detail": msg}),
        ),
        Err(BiliError::Upstream(msg)) => json_resp(
            StatusCode::BAD_GATEWAY,
            json!({"ok": false, "detail": msg}),
        ),
    }
}

// ==================== VRChat Routes (/play/vrc & /play/vrc/cover) ====================

#[derive(Deserialize)]
struct PlayVrcQuery {
    id: Option<String>,
    keywords: Option<String>,
    #[serde(default = "flex_serde::default_standard")]
    level: String,
    #[serde(default, deserialize_with = "flex_serde::de_bool_false")]
    unblock: bool,
    user: Option<String>,
    bvid: Option<String>,
    #[serde(default = "flex_serde::default_qn")]
    qn: i32,
    #[serde(default, deserialize_with = "flex_serde::de_bool_false")]
    danmaku: bool,
}

async fn play_vrc_main(
    State(state): State<Arc<AppState>>,
    method: Method,
    Query(q): Query<PlayVrcQuery>,
    req: Request,
) -> Response {
    if let Err(resp) = validate_level(&q.level) {
        return resp;
    }
    let headers = req.headers();
    let client_ip = get_real_ip(headers, peer_from_req(&req));

    // 1. Detect Bilibili intent
    let (is_bili_intent, detected_target) = if let Some(bvid_raw) =
        q.bvid.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        let (_, target) = state.bili_client.detect_bili_target(Some(bvid_raw)).await;
        (true, target)
    } else if let Some(id_raw) = q.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        state.bili_client.detect_bili_target(Some(id_raw)).await
    } else {
        (false, None)
    };

    if is_bili_intent {
        let Some(target) = detected_target else {
            return error_detail(StatusCode::BAD_REQUEST, "无效的 B站 BV 号或链接");
        };
        state.ip_sessions.clear(&client_ip);

        // Reuse /play/vrc as the danmaku/metadata JSON endpoint for VRChat VRCStringDownloader
        // (User-Agent: UnityPlayer/...), Accept: application/json, or explicit ?danmaku=1.
        // Media players (AVPro/UnityVideo/VLC/HEAD/Range) and plain direct links keep 302 redirect.
        if q.danmaku || is_vrc_string_downloader_request(&method, headers) {
            let cookies = state.bili_cookies.load_cookie(true);
            let info_res = state
                .bili_client
                .get_video_info(&target, cookies.as_ref())
                .await;

            let (resolved_bvid, resolved_cid, title, artist, duration_ms) = match info_res {
                Ok(info) => {
                    let selected_page = info
                        .pages
                        .iter()
                        .find(|p| p.page == info.default_page)
                        .or_else(|| info.pages.first());
                    let cid = selected_page.map(|p| p.cid).unwrap_or(0);
                    let dur = selected_page
                        .map(|p| p.duration_ms)
                        .filter(|&d| d > 0)
                        .unwrap_or(info.duration_ms);
                    let display_title = if info.pages.len() > 1 {
                        if let Some(p) = selected_page {
                            if !p.part.is_empty() && p.part != info.title {
                                format!("{} - P{} {}", info.title, p.page, p.part)
                            } else {
                                info.title.clone()
                            }
                        } else {
                            info.title.clone()
                        }
                    } else {
                        info.title.clone()
                    };
                    (info.bvid, cid, display_title, info.artist, dur)
                }
                Err(_) => {
                    let bvid = target.bvid.clone().unwrap_or_default();
                    let cid = if !bvid.is_empty() {
                        state
                            .bili_client
                            .get_cid(&bvid, cookies.as_ref())
                            .await
                            .ok()
                            .and_then(|s| s.parse::<i64>().ok())
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    (bvid.clone(), cid, bvid, "Bilibili".to_string(), 0)
                }
            };

            let dm = resolve_bili_danmaku_for_vrc(&state, &resolved_bvid, resolved_cid, duration_ms)
                .await;

            return vrc_public_json(
                StatusCode::OK,
                json!({
                    "mediaType": "video",
                    "isVideo": true,
                    "source": "bili",
                    "bvid": resolved_bvid,
                    "cid": dm.cid,
                    "songName": title,
                    "artist": artist,
                    "danmaku": dm.tsv,
                    "danmakuCount": dm.count,
                    "danmakuFormat": dm.source_format,
                    "lyric": "",
                    "transLyric": "",
                    "yrcLyric": "",
                    "ytlrcLyric": "",
                    "romaLyric": "",
                }),
                true,
            );
        }

        let cookies = state.bili_cookies.load_cookie(true);
        let play_res = if let (Some(ref bvid), 1) = (&target.bvid, target.page) {
            state
                .bili_client
                .get_play_url(bvid, q.qn, cookies.as_ref())
                .await
        } else {
            match state
                .bili_client
                .get_video_info(&target, cookies.as_ref())
                .await
            {
                Ok(info) => {
                    let selected_cid = info
                        .pages
                        .iter()
                        .find(|p| p.page == info.default_page)
                        .or_else(|| info.pages.first())
                        .map(|p| p.cid)
                        .unwrap_or(0);
                    if selected_cid > 0 {
                        state
                            .bili_client
                            .get_play_url_for_cid(&info.bvid, selected_cid, q.qn, cookies.as_ref())
                            .await
                            .map(|s| s.url)
                    } else {
                        state
                            .bili_client
                            .get_play_url(&info.bvid, q.qn, cookies.as_ref())
                            .await
                    }
                }
                Err(e) => Err(e),
            }
        };

        match play_res {
            Ok(video_url) => {
                return redirect_with_headers(
                    StatusCode::FOUND,
                    &video_url,
                    &[
                        ("Cache-Control", "no-store, no-cache, must-revalidate"),
                        ("Pragma", "no-cache"),
                        ("Vary", "User-Agent, Range"),
                    ],
                );
            }
            Err(BiliError::InvalidFormat(msg)) => {
                return error_detail(StatusCode::BAD_REQUEST, msg);
            }
            Err(BiliError::Upstream(msg)) => {
                return error_detail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("获取视频流失败: {msg}"),
                );
            }
        }
    }

    // 2. NetEase Cloud Music branch
    let mut song_id_opt = q
        .id
        .as_deref()
        .map(extract_song_id_from_url)
        .filter(|s| !s.is_empty());

    if let Some(user) = q.user.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        if let Some(ref sid) = song_id_opt {
            if sid.chars().all(|c| c.is_ascii_digit()) {
                state.user_bindings.set(user, sid.clone(), true);
            }
        } else if q.keywords.as_deref().unwrap_or("").trim().is_empty() {
            if let Some(binding) = state.user_bindings.get(user) {
                song_id_opt = Some(binding.song_id);
            }
        }
    }

    let mut target_id = song_id_opt;
    if let Some(kw) = q.keywords.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let already_numeric = target_id
            .as_deref()
            .is_some_and(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()));
        if !already_numeric {
            let res = state.ncm_client.search_song(kw, 1, 0, 1).await;
            if let Some(first_id) = res
                .get("result")
                .and_then(|r| r.get("songs"))
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|s| s.get("id"))
                .and_then(Value::as_i64)
            {
                target_id = Some(first_id.to_string());
            }
        }
    }

    let Some(target_str) = target_id else {
        return error_detail(StatusCode::BAD_REQUEST, "ID Missing");
    };
    let Ok(parsed_song_id) = target_str.trim().parse::<i64>() else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的歌曲 ID");
    };

    let is_player_request = is_vrc_player_request(&method, headers);

    // Branch A: Media player -> 302 redirect to stable cached audio URL (with lossless FLAC-in-MP4 remux)
    if is_player_request {
        // Keep IP cover session alive for player-first or >10m replay requests
        if !state.ip_sessions.contains(&client_ip) {
            state.ip_sessions.set(&client_ip, parsed_song_id);
        }

        if let Some((final_url, is_flac, cache_key)) =
            resolve_cached_audio_for_vrc(&state, parsed_song_id, &q.level, q.unblock).await
        {
            // Raw `.flac` streams over HTTP suffer from +0.6s~+1.0s seek desync and rapid-seek
            // `LoadFailed` crashes in Windows Media Foundation (`MFFlacSrcSnk.dll`).
            // Losslessly remuxing into an MP4 container (`-c:a copy -movflags +faststart`) keeps
            // bit-exact FLAC quality while enabling sample-accurate `MFMP4SrcSnk.dll` seeking.
            let target_location = if is_flac {
                let remux_key = format!("{parsed_song_id}_{}", q.level);
                if state
                    .audio_remux
                    .get_or_remux_flac_to_mp4(&remux_key, &final_url)
                    .await
                    .is_some()
                {
                    build_public_audio_cache_url(headers, &remux_key)
                } else {
                    // Evict possibly-expired/403 cached upstream URL so the next retry refreshes cleanly
                    state.audio_urls.invalidate(&cache_key);
                    final_url
                }
            } else {
                final_url
            };

            return redirect_with_headers(
                StatusCode::FOUND,
                &target_location,
                &[
                    ("Cache-Control", "no-store, no-cache, must-revalidate, max-age=0"),
                    ("Pragma", "no-cache"),
                    ("Vary", "User-Agent, Range, Accept"),
                ],
            );
        }
        return error_detail(StatusCode::NOT_FOUND, "Audio URL Not Found");
    }

    // Branch B: Udon / Browser JSON lyrics + metadata (with YRC word-by-word enhancement)
    state.ip_sessions.set(&client_ip, parsed_song_id);

    let mut song_name = "未知歌曲".to_string();
    let mut artist_name = "未知歌手".to_string();

    if let Some(detail) = state
        .ncm_client
        .get_song_detail_cached(&state.db, parsed_song_id)
        .await
    {
        if let Some(song) = detail
            .get("songs")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        {
            if let Some(name) = song
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                song_name = name.to_string();
            }
            if let Some(ar_list) = song.get("ar").and_then(Value::as_array) {
                let names: Vec<&str> = ar_list
                    .iter()
                    .filter_map(|ar| {
                        ar.get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .collect();
                if !names.is_empty() {
                    artist_name = names.join(", ");
                }
            }
        }
    }

    let lyrics_res = fetch_lyrics_for_vrc(
        &state.http,
        &state.db,
        &state.config.lyrics_primary_url,
        state.ncm_client.api_base_url(),
        state.ncm_client.real_ip(),
        state.config.lyrics_retry_backoff_ms,
        parsed_song_id,
    )
    .await;

    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    resp_headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp_headers.insert(
        header::VARY,
        HeaderValue::from_static("User-Agent, Range, Accept"),
    );

    (
        StatusCode::OK,
        resp_headers,
        Json(json!({
            "songName": song_name,
            "artist": artist_name,
            "lyric": lyrics_res.lrc,
            "transLyric": lyrics_res.trans,
            "yrcLyric": lyrics_res.yrc,
            "ytlrcLyric": lyrics_res.ytlrc,
            "romaLyric": lyrics_res.roma,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct CoverQuery {
    id: Option<String>,
}

enum CoverFetchError {
    NotFound,
    BadGateway,
}

fn is_vrc_player_request(method: &Method, headers: &HeaderMap) -> bool {
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    let has_range = headers.get(header::RANGE).is_some();
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();

    let is_media_accept = (accept.contains("audio/") || accept.contains("video/"))
        && !accept.contains("text/html")
        && !accept.contains("application/json");
    let is_player_ua = PLAYER_UA_KEYWORDS.iter().any(|kw| user_agent.contains(kw));
    *method == Method::HEAD || has_range || is_media_accept || is_player_ua
}

/// Detect VRChat `VRCStringDownloader` (`User-Agent: UnityPlayer/...`) or explicit JSON metadata
/// requests so `/play/vrc?bvid=...` can return danmaku JSON while preserving 302 redirects for
/// video players, browsers, and legacy plain requests.
fn is_vrc_string_downloader_request(method: &Method, headers: &HeaderMap) -> bool {
    if *method != Method::GET || is_vrc_player_request(method, headers) {
        return false;
    }
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    user_agent.contains("unityplayer")
        || (accept.contains("application/json") && !accept.contains("text/html"))
}

/// Resolve cached Bilibili danmaku for a `(bvid, cid)` pair, resolving `cid` lazily if `cid <= 0`.
async fn resolve_bili_danmaku_for_vrc(
    state: &AppState,
    bvid: &str,
    cid: i64,
    duration_ms: i64,
) -> CachedDanmaku {
    let cookies = state.bili_cookies.load_cookie(true);
    let resolved_cid = if cid > 0 {
        cid
    } else if !bvid.trim().is_empty() {
        state
            .bili_client
            .get_cid(bvid.trim(), cookies.as_ref())
            .await
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
    } else {
        0
    };

    fetch_danmaku_cached(
        &state.danmaku_cache,
        &state.bili_client,
        resolved_cid,
        duration_ms,
        cookies.as_ref(),
    )
    .await
}

/// Fetch 512x512 album cover bytes with 30 MB RAM LRU caching and per-`song_id` single-flight
/// deduplication. Shared by `/play/vrc/cover`, `/vrc/g/c/{slot}`, and background prefetch warm-up.
async fn fetch_cover_bytes_cached(
    state: &AppState,
    song_id: i64,
    pic_url_hint: Option<&str>,
) -> Result<(Bytes, String), CoverFetchError> {
    if let Some((bytes, media_type, _)) = state.cover_cache.get(song_id) {
        return Ok((bytes, media_type));
    }

    let lock = state.cover_cache.acquire_flight_lock(song_id);
    let result = async {
        let _guard = lock.lock().await;
        if let Some((bytes, media_type, _)) = state.cover_cache.get(song_id) {
            return Ok((bytes, media_type));
        }

        let raw_cover_url = match pic_url_hint.map(str::trim).filter(|s| !s.is_empty()) {
            Some(u) => u.to_string(),
            None => {
                let Some(detail) = state
                    .ncm_client
                    .get_song_detail_cached(&state.db, song_id)
                    .await
                else {
                    return Err(CoverFetchError::NotFound);
                };
                match detail
                    .get("songs")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|s| s.get("al"))
                    .and_then(|al| al.get("picUrl"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    Some(u) => u.to_string(),
                    None => return Err(CoverFetchError::NotFound),
                }
            }
        };

        let base_cover = raw_cover_url.split('?').next().unwrap_or(&raw_cover_url);
        let cover_url = format!("{base_cover}?param=512y512");

        let img_resp = match state
            .http
            .get(&cover_url)
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                warn!("Cover proxy upstream error: {e}");
                return Err(CoverFetchError::BadGateway);
            }
        };

        let upstream_status = img_resp.status();
        if upstream_status != reqwest::StatusCode::OK {
            return if upstream_status == reqwest::StatusCode::NOT_FOUND {
                Err(CoverFetchError::NotFound)
            } else {
                Err(CoverFetchError::BadGateway)
            };
        }

        let content_type = img_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();

        if !content_type.starts_with("image/") {
            return Err(CoverFetchError::BadGateway);
        }

        let media_type = content_type
            .split(';')
            .next()
            .unwrap_or("image/jpeg")
            .trim()
            .to_string();

        let bytes = match img_resp.bytes().await {
            Ok(b) => b,
            Err(_) => return Err(CoverFetchError::BadGateway),
        };

        state
            .cover_cache
            .set(song_id, bytes.clone(), media_type.clone());
        Ok((bytes, media_type))
    }
    .await;

    state.cover_cache.release_flight_lock(song_id, lock);
    result
}

/// Fetch and cache a Bilibili video thumbnail (`pic_url`) in the shared 30 MB LRU `CoverCache`,
/// sending `Referer: https://www.bilibili.com/` so `hdslb.com` anti-hotlink checks succeed.
async fn fetch_bili_cover_bytes_cached(
    state: &AppState,
    pic_url: &str,
) -> Result<(Bytes, String), CoverFetchError> {
    let trimmed = pic_url.trim();
    if trimmed.is_empty() {
        return Err(CoverFetchError::NotFound);
    }
    let cache_key = format!("url:{trimmed}");
    if let Some((bytes, media_type, _)) = state.cover_cache.get_by_key(&cache_key) {
        return Ok((bytes, media_type));
    }

    let lock = state.cover_cache.acquire_flight_lock_by_key(&cache_key);
    let result = async {
        let _guard = lock.lock().await;
        if let Some((bytes, media_type, _)) = state.cover_cache.get_by_key(&cache_key) {
            return Ok((bytes, media_type));
        }

        let img_resp = match state
            .http
            .get(trimmed)
            .header("User-Agent", BILI_MODERN_USER_AGENT)
            .header("Referer", "https://www.bilibili.com/")
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                warn!("Bilibili cover proxy upstream error: {e}");
                return Err(CoverFetchError::BadGateway);
            }
        };

        let upstream_status = img_resp.status();
        if upstream_status != reqwest::StatusCode::OK {
            return if upstream_status == reqwest::StatusCode::NOT_FOUND {
                Err(CoverFetchError::NotFound)
            } else {
                Err(CoverFetchError::BadGateway)
            };
        }

        let content_type = img_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();

        if !content_type.starts_with("image/") {
            return Err(CoverFetchError::BadGateway);
        }

        let media_type = content_type
            .split(';')
            .next()
            .unwrap_or("image/jpeg")
            .trim()
            .to_string();

        let bytes = match img_resp.bytes().await {
            Ok(b) => b,
            Err(_) => return Err(CoverFetchError::BadGateway),
        };

        state
            .cover_cache
            .set_by_key(cache_key.clone(), bytes.clone(), media_type.clone());
        Ok((bytes, media_type))
    }
    .await;

    state.cover_cache.release_flight_lock_by_key(&cache_key, lock);
    result
}

async fn play_vrc_cover(
    State(state): State<Arc<AppState>>,
    Query(q): Query<CoverQuery>,
    req: Request,
) -> Response {
    let song_id = if let Some(raw) = q.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let extracted = extract_song_id_from_url(raw);
        match extracted.parse::<i64>() {
            Ok(id) => id,
            Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的歌曲 ID"),
        }
    } else {
        let client_ip = get_real_ip(req.headers(), peer_from_req(&req));
        match state.ip_sessions.get(&client_ip) {
            Some(id) => id,
            None => return StatusCode::NOT_FOUND.into_response(),
        }
    };

    match fetch_cover_bytes_cached(&state, song_id, None).await {
        Ok((bytes, media_type)) => {
            let mut resp_headers = HeaderMap::new();
            if let Ok(hv) = HeaderValue::from_str(&media_type) {
                resp_headers.insert(header::CONTENT_TYPE, hv);
            }
            resp_headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-cache, no-store"),
            );
            (StatusCode::OK, resp_headers, bytes).into_response()
        }
        Err(CoverFetchError::NotFound) => StatusCode::NOT_FOUND.into_response(),
        Err(CoverFetchError::BadGateway) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

async fn play_vrc_cached_audio(
    State(state): State<Arc<AppState>>,
    method: Method,
    AxumPath(file): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(key) = file.strip_suffix(".mp4") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some((song_id, level)) = AudioRemuxCache::parse_key(key) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !is_valid_audio_level(&level) {
        return StatusCode::BAD_REQUEST.into_response();
    }

    // Fast path: cached on disk; fallback: transparently re-remux on LRU eviction instead of 404
    let path = if let Some(hit) = state.audio_remux.get_cached(key) {
        hit
    } else if let Some((source_url, is_flac, cache_key)) =
        resolve_cached_audio_for_vrc(&state, song_id, &level, false).await
    {
        if !is_flac {
            return redirect_with_headers(
                StatusCode::FOUND,
                &source_url,
                &[("Cache-Control", "no-store, no-cache, must-revalidate")],
            );
        }
        match state.audio_remux.get_or_remux_flac_to_mp4(key, &source_url).await {
            Some(p) => p,
            None => {
                state.audio_urls.invalidate(&cache_key);
                return StatusCode::NOT_FOUND.into_response();
            }
        }
    } else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    serve_inline_audio_with_range(&path, &file, "audio/mp4", range, method == Method::HEAD).await
}

// ==================== Music, Playlist, Stream & Search Routes ====================

#[derive(Deserialize)]
struct ResolveQuery {
    id: i64,
    #[serde(default = "flex_serde::default_standard")]
    level: String,
    #[serde(default, deserialize_with = "flex_serde::de_bool_false")]
    unblock: bool,
    #[serde(default, deserialize_with = "flex_serde::de_bool_false")]
    #[allow(dead_code)]
    simple: bool,
    #[serde(default, deserialize_with = "flex_serde::de_bool_false")]
    #[allow(dead_code)]
    use_gpu: bool,
    #[serde(default, deserialize_with = "flex_serde::de_opt_usize")]
    #[allow(dead_code)]
    threads: Option<usize>,
    gpu_device: Option<String>,
}

async fn resolve_song(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ResolveQuery>,
) -> Response {
    if let Err(resp) = validate_level(&q.level) {
        return resp;
    }
    if let Err(resp) = validate_gpu_device(q.gpu_device.as_deref()) {
        return resp;
    }
    let cookie = state.ncm_cookies.load_cookie(true);
    let result = state
        .ncm_client
        .get_download_url(q.id, &q.level, q.unblock, cookie)
        .await;
    let status = if result.get("success").and_then(Value::as_bool) == Some(true) {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    json_resp(status, result)
}

#[derive(Deserialize)]
struct SongDetailQuery {
    id: String,
    #[serde(default = "flex_serde::default_standard")]
    level: String,
    #[serde(default, deserialize_with = "flex_serde::de_bool_false")]
    unblock: bool,
}

async fn song_detail(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SongDetailQuery>,
) -> Response {
    if let Err(resp) = validate_level(&q.level) {
        return resp;
    }
    let mut data = state.ncm_client.get_song_detail(&q.id).await;
    if data.get("code").and_then(Value::as_i64) == Some(200)
        && data
            .get("songs")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    {
        match q.id.trim().parse::<i64>() {
            Ok(song_id) => {
                let cookie = state.ncm_cookies.load_cookie(true);
                let url_res = state
                    .ncm_client
                    .get_download_url(song_id, &q.level, q.unblock, cookie)
                    .await;
                let ok = url_res.get("success").and_then(Value::as_bool) == Some(true);
                let url_val = url_res
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let err_msg = url_res
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("无法获取播放链接")
                    .to_string();

                if let Some(songs) = data.get_mut("songs").and_then(Value::as_array_mut) {
                    for song in songs {
                        if let Some(obj) = song.as_object_mut() {
                            if ok && url_val.is_some() {
                                obj.insert("playUrl".into(), json!(url_val));
                                obj.insert("playLevel".into(), json!(q.level));
                                obj.insert("playSuccess".into(), json!(true));
                            } else {
                                obj.insert("playUrl".into(), Value::Null);
                                obj.insert("playLevel".into(), json!(q.level));
                                obj.insert("playSuccess".into(), json!(false));
                                obj.insert("playError".into(), json!(err_msg));
                            }
                        }
                    }
                }
            }
            Err(_) => {
                if let Some(songs) = data.get_mut("songs").and_then(Value::as_array_mut) {
                    for song in songs {
                        if let Some(obj) = song.as_object_mut() {
                            obj.insert("playUrl".into(), Value::Null);
                            obj.insert("playSuccess".into(), json!(false));
                            obj.insert("playError".into(), json!("无效的歌曲 ID"));
                        }
                    }
                }
            }
        }
    }
    json_resp(StatusCode::OK, data)
}

#[derive(Deserialize)]
struct PlaylistQuery {
    id: String,
}

async fn playlist_detail(
    State(state): State<Arc<AppState>>,
    Query(q): Query<PlaylistQuery>,
) -> Response {
    let cookie = state.ncm_cookies.load_cookie(true);
    let data = state
        .ncm_client
        .get_playlist_detail(&q.id, cookie.as_deref())
        .await;
    json_resp(StatusCode::OK, data)
}

async fn playlist_tracks(
    State(state): State<Arc<AppState>>,
    Query(q): Query<PlaylistQuery>,
) -> Response {
    let raw = q.id.trim();
    let playlist_id = if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_digit()) {
        raw.to_string()
    } else {
        static RE_PL: OnceLock<Regex> = OnceLock::new();
        let re = RE_PL.get_or_init(|| Regex::new(r"[?&]id=(\d+)").unwrap());
        match re.captures(raw).and_then(|c| c.get(1)) {
            Some(m) => m.as_str().to_string(),
            None => {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({"code": 400, "message": "无效的歌单ID或URL"}),
                );
            }
        }
    };

    let cookie = state.ncm_cookies.load_cookie(true);
    let data = state
        .ncm_client
        .get_playlist_tracks(&playlist_id, cookie.as_deref())
        .await;
    let status = if data["code"] == 200 {
        StatusCode::OK
    } else {
        StatusCode::BAD_GATEWAY
    };
    json_resp(status, data)
}

#[derive(Deserialize)]
struct PlayQuery {
    id: Option<String>,
    keywords: Option<String>,
    #[serde(default = "flex_serde::default_standard")]
    level: String,
    #[serde(default, deserialize_with = "flex_serde::de_bool_false")]
    unblock: bool,
}

async fn resolve_id_or_keywords(
    state: &AppState,
    id: Option<&str>,
    keywords: Option<&str>,
) -> Result<(i64, Option<(String, String)>), Response> {
    let id_trimmed = id.map(str::trim).filter(|s| !s.is_empty());
    let kw_trimmed = keywords.map(str::trim).filter(|s| !s.is_empty());

    if id_trimmed.is_none() && kw_trimmed.is_none() {
        return Err(error_detail(
            StatusCode::BAD_REQUEST,
            "必须提供 id 或 keywords 参数",
        ));
    }

    let id_is_digits = id_trimmed.is_some_and(|s| s.chars().all(|c| c.is_ascii_digit()));
    if let (Some(kw), false) = (kw_trimmed, id_is_digits) {
        let search_res = state.ncm_client.search_song(kw, 1, 0, 1).await;
        if search_res.get("code").and_then(Value::as_i64) != Some(200) {
            return Err(error_detail(StatusCode::NOT_FOUND, "搜索失败"));
        }
        let Some(first) = search_res
            .get("result")
            .and_then(|r| r.get("songs"))
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            return Err(error_detail(StatusCode::NOT_FOUND, "未找到相关歌曲"));
        };
        let Some(song_id) = first.get("id").and_then(Value::as_i64) else {
            return Err(error_detail(StatusCode::BAD_REQUEST, "无效的歌曲 ID"));
        };
        let song_name = first
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let artist = first
            .get("ar")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|ar| ar.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("未知歌手")
            .to_string();
        return Ok((song_id, Some((song_name, artist))));
    }

    let Ok(parsed) = id_trimmed.unwrap_or("").parse::<i64>() else {
        return Err(error_detail(StatusCode::BAD_REQUEST, "无效的歌曲 ID"));
    };
    Ok((parsed, None))
}

async fn play_redirect(
    State(state): State<Arc<AppState>>,
    Query(q): Query<PlayQuery>,
) -> Response {
    if let Err(resp) = validate_level(&q.level) {
        return resp;
    }
    let (song_id, _) = match resolve_id_or_keywords(
        &state,
        q.id.as_deref(),
        q.keywords.as_deref(),
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let cookie = state.ncm_cookies.load_cookie(true);
    let result = state
        .ncm_client
        .get_download_url(song_id, &q.level, q.unblock, cookie)
        .await;
    if result.get("success").and_then(Value::as_bool) == Some(true) {
        if let Some(url) = result.get("url").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return redirect_with_headers(StatusCode::TEMPORARY_REDIRECT, url, &[]);
        }
    }
    error_detail(StatusCode::NOT_FOUND, "无法获取歌曲链接")
}

async fn play_direct(
    State(state): State<Arc<AppState>>,
    Query(q): Query<PlayQuery>,
) -> Response {
    if let Err(resp) = validate_level(&q.level) {
        return resp;
    }
    let id_trimmed = q.id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let kw_trimmed = q.keywords.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if id_trimmed.is_none() && kw_trimmed.is_none() {
        return error_detail(StatusCode::BAD_REQUEST, "必须提供 id 或 keywords 参数");
    }

    let mut song_name_opt: Option<String> = None;
    let mut artist_opt: Option<String> = None;
    let id_is_digits = id_trimmed.is_some_and(|s| s.chars().all(|c| c.is_ascii_digit()));

    let song_id = if let (Some(kw), false) = (kw_trimmed, id_is_digits) {
        let search_res = state.ncm_client.search_song(kw, 1, 0, 1).await;
        if search_res.get("code").and_then(Value::as_i64) != Some(200) {
            return json_resp(
                StatusCode::NOT_FOUND,
                json!({"code": 404, "success": false, "message": "搜索失败"}),
            );
        }
        let Some(first) = search_res
            .get("result")
            .and_then(|r| r.get("songs"))
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            return json_resp(
                StatusCode::NOT_FOUND,
                json!({"code": 404, "success": false, "message": "未找到相关歌曲"}),
            );
        };
        song_name_opt = Some(
            first
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        );
        artist_opt = Some(
            first
                .get("ar")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|ar| ar.get("name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("未知歌手")
                .to_string(),
        );
        match first.get("id").and_then(Value::as_i64) {
            Some(id) => id,
            None => {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({"code": 400, "success": false, "message": "无效的歌曲 ID"}),
                );
            }
        }
    } else {
        match id_trimmed.unwrap_or("").parse::<i64>() {
            Ok(id) => id,
            Err(_) => {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({"code": 400, "success": false, "message": "无效的歌曲 ID"}),
                );
            }
        }
    };

    let cookie = state.ncm_cookies.load_cookie(true);
    let result = state
        .ncm_client
        .get_download_url(song_id, &q.level, q.unblock, cookie)
        .await;

    if result.get("success").and_then(Value::as_bool) == Some(true) {
        if let Some(url) = result.get("url").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            if song_name_opt.is_none() {
                if let Some(detail) = state
                    .ncm_client
                    .get_song_detail_cached(&state.db, song_id)
                    .await
                {
                    if let Some(song) = detail
                        .get("songs")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                    {
                        song_name_opt = Some(
                            song.get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        );
                        artist_opt = Some(
                            song.get("ar")
                                .and_then(Value::as_array)
                                .and_then(|a| a.first())
                                .and_then(|ar| ar.get("name"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("未知歌手")
                                .to_string(),
                        );
                    }
                }
            }

            let mut resp = json!({
                "code": 200,
                "success": true,
                "url": url,
                "song_id": song_id,
                "level": q.level,
            });
            if let Some(name) = song_name_opt {
                resp["song_name"] = json!(name);
            }
            if let Some(artist) = artist_opt {
                resp["artist"] = json!(artist);
            }
            return json_resp(StatusCode::OK, resp);
        }
    }

    json_resp(
        StatusCode::NOT_FOUND,
        json!({"code": 404, "success": false, "message": "无法获取歌曲链接", "song_id": song_id}),
    )
}

async fn stream_audio_proxy(
    State(state): State<Arc<AppState>>,
    method: Method,
    Query(q): Query<PlayQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = validate_level(&q.level) {
        return resp;
    }
    let extracted_id = q
        .id
        .as_deref()
        .map(extract_song_id_from_url)
        .filter(|s| !s.is_empty());
    let (song_id, _) = match resolve_id_or_keywords(
        &state,
        extracted_id.as_deref(),
        q.keywords.as_deref(),
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let Some((real_audio_url, is_flac, cache_key)) =
        resolve_cached_audio_for_vrc(&state, song_id, &q.level, q.unblock).await
    else {
        return error_detail(StatusCode::NOT_FOUND, "无法获取歌曲链接");
    };

    // Apply timeout ONLY to connecting & receiving response headers, NOT to total body streaming!
    let mut req_builder = if method == Method::HEAD {
        state.http.head(&real_audio_url)
    } else {
        state.http.get(&real_audio_url)
    }
    .header("User-Agent", "Mozilla/5.0");
    if method != Method::HEAD {
        if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
            req_builder = req_builder.header("Range", range);
        }
    }

    let upstream = match tokio::time::timeout(Duration::from_secs(15), req_builder.send()).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            state.audio_urls.invalidate(&cache_key);
            return error_detail(StatusCode::BAD_GATEWAY, format!("获取音频流失败: {e}"));
        }
        Err(_) => {
            return error_detail(StatusCode::GATEWAY_TIMEOUT, "连接上游音频流超时");
        }
    };

    let up_status = upstream.status();
    if up_status != reqwest::StatusCode::OK && up_status != reqwest::StatusCode::PARTIAL_CONTENT {
        if up_status == reqwest::StatusCode::FORBIDDEN || up_status == reqwest::StatusCode::NOT_FOUND {
            state.audio_urls.invalidate(&cache_key);
        }
        let code = StatusCode::from_u16(up_status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return error_detail(code, format!("无法获取音频流: HTTP {}", up_status.as_u16()));
    }

    let resp_status = if up_status == reqwest::StatusCode::PARTIAL_CONTENT {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };

    let upstream_ct = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("audio/mpeg");
    let content_type = if is_flac
        && (upstream_ct.to_ascii_lowercase().starts_with("audio/mpeg")
            || upstream_ct
                .to_ascii_lowercase()
                .starts_with("application/octet-stream"))
    {
        "audio/flac".to_string()
    } else {
        upstream_ct.to_string()
    };
    let content_length = upstream
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_range = upstream
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let mut resp_headers = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&content_type) {
        resp_headers.insert(header::CONTENT_TYPE, hv);
    }
    resp_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    if let Some(cl) = content_length.and_then(|s| HeaderValue::from_str(&s).ok()) {
        resp_headers.insert(header::CONTENT_LENGTH, cl);
    }
    if let Some(cr) = content_range.and_then(|s| HeaderValue::from_str(&s).ok()) {
        resp_headers.insert(header::CONTENT_RANGE, cr);
    }

    if method == Method::HEAD {
        return (resp_status, resp_headers, Body::empty()).into_response();
    }

    let body = Body::from_stream(upstream.bytes_stream());
    (resp_status, resp_headers, body).into_response()
}

#[derive(Deserialize)]
struct BiliDanmakuQuery {
    q: Option<String>,
    bvid: Option<String>,
    cid: Option<i64>,
    #[serde(default)]
    page: Option<i32>,
}

async fn api_bili_danmaku(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BiliDanmakuQuery>,
) -> Response {
    let raw_target = query
        .bvid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| query.q.as_deref().map(str::trim).filter(|s| !s.is_empty()));

    if raw_target.is_none() && query.cid.unwrap_or(0) <= 0 {
        return json_resp(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "detail": "请提供 bvid、q 或 cid 参数"}),
        );
    }

    let cookies = state.bili_cookies.load_cookie(true);
    let mut bvid = String::new();
    let mut cid = query.cid.unwrap_or(0);
    let mut title = String::new();
    let mut artist = String::new();
    let mut duration_ms = 0i64;

    if let Some(raw) = raw_target {
        let (_, target_opt) = state.bili_client.detect_bili_target(Some(raw)).await;
        let Some(mut target) = target_opt else {
            return json_resp(
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "detail": "无效的 B站 BV/AV 号或视频链接"}),
            );
        };
        if let Some(p) = query.page.filter(|&p| p >= 1) {
            target.page = p;
        }
        match state
            .bili_client
            .get_video_info(&target, cookies.as_ref())
            .await
        {
            Ok(info) => {
                bvid = info.bvid.clone();
                title = info.title.clone();
                artist = info.artist.clone();
                let selected = info
                    .pages
                    .iter()
                    .find(|p| p.page == info.default_page)
                    .or_else(|| info.pages.first());
                if cid <= 0 {
                    cid = selected.map(|p| p.cid).unwrap_or(0);
                }
                duration_ms = selected
                    .map(|p| p.duration_ms)
                    .filter(|&d| d > 0)
                    .unwrap_or(info.duration_ms);
            }
            Err(e) => {
                if cid <= 0 {
                    return json_resp(
                        StatusCode::BAD_GATEWAY,
                        json!({"ok": false, "detail": format!("获取视频信息失败: {e}")}),
                    );
                }
                bvid = target.bvid.unwrap_or_default();
            }
        }
    }

    let dm = resolve_bili_danmaku_for_vrc(&state, &bvid, cid, duration_ms).await;
    json_resp(
        StatusCode::OK,
        json!({
            "ok": true,
            "bvid": bvid,
            "cid": dm.cid,
            "title": title,
            "artist": artist,
            "source_format": dm.source_format,
            "total_raw": dm.total_raw,
            "count": dm.count,
            "tsv": dm.tsv,
            "items": dm.items,
        }),
    )
}

#[derive(Deserialize)]
struct LyricQuery {
    id: Option<String>,
    bvid: Option<String>,
    cid: Option<i64>,
    #[serde(default)]
    page: Option<i32>,
}

async fn get_lyric(State(state): State<Arc<AppState>>, Query(q): Query<LyricQuery>) -> Response {
    // Reuse /lyric as a Bilibili danmaku endpoint when `bvid`, `cid`, or a Bilibili URL/BV in `id` is supplied.
    let raw_bili = q
        .bvid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let bili_from_id = if raw_bili.is_none() {
        if let Some(id_str) = q.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let (is_bili, target) = state.bili_client.detect_bili_target(Some(id_str)).await;
            if is_bili {
                Some(target)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    if raw_bili.is_some() || bili_from_id.is_some() || q.cid.unwrap_or(0) > 0 {
        let cookies = state.bili_cookies.load_cookie(true);
        let target_opt = if let Some(raw) = raw_bili {
            state.bili_client.detect_bili_target(Some(&raw)).await.1
        } else {
            bili_from_id.flatten()
        };

        let mut bvid = String::new();
        let mut cid = q.cid.unwrap_or(0);
        let mut title = String::new();
        let mut artist = String::new();
        let mut duration_ms = 0i64;

        if let Some(mut target) = target_opt {
            if let Some(p) = q.page.filter(|&p| p >= 1) {
                target.page = p;
            }
            if let Ok(info) = state
                .bili_client
                .get_video_info(&target, cookies.as_ref())
                .await
            {
                bvid = info.bvid.clone();
                title = info.title.clone();
                artist = info.artist.clone();
                let selected = info
                    .pages
                    .iter()
                    .find(|p| p.page == info.default_page)
                    .or_else(|| info.pages.first());
                if cid <= 0 {
                    cid = selected.map(|p| p.cid).unwrap_or(0);
                }
                duration_ms = selected
                    .map(|p| p.duration_ms)
                    .filter(|&d| d > 0)
                    .unwrap_or(info.duration_ms);
            } else if let Some(bv) = target.bvid {
                bvid = bv;
            }
        } else if cid <= 0 {
            return error_detail(StatusCode::BAD_REQUEST, "无效的 B站 BV 号或链接");
        }

        let dm = resolve_bili_danmaku_for_vrc(&state, &bvid, cid, duration_ms).await;
        return json_resp(
            StatusCode::OK,
            json!({
                "code": 200,
                "mediaType": "video",
                "isVideo": true,
                "source": "bili",
                "bvid": bvid,
                "cid": dm.cid,
                "songName": title,
                "artist": artist,
                "danmakuFormat": dm.source_format,
                "totalRaw": dm.total_raw,
                "danmakuCount": dm.count,
                "danmaku": dm.tsv,
                "items": dm.items,
            }),
        );
    }

    let Some(song_id) = q
        .id
        .as_deref()
        .map(str::trim)
        .and_then(|s| s.parse::<i64>().ok())
    else {
        return error_detail(StatusCode::BAD_REQUEST, "缺少有效的歌曲 id 或 B站 bvid/cid 参数");
    };

    let (ok, data, error) = fetch_lyrics_payload(
        &state.http,
        &state.db,
        &state.config.lyrics_primary_url,
        state.ncm_client.api_base_url(),
        state.ncm_client.real_ip(),
        state.config.lyrics_retry_backoff_ms,
        song_id,
        2,
        10,
    )
    .await;

    if ok {
        if let Some(payload) = data {
            return json_resp(StatusCode::OK, payload);
        }
    }
    error_detail(
        StatusCode::BAD_GATEWAY,
        format!("歌词请求失败: {}", error.unwrap_or_else(|| "未知错误".to_string())),
    )
}

#[derive(Deserialize)]
struct SearchQuery {
    keywords: String,
    #[serde(default = "flex_serde::default_search_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}

async fn search_song(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SearchQuery>,
) -> Response {
    let result = state
        .ncm_client
        .search_song(&q.keywords, q.limit, q.offset, 1)
        .await;
    if result.get("code").and_then(Value::as_i64) != Some(200) {
        return json_resp(
            StatusCode::NOT_FOUND,
            json!({"code": 404, "message": "搜索失败", "songs": []}),
        );
    }

    let songs = result
        .get("result")
        .and_then(|r| r.get("songs"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if songs.is_empty() {
        return json_resp(
            StatusCode::OK,
            json!({"code": 200, "message": "未找到相关歌曲", "songs": []}),
        );
    }

    let formatted: Vec<Value> = songs
        .iter()
        .map(|song| {
            let artists = song
                .get("ar")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|ar| ar.get("name").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let al = song.get("al");
            let st = NcmClient::song_status_code(song);
            let is_grey = NcmClient::is_grey_song(song);
            json!({
                "id": song.get("id").cloned().unwrap_or(Value::Null),
                "name": song.get("name").and_then(Value::as_str).unwrap_or(""),
                "artist": artists,
                "album": al.and_then(|a| a.get("name")).and_then(Value::as_str).unwrap_or(""),
                "duration": song.get("dt").and_then(Value::as_i64).unwrap_or(0),
                "picUrl": al.and_then(|a| a.get("picUrl")).and_then(Value::as_str).unwrap_or(""),
                "mvId": song.get("mv").and_then(Value::as_i64).unwrap_or(0),
                "fee": song.get("fee").and_then(Value::as_i64).unwrap_or(0),
                "st": st,
                "isGrey": is_grey,
            })
        })
        .collect();

    let total = formatted.len();
    json_resp(
        StatusCode::OK,
        json!({
            "code": 200,
            "message": "搜索成功",
            "songs": formatted,
            "total": total,
        }),
    )
}

#[derive(Deserialize)]
struct VrcSearchQuery {
    keywords: String,
    #[serde(default = "flex_serde::default_standard")]
    level: String,
    #[serde(default, deserialize_with = "flex_serde::de_bool_false")]
    simple: bool,
    #[serde(
        default = "flex_serde::default_true",
        deserialize_with = "flex_serde::de_bool_true"
    )]
    use_gpu: bool,
    #[serde(default, deserialize_with = "flex_serde::de_opt_usize")]
    threads: Option<usize>,
    gpu_device: Option<String>,
    #[serde(
        default = "flex_serde::default_true",
        deserialize_with = "flex_serde::de_bool_true"
    )]
    mv: bool,
    access_token: Option<String>,
    access_hash: Option<String>,
}

async fn vrc_search_song(
    State(state): State<Arc<AppState>>,
    Query(q): Query<VrcSearchQuery>,
) -> Response {
    if let Err(resp) = validate_level(&q.level) {
        return resp;
    }
    let safe_gpu = match validate_gpu_device(q.gpu_device.as_deref()) {
        Ok(g) => g,
        Err(resp) => return resp,
    };

    let result = state.ncm_client.search_song(&q.keywords, 1, 0, 1).await;
    if result.get("code").and_then(Value::as_i64) != Some(200) {
        return error_detail(StatusCode::NOT_FOUND, "搜索失败");
    }
    let Some(song_id) = result
        .get("result")
        .and_then(|r| r.get("songs"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|s| s.get("id"))
        .and_then(Value::as_i64)
    else {
        return error_detail(StatusCode::NOT_FOUND, "未找到相关歌曲");
    };

    let mut ser = form_urlencoded::Serializer::new(String::new());
    ser.append_pair("id", &song_id.to_string());
    ser.append_pair("level", &q.level);
    ser.append_pair("mv", if q.mv { "1" } else { "0" });
    ser.append_pair("use_gpu", if q.use_gpu { "1" } else { "0" });
    if q.simple {
        ser.append_pair("simple", "1");
    }
    if let Some(t) = q.threads {
        ser.append_pair("threads", &t.to_string());
    }
    if let Some(g) = safe_gpu {
        ser.append_pair("gpu_device", &g);
    }
    let forwarded_token = q
        .access_token
        .filter(|s| !s.is_empty())
        .or_else(|| q.access_hash.filter(|s| !s.is_empty()));
    if let Some(tok) = forwarded_token {
        ser.append_pair("access_token", &tok);
    }

    let redirect_url = format!("/video?{}", ser.finish());
    redirect_with_headers(StatusCode::FOUND, &redirect_url, &[])
}

// ==================== Video, Cache, Threadpool & User Binding Routes ====================

async fn threadpool_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    json_resp(
        StatusCode::OK,
        json!({
            "code": 200,
            "message": "线程池状态获取成功",
            "data": state.video_gen.get_executor_status(),
        }),
    )
}

async fn video_cache_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    json_resp(StatusCode::OK, state.video_gen.get_cache_info())
}

async fn video_cache_clear(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers, &uri) {
        return resp;
    }
    match state.video_gen.clear_cache() {
        Ok(v) => json_resp(StatusCode::OK, v),
        Err(e) => json_resp(StatusCode::OK, json!({"success": false, "error": e})),
    }
}

#[derive(Deserialize)]
struct VideoQuery {
    #[serde(default, deserialize_with = "flex_serde::de_opt_i64")]
    id: Option<i64>,
    keywords: Option<String>,
    #[serde(default = "flex_serde::default_standard")]
    level: String,
    #[serde(default, deserialize_with = "flex_serde::de_bool_false")]
    unblock: bool,
    #[serde(default, deserialize_with = "flex_serde::de_bool_false")]
    simple: bool,
    #[serde(
        default = "flex_serde::default_true",
        deserialize_with = "flex_serde::de_bool_true"
    )]
    use_gpu: bool,
    #[serde(default, deserialize_with = "flex_serde::de_opt_usize")]
    threads: Option<usize>,
    gpu_device: Option<String>,
    #[serde(
        default = "flex_serde::default_true",
        deserialize_with = "flex_serde::de_bool_true"
    )]
    mv: bool,
    user: Option<String>,
}

async fn generate_video_route(
    State(state): State<Arc<AppState>>,
    Query(mut q): Query<VideoQuery>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if !verify_access_session(&state, &headers, &uri) {
        return error_detail(
            StatusCode::FORBIDDEN,
            "需要访问令牌。请先在 Web UI 中登录，或在 URL 中提供有效的 access_token 参数。",
        );
    }
    if let Err(resp) = validate_level(&q.level) {
        return resp;
    }
    let safe_gpu = match validate_gpu_device(q.gpu_device.as_deref()) {
        Ok(g) => g,
        Err(resp) => return resp,
    };

    if let Some(ref user) = q.user {
        if let Some(id_val) = q.id {
            state.user_bindings.set(user, id_val.to_string(), q.mv);
        } else if let Some(binding) = state.user_bindings.get(user) {
            q.id = binding.song_id.parse::<i64>().ok().filter(|&v| v != 0);
            q.mv = binding.mv;
        }
    }

    let song_id = if let Some(id_val) = q.id {
        id_val
    } else if let Some(kw) = q.keywords.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let search_res = state.ncm_client.search_song(kw, 1, 0, 1).await;
        if search_res.get("code").and_then(Value::as_i64) != Some(200) {
            return error_detail(StatusCode::NOT_FOUND, "搜索失败");
        }
        match search_res
            .get("result")
            .and_then(|r| r.get("songs"))
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|s| s.get("id"))
            .and_then(Value::as_i64)
        {
            Some(id) => id,
            None => return error_detail(StatusCode::NOT_FOUND, "未找到相关歌曲"),
        }
    } else {
        return error_detail(StatusCode::BAD_REQUEST, "必须提供 id 或 keywords 参数");
    };

    let range_hdr = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    // 1. Try MV redirect if enabled
    if q.mv {
        if let Some(detail) = state
            .ncm_client
            .get_song_detail_cached(&state.db, song_id)
            .await
        {
            let mv_id = detail
                .get("songs")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|s| s.get("mv"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if mv_id > 0 {
                if let Ok(mv_data) = state.ncm_client.get_mv_url(mv_id).await {
                    let mv_inner = mv_data.get("data");
                    let mv_url = mv_inner
                        .and_then(|d| d.get("url"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let inner_code = mv_inner.and_then(|d| d.get("code")).and_then(Value::as_i64);
                    if mv_data.get("code").and_then(Value::as_i64) == Some(200)
                        && inner_code == Some(200)
                    {
                        if let Some(url) = mv_url {
                            return redirect_with_headers(
                                StatusCode::FOUND,
                                url,
                                &[("Cache-Control", "public, max-age=3600")],
                            );
                        }
                    }
                }
            }
        }
    }

    // 1.5. No MV available & video synthesis disabled -> degrade cleanly to pure audio playback
    if !state.config.enable_video_synthesis {
        let Some((final_url, is_flac, cache_key)) =
            resolve_cached_audio_for_vrc(&state, song_id, &q.level, q.unblock).await
        else {
            return error_detail(StatusCode::NOT_FOUND, "无法获取歌曲链接");
        };

        let stream_path = format!(
            "/stream?id={song_id}&level={}&unblock={}",
            q.level,
            if q.unblock { "true" } else { "false" }
        );
        let fallback_location = if is_flac {
            let remux_key = format!("{song_id}_{}", q.level);
            if state
                .audio_remux
                .get_or_remux_flac_to_mp4(&remux_key, &final_url)
                .await
                .is_some()
            {
                build_public_audio_cache_url(&headers, &remux_key)
            } else {
                state.audio_urls.invalidate(&cache_key);
                build_public_url(&headers, &stream_path)
            }
        } else {
            build_public_url(&headers, &stream_path)
        };

        return redirect_with_headers(
            StatusCode::FOUND,
            &fallback_location,
            &[
                ("Cache-Control", "no-store, no-cache, must-revalidate, max-age=0"),
                ("Pragma", "no-cache"),
                ("X-Playback-Mode", "audio-fallback"),
            ],
        );
    }

    // 2. Check cached MP4
    if let Ok(Some(cached_path)) = state
        .video_gen
        .get_cached_video(song_id, &q.level, !q.simple)
    {
        let mut song_name = format!("Song_{song_id}");
        let mut artist_name = "Unknown".to_string();
        if let Some(detail) = state
            .ncm_client
            .get_song_detail_cached(&state.db, song_id)
            .await
        {
            if let Some(song) = detail
                .get("songs")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
            {
                if let Some(n) = song.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    song_name = n.to_string();
                }
                if let Some(a) = song
                    .get("ar")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|ar| ar.get("name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    artist_name = a.to_string();
                }
            }
        }
        let filename = format!("{song_name} - {artist_name}.mp4");
        return serve_file_with_range(&cached_path, &filename, "video/mp4", range_hdr.as_deref())
            .await;
    }

    // 3. Cache miss -> synthesize MP4
    let cookie = state.ncm_cookies.load_cookie(true);
    let audio_res = state
        .ncm_client
        .get_download_url(song_id, &q.level, q.unblock, cookie)
        .await;
    let Some(audio_url) = audio_res
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && audio_res.get("success").and_then(Value::as_bool) == Some(true))
    else {
        let err = audio_res
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("未知错误");
        return error_detail(StatusCode::NOT_FOUND, format!("无法获取歌曲链接: {err}"));
    };

    let Some(detail) = state
        .ncm_client
        .get_song_detail_cached(&state.db, song_id)
        .await
    else {
        return error_detail(StatusCode::NOT_FOUND, "无法获取歌曲详情");
    };
    let Some(song_info) = detail
        .get("songs")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return error_detail(StatusCode::NOT_FOUND, "无法获取歌曲详情");
    };

    let Some(cover_url) = song_info
        .get("al")
        .and_then(|al| al.get("picUrl"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return error_detail(StatusCode::NOT_FOUND, "无法获取封面图片");
    };

    let song_name = song_info
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("未知歌曲");
    let artist_name = song_info
        .get("ar")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|ar| ar.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("未知歌手");

    let gen_result = if q.simple {
        state
            .video_gen
            .generate_video_simple(
                &state.http,
                audio_url,
                cover_url,
                None,
                q.use_gpu,
                q.threads,
                safe_gpu.as_deref(),
                song_id,
                &q.level,
                270,
            )
            .await
    } else {
        let (ok, payload, _) = fetch_lyrics_payload(
            &state.http,
            &state.db,
            &state.config.lyrics_primary_url,
            state.ncm_client.api_base_url(),
            state.ncm_client.real_ip(),
            state.config.lyrics_retry_backoff_ms,
            song_id,
            2,
            8,
        )
        .await;
        let lrc_opt = payload
            .as_ref()
            .and_then(|p| p.get("data"))
            .and_then(|d| d.get("lyrics"))
            .and_then(|l| l.get("lrc"))
            .and_then(|l| l.get("lyric"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let tlyric_opt = payload
            .as_ref()
            .and_then(|p| p.get("data"))
            .and_then(|d| d.get("lyrics"))
            .and_then(|l| l.get("tlyric"))
            .and_then(|l| l.get("lyric"))
            .and_then(Value::as_str);

        if !ok || lrc_opt.is_none() {
            state
                .video_gen
                .generate_video_simple(
                    &state.http,
                    audio_url,
                    cover_url,
                    None,
                    q.use_gpu,
                    q.threads,
                    safe_gpu.as_deref(),
                    song_id,
                    &q.level,
                    270,
                )
                .await
        } else {
            state
                .video_gen
                .generate_video(
                    &state.http,
                    audio_url,
                    cover_url,
                    lrc_opt.unwrap_or(""),
                    tlyric_opt,
                    q.use_gpu,
                    q.threads,
                    safe_gpu.as_deref(),
                    song_id,
                    &q.level,
                    540,
                )
                .await
        }
    };

    match gen_result {
        Ok(video_path) => {
            let filename = format!("{song_name} - {artist_name}.mp4");
            serve_file_with_range(&video_path, &filename, "video/mp4", range_hdr.as_deref()).await
        }
        Err(VideoError::Timeout(_)) => error_detail(StatusCode::GATEWAY_TIMEOUT, "视频生成超时"),
        Err(VideoError::InvalidInput(msg)) => error_detail(StatusCode::BAD_REQUEST, msg),
        Err(VideoError::Failed(msg)) => {
            error_detail(StatusCode::INTERNAL_SERVER_ERROR, format!("视频生成失败: {msg}"))
        }
    }
}

#[derive(Deserialize)]
struct SetBindingQuery {
    user: String,
    song_id: i64,
    #[serde(
        default = "flex_serde::default_true",
        deserialize_with = "flex_serde::de_bool_true"
    )]
    mv: bool,
}

#[derive(Deserialize)]
struct UserQuery {
    user: String,
}

async fn set_user_binding(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SetBindingQuery>,
) -> Response {
    state
        .user_bindings
        .set(&q.user, q.song_id.to_string(), q.mv);
    json_resp(
        StatusCode::OK,
        json!({
            "code": 200,
            "message": "绑定成功",
            "data": {"user": q.user, "song_id": q.song_id, "mv": q.mv},
        }),
    )
}

async fn get_user_binding(
    State(state): State<Arc<AppState>>,
    Query(q): Query<UserQuery>,
) -> Response {
    if let Some(binding) = state.user_bindings.get(&q.user) {
        let song_id_val: Value = match binding.song_id.parse::<i64>() {
            Ok(n) => json!(n),
            Err(_) => json!(binding.song_id),
        };
        return json_resp(
            StatusCode::OK,
            json!({
                "code": 200,
                "data": {"user": q.user, "song_id": song_id_val, "mv": binding.mv},
            }),
        );
    }
    json_resp(
        StatusCode::OK,
        json!({"code": 404, "message": "未找到绑定记录"}),
    )
}

async fn delete_user_binding(
    State(state): State<Arc<AppState>>,
    Query(q): Query<UserQuery>,
) -> Response {
    if state.user_bindings.delete(&q.user) {
        json_resp(StatusCode::OK, json!({"code": 200, "message": "删除成功"}))
    } else {
        json_resp(
            StatusCode::OK,
            json!({"code": 404, "message": "未找到绑定记录"}),
        )
    }
}

// ==================== VRC 4-Digit Room + Shared Pool Helpers ====================

fn vrc_public_headers(include_vary: bool) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate, max-age=0"),
    );
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(
        header::HeaderName::from_static("cdn-cache-control"),
        HeaderValue::from_static("no-store"),
    );
    if include_vary {
        headers.insert(
            header::VARY,
            HeaderValue::from_static("User-Agent, Range, Accept"),
        );
    }
    headers
}

fn has_balanced_ascii_braces(s: &str) -> bool {
    let mut depth: i32 = 0;
    for b in s.bytes() {
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth < 0 {
                return false;
            }
        }
    }
    depth == 0
}

/// VRChat SDK's `VRCJson.TryDeserializeFromJson` has a parser bug where unmatched ASCII `{` or `}`
/// inside strings of nested JSON objects causes `TokenError.UnableToParse`.
/// Replace ASCII braces with fullwidth equivalents inside nested values (while preserving valid
/// balanced JSON metadata lines inside lyric payloads).
fn sanitize_vrc_json_braces(value: &mut Value, depth: usize, parent_key: Option<&str>) {
    match value {
        Value::String(s) => {
            if depth >= 2 && (s.contains('{') || s.contains('}')) {
                let is_lyric_field = matches!(
                    parent_key,
                    Some("lyric" | "transLyric" | "yrcLyric" | "ytlrcLyric" | "romaLyric")
                );
                if !is_lyric_field || !has_balanced_ascii_braces(s) {
                    *s = s.replace('{', "｛").replace('}', "｝");
                }
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                sanitize_vrc_json_braces(item, depth + 1, parent_key);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                sanitize_vrc_json_braces(v, depth + 1, Some(k.as_str()));
            }
        }
        _ => {}
    }
}

fn vrc_public_json(status: StatusCode, mut value: Value, include_vary: bool) -> Response {
    sanitize_vrc_json_braces(&mut value, 0, None);
    (status, vrc_public_headers(include_vary), Json(value)).into_response()
}

fn spawn_prefetch_warmup(state: Arc<AppState>, hints: Vec<PrefetchHint>) {
    for hint in hints {
        let st = state.clone();
        tokio::spawn(async move {
            if hint.source == "bili" {
                let st_stream = st.clone();
                let bvid = hint.bvid.clone();
                let cid = hint.bili_cid;
                let qn = hint.qn;
                let stream_fut = async move {
                    if !bvid.is_empty() {
                        let _ = resolve_cached_bili_stream(&st_stream, &bvid, cid, qn).await;
                    }
                };

                let st_cover = st.clone();
                let pic_url = hint.pic_url.clone();
                let cover_fut = async move {
                    if !pic_url.trim().is_empty() {
                        let _ = fetch_bili_cover_bytes_cached(&st_cover, &pic_url).await;
                    }
                };

                let st_dm = st.clone();
                let dm_bvid = hint.bvid.clone();
                let dm_cid = hint.bili_cid;
                let dm_dur = hint.duration_ms;
                let dm_fut = async move {
                    if dm_cid > 0 || !dm_bvid.is_empty() {
                        let _ = resolve_bili_danmaku_for_vrc(&st_dm, &dm_bvid, dm_cid, dm_dur).await;
                    }
                };

                tokio::join!(stream_fut, cover_fut, dm_fut);
                return;
            }

            if hint.source == "ncm_mv" {
                let st_mv = st.clone();
                let mv_id = hint.mv_id;
                let mv_fut = async move {
                    if mv_id > 0 {
                        let _ = resolve_cached_mv_url_for_vrc(&st_mv, mv_id).await;
                    }
                };

                let st_cover = st.clone();
                let song_id = hint.song_id;
                let pic_url = if hint.pic_url.trim().is_empty() {
                    None
                } else {
                    Some(hint.pic_url.clone())
                };
                let cover_fut = async move {
                    if song_id > 0 || pic_url.is_some() {
                        let _ = fetch_cover_bytes_cached(&st_cover, song_id, pic_url.as_deref()).await;
                    }
                };

                tokio::join!(mv_fut, cover_fut);
                return;
            }

            let st_audio = st.clone();
            let level = hint.level.clone();
            let song_id = hint.song_id;
            let unblock = hint.unblock;
            let audio_fut = async move {
                if let Some((final_url, is_flac, cache_key)) =
                    resolve_cached_audio_for_vrc(&st_audio, song_id, &level, unblock).await
                {
                    if is_flac {
                        let remux_key = format!("{song_id}_{level}");
                        if st_audio
                            .audio_remux
                            .get_or_remux_flac_to_mp4(&remux_key, &final_url)
                            .await
                            .is_none()
                        {
                            st_audio.audio_urls.invalidate(&cache_key);
                        }
                    }
                }
            };

            let st_cover = st.clone();
            let pic_url = if hint.pic_url.trim().is_empty() {
                None
            } else {
                Some(hint.pic_url.clone())
            };
            let cover_fut = async move {
                let _ = fetch_cover_bytes_cached(&st_cover, song_id, pic_url.as_deref()).await;
            };

            let st_lyrics = st.clone();
            let lyrics_fut = async move {
                let _ = fetch_lyrics_for_vrc(
                    &st_lyrics.http,
                    &st_lyrics.db,
                    &st_lyrics.config.lyrics_primary_url,
                    st_lyrics.ncm_client.api_base_url(),
                    st_lyrics.ncm_client.real_ip(),
                    st_lyrics.config.lyrics_retry_backoff_ms,
                    song_id,
                )
                .await;
            };

            tokio::join!(audio_fut, cover_fut, lyrics_fut);
        });
    }
}

async fn build_vrc_snapshot_response(state: &AppState, snap: VrcRoomSnapshot) -> Response {
    let inline_danmaku = if snap.include_lyrics && snap.current_source == "bili" {
        let dm = resolve_bili_danmaku_for_vrc(
            state,
            &snap.current_bvid,
            snap.current_bili_cid,
            snap.current_duration_sec.saturating_mul(1000),
        )
        .await;
        json!({
            "bvid": snap.current_bvid,
            "cid": dm.cid,
            "songName": snap.current_title,
            "artist": snap.current_artist,
            "danmaku": dm.tsv,
            "danmakuCount": dm.count,
            "danmakuFormat": dm.source_format,
        })
    } else {
        Value::Null
    };

    let inline_lyrics = if !snap.include_lyrics || snap.current_media_type == "video" {
        Value::Null
    } else if snap.current_song_id > 0 {
        let lyrics_res = fetch_lyrics_for_vrc(
            &state.http,
            &state.db,
            &state.config.lyrics_primary_url,
            state.ncm_client.api_base_url(),
            state.ncm_client.real_ip(),
            state.config.lyrics_retry_backoff_ms,
            snap.current_song_id,
        )
        .await;
        json!({
            "songId": snap.current_song_id,
            "songName": snap.current_title,
            "artist": snap.current_artist,
            "lyric": lyrics_res.lrc,
            "transLyric": lyrics_res.trans,
            "yrcLyric": lyrics_res.yrc,
            "ytlrcLyric": lyrics_res.ytlrc,
            "romaLyric": lyrics_res.roma,
        })
    } else {
        json!({
            "songId": 0,
            "songName": "",
            "artist": "",
            "lyric": "",
            "transLyric": "",
            "yrcLyric": "",
            "ytlrcLyric": "",
            "romaLyric": "",
        })
    };

    vrc_public_json(
        StatusCode::OK,
        json!({
            "ok": true,
            "roomId": snap.room_id,
            "roomCode": snap.room_code,
            "commSlot": snap.comm_slot,
            "sessionId": snap.session_id,
            "username": snap.username,
            "rev": snap.rev,
            "playMode": snap.play_mode,
            "currentIndex": snap.current_index,
            "isPaused": snap.is_paused,
            "currentSource": snap.current_source,
            "currentBvid": snap.current_bvid,
            "currentMediaType": snap.current_media_type,
            "prefetchMediaType": snap.prefetch_media_type,
            "audioSlot": snap.audio_slot,
            "coverSlot": snap.cover_slot,
            "prefetchIndex": snap.prefetch_index,
            "prefetchAudioSlot": snap.prefetch_audio_slot,
            "prefetchCoverSlot": snap.prefetch_cover_slot,
            "currentSongId": snap.current_song_id,
            "currentTitle": snap.current_title,
            "currentArtist": snap.current_artist,
            "currentDurationSec": snap.current_duration_sec,
            "inlineLyrics": inline_lyrics,
            "inlineDanmaku": inline_danmaku,
            "queue": snap.queue,
        }),
        false,
    )
}

fn map_vrc_api_error(err: VrcRoomError) -> Response {
    match err {
        VrcRoomError::RoomNotFound => json_resp(
            StatusCode::NOT_FOUND,
            json!({"ok": false, "error": "room_not_found", "detail": "房间不存在或已释放"}),
        ),
        VrcRoomError::CommSlotsFull => json_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ok": false, "error": "comm_slots_full", "detail": "服务器房间槽位已满，请稍后再试"}),
        ),
        VrcRoomError::InvalidIndex => json_resp(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "error": "invalid_index", "detail": "队列索引超出范围"}),
        ),
        VrcRoomError::InvalidMode => json_resp(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "error": "invalid_mode", "detail": "无效的播放模式或控制指令"}),
        ),
        VrcRoomError::InvalidUsername => json_resp(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "error": "invalid_username", "detail": "无效的用户名"}),
        ),
        VrcRoomError::EmptyItems => json_resp(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "error": "empty_items", "detail": "请至少添加一首歌曲"}),
        ),
        VrcRoomError::RoomClaimed | VrcRoomError::ClaimExpired => json_resp(
            StatusCode::CONFLICT,
            json!({"ok": false, "error": "room_claimed", "detail": "该房间已被绑定"}),
        ),
        VrcRoomError::RateLimited => json_resp(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"ok": false, "error": "rate_limited", "detail": "请求过于频繁"}),
        ),
        VrcRoomError::SlotInactive => json_resp(
            StatusCode::NOT_FOUND,
            json!({"ok": false, "error": "slot_inactive", "detail": "槽位未激活"}),
        ),
    }
}

fn parse_optional_json_body<T: serde::de::DeserializeOwned + Default>(
    bytes: &[u8],
) -> Result<T, Response> {
    if bytes.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes)
        .map_err(|_| error_detail(StatusCode::BAD_REQUEST, "无效的 JSON 请求体"))
}

fn extract_song_metadata_from_ncm(song: &Value, fallback_id: i64) -> QueueTrack {
    let song_id = song
        .get("id")
        .and_then(Value::as_i64)
        .unwrap_or(fallback_id);
    let title = song
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("未知歌曲")
        .to_string();
    let artist = song
        .get("ar")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|ar| {
                    ar.get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未知歌手".to_string());
    let al = song.get("al");
    let album = al
        .and_then(|a| a.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let pic_url = al
        .and_then(|a| a.get("picUrl"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let duration_ms = song.get("dt").and_then(Value::as_i64).unwrap_or(0);

    QueueTrack {
        source: "ncm".to_string(),
        song_id,
        mv_id: 0,
        bvid: String::new(),
        bili_cid: 0,
        bili_page: 1,
        title,
        artist,
        album,
        duration_ms,
        pic_url,
    }
}

fn bili_video_info_to_tracks(info: &BiliVideoInfo, import_all_pages: bool) -> Vec<QueueTrack> {
    if import_all_pages && info.pages.len() > 1 {
        return info
            .pages
            .iter()
            .take(100)
            .map(|p| {
                let part = p.part.trim();
                let title = if part.is_empty() || part == info.title.trim() {
                    format!("{} (P{})", info.title, p.page)
                } else {
                    format!("{} - P{} {}", info.title, p.page, part)
                };
                QueueTrack {
                    source: "bili".to_string(),
                    song_id: info.aid,
                    mv_id: 0,
                    bvid: info.bvid.clone(),
                    bili_cid: p.cid,
                    bili_page: p.page,
                    title,
                    artist: info.artist.clone(),
                    album: "Bilibili".to_string(),
                    duration_ms: if p.duration_ms > 0 {
                        p.duration_ms
                    } else {
                        info.duration_ms
                    },
                    pic_url: info.pic_url.clone(),
                }
            })
            .collect();
    }

    let selected = info
        .pages
        .iter()
        .find(|p| p.page == info.default_page)
        .or_else(|| info.pages.first());

    let (cid, page, dur, title) = match selected {
        Some(p) => {
            let part = p.part.trim();
            let t = if info.pages.len() > 1 && p.page > 1 {
                if part.is_empty() || part == info.title.trim() {
                    format!("{} (P{})", info.title, p.page)
                } else {
                    format!("{} - P{} {}", info.title, p.page, part)
                }
            } else {
                info.title.clone()
            };
            (
                p.cid,
                p.page,
                if p.duration_ms > 0 {
                    p.duration_ms
                } else {
                    info.duration_ms
                },
                t,
            )
        }
        None => (0, info.default_page.max(1), info.duration_ms, info.title.clone()),
    };

    vec![QueueTrack {
        source: "bili".to_string(),
        song_id: info.aid,
        mv_id: 0,
        bvid: info.bvid.clone(),
        bili_cid: cid,
        bili_page: page,
        title,
        artist: info.artist.clone(),
        album: "Bilibili".to_string(),
        duration_ms: dur,
        pic_url: info.pic_url.clone(),
    }]
}

// ==================== Public VRC Room Routes (No Auth) ====================

async fn vrc_claim_room(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
    req: Request,
) -> Response {
    let client_ip = get_real_ip(req.headers(), peer_from_req(&req));
    match state
        .vrc_rooms
        .claim_room_vrc(&state.db, &room_id_raw, &client_ip)
    {
        Ok(snap) => build_vrc_snapshot_response(&state, snap).await,
        Err(VrcRoomError::RateLimited) => vrc_public_json(
            StatusCode::OK,
            json!({
                "ok": false,
                "error": "rate_limited",
                "message": "尝试次数过多，请 1 分钟后再试",
            }),
            false,
        ),
        Err(VrcRoomError::RoomClaimed) => vrc_public_json(
            StatusCode::OK,
            json!({
                "ok": false,
                "error": "room_claimed",
                "message": "该房间已被其他实例绑定，请在网页端点击“允许重新绑定”",
            }),
            false,
        ),
        Err(VrcRoomError::ClaimExpired) => vrc_public_json(
            StatusCode::OK,
            json!({
                "ok": false,
                "error": "room_claimed",
                "message": "该房间绑定窗口已过期，请在网页端点击“允许重新绑定”",
            }),
            false,
        ),
        Err(_) => vrc_public_json(
            StatusCode::OK,
            json!({
                "ok": false,
                "error": "room_not_found",
                "message": "房间不存在或已过期，请核对 4 位房间号",
            }),
            false,
        ),
    }
}

async fn vrc_poll_slot(
    State(state): State<Arc<AppState>>,
    AxumPath((slot_raw, phase_raw)): AxumPath<(String, String)>,
) -> Response {
    let Ok(slot) = slot_raw.parse::<u8>() else {
        return vrc_public_json(
            StatusCode::OK,
            json!({
                "ok": false,
                "error": "slot_inactive",
                "message": "通信槽位无效或已释放",
            }),
            false,
        );
    };
    let phase_valid = matches!(phase_raw.as_str(), "0" | "1");
    if !phase_valid {
        return vrc_public_json(
            StatusCode::OK,
            json!({
                "ok": false,
                "error": "slot_inactive",
                "message": "轮询相位参数无效",
            }),
            false,
        );
    }

    match state.vrc_rooms.poll_slot_vrc(&state.db, slot) {
        Ok(snap) => build_vrc_snapshot_response(&state, snap).await,
        Err(_) => vrc_public_json(
            StatusCode::OK,
            json!({
                "ok": false,
                "error": "slot_inactive",
                "message": "房间槽位未激活或已释放，请重新输入房间号",
            }),
            false,
        ),
    }
}

async fn vrc_action_slot(
    State(state): State<Arc<AppState>>,
    AxumPath((slot_raw, action_raw)): AxumPath<(String, String)>,
) -> Response {
    let Ok(slot) = slot_raw.parse::<u8>() else {
        return vrc_public_json(
            StatusCode::OK,
            json!({
                "ok": false,
                "error": "slot_inactive",
                "message": "通信槽位无效或已释放",
            }),
            false,
        );
    };
    let Some(action) = action_raw.parse::<u8>().ok().and_then(VrcAction::from_u8) else {
        return vrc_public_json(
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "error": "invalid_action",
                "message": "无效的房间控制指令",
            }),
            false,
        );
    };

    match state.vrc_rooms.action_slot_vrc(&state.db, slot, action) {
        Ok((snap, hints)) => {
            if !hints.is_empty() {
                spawn_prefetch_warmup(state.clone(), hints);
            }
            build_vrc_snapshot_response(&state, snap).await
        }
        Err(_) => vrc_public_json(
            StatusCode::OK,
            json!({
                "ok": false,
                "error": "slot_inactive",
                "message": "房间槽位未激活或已释放，请重新输入房间号",
            }),
            false,
        ),
    }
}

async fn vrc_global_audio_slot(
    State(state): State<Arc<AppState>>,
    method: Method,
    AxumPath(slot_raw): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(slot) = slot_raw.parse::<usize>().ok() else {
        return vrc_public_json(
            StatusCode::NOT_FOUND,
            json!({"ok": false, "error": "slot_empty", "message": "无效的全局音频槽位"}),
            true,
        );
    };
    let Some(entry) = state.vrc_rooms.get_audio_slot(slot) else {
        return vrc_public_json(
            StatusCode::NOT_FOUND,
            json!({"ok": false, "error": "slot_empty", "message": "音频槽位为空"}),
            true,
        );
    };

    if entry.source == "bili" {
        if is_vrc_player_request(&method, &headers) {
            if entry.bvid.trim().is_empty() {
                return vrc_public_json(
                    StatusCode::NOT_FOUND,
                    json!({"ok": false, "error": "video_not_found", "message": "B站视频 BV 号缺失"}),
                    true,
                );
            }
            match resolve_cached_bili_stream(&state, &entry.bvid, entry.bili_cid, entry.qn).await {
                Ok((stream, _)) => {
                    let target_location = if stream.needs_proxy {
                        build_public_url(&headers, &format!("/vrc/g/bili_stream/{slot}"))
                    } else {
                        stream.url
                    };
                    return redirect_with_headers(
                        StatusCode::FOUND,
                        &target_location,
                        &[
                            ("Cache-Control", "no-store, no-cache, must-revalidate, max-age=0"),
                            ("Pragma", "no-cache"),
                            ("CDN-Cache-Control", "no-store"),
                            ("Access-Control-Allow-Origin", "*"),
                            ("Vary", "User-Agent, Range, Accept"),
                        ],
                    );
                }
                Err(e) => {
                    return vrc_public_json(
                        StatusCode::NOT_FOUND,
                        json!({"ok": false, "error": "video_not_found", "message": format!("无法获取B站视频流: {e}")}),
                        true,
                    );
                }
            }
        }

        // Udon / JSON request for Bilibili video slot (reuses lyrics slot URL for danmaku)
        let dm = resolve_bili_danmaku_for_vrc(&state, &entry.bvid, entry.bili_cid, entry.duration_ms)
            .await;
        return vrc_public_json(
            StatusCode::OK,
            json!({
                "mediaType": "video",
                "isVideo": true,
                "source": "bili",
                "bvid": entry.bvid,
                "cid": dm.cid,
                "songName": entry.title,
                "artist": entry.artist,
                "danmaku": dm.tsv,
                "danmakuCount": dm.count,
                "danmakuFormat": dm.source_format,
                "lyric": "",
                "transLyric": "",
                "yrcLyric": "",
                "ytlrcLyric": "",
                "romaLyric": "",
            }),
            true,
        );
    }

    if entry.source == "ncm_mv" {
        if is_vrc_player_request(&method, &headers) {
            if let Some(mv_url) = resolve_cached_mv_url_for_vrc(&state, entry.mv_id).await {
                return redirect_with_headers(
                    StatusCode::FOUND,
                    &mv_url,
                    &[
                        ("Cache-Control", "no-store, no-cache, must-revalidate, max-age=0"),
                        ("Pragma", "no-cache"),
                        ("CDN-Cache-Control", "no-store"),
                        ("Access-Control-Allow-Origin", "*"),
                        ("Vary", "User-Agent, Range, Accept"),
                    ],
                );
            }

            // Graceful fallback to NCM audio if MV URL resolution fails so the room never stalls
            if entry.song_id > 0 {
                if let Some((final_url, is_flac, cache_key)) =
                    resolve_cached_audio_for_vrc(&state, entry.song_id, &entry.level, entry.unblock)
                        .await
                {
                    let target_location = if is_flac {
                        let remux_key = format!("{}_{}", entry.song_id, entry.level);
                        if state
                            .audio_remux
                            .get_or_remux_flac_to_mp4(&remux_key, &final_url)
                            .await
                            .is_some()
                        {
                            build_public_audio_cache_url(&headers, &remux_key)
                        } else {
                            state.audio_urls.invalidate(&cache_key);
                            final_url
                        }
                    } else {
                        final_url
                    };

                    return redirect_with_headers(
                        StatusCode::FOUND,
                        &target_location,
                        &[
                            ("Cache-Control", "no-store, no-cache, must-revalidate, max-age=0"),
                            ("Pragma", "no-cache"),
                            ("CDN-Cache-Control", "no-store"),
                            ("Access-Control-Allow-Origin", "*"),
                            ("Vary", "User-Agent, Range, Accept"),
                        ],
                    );
                }
            }

            return vrc_public_json(
                StatusCode::NOT_FOUND,
                json!({"ok": false, "error": "video_not_found", "message": "无法获取 MV 视频链接"}),
                true,
            );
        }

        // Udon / JSON request for NetEase MV video slot
        return vrc_public_json(
            StatusCode::OK,
            json!({
                "mediaType": "video",
                "isVideo": true,
                "source": "ncm_mv",
                "mvId": entry.mv_id,
                "songName": entry.title,
                "artist": entry.artist,
                "lyric": "",
                "transLyric": "",
                "yrcLyric": "",
                "ytlrcLyric": "",
                "romaLyric": "",
            }),
            true,
        );
    }

    if is_vrc_player_request(&method, &headers) {
        if let Some((final_url, is_flac, cache_key)) =
            resolve_cached_audio_for_vrc(&state, entry.song_id, &entry.level, entry.unblock).await
        {
            let target_location = if is_flac {
                let remux_key = format!("{}_{}", entry.song_id, entry.level);
                if state
                    .audio_remux
                    .get_or_remux_flac_to_mp4(&remux_key, &final_url)
                    .await
                    .is_some()
                {
                    build_public_audio_cache_url(&headers, &remux_key)
                } else {
                    state.audio_urls.invalidate(&cache_key);
                    final_url
                }
            } else {
                final_url
            };

            return redirect_with_headers(
                StatusCode::FOUND,
                &target_location,
                &[
                    ("Cache-Control", "no-store, no-cache, must-revalidate, max-age=0"),
                    ("Pragma", "no-cache"),
                    ("CDN-Cache-Control", "no-store"),
                    ("Access-Control-Allow-Origin", "*"),
                    ("Vary", "User-Agent, Range, Accept"),
                ],
            );
        }

        return vrc_public_json(
            StatusCode::NOT_FOUND,
            json!({"ok": false, "error": "audio_not_found", "message": "无法获取音频链接"}),
            true,
        );
    }

    // Udon / JSON lyrics branch
    let mut song_name = "未知歌曲".to_string();
    let mut artist_name = "未知歌手".to_string();

    if let Some(detail) = state
        .ncm_client
        .get_song_detail_cached(&state.db, entry.song_id)
        .await
    {
        if let Some(song) = detail
            .get("songs")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        {
            if let Some(name) = song
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                song_name = name.to_string();
            }
            if let Some(ar_list) = song.get("ar").and_then(Value::as_array) {
                let names: Vec<&str> = ar_list
                    .iter()
                    .filter_map(|ar| {
                        ar.get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .collect();
                if !names.is_empty() {
                    artist_name = names.join(", ");
                }
            }
        }
    }

    let lyrics_res = fetch_lyrics_for_vrc(
        &state.http,
        &state.db,
        &state.config.lyrics_primary_url,
        state.ncm_client.api_base_url(),
        state.ncm_client.real_ip(),
        state.config.lyrics_retry_backoff_ms,
        entry.song_id,
    )
    .await;

    vrc_public_json(
        StatusCode::OK,
        json!({
            "songName": song_name,
            "artist": artist_name,
            "lyric": lyrics_res.lrc,
            "transLyric": lyrics_res.trans,
            "yrcLyric": lyrics_res.yrc,
            "ytlrcLyric": lyrics_res.ytlrc,
            "romaLyric": lyrics_res.roma,
        }),
        true,
    )
}

async fn vrc_global_bili_stream_slot(
    State(state): State<Arc<AppState>>,
    method: Method,
    AxumPath(slot_raw): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(slot) = slot_raw.parse::<usize>().ok() else {
        return (StatusCode::NOT_FOUND, vrc_public_headers(false)).into_response();
    };
    let Some(entry) = state.vrc_rooms.get_audio_slot(slot) else {
        return (StatusCode::NOT_FOUND, vrc_public_headers(false)).into_response();
    };
    if entry.source != "bili" || entry.bvid.trim().is_empty() {
        return (StatusCode::NOT_FOUND, vrc_public_headers(false)).into_response();
    }

    let (stream, cache_key) =
        match resolve_cached_bili_stream(&state, &entry.bvid, entry.bili_cid, entry.qn).await {
            Ok(v) => v,
            Err(e) => {
                return vrc_public_json(
                    StatusCode::BAD_GATEWAY,
                    json!({"ok": false, "detail": format!("获取B站视频流失败: {e}")}),
                    false,
                );
            }
        };

    let mut req_builder = if method == Method::HEAD {
        state.http.head(&stream.url)
    } else {
        state.http.get(&stream.url)
    }
    .header("User-Agent", BILI_MODERN_USER_AGENT)
    .header("Referer", "https://www.bilibili.com/")
    .header("Origin", "https://www.bilibili.com");

    if method != Method::HEAD {
        if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
            req_builder = req_builder.header("Range", range);
        }
    }

    let upstream = match tokio::time::timeout(Duration::from_secs(15), req_builder.send()).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            state.bili_streams.invalidate(&cache_key);
            return vrc_public_json(
                StatusCode::BAD_GATEWAY,
                json!({"ok": false, "detail": format!("代理B站视频流失败: {e}")}),
                false,
            );
        }
        Err(_) => {
            return vrc_public_json(
                StatusCode::GATEWAY_TIMEOUT,
                json!({"ok": false, "detail": "连接上游B站视频流超时"}),
                false,
            );
        }
    };

    let up_status = upstream.status();
    if up_status != reqwest::StatusCode::OK && up_status != reqwest::StatusCode::PARTIAL_CONTENT {
        if up_status == reqwest::StatusCode::FORBIDDEN || up_status == reqwest::StatusCode::NOT_FOUND {
            state.bili_streams.invalidate(&cache_key);
        }
        let code = StatusCode::from_u16(up_status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return vrc_public_json(
            code,
            json!({"ok": false, "detail": format!("无法获取B站视频流: HTTP {}", up_status.as_u16())}),
            false,
        );
    }

    let resp_status = if up_status == reqwest::StatusCode::PARTIAL_CONTENT {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };

    let content_type = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("video/mp4")
        .to_string();
    let content_length = upstream
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_range = upstream
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let mut resp_headers = vrc_public_headers(false);
    if let Ok(hv) = HeaderValue::from_str(&content_type) {
        resp_headers.insert(header::CONTENT_TYPE, hv);
    }
    resp_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some(cl) = content_length.and_then(|s| HeaderValue::from_str(&s).ok()) {
        resp_headers.insert(header::CONTENT_LENGTH, cl);
    }
    if let Some(cr) = content_range.and_then(|s| HeaderValue::from_str(&s).ok()) {
        resp_headers.insert(header::CONTENT_RANGE, cr);
    }

    if method == Method::HEAD {
        return (resp_status, resp_headers, Body::empty()).into_response();
    }

    let body = Body::from_stream(upstream.bytes_stream());
    (resp_status, resp_headers, body).into_response()
}

async fn vrc_global_cover_slot(
    State(state): State<Arc<AppState>>,
    AxumPath(slot_raw): AxumPath<String>,
) -> Response {
    let Some(slot) = slot_raw.parse::<usize>().ok() else {
        return (StatusCode::NOT_FOUND, vrc_public_headers(false)).into_response();
    };
    let Some(entry) = state.vrc_rooms.get_cover_slot(slot) else {
        return (StatusCode::NOT_FOUND, vrc_public_headers(false)).into_response();
    };

    let fetched = if entry.source == "bili" {
        if entry.pic_url.trim().is_empty() {
            Err(CoverFetchError::NotFound)
        } else {
            fetch_bili_cover_bytes_cached(&state, entry.pic_url.trim()).await
        }
    } else {
        let pic_hint = if entry.pic_url.trim().is_empty() {
            None
        } else {
            Some(entry.pic_url.as_str())
        };
        fetch_cover_bytes_cached(&state, entry.song_id, pic_hint).await
    };

    match fetched {
        Ok((bytes, media_type)) => {
            let mut resp_headers = vrc_public_headers(false);
            if let Ok(hv) = HeaderValue::from_str(&media_type) {
                resp_headers.insert(header::CONTENT_TYPE, hv);
            }
            (StatusCode::OK, resp_headers, bytes).into_response()
        }
        Err(CoverFetchError::NotFound) => {
            (StatusCode::NOT_FOUND, vrc_public_headers(false)).into_response()
        }
        Err(CoverFetchError::BadGateway) => {
            (StatusCode::BAD_GATEWAY, vrc_public_headers(false)).into_response()
        }
    }
}

// ==================== Web API VRC Room Routes (Public Access) ====================

#[derive(Deserialize, Default)]
struct CreateRoomBody {
    username: Option<String>,
    #[serde(default)]
    force_new: bool,
    audio_level: Option<String>,
}

async fn api_vrc_create_room(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let client_ip = get_real_ip(req.headers(), peer_from_req(&req));
    if !state
        .rate_limiter
        .allow("vrc_room_create", &client_ip, 30, 60)
    {
        return json_resp(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"ok": false, "error": "rate_limited", "detail": "创建房间过于频繁，请稍后再试"}),
        );
    }
    let bytes = match axum::body::to_bytes(req.into_body(), 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的请求体"),
    };
    let body: CreateRoomBody = match parse_optional_json_body(&bytes) {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    if let Some(ref lvl) = body.audio_level {
        if let Err(resp) = validate_level(lvl) {
            return resp;
        }
    }

    match state.vrc_rooms.create_room(
        &state.db,
        body.username.as_deref(),
        body.force_new,
        body.audio_level.as_deref(),
    ) {
        Ok((room, hints)) => {
            if !hints.is_empty() {
                spawn_prefetch_warmup(state.clone(), hints);
            }
            json_resp(StatusCode::OK, json!({"ok": true, "room": room}))
        }
        Err(e) => map_vrc_api_error(e),
    }
}

async fn api_vrc_get_room(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
) -> Response {
    let Some(room_id) = VrcRoomManager::parse_room_id(&room_id_raw) else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的房间号");
    };
    match state.vrc_rooms.get_room_web(&state.db, room_id) {
        Ok(room) => json_resp(StatusCode::OK, json!({"ok": true, "room": room})),
        Err(e) => map_vrc_api_error(e),
    }
}

async fn api_vrc_delete_room(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
) -> Response {
    let Some(room_id) = VrcRoomManager::parse_room_id(&room_id_raw) else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的房间号");
    };
    match state.vrc_rooms.delete_room(&state.db, room_id) {
        Ok(()) => json_resp(StatusCode::OK, json!({"ok": true})),
        Err(e) => map_vrc_api_error(e),
    }
}

async fn api_vrc_reopen_room(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
) -> Response {
    let Some(room_id) = VrcRoomManager::parse_room_id(&room_id_raw) else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的房间号");
    };
    match state.vrc_rooms.reopen_room(&state.db, room_id) {
        Ok(room) => json_resp(StatusCode::OK, json!({"ok": true, "room": room})),
        Err(e) => map_vrc_api_error(e),
    }
}

#[derive(Deserialize)]
struct BindUserBody {
    username: String,
}

async fn api_vrc_bind_user(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
    req: Request,
) -> Response {
    let Some(room_id) = VrcRoomManager::parse_room_id(&room_id_raw) else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的房间号");
    };
    let bytes = match axum::body::to_bytes(req.into_body(), 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的请求体"),
    };
    let body: BindUserBody = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的 JSON 请求体"),
    };

    match state
        .vrc_rooms
        .bind_user(&state.db, room_id, &body.username)
    {
        Ok((room, hints)) => {
            if !hints.is_empty() {
                spawn_prefetch_warmup(state.clone(), hints);
            }
            json_resp(StatusCode::OK, json!({"ok": true, "room": room}))
        }
        Err(e) => map_vrc_api_error(e),
    }
}

#[derive(Deserialize)]
struct SetAudioLevelBody {
    audio_level: String,
}

async fn api_vrc_set_audio_level(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
    request: Request,
) -> Response {
    let Some(room_id) = VrcRoomManager::parse_room_id(&room_id_raw) else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的房间号");
    };
    let bytes = match axum::body::to_bytes(request.into_body(), 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的请求体"),
    };
    let req: SetAudioLevelBody = match serde_json::from_slice(&bytes) {
        Ok(body) => body,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的 JSON 请求体"),
    };
    if let Err(resp) = validate_level(&req.audio_level) {
        return resp;
    }

    match state
        .vrc_rooms
        .set_audio_level(&state.db, room_id, &req.audio_level)
    {
        Ok((room, hints)) => {
            if !hints.is_empty() {
                spawn_prefetch_warmup(state, hints);
            }
            json_resp(StatusCode::OK, json!({"ok": true, "room": room}))
        }
        Err(e) => map_vrc_api_error(e),
    }
}

fn de_opt_song_id_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<Value>::deserialize(deserializer)?;
    match opt {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("invalid song_id number")),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let extracted = extract_song_id_from_url(trimmed);
            extracted
                .parse::<i64>()
                .map(Some)
                .map_err(|_| serde::de::Error::custom("invalid song_id string"))
        }
        _ => Err(serde::de::Error::custom("invalid song_id type")),
    }
}

fn de_mv_id_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<Value>::deserialize(deserializer)?;
    match opt {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(n)) => Ok(n.as_i64().unwrap_or(0)),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(0)
            } else {
                trimmed
                    .parse::<i64>()
                    .map_err(|_| serde::de::Error::custom("invalid mv_id string"))
            }
        }
        _ => Err(serde::de::Error::custom("invalid mv_id type")),
    }
}

#[derive(Deserialize)]
struct QueueAddItemInput {
    #[serde(default)]
    source: Option<String>,
    #[serde(default, deserialize_with = "de_opt_song_id_i64")]
    song_id: Option<i64>,
    #[serde(default, deserialize_with = "de_mv_id_i64")]
    mv_id: i64,
    #[serde(default)]
    bvid: Option<String>,
    #[serde(default)]
    bili_cid: Option<i64>,
    #[serde(default)]
    bili_page: Option<i32>,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    duration_ms: Option<i64>,
    pic_url: Option<String>,
}

#[derive(Deserialize)]
struct QueueAddBody {
    #[serde(default = "default_append_mode")]
    mode: String,
    #[serde(default = "default_auto_source")]
    source: String,
    #[serde(default)]
    import_all_pages: bool,
    #[serde(default)]
    items: Vec<QueueAddItemInput>,
    query: Option<String>,
}

fn default_append_mode() -> String {
    "append".to_string()
}

fn default_auto_source() -> String {
    "auto".to_string()
}

async fn api_vrc_queue_add(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
    req: Request,
) -> Response {
    let Some(room_id) = VrcRoomManager::parse_room_id(&room_id_raw) else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的房间号");
    };
    let bytes = match axum::body::to_bytes(req.into_body(), 2 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的请求体"),
    };
    let body: QueueAddBody = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的 JSON 请求体"),
    };

    let mode = match body.mode.trim().to_lowercase().as_str() {
        "" | "append" => AddMode::Append,
        "play_next" => AddMode::PlayNext,
        "play_now" => AddMode::PlayNow,
        _ => return error_detail(StatusCode::BAD_REQUEST, "无效的添加模式"),
    };

    let req_source = body.source.trim().to_lowercase();
    if !matches!(req_source.as_str(), "" | "auto" | "ncm" | "ncm_mv" | "bili") {
        return error_detail(StatusCode::BAD_REQUEST, "无效的媒体来源 source");
    }

    // Ensure room exists before hitting upstream NCM / Bilibili APIs
    if let Err(e) = state.vrc_rooms.get_room_web(&state.db, room_id) {
        return map_vrc_api_error(e);
    }

    let bili_cookies = state.bili_cookies.load_cookie(true);
    let mut tracks = Vec::with_capacity(body.items.len().max(1));

    if !body.items.is_empty() {
        for item in body.items {
            let item_src = item
                .source
                .as_deref()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty());
            if let Some(ref s) = item_src {
                if !matches!(s.as_str(), "ncm" | "ncm_mv" | "bili") {
                    return error_detail(StatusCode::BAD_REQUEST, "无效的条目媒体来源 source");
                }
            }
            let has_bvid = item
                .bvid
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            let effective_src = match item_src.as_deref() {
                Some(s) => s,
                None => {
                    if req_source == "bili" || has_bvid {
                        "bili"
                    } else if req_source == "ncm_mv" {
                        "ncm_mv"
                    } else {
                        "ncm"
                    }
                }
            };

            if effective_src == "bili" {
                let bvid_raw = item.bvid.as_deref().map(str::trim).filter(|s| !s.is_empty());
                let page = item.bili_page.unwrap_or(1).max(1);
                let cid_missing = item.bili_cid.unwrap_or(0) <= 0;
                let title_missing = item
                    .title
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty);

                let (bvid_opt, aid_opt) = if let Some(raw_bv) = bvid_raw {
                    let (_, target_opt) = state.bili_client.detect_bili_target(Some(raw_bv)).await;
                    match target_opt {
                        Some(t) => (t.bvid, t.aid.or(item.song_id.filter(|&id| id > 0))),
                        None => (Some(raw_bv.to_string()), item.song_id.filter(|&id| id > 0)),
                    }
                } else {
                    (None, item.song_id.filter(|&id| id > 0))
                };

                if bvid_opt.is_none() && aid_opt.is_none() {
                    return error_detail(StatusCode::BAD_REQUEST, "B站视频条目缺少有效的 bvid");
                }

                if cid_missing || title_missing || body.import_all_pages {
                    let target = BiliTarget {
                        bvid: bvid_opt.clone(),
                        aid: aid_opt,
                        page,
                    };
                    match state
                        .bili_client
                        .get_video_info(&target, bili_cookies.as_ref())
                        .await
                    {
                        Ok(info) => {
                            let mut expanded =
                                bili_video_info_to_tracks(&info, body.import_all_pages);
                            if expanded.len() == 1 && !body.import_all_pages {
                                let tr = &mut expanded[0];
                                if let Some(t) =
                                    item.title.as_deref().map(str::trim).filter(|s| !s.is_empty())
                                {
                                    tr.title = t.to_string();
                                }
                                if let Some(a) =
                                    item.artist.as_deref().map(str::trim).filter(|s| !s.is_empty())
                                {
                                    tr.artist = a.to_string();
                                }
                                if let Some(dt) = item.duration_ms.filter(|&d| d > 0) {
                                    tr.duration_ms = dt;
                                }
                                if let Some(p) = item
                                    .pic_url
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    tr.pic_url = p.to_string();
                                }
                            }
                            tracks.extend(expanded);
                        }
                        Err(e) => {
                            if let Some(bv) = bvid_opt.filter(|_| !cid_missing && !title_missing) {
                                tracks.push(QueueTrack {
                                    source: "bili".to_string(),
                                    song_id: aid_opt.unwrap_or(0),
                                    mv_id: 0,
                                    bvid: bv,
                                    bili_cid: item.bili_cid.unwrap_or(0),
                                    bili_page: page,
                                    title: item.title.unwrap_or_default().trim().to_string(),
                                    artist: item
                                        .artist
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or("未知UP主")
                                        .to_string(),
                                    album: item
                                        .album
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or("Bilibili")
                                        .to_string(),
                                    duration_ms: item.duration_ms.unwrap_or(0).max(0),
                                    pic_url: item.pic_url.unwrap_or_default().trim().to_string(),
                                });
                            } else {
                                return json_resp(
                                    StatusCode::BAD_GATEWAY,
                                    json!({"ok": false, "detail": format!("获取B站视频信息失败: {e}")}),
                                );
                            }
                        }
                    }
                } else {
                    tracks.push(QueueTrack {
                        source: "bili".to_string(),
                        song_id: aid_opt.unwrap_or(0),
                        mv_id: 0,
                        bvid: bvid_opt.unwrap_or_default(),
                        bili_cid: item.bili_cid.unwrap_or(0),
                        bili_page: page,
                        title: item.title.unwrap_or_default().trim().to_string(),
                        artist: item
                            .artist
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("未知UP主")
                            .to_string(),
                        album: item
                            .album
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Bilibili")
                            .to_string(),
                        duration_ms: item.duration_ms.unwrap_or(0).max(0),
                        pic_url: item.pic_url.unwrap_or_default().trim().to_string(),
                    });
                }
                continue;
            }

            if effective_src == "ncm_mv" {
                let song_id = item.song_id.unwrap_or(0).max(0);
                let mut mv_id = item.mv_id;
                let title_missing = item
                    .title
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty);
                let artist_missing = item
                    .artist
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty);
                let album_missing = item
                    .album
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty);
                let duration_missing = item.duration_ms.unwrap_or(0) <= 0;
                let pic_missing = item
                    .pic_url
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty);

                let detail_song = if song_id > 0
                    && (mv_id <= 0
                        || title_missing
                        || artist_missing
                        || album_missing
                        || duration_missing
                        || pic_missing)
                {
                    state
                        .ncm_client
                        .get_song_detail_cached(&state.db, song_id)
                        .await
                        .and_then(|detail| {
                            detail
                                .get("songs")
                                .and_then(Value::as_array)
                                .and_then(|a| a.first())
                                .cloned()
                        })
                } else {
                    None
                };

                if mv_id <= 0 {
                    if let Some(ref s) = detail_song {
                        mv_id = s.get("mv").and_then(Value::as_i64).unwrap_or(0);
                    }
                }

                if mv_id <= 0 {
                    return json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({"ok": false, "detail": "该歌曲暂无可用 MV"}),
                    );
                }

                let base = detail_song
                    .as_ref()
                    .map(|s| extract_song_metadata_from_ncm(s, song_id));

                let title = item
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| base.as_ref().map(|b| b.title.clone()))
                    .unwrap_or_else(|| format!("MV {}", mv_id));
                let artist = item
                    .artist
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| base.as_ref().map(|b| b.artist.clone()))
                    .unwrap_or_else(|| "未知歌手".to_string());
                let album = item
                    .album
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| base.as_ref().map(|b| b.album.clone()))
                    .unwrap_or_default();
                let duration_ms = item
                    .duration_ms
                    .filter(|&d| d > 0)
                    .or_else(|| base.as_ref().map(|b| b.duration_ms).filter(|&d| d > 0))
                    .unwrap_or(0);
                let pic_url = item
                    .pic_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| base.as_ref().map(|b| b.pic_url.clone()))
                    .unwrap_or_default();

                tracks.push(QueueTrack {
                    source: "ncm_mv".to_string(),
                    song_id,
                    mv_id,
                    bvid: String::new(),
                    bili_cid: 0,
                    bili_page: 1,
                    title,
                    artist,
                    album,
                    duration_ms,
                    pic_url,
                });
                continue;
            }

            // NetEase Cloud Music audio item
            let Some(song_id) = item.song_id else {
                return error_detail(StatusCode::BAD_REQUEST, "网易云条目缺少 song_id");
            };
            let title_missing = item
                .title
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty);

            if title_missing {
                let enriched = if let Some(detail) = state
                    .ncm_client
                    .get_song_detail_cached(&state.db, song_id)
                    .await
                {
                    detail
                        .get("songs")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .map(|s| extract_song_metadata_from_ncm(s, song_id))
                } else {
                    None
                };

                let mut track = enriched.unwrap_or_else(|| QueueTrack {
                    source: "ncm".to_string(),
                    song_id,
                    mv_id: 0,
                    bvid: String::new(),
                    bili_cid: 0,
                    bili_page: 1,
                    title: format!("歌曲 {}", song_id),
                    artist: "未知歌手".to_string(),
                    album: String::new(),
                    duration_ms: 0,
                    pic_url: String::new(),
                });

                if let Some(a) = item.artist.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    track.artist = a.to_string();
                }
                if let Some(al) = item.album.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    track.album = al.to_string();
                }
                if let Some(dt) = item.duration_ms.filter(|&d| d > 0) {
                    track.duration_ms = dt;
                }
                if let Some(p) = item.pic_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    track.pic_url = p.to_string();
                }
                tracks.push(track);
            } else {
                tracks.push(QueueTrack {
                    source: "ncm".to_string(),
                    song_id,
                    mv_id: 0,
                    bvid: String::new(),
                    bili_cid: 0,
                    bili_page: 1,
                    title: item.title.unwrap_or_default().trim().to_string(),
                    artist: item
                        .artist
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("未知歌手")
                        .to_string(),
                    album: item.album.unwrap_or_default().trim().to_string(),
                    duration_ms: item.duration_ms.unwrap_or(0).max(0),
                    pic_url: item.pic_url.unwrap_or_default().trim().to_string(),
                });
            }
        }
    } else if let Some(raw_query) = body.query.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let mut handled_bili = false;
        if req_source != "ncm" && req_source != "ncm_mv" {
            let (is_bili_intent, target_opt) =
                state.bili_client.detect_bili_target(Some(raw_query)).await;
            if is_bili_intent {
                handled_bili = true;
                let Some(target) = target_opt else {
                    return json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({"ok": false, "detail": "无效的 B站 BV/AV 号或视频链接"}),
                    );
                };
                match state
                    .bili_client
                    .get_video_info(&target, bili_cookies.as_ref())
                    .await
                {
                    Ok(info) => {
                        tracks.extend(bili_video_info_to_tracks(&info, body.import_all_pages));
                    }
                    Err(BiliError::InvalidFormat(msg)) => {
                        return json_resp(
                            StatusCode::BAD_REQUEST,
                            json!({"ok": false, "detail": msg}),
                        );
                    }
                    Err(BiliError::Upstream(msg)) => {
                        return json_resp(
                            StatusCode::BAD_GATEWAY,
                            json!({"ok": false, "detail": msg}),
                        );
                    }
                }
            } else if req_source == "bili" {
                handled_bili = true;
                match state
                    .bili_client
                    .search_videos(raw_query, 1, 1, bili_cookies.as_ref())
                    .await
                {
                    Ok(results) => {
                        let Some(first) = results.into_iter().next() else {
                            return json_resp(
                                StatusCode::NOT_FOUND,
                                json!({"ok": false, "detail": "未找到匹配的 B站视频"}),
                            );
                        };
                        let target = BiliTarget {
                            bvid: Some(first.bvid),
                            aid: if first.aid > 0 { Some(first.aid) } else { None },
                            page: 1,
                        };
                        match state
                            .bili_client
                            .get_video_info(&target, bili_cookies.as_ref())
                            .await
                        {
                            Ok(info) => {
                                tracks.extend(bili_video_info_to_tracks(
                                    &info,
                                    body.import_all_pages,
                                ));
                            }
                            Err(e) => {
                                return json_resp(
                                    StatusCode::BAD_GATEWAY,
                                    json!({"ok": false, "detail": format!("获取B站视频详情失败: {e}")}),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        return json_resp(
                            StatusCode::BAD_GATEWAY,
                            json!({"ok": false, "detail": format!("B站视频搜索失败: {e}")}),
                        );
                    }
                }
            }
        }

        if !handled_bili {
            let extracted = extract_song_id_from_url(raw_query);
            let parsed_id =
                if !extracted.is_empty() && extracted.chars().all(|c| c.is_ascii_digit()) {
                    extracted.parse::<i64>().ok()
                } else {
                    None
                };

            let resolved_song = if let Some(song_id) = parsed_id {
                state
                    .ncm_client
                    .get_song_detail_cached(&state.db, song_id)
                    .await
                    .and_then(|detail| {
                        detail
                            .get("songs")
                            .and_then(Value::as_array)
                            .and_then(|a| a.first())
                            .map(|s| (s.clone(), extract_song_metadata_from_ncm(s, song_id)))
                    })
            } else {
                let search_res = state.ncm_client.search_song(raw_query, 1, 0, 1).await;
                if search_res.get("code").and_then(Value::as_i64) == Some(200) {
                    search_res
                        .get("result")
                        .and_then(|r| r.get("songs"))
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(|s| {
                            let sid = s.get("id").and_then(Value::as_i64)?;
                            Some((s.clone(), extract_song_metadata_from_ncm(s, sid)))
                        })
                } else {
                    None
                }
            };

            let Some((raw_song, mut track)) = resolved_song else {
                return json_resp(
                    StatusCode::NOT_FOUND,
                    json!({"ok": false, "detail": "未找到匹配歌曲"}),
                );
            };
            if req_source == "ncm_mv" {
                let mv_id = raw_song.get("mv").and_then(Value::as_i64).unwrap_or(0);
                if mv_id <= 0 {
                    return json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({"ok": false, "detail": "该歌曲暂无可用 MV"}),
                    );
                }
                track.source = "ncm_mv".to_string();
                track.mv_id = mv_id;
            }
            tracks.push(track);
        }
    } else {
        return map_vrc_api_error(VrcRoomError::EmptyItems);
    }

    let first = tracks.first().cloned();
    match state.vrc_rooms.add_tracks_with_result(&state.db, room_id, mode, tracks) {
        Ok((result, room, hints)) => {
            let added_summary = first.map(|t| json!({
                "source": t.source,
                "song_id": t.song_id,
                "mv_id": t.mv_id,
                "bvid": t.bvid,
                "bili_page": t.bili_page,
                "title": t.title,
                "artist": t.artist,
                "count": result.accepted,
            }));
            if !hints.is_empty() {
                spawn_prefetch_warmup(state.clone(), hints);
            }
            json_resp(
                StatusCode::OK,
                json!({"ok": true, "added": added_summary, "room": room, "queue_result": result}),
            )
        }
        Err(e) => map_vrc_api_error(e),
    }
}

fn de_string_or_int<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    match val {
        Value::String(s) => Ok(s),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err(serde::de::Error::custom("expected string or number")),
    }
}

#[derive(Deserialize)]
struct ImportPlaylistBody {
    #[serde(deserialize_with = "de_string_or_int")]
    playlist_id: String,
    #[serde(default)]
    replace: bool,
    #[serde(default)]
    play_now: bool,
}

async fn api_vrc_queue_import_playlist(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
    req: Request,
) -> Response {
    let Some(room_id) = VrcRoomManager::parse_room_id(&room_id_raw) else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的房间号");
    };
    let bytes = match axum::body::to_bytes(req.into_body(), 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的请求体"),
    };
    let body: ImportPlaylistBody = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的 JSON 请求体"),
    };

    // Ensure room exists before hitting upstream NCM API
    if let Err(e) = state.vrc_rooms.get_room_web(&state.db, room_id) {
        return map_vrc_api_error(e);
    }

    let raw = body.playlist_id.trim();
    let playlist_id = if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_digit()) {
        raw.to_string()
    } else {
        static RE_VRC_PL: OnceLock<Regex> = OnceLock::new();
        let re = RE_VRC_PL.get_or_init(|| Regex::new(r"[?&]id=(\d+)").unwrap());
        match re.captures(raw).and_then(|c| c.get(1)) {
            Some(m) => m.as_str().to_string(),
            None => return error_detail(StatusCode::BAD_REQUEST, "无效的歌单 ID 或 URL"),
        }
    };

    let cookie = state.ncm_cookies.load_cookie(true);
    let pl_data = state
        .ncm_client
        .get_playlist_tracks(&playlist_id, cookie.as_deref())
        .await;
    if pl_data.get("code").and_then(Value::as_i64) != Some(200) {
        return error_detail(StatusCode::BAD_GATEWAY, "获取歌单歌曲失败");
    }

    let Some(songs) = pl_data.get("songs").and_then(Value::as_array) else {
        return error_detail(StatusCode::BAD_GATEWAY, "歌单数据不完整");
    };
    let mut tracks = Vec::with_capacity(songs.len());
    for song in songs {
        let Some(id) = song.get("id").and_then(Value::as_i64).filter(|&id| id > 0) else {
            return error_detail(StatusCode::BAD_GATEWAY, "歌单曲目无效");
        };
        tracks.push(extract_song_metadata_from_ncm(song, id));
    }

    match state.vrc_rooms.import_tracks_with_result(
        &state.db,
        room_id,
        tracks,
        body.replace,
        body.play_now,
    ) {
        Ok((result, room, hints)) => {
            if !hints.is_empty() {
                spawn_prefetch_warmup(state.clone(), hints);
            }
            json_resp(
                StatusCode::OK,
                json!({"ok": true, "imported": result.accepted, "room": room, "queue_result": result}),
            )
        }
        Err(e) => map_vrc_api_error(e),
    }
}

#[derive(Deserialize)]
struct QueueIndexBody {
    index: usize,
}

async fn api_vrc_queue_remove(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
    req: Request,
) -> Response {
    let Some(room_id) = VrcRoomManager::parse_room_id(&room_id_raw) else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的房间号");
    };
    let bytes = match axum::body::to_bytes(req.into_body(), 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的请求体"),
    };
    let body: QueueIndexBody = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的 JSON 请求体"),
    };

    match state
        .vrc_rooms
        .remove_track(&state.db, room_id, body.index)
    {
        Ok((room, hints)) => {
            if !hints.is_empty() {
                spawn_prefetch_warmup(state.clone(), hints);
            }
            json_resp(StatusCode::OK, json!({"ok": true, "room": room}))
        }
        Err(e) => map_vrc_api_error(e),
    }
}

#[derive(Deserialize)]
struct QueueMoveBody {
    from: usize,
    to: usize,
}

async fn api_vrc_queue_move(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
    req: Request,
) -> Response {
    let Some(room_id) = VrcRoomManager::parse_room_id(&room_id_raw) else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的房间号");
    };
    let bytes = match axum::body::to_bytes(req.into_body(), 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的请求体"),
    };
    let body: QueueMoveBody = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的 JSON 请求体"),
    };

    match state
        .vrc_rooms
        .move_track(&state.db, room_id, body.from, body.to)
    {
        Ok((room, hints)) => {
            if !hints.is_empty() {
                spawn_prefetch_warmup(state.clone(), hints);
            }
            json_resp(StatusCode::OK, json!({"ok": true, "room": room}))
        }
        Err(e) => map_vrc_api_error(e),
    }
}

async fn api_vrc_queue_jump(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
    req: Request,
) -> Response {
    let Some(room_id) = VrcRoomManager::parse_room_id(&room_id_raw) else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的房间号");
    };
    let bytes = match axum::body::to_bytes(req.into_body(), 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的请求体"),
    };
    let body: QueueIndexBody = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的 JSON 请求体"),
    };

    match state.vrc_rooms.jump_track(&state.db, room_id, body.index) {
        Ok((room, hints)) => {
            if !hints.is_empty() {
                spawn_prefetch_warmup(state.clone(), hints);
            }
            json_resp(StatusCode::OK, json!({"ok": true, "room": room}))
        }
        Err(e) => map_vrc_api_error(e),
    }
}

#[derive(Deserialize)]
struct QueueControlBody {
    action: String,
    play_mode: Option<u8>,
}

async fn api_vrc_queue_control(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id_raw): AxumPath<String>,
    req: Request,
) -> Response {
    let Some(room_id) = VrcRoomManager::parse_room_id(&room_id_raw) else {
        return error_detail(StatusCode::BAD_REQUEST, "无效的房间号");
    };
    let bytes = match axum::body::to_bytes(req.into_body(), 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的请求体"),
    };
    let body: QueueControlBody = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(_) => return error_detail(StatusCode::BAD_REQUEST, "无效的 JSON 请求体"),
    };

    match state.vrc_rooms.control_room(
        &state.db,
        room_id,
        body.action.trim().to_lowercase().as_str(),
        body.play_mode,
    ) {
        Ok((room, hints)) => {
            if !hints.is_empty() {
                spawn_prefetch_warmup(state.clone(), hints);
            }
            json_resp(StatusCode::OK, json!({"ok": true, "room": room}))
        }
        Err(e) => map_vrc_api_error(e),
    }
}

async fn api_vrc_pool_status(State(state): State<Arc<AppState>>) -> Response {
    let pool = state.vrc_rooms.pool_status(&state.db);
    let (cover_cache_entries, cover_cache_bytes) = state.cover_cache.stats();
    json_resp(
        StatusCode::OK,
        json!({
            "ok": true,
            "active_rooms": pool.active_rooms,
            "comm_slots_used": pool.comm_slots_used,
            "comm_slots_total": pool.comm_slots_total,
            "audio_pool_total": pool.audio_pool_total,
            "audio_pool_pinned": pool.audio_pool_pinned,
            "cover_pool_total": pool.cover_pool_total,
            "cover_pool_pinned": pool.cover_pool_pinned,
            "cover_cache_entries": cover_cache_entries,
            "cover_cache_bytes": cover_cache_bytes,
        }),
    )
}
