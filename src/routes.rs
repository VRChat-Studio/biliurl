use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequest, Multipart, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::warn;
use url::Url;

use crate::assets::{serve_static, INDEX_HTML, LOGIN_HTML};
use crate::auth::{
    build_delete_cookie_header, build_session_cookie_header, extract_session_token, get_real_ip,
    is_cookie_secure, now_unix_secs_i64, LEGACY_COOKIE_NAME, SESSION_COOKIE_NAME,
};
use crate::bili::BiliError;
use crate::config::{is_valid_audio_level, is_valid_gpu_device, ALLOWED_AUDIO_LEVELS};
use crate::lyrics::{fetch_lyrics_for_vrc, fetch_lyrics_payload};
use crate::ncm::extract_song_id_from_url;
use crate::state::AppState;
use crate::video::{serve_file_with_range, VideoError};

/// VRChat / mobile / media player User-Agent substrings.
const PLAYER_UA_KEYWORDS: &[&str] = &[
    "nsplayer",
    "wmfsdk",
    "lav",
    "lavf",
    "altstream",
    "unityvideo",
    "exoplayer",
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
    "e",
    "h",
];

pub fn build_router(state: Arc<AppState>) -> Router {
    let mut router = Router::new()
        // Core UI & meta
        .route("/", get(root))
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
        // Music & streaming routes
        .route("/resolve", get(resolve_song))
        .route("/song/detail", get(song_detail))
        .route("/playlist/detail", get(playlist_detail))
        .route("/playlist/tracks", get(playlist_tracks))
        .route("/play", get(play_redirect))
        .route("/play/direct", get(play_direct))
        .route("/stream", get(stream_audio_proxy))
        .route("/lyric", get(get_lyric))
        .route("/search", get(search_song))
        .route("/vrcsearch", get(vrc_search_song))
        // Video & admin routes
        .route("/video", get(generate_video_route))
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

async fn root(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if !verify_access_session(&state, &headers, &uri) {
        return Html(LOGIN_HTML).into_response();
    }
    Html(INDEX_HTML).into_response()
}

async fn api_info(State(state): State<Arc<AppState>>) -> Response {
    if state.config.dev_mode {
        json_resp(
            StatusCode::OK,
            json!({"message": "NCM API Service is running", "docs": "/docs"}),
        )
    } else {
        json_resp(
            StatusCode::OK,
            json!({"message": "NCM API Service is running"}),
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
            json!({"code": 200, "message": "已授权", "authorized": true}),
        )
    } else {
        json_resp(
            StatusCode::UNAUTHORIZED,
            json!({"code": 401, "message": "未授权", "authorized": false}),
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
        Some(_) => json_resp(
            StatusCode::OK,
            json!({"code": 200, "message": "Cookie 刷新成功", "has_cookie": true}),
        ),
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
    json_resp(StatusCode::OK, json!({"code": 200, "message": "已退出登录"}))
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
    let (is_bili_intent, detected_bvid) = if let Some(bvid_raw) =
        q.bvid.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        let (_, bv) = state.bili_client.detect_bvid(Some(bvid_raw)).await;
        (true, bv)
    } else if let Some(id_raw) = q.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        state.bili_client.detect_bvid(Some(id_raw)).await
    } else {
        (false, None)
    };

    if is_bili_intent {
        let Some(valid_bvid) = detected_bvid else {
            return error_detail(StatusCode::BAD_REQUEST, "无效的 B站 BV 号或链接");
        };
        state.ip_sessions.clear(&client_ip);

        let cookies = state.bili_cookies.load_cookie(true);
        match state
            .bili_client
            .get_play_url(&valid_bvid, q.qn, cookies.as_ref())
            .await
        {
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

    if let Some(ref user) = q.user {
        if let Some(ref sid) = song_id_opt {
            state.user_bindings.set(user, sid.clone(), true);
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
    let is_player_request = method == Method::HEAD || has_range || is_media_accept || is_player_ua;

    // Branch A: Media player -> 302 redirect to audio URL
    if is_player_request {
        let cookie = state.ncm_cookies.load_cookie(true);
        let audio_res = state
            .ncm_client
            .get_download_url(parsed_song_id, &q.level, q.unblock, cookie)
            .await;
        if let Some(mp3_url) = audio_res
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let final_url = append_cache_buster_if_safe(mp3_url);
            return redirect_with_headers(
                StatusCode::FOUND,
                &final_url,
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

    let Some(detail) = state
        .ncm_client
        .get_song_detail_cached(&state.db, song_id)
        .await
    else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let Some(raw_cover_url) = detail
        .get("songs")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|s| s.get("al"))
        .and_then(|al| al.get("picUrl"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let base_cover = raw_cover_url.split('?').next().unwrap_or(raw_cover_url);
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
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    let upstream_status = img_resp.status();
    if upstream_status != reqwest::StatusCode::OK {
        return if upstream_status == reqwest::StatusCode::NOT_FOUND {
            StatusCode::NOT_FOUND.into_response()
        } else {
            StatusCode::BAD_GATEWAY.into_response()
        };
    }

    let content_type = img_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();

    if !content_type.starts_with("image/") {
        return StatusCode::BAD_GATEWAY.into_response();
    }

    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or("image/jpeg")
        .trim()
        .to_string();

    let bytes = match img_resp.bytes().await {
        Ok(b) => b,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };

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
    json_resp(StatusCode::OK, data)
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
    Query(q): Query<PlayQuery>,
    headers: HeaderMap,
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
    let Some(real_audio_url) = result
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && result.get("success").and_then(Value::as_bool) == Some(true))
    else {
        return error_detail(StatusCode::NOT_FOUND, "无法获取歌曲链接");
    };

    let mut req_builder = state
        .http
        .get(real_audio_url)
        .header("User-Agent", "Mozilla/5.0")
        .timeout(Duration::from_secs(15));
    if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        req_builder = req_builder.header("Range", range);
    }

    let upstream = match req_builder.send().await {
        Ok(r) => r,
        Err(e) => return error_detail(StatusCode::BAD_GATEWAY, format!("获取音频流失败: {e}")),
    };

    let up_status = upstream.status();
    if up_status != reqwest::StatusCode::OK && up_status != reqwest::StatusCode::PARTIAL_CONTENT {
        let code = StatusCode::from_u16(up_status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return error_detail(code, format!("无法获取音频流: HTTP {}", up_status.as_u16()));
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
        .unwrap_or("audio/mpeg")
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

    let mut resp_headers = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&content_type) {
        resp_headers.insert(header::CONTENT_TYPE, hv);
    }
    resp_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    if let Some(cl) = content_length.and_then(|s| HeaderValue::from_str(&s).ok()) {
        resp_headers.insert(header::CONTENT_LENGTH, cl);
    }
    if let Some(cr) = content_range.and_then(|s| HeaderValue::from_str(&s).ok()) {
        resp_headers.insert(header::CONTENT_RANGE, cr);
    }

    let body = Body::from_stream(upstream.bytes_stream());
    (resp_status, resp_headers, body).into_response()
}

#[derive(Deserialize)]
struct LyricQuery {
    id: i64,
}

async fn get_lyric(State(state): State<Arc<AppState>>, Query(q): Query<LyricQuery>) -> Response {
    let (ok, data, error) = fetch_lyrics_payload(
        &state.http,
        &state.db,
        &state.config.lyrics_primary_url,
        state.ncm_client.api_base_url(),
        state.config.lyrics_retry_backoff_ms,
        q.id,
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
            json!({
                "id": song.get("id").cloned().unwrap_or(Value::Null),
                "name": song.get("name").and_then(Value::as_str).unwrap_or(""),
                "artist": artists,
                "album": al.and_then(|a| a.get("name")).and_then(Value::as_str).unwrap_or(""),
                "duration": song.get("dt").and_then(Value::as_i64).unwrap_or(0),
                "picUrl": al.and_then(|a| a.get("picUrl")).and_then(Value::as_str).unwrap_or(""),
                "mvId": song.get("mv").and_then(Value::as_i64).unwrap_or(0),
                "fee": song.get("fee").and_then(Value::as_i64).unwrap_or(0),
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
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<SetBindingQuery>,
) -> Response {
    if !verify_access_session(&state, &headers, &uri) {
        return error_detail(StatusCode::FORBIDDEN, "需要访问令牌");
    }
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
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<UserQuery>,
) -> Response {
    if !verify_access_session(&state, &headers, &uri) {
        return error_detail(StatusCode::FORBIDDEN, "需要访问令牌");
    }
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
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<UserQuery>,
) -> Response {
    if !verify_access_session(&state, &headers, &uri) {
        return error_detail(StatusCode::FORBIDDEN, "需要访问令牌");
    }
    if state.user_bindings.delete(&q.user) {
        json_resp(StatusCode::OK, json!({"code": 200, "message": "删除成功"}))
    } else {
        json_resp(
            StatusCode::OK,
            json!({"code": 404, "message": "未找到绑定记录"}),
        )
    }
}
