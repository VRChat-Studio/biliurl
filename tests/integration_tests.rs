use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

use biliurl_rs::bili::BiliClient;
use biliurl_rs::build_app;
use biliurl_rs::config::{AppConfig, LEGACY_ACCESS_PASSWORD_SALT};
use biliurl_rs::db::{DatabaseManager, DEFAULT_LYRICS_TTL, DEFAULT_SONG_INFO_TTL};
use biliurl_rs::state::AppState;
use biliurl_rs::video::VideoGenerator;

#[derive(Default)]
struct MockUpstreamState {
    song_detail_calls: AtomicUsize,
    primary_lyrics_down: AtomicBool,
    lyric_new_down: AtomicBool,
    cover_mode: AtomicUsize, // 0 = valid jpeg, 1 = 500 error, 2 = 200 text/html
    audio_signed_url: AtomicBool,
    bili_dash_only: AtomicBool,
    song_url_dirty_and_grey: AtomicBool,
    last_stream_range: std::sync::Mutex<Option<String>>,
    base_url: std::sync::Mutex<String>,
}

async fn start_mock_upstream() -> (String, Arc<MockUpstreamState>) {
    let mock = Arc::new(MockUpstreamState::default());

    let app = Router::new()
        // NCM mock endpoints
        .route(
            "/ncm/song/detail",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                m.song_detail_calls.fetch_add(1, Ordering::SeqCst);
                let ids = q.get("ids").cloned().unwrap_or_default();
                let base = m.base_url.lock().unwrap().clone();
                if ids == "987654" {
                    return Json(json!({
                        "code": 200,
                        "songs": [{
                            "id": 987654,
                            "name": null,
                            "ar": [{"name": null}],
                            "al": {"picUrl": format!("{base}/img/cover.jpg")}
                        }]
                    }));
                }
                if ids == "111" {
                    return Json(json!({
                        "code": 200,
                        "songs": [{"id": 111, "name": "Song 1"}]
                    }));
                }
                Json(json!({
                    "code": 200,
                    "songs": [{
                        "id": ids.parse::<i64>().unwrap_or(123456),
                        "name": "Demo Song",
                        "ar": [{"name": "Demo Artist"}],
                        "al": {"name": "Demo Album", "picUrl": format!("{base}/img/cover.jpg")},
                        "mv": 0
                    }]
                }))
            })
            .post(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                m.song_detail_calls.fetch_add(1, Ordering::SeqCst);
                let ids = q.get("ids").cloned().unwrap_or_default();
                Json(json!({
                    "code": 200,
                    "songs": [{"id": ids.parse::<i64>().unwrap_or(111), "name": "Song 1"}]
                }))
            }),
        )
        .route(
            "/ncm/song/url/v1",
            post(|State(m): State<Arc<MockUpstreamState>>, body: String| async move {
                let mut song_id: i64 = 123456;
                let mut unblock = false;
                let mut has_legacy_source = false;
                for (k, v) in form_urlencoded::parse(body.as_bytes()) {
                    if k == "id" {
                        song_id = v.parse().unwrap_or(123456);
                    } else if k == "unblock" {
                        unblock = v == "true";
                    } else if k == "source" && (v.contains("migu") || v.contains("qq")) {
                        has_legacy_source = true;
                    }
                }
                assert!(
                    !has_legacy_source,
                    "song/url/v1 must not send legacy incompatible source=migu,qq"
                );
                let base = m.base_url.lock().unwrap().clone();

                if song_id == 778899 {
                    if !unblock {
                        return Json(json!({
                            "code": 200,
                            "data": [{
                                "id": song_id,
                                "url": "https://m702.music.126.net/trial_30s.mp3?vuutv=abc",
                                "level": "standard",
                                "fee": 1,
                                "freeTrialInfo": {"fragmentType": -1, "start": 0, "end": 30},
                                "time": 30040
                            }]
                        }));
                    }
                    return Json(json!({
                        "code": 200,
                        "data": [{
                            "id": song_id,
                            "url": "https://ak-hk.stream.music.joox.com/full.mp3?vkey=XYZ&amp;hdnts=exp=999",
                            "level": "standard",
                            "freeTrialInfo": "null",
                            "fee": 0
                        }]
                    }));
                }

                if m.song_url_dirty_and_grey.load(Ordering::SeqCst) {
                    if !unblock {
                        // Return grey Kugou placeholder
                        return Json(json!({
                            "code": 200,
                            "data": [{"id": song_id, "url": "https://cdn.example.com/1325645003.mp3", "level": "standard"}]
                        }));
                    }
                    // Dirty read wrong ID on unblock -> forces song/url/match fallback
                    return Json(json!({
                        "code": 200,
                        "data": [{"id": 99999999, "url": "https://wrong.example.com/wrong.mp3", "level": "standard"}]
                    }));
                }

                if song_id == 12345 {
                    return Json(json!({
                        "code": 200,
                        "data": [{"id": song_id, "url": format!("{base}/audio/stream.mp3"), "level": "standard"}]
                    }));
                }

                let url = if m.audio_signed_url.load(Ordering::SeqCst) {
                    "https://cdn.example.com/audio.mp3?sign=abcdef&expires=9999999999".to_string()
                } else {
                    "https://m801.music.126.net/song.mp3".to_string()
                };

                Json(json!({
                    "code": 200,
                    "data": [{"id": song_id, "url": url, "level": "standard"}]
                }))
            }),
        )
        .route(
            "/ncm/song/url/match",
            get(|Query(q): Query<BTreeMap<String, String>>| async move {
                let id = q.get("id").cloned().unwrap_or_default();
                Json(json!({
                    "code": 200,
                    "data": format!("https://unlocked.example.com/{id}.mp3")
                }))
            }),
        )
        .route(
            "/ncm/cloudsearch",
            get(|| async {
                Json(json!({
                    "code": 200,
                    "result": {
                        "songs": [{
                            "id": 222333,
                            "name": "Demo",
                            "ar": [{"name": "A"}],
                            "al": {"name": "Alb", "picUrl": "https://img.example.com/a.jpg"},
                            "dt": 180000,
                            "mv": 0,
                            "fee": 0
                        }]
                    }
                }))
            }),
        )
        .route(
            "/ncm/playlist/detail",
            get(|| async {
                Json(json!({
                    "code": 200,
                    "playlist": {
                        "id": 777,
                        "name": "My Playlist",
                        "creator": {"nickname": "Tester"},
                        "coverImgUrl": "https://img.example.com/pl.jpg",
                        "playCount": 123456,
                        "trackCount": 1,
                        "trackIds": [{"id": 111}]
                    }
                }))
            })
            .post(|| async {
                Json(json!({
                    "code": 200,
                    "playlist": {
                        "id": 777,
                        "name": "My Playlist",
                        "creator": {"nickname": "Tester"},
                        "coverImgUrl": "https://img.example.com/pl.jpg",
                        "playCount": 123456,
                        "trackCount": 1,
                        "trackIds": [{"id": 111}]
                    }
                }))
            }),
        )
        .route(
            "/ncm/logout",
            get(|| async { Json(json!({"code": 200})) }),
        )
        .route(
            "/ncm/captcha/sent",
            get(|| async { Json(json!({"code": 200, "data": true})) }),
        )
        .route(
            "/ncm/captcha/verify",
            get(|| async { Json(json!({"code": 200, "data": true})) }),
        )
        .route(
            "/ncm/login/cellphone",
            post(|| async {
                Json(json!({"code": 200, "cookie": "MUSIC_U=sms_pwd_secret_cookie; os=pc"}))
            }),
        )
        .route(
            "/ncm/user/account",
            post(|| async {
                Json(json!({
                    "code": 200,
                    "account": {"id": 1001},
                    "profile": {"nickname": "TestUser"}
                }))
            }),
        )
        .route(
            "/ncm/login/qr/check",
            get(|| async {
                Json(json!({
                    "code": 803,
                    "message": "授权登录成功",
                    "cookie": "MUSIC_U=qr_secret_cookie_value_999; os=pc"
                }))
            }),
        )
        .route(
            "/ncm/lyric/new",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                if m.lyric_new_down.load(Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"code": 503}))).into_response();
                }
                let id = q.get("id").cloned().unwrap_or_default();
                if id == "777888" {
                    return Json(json!({
                        "code": 200,
                        "lrc": {"lyric": "[00:01.00]YRC Fallback Line"},
                        "tlyric": {"lyric": "[00:01.00]逐字翻译行"},
                        "yrc": {"lyric": "[1000,2000](1000,500,0)YRC(1500,500,0)Word"},
                        "ytlrc": {"lyric": "[00:01.00]YRC对齐翻译"},
                        "romalrc": {"lyric": "[00:01.00]romaji line"}
                    })).into_response();
                }
                (StatusCode::NOT_FOUND, Json(json!({"code": 404}))).into_response()
            }),
        )
        .route(
            "/ncm/lyric",
            get(|| async {
                Json(json!({
                    "code": 200,
                    "lrc": {"lyric": "[00:01.00]Fallback Line"},
                    "tlyric": {"lyric": "[00:01.00]翻译行"},
                    "yrc": {"lyric": "[1000,2000](1000,500,0)Fallback"}
                }))
            }),
        )
        // Primary lyrics mock endpoint
        .route(
            "/primary-lyrics",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                if m.primary_lyrics_down.load(Ordering::SeqCst) {
                    return (StatusCode::BAD_GATEWAY, "primary down").into_response();
                }
                let id = q.get("id").cloned().unwrap_or_default();
                if id == "987654" {
                    return Json(json!({
                        "code": 200,
                        "data": {
                            "lyrics": {
                                "lrc": {"lyric": "[00:01.00]Line 1"},
                                "tlyric": {"lyric": null}
                            }
                        }
                    }))
                    .into_response();
                }
                Json(json!({
                    "code": 200,
                    "data": {
                        "lyrics": {
                            "lrc": {"lyric": "[00:01.00]Primary LRC"},
                            "tlyric": {"lyric": "[00:01.00]主源翻译"},
                            "yrc": {"lyric": "[1000,1500](1000,500,0)Pri(1500,500,0)mary"},
                            "ytlrc": {"lyric": "[00:01.00]逐字主源翻译"},
                            "romalrc": {"lyric": "[00:01.00]roma primary"}
                        }
                    }
                }))
                .into_response()
            }),
        )
        // Cover image proxy mock
        .route(
            "/img/cover.jpg",
            get(|State(m): State<Arc<MockUpstreamState>>| async move {
                match m.cover_mode.load(Ordering::SeqCst) {
                    1 => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        [(header::CONTENT_TYPE, "text/html")],
                        "error",
                    )
                        .into_response(),
                    2 => (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "text/html")],
                        "<html>oops</html>",
                    )
                        .into_response(),
                    _ => (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "image/jpeg")],
                        b"\xff\xd8\xff\xe0FAKEJPEG".to_vec(),
                    )
                        .into_response(),
                }
            }),
        )
        // Audio stream Range 206 mock
        .route(
            "/audio/stream.mp3",
            get(|State(m): State<Arc<MockUpstreamState>>, headers: HeaderMap| async move {
                let range = headers
                    .get(header::RANGE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                *m.last_stream_range.lock().unwrap() = range;
                let mut h = HeaderMap::new();
                h.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/mpeg"));
                h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("10"));
                h.insert(header::CONTENT_RANGE, HeaderValue::from_static("bytes 0-9/100"));
                (StatusCode::PARTIAL_CONTENT, h, b"0123456789".to_vec()).into_response()
            }),
        )
        // Bilibili mock endpoints
        .route(
            "/bili-passport/x/passport-login/web/qrcode/generate",
            get(|| async {
                Json(json!({
                    "code": 0,
                    "data": {
                        "url": "https://passport.bilibili.com/h5-app/passport/login/scan?navhide=1&qrcode_key=testkey123",
                        "qrcode_key": "testkey123"
                    }
                }))
            }),
        )
        .route(
            "/bili-passport/x/passport-login/web/qrcode/poll",
            get(|| async {
                let mut h = HeaderMap::new();
                h.append(
                    header::SET_COOKIE,
                    HeaderValue::from_static("SESSDATA=mock_sess_123; Path=/; HttpOnly"),
                );
                h.append(
                    header::SET_COOKIE,
                    HeaderValue::from_static("bili_jct=mock_jct_456; Path=/"),
                );
                (StatusCode::OK, h, Json(json!({"code": 0, "data": {"code": 0}}))).into_response()
            }),
        )
        .route(
            "/bili-api/x/web-interface/nav",
            get(|| async {
                Json(json!({
                    "code": 0,
                    "data": {
                        "isLogin": true,
                        "mid": 42,
                        "uname": "BiliTester",
                        "face": "https://i0.hdslb.com/face.jpg",
                        "vipStatus": 1,
                        "level_info": {"current_level": 6},
                        "wbi_img": {
                            "img_url": "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
                            "sub_url": "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"
                        }
                    }
                }))
            }),
        )
        .route(
            "/bili-api/x/player/pagelist",
            get(|| async {
                Json(json!({"code": 0, "data": [{"cid": 999888}]}))
            }),
        )
        .route(
            "/bili-api/x/player/wbi/playurl",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                if m.bili_dash_only.load(Ordering::SeqCst) {
                    return Json(json!({"code": 0, "data": {"dash": {"video": []}}}));
                }
                let bvid = q.get("bvid").cloned().unwrap_or_default();
                let url = if bvid == "BV1ab411c7mD" {
                    "https://upos.bilivideo.com/short.mp4"
                } else {
                    "https://upos.bilivideo.com/test.mp4"
                };
                Json(json!({
                    "code": 0,
                    "data": {
                        "quality": 64,
                        "format": "mp4",
                        "timelength": 10000,
                        "durl": [{"url": url, "backup_url": []}]
                    }
                }))
            }),
        )
        // Mock b23.tv redirect target
        .route(
            "/b23/abc1234",
            get(|| async {
                let mut h = HeaderMap::new();
                h.insert(
                    header::LOCATION,
                    HeaderValue::from_static("https://www.bilibili.com/video/BV1ab411c7mD?share=1"),
                );
                (StatusCode::FOUND, h).into_response()
            }),
        )
        .with_state(mock.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    *mock.base_url.lock().unwrap() = base_url.clone();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    (base_url, mock)
}

struct TestEnv {
    _tmp: TempDir,
    state: Arc<AppState>,
    app: Router,
    mock: Arc<MockUpstreamState>,
}

impl TestEnv {
    async fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let (base_url, mock) = start_mock_upstream().await;

        let mut cfg = AppConfig::from_env();
        cfg.data_dir = tmp.path().to_path_buf();
        cfg.dev_mode = false;
        cfg.ncm_access_password = Some("TestInitPass123!".to_string());
        cfg.ncm_api_base_url = format!("{base_url}/ncm/");
        cfg.lyrics_primary_url = format!("{base_url}/primary-lyrics");
        cfg.lyrics_retry_backoff_ms = 5;
        cfg.bili_api_base_url = format!("{base_url}/bili-api");
        cfg.bili_passport_base_url = format!("{base_url}/bili-passport");
        cfg.b23_test_origin = Some(format!("{base_url}/b23"));
        cfg.pbkdf2_iterations = 200_000;

        let state = AppState::new(cfg).unwrap();
        let app = build_app(state.clone());
        Self {
            _tmp: tmp,
            state,
            app,
            mock,
        }
    }

    async fn send(&self, req: Request<Body>) -> Response {
        self.app.clone().oneshot(req).await.unwrap()
    }

    async fn login(&self, password: &str) -> String {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/auth/verify")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("password={password}")))
            .unwrap();
        let resp = self.send(req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp_json(resp).await;
        assert!(body.get("hash").is_none(), "must never return hash");
        body["token"].as_str().unwrap().to_string()
    }
}

async fn resp_bytes(resp: Response) -> Vec<u8> {
    resp.into_body().collect().await.unwrap().to_bytes().to_vec()
}

async fn resp_json(resp: Response) -> Value {
    let bytes = resp_bytes(resp).await;
    serde_json::from_slice(&bytes).unwrap()
}

// ==================== Test 01: Management Endpoints Require Auth ====================
#[tokio::test]
async fn test_01_management_endpoints_require_auth() {
    let env = TestEnv::new().await;

    let protected_get = [
        "/login/qr/key",
        "/login/qr/create?key=abc",
        "/login/qr/check?key=abc",
        "/cookie/refresh",
        "/user/info",
        "/video/cache/info",
        "/threadpool/status",
        "/bili/login/qr",
        "/bili/login/poll?qr_key=abc",
        "/bili/login/info",
    ];
    for path in protected_get {
        let r = env
            .send(Request::get(path).body(Body::empty()).unwrap())
            .await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "GET {path} should be 401");
    }

    let protected_post = [
        "/logout",
        "/video/cache/clear",
        "/login/sms/send",
        "/login/sms/verify",
        "/login/password",
        "/cookie/import",
    ];
    for path in protected_post {
        let r = env
            .send(
                Request::post(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "POST {path} should be 401");
    }

    let r_del = env
        .send(Request::delete("/bili/login").body(Body::empty()).unwrap())
        .await;
    assert_eq!(r_del.status(), StatusCode::UNAUTHORIZED);

    // GET /logout & GET /video/cache/clear -> 405 Method Not Allowed
    assert_eq!(
        env.send(Request::get("/logout").body(Body::empty()).unwrap())
            .await
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        env.send(Request::get("/video/cache/clear").body(Body::empty()).unwrap())
            .await
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
}

// ==================== Test 02: Removed Endpoints & Prod Docs Disabled ====================
#[tokio::test]
async fn test_02_removed_endpoints_and_prod_docs_disabled() {
    let env = TestEnv::new().await;
    for path in ["/user/cookie", "/debug/session", "/docs", "/redoc", "/openapi.json"] {
        let r = env
            .send(Request::get(path).body(Body::empty()).unwrap())
            .await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path} should be 404");
    }

    // Also verify /favicon.ico -> 204 and /static assets have no-cache headers
    let fav = env
        .send(Request::get("/favicon.ico").body(Body::empty()).unwrap())
        .await;
    assert_eq!(fav.status(), StatusCode::NO_CONTENT);

    let js = env
        .send(Request::get("/static/js/app.js").body(Body::empty()).unwrap())
        .await;
    assert_eq!(js.status(), StatusCode::OK);
    assert!(js
        .headers()
        .get(header::CACHE_CONTROL)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("no-store"));
}

// ==================== Test 03: Auth Session Lifecycle & Anti-Pass-the-Hash ====================
#[tokio::test]
async fn test_03_auth_session_lifecycle_and_no_pass_the_hash() {
    let env = TestEnv::new().await;
    let stored_hash = env.state.auth.load_password_hash();
    assert!(stored_hash.starts_with("pbkdf2_sha256$200000$"));

    // Pass-the-hash rejected via query & cookie
    let r_pth = env
        .send(
            Request::get(format!("/threadpool/status?access_hash={stored_hash}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_pth.status(), StatusCode::UNAUTHORIZED);

    let r_pth_cookie = env
        .send(
            Request::get("/threadpool/status")
                .header(header::COOKIE, format!("access_token={stored_hash}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_pth_cookie.status(), StatusCode::UNAUTHORIZED);

    // Valid login issues random token != stored_hash
    let token = env.login("TestInitPass123!").await;
    assert_ne!(token, stored_hash);

    let r_ok = env
        .send(
            Request::get("/threadpool/status")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_ok.status(), StatusCode::OK);

    // ?access_hash=<valid_session_token> alias works
    let r_check = env
        .send(
            Request::get(format!("/auth/check?access_hash={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_check.status(), StatusCode::OK);

    // POST /auth/logout revokes session
    let r_out = env
        .send(
            Request::post("/auth/logout")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_out.status(), StatusCode::OK);

    let r_after = env
        .send(
            Request::get("/threadpool/status")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_after.status(), StatusCode::UNAUTHORIZED);

    // Change password via multipart/form-data (as sent by app.js FormData) revokes all sessions
    let token2 = env.login("TestInitPass123!").await;
    let boundary = "----TestBoundary123";
    let multipart_body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"current_password\"\r\n\r\nTestInitPass123!\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"new_password\"\r\n\r\nNewStrongPass456!\r\n--{boundary}--\r\n"
    );
    let r_chg = env
        .send(
            Request::post("/auth/change-password")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(multipart_body))
                .unwrap(),
        )
        .await;
    assert_eq!(r_chg.status(), StatusCode::OK);
    let chg_json = resp_json(r_chg).await;
    assert!(chg_json.get("hash").is_none());

    // Old session revoked
    let r_revoked = env
        .send(
            Request::get("/threadpool/status")
                .header(header::AUTHORIZATION, format!("Bearer {token2}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_revoked.status(), StatusCode::UNAUTHORIZED);
}

// ==================== Test 04: Rate Limiting on /auth/verify ====================
#[tokio::test]
async fn test_04_rate_limiting_on_auth_verify() {
    let env = TestEnv::new().await;
    for _ in 0..10 {
        let r = env
            .send(
                Request::post("/auth/verify")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"password":"wrong-password"}"#))
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
    let r_limited = env
        .send(
            Request::post("/auth/verify")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"password":"wrong-password"}"#))
                .unwrap(),
        )
        .await;
    assert_eq!(r_limited.status(), StatusCode::TOO_MANY_REQUESTS);
}

// ==================== Test 05: Legacy v2 Password Auto-Migration ====================
#[tokio::test]
async fn test_05_legacy_v2_password_migration() {
    let env = TestEnv::new().await;
    let legacy_pw = "legacy_pass_789";
    let salted = format!("{legacy_pw}{LEGACY_ACCESS_PASSWORD_SALT}");
    let legacy_hash = hex::encode(Sha256::digest(salted.as_bytes()));
    let pw_file = env.state.config.access_password_file();
    fs::write(
        &pw_file,
        serde_json::to_string(&json!({"password_hash": legacy_hash, "salt_version": "v2"}))
            .unwrap(),
    )
    .unwrap();
    env.state.auth.reset_cache();

    assert!(env.state.auth.verify_password(legacy_pw));
    let upgraded = env.state.auth.load_password_hash();
    assert!(upgraded.starts_with("pbkdf2_sha256$200000$"));
}

// ==================== Test 06: Input Validation (level & gpu_device) ====================
#[tokio::test]
async fn test_06_input_validation_level_and_gpu_device() {
    let env = TestEnv::new().await;
    let token = env.login("TestInitPass123!").await;

    let r1 = env
        .send(
            Request::get("/resolve?id=12345&level=../../etc/passwd")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r1.status(), StatusCode::BAD_REQUEST);

    let r2 = env
        .send(
            Request::get("/video?id=12345&level=../bad")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r2.status(), StatusCode::BAD_REQUEST);

    let r3 = env
        .send(
            Request::get("/video?id=12345&gpu_device=/dev/dri/renderD128;touch%20/tmp/pwn")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r3.status(), StatusCode::BAD_REQUEST);

    let r4 = env
        .send(
            Request::get("/resolve?id=12345&gpu_device=/etc/passwd")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r4.status(), StatusCode::BAD_REQUEST);

    // Unauthenticated /video -> 403
    let r5 = env
        .send(Request::get("/video?id=12345").body(Body::empty()).unwrap())
        .await;
    assert_eq!(r5.status(), StatusCode::FORBIDDEN);
}

// ==================== Test 07: Cookie Hygiene & Logout Cache Clear ====================
#[tokio::test]
async fn test_07_cookie_hygiene_and_logout_cache_clear() {
    let env = TestEnv::new().await;
    let token = env.login("TestInitPass123!").await;

    // Query param rejected with 400
    let r_bad = env
        .send(
            Request::post("/cookie/import?cookie=MUSIC_U=secret_cookie_value")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bad.status(), StatusCode::BAD_REQUEST);

    // Body import succeeds
    let r_imp = env
        .send(
            Request::post("/cookie/import")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"cookie":"MUSIC_U=super_secret_vip_cookie_12345; os=pc"}"#,
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(r_imp.status(), StatusCode::OK);

    // /cookie/refresh never leaks raw cookie
    let r_ref = env
        .send(
            Request::get("/cookie/refresh")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_ref.status(), StatusCode::OK);
    let ref_bytes = resp_bytes(r_ref).await;
    let ref_text = String::from_utf8(ref_bytes).unwrap();
    assert!(!ref_text.contains("super_secret_vip_cookie"));
    let ref_json: Value = serde_json::from_str(&ref_text).unwrap();
    assert_eq!(ref_json["has_cookie"], json!(true));
    assert!(ref_json.get("cookie").is_none());

    // QR check 803 strips cookie & sets has_cookie
    let r_qr = env
        .send(
            Request::get("/login/qr/check?key=k1")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_qr.status(), StatusCode::OK);
    let qr_json = resp_json(r_qr).await;
    assert_eq!(qr_json["code"], json!(803));
    assert_eq!(qr_json["has_cookie"], json!(true));
    assert!(qr_json.get("cookie").is_none());

    // POST /logout clears file + cache
    let r_logout = env
        .send(
            Request::post("/logout")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_logout.status(), StatusCode::OK);
    assert!(env.state.ncm_cookies.load_cookie(true).is_none());
    assert!(!env.state.config.cookie_file().exists());

    // External file removal cleared by refresh_cache
    env.state
        .ncm_cookies
        .save_cookie("MUSIC_U=another_secret_cookie_67890")
        .unwrap();
    assert!(env.state.ncm_cookies.load_cookie(true).is_some());
    fs::remove_file(env.state.config.cookie_file()).unwrap();
    assert!(env.state.ncm_cookies.refresh_cache().is_none());
    assert!(env.state.ncm_cookies.load_cookie(true).is_none());
}

// ==================== Test 08: SQLite WAL, Song Info Cache & Empty Lyrics Guard ====================
#[tokio::test]
async fn test_08_sqlite_wal_song_info_cache_and_empty_lyrics_guard() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("unit_cache.db");
    let mgr = DatabaseManager::new(db_path.clone()).unwrap();

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_lowercase(), "wal");

    let empty_payload =
        json!({"code": 200, "data": {"lyrics": {"lrc": {"lyric": ""}, "tlyric": {"lyric": ""}}}});
    assert!(!mgr.save_lyrics(10001, &empty_payload));
    assert!(mgr.get_lyrics(10001, DEFAULT_LYRICS_TTL).is_none());

    let valid_payload = json!({"code": 200, "data": {"lyrics": {"lrc": {"lyric": "[00:01.00]Hello"}, "tlyric": {"lyric": ""}}}});
    assert!(mgr.save_lyrics(10002, &valid_payload));
    let fetched = mgr.get_lyrics(10002, DEFAULT_LYRICS_TTL).unwrap();
    assert_eq!(
        fetched["data"]["lyrics"]["lrc"]["lyric"],
        json!("[00:01.00]Hello")
    );

    let detail_payload =
        json!({"code": 200, "songs": [{"id": 10002, "name": "Test Song", "ar": [{"name": "Artist"}]}]});
    assert!(mgr.save_song_info(10002, &detail_payload));
    let cached_detail = mgr.get_song_info(10002, DEFAULT_SONG_INFO_TTL).unwrap();
    assert_eq!(cached_detail["songs"][0]["name"], json!("Test Song"));
}

// ==================== Test 09: /play/vrc Headers, Null Safety, HEAD, YRC & Cover ====================
#[tokio::test]
async fn test_09_play_vrc_headers_null_safety_head_and_cover() {
    let env = TestEnv::new().await;

    let r_udon = env
        .send(
            Request::get("/play/vrc?id=987654")
                .header(header::USER_AGENT, "VRChat-Udon")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_udon.status(), StatusCode::OK);
    assert!(r_udon
        .headers()
        .get(header::CACHE_CONTROL)
        .unwrap()
        .to_str()
        .unwrap()
        .to_lowercase()
        .contains("no-store"));
    let vary = r_udon
        .headers()
        .get(header::VARY)
        .unwrap()
        .to_str()
        .unwrap()
        .to_lowercase();
    assert!(vary.contains("user-agent"));
    assert!(vary.contains("range"));

    let body = resp_json(r_udon).await;
    for key in [
        "songName",
        "artist",
        "lyric",
        "transLyric",
        "yrcLyric",
        "ytlrcLyric",
        "romaLyric",
    ] {
        assert!(body[key].is_string(), "{key} must be a non-null string");
    }
    assert_eq!(body["songName"], json!("未知歌曲"));
    assert_eq!(body["artist"], json!("未知歌手"));
    assert_eq!(body["transLyric"], json!(""));

    // HEAD /play/vrc and Accept: audio/* both redirect 302
    let r_head = env
        .send(
            Request::head("/play/vrc?id=987654")
                .header(header::USER_AGENT, "VRChat-Udon")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_head.status(), StatusCode::FOUND);

    let r_accept = env
        .send(
            Request::get("/play/vrc?id=987654")
                .header(header::USER_AGENT, "GenericClient/1.0")
                .header(header::ACCEPT, "audio/mpeg, audio/*")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_accept.status(), StatusCode::FOUND);

    // /play/vrc/cover hits song_info_cache (upstream song/detail called only ONCE!)
    let r_cover = env
        .send(
            Request::get("/play/vrc/cover?id=987654")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_cover.status(), StatusCode::OK);
    assert_eq!(
        r_cover.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/jpeg"
    );
    assert_eq!(env.mock.song_detail_calls.load(Ordering::SeqCst), 1);

    // Upstream 500 or non-image Content-Type -> 502
    env.mock.cover_mode.store(1, Ordering::SeqCst);
    let r_bad_cover = env
        .send(
            Request::get("/play/vrc/cover?id=987654")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bad_cover.status(), StatusCode::BAD_GATEWAY);

    env.mock.cover_mode.store(2, Ordering::SeqCst);
    let r_bad_ct = env
        .send(
            Request::get("/play/vrc/cover?id=987654")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bad_ct.status(), StatusCode::BAD_GATEWAY);
}

// ==================== Test 10: Invalid ID, Player UA, Signed URL & Bili Full URL ====================
#[tokio::test]
async fn test_10_play_vrc_invalid_id_player_ua_signed_url_and_bili_full_url() {
    let env = TestEnv::new().await;

    assert_eq!(
        env.send(
            Request::get("/play/vrc?id=not-a-number")
                .body(Body::empty())
                .unwrap()
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        env.send(
            Request::get("/play/vrc?id=https://www.bilibili.com/video/invalid")
                .body(Body::empty())
                .unwrap()
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    // Signed URL must NOT append _t
    env.mock.audio_signed_url.store(true, Ordering::SeqCst);
    let r_signed = env
        .send(
            Request::get("/play/vrc?id=123456")
                .header(header::USER_AGENT, "UnityVideoPlayer/2022")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_signed.status(), StatusCode::FOUND);
    assert_eq!(
        r_signed.headers().get(header::LOCATION).unwrap(),
        "https://cdn.example.com/audio.mp3?sign=abcdef&expires=9999999999"
    );

    // Plain URL appends ?_t=
    env.mock.audio_signed_url.store(false, Ordering::SeqCst);
    let r_plain = env
        .send(
            Request::get("/play/vrc?id=123456")
                .header(header::USER_AGENT, "ExoPlayerLib/2.18")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_plain.status(), StatusCode::FOUND);
    assert!(r_plain
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("https://m801.music.126.net/song.mp3?_t="));

    // Full Bilibili URL redirects & clears IP session cache
    env.state.ip_sessions.set("10.0.0.1", 123456);
    let r_bili = env
        .send(
            Request::get("/play/vrc?id=https://www.bilibili.com/video/BV1xx411c7mD/?p=1")
                .header("x-forwarded-for", "10.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bili.status(), StatusCode::FOUND);
    assert_eq!(
        r_bili.headers().get(header::LOCATION).unwrap(),
        "https://upos.bilivideo.com/test.mp4"
    );
    assert!(!env.state.ip_sessions.contains("10.0.0.1"));

    // DASH-only Bilibili returns 400
    env.mock.bili_dash_only.store(true, Ordering::SeqCst);
    let r_dash = env
        .send(
            Request::get("/play/vrc?bvid=BV1xx411c7mD")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_dash.status(), StatusCode::BAD_REQUEST);
}

// ==================== Test 11: /stream Range 206 Proxy ====================
#[tokio::test]
async fn test_11_stream_range_206_proxy() {
    let env = TestEnv::new().await;
    let r = env
        .send(
            Request::get("/stream?id=12345")
                .header(header::RANGE, "bytes=0-9")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r.headers().get(header::CONTENT_RANGE).unwrap(),
        "bytes 0-9/100"
    );
    let bytes = resp_bytes(r).await;
    assert_eq!(bytes, b"0123456789");
    assert_eq!(
        env.mock.last_stream_range.lock().unwrap().as_deref(),
        Some("bytes=0-9")
    );
}

// ==================== Test 12: WBI Signing, FFmpeg Path Escape & Playlist Fields ====================
#[tokio::test]
async fn test_12_bili_wbi_signing_video_escape_and_playlist_fields() {
    let mut params = BTreeMap::new();
    params.insert("bvid".to_string(), "BV1xx411c7mD".to_string());
    params.insert("cid".to_string(), "123".to_string());
    params.insert("qn".to_string(), "64".to_string());

    let signed = BiliClient::enc_wbi(
        &params,
        "7cd084941338484aae1ad9425b84077c",
        "4932caff0ff746eab6f01bf08b70ac45",
    );
    assert!(signed.contains_key("wts"));
    assert_eq!(signed.get("w_rid").map(String::len), Some(32));

    let escaped = VideoGenerator::escape_ffmpeg_subtitles_path(r"C:\Users\demo\lyrics.srt");
    assert_eq!(escaped, r"C\:/Users/demo/lyrics.srt");

    let env = TestEnv::new().await;
    let r_pl = env
        .send(
            Request::get("/playlist/tracks?id=777")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_pl.status(), StatusCode::OK);
    let pl_json = resp_json(r_pl).await;
    assert_eq!(pl_json["code"], json!(200));
    assert_eq!(pl_json["playlist_info"]["creator"], json!("Tester"));
    assert_eq!(pl_json["playlist_info"]["playCount"], json!(123456));
    assert_eq!(pl_json["total"], json!(1));
}

// ==================== Test 13: Lyrics /lyric/new + /lyric Fallback, YRC Fields & /vrcsearch ====================
#[tokio::test]
async fn test_13_lyrics_fallbacks_yrc_vrc_fields_and_vrcsearch_token_forward() {
    let env = TestEnv::new().await;
    env.mock.primary_lyrics_down.store(true, Ordering::SeqCst);

    // 1. Primary down -> tries /lyric/new FIRST (gets YRC + ytlrc + romalrc!)
    let r_vrc_yrc = env
        .send(
            Request::get("/play/vrc?id=777888")
                .header(header::USER_AGENT, "VRChat-Udon")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_vrc_yrc.status(), StatusCode::OK);
    let vrc_body = resp_json(r_vrc_yrc).await;
    assert_eq!(vrc_body["lyric"], json!("[00:01.00]YRC Fallback Line"));
    assert_eq!(vrc_body["transLyric"], json!("[00:01.00]逐字翻译行"));
    assert_eq!(
        vrc_body["yrcLyric"],
        json!("[1000,2000](1000,500,0)YRC(1500,500,0)Word")
    );
    assert_eq!(vrc_body["ytlrcLyric"], json!("[00:01.00]YRC对齐翻译"));
    assert_eq!(vrc_body["romaLyric"], json!("[00:01.00]romaji line"));

    // 2. Primary down AND /lyric/new down -> falls back to /lyric + produces `processed`
    env.mock.lyric_new_down.store(true, Ordering::SeqCst);
    let r_lrc = env
        .send(
            Request::get("/lyric?id=555666")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_lrc.status(), StatusCode::OK);
    let lrc_body = resp_json(r_lrc).await;
    let lyrics_node = &lrc_body["data"]["lyrics"];
    assert_eq!(
        lyrics_node["lrc"]["lyric"],
        json!("[00:01.00]Fallback Line")
    );
    assert_eq!(
        lyrics_node["processed"][0]["translation"],
        json!("翻译行")
    );

    // 3. /vrcsearch forwards access_hash as access_token to /video
    let r_vrcsearch = env
        .send(
            Request::get("/vrcsearch?keywords=demo&access_hash=tok_xyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_vrcsearch.status(), StatusCode::FOUND);
    let loc = r_vrcsearch
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(loc.starts_with("/video?"));
    assert!(loc.contains("access_token=tok_xyz"));
}

// ==================== Test 14: b23.tv Short Link, SSRF Guard, Grey Unlock & Range Video Cache ====================
#[tokio::test]
async fn test_14_b23_short_link_ssrf_grey_unlock_and_cached_video_range() {
    let env = TestEnv::new().await;

    // 1. b23.tv short link resolves safely to BV1ab411c7mD
    let r_b23 = env
        .send(
            Request::get("/play/vrc?id=https://b23.tv/abc1234")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_b23.status(), StatusCode::FOUND);
    assert_eq!(
        r_b23.headers().get(header::LOCATION).unwrap(),
        "https://upos.bilivideo.com/short.mp4"
    );

    // 2. SSRF guard: non-b23 host is rejected by resolve_b23_short_url
    assert!(env
        .state
        .bili_client
        .resolve_b23_short_url("http://127.0.0.1:8080/abc")
        .await
        .is_none());

    // 3. Grey song placeholder + dirty-read ID mismatch -> song/url/match unlock
    env.mock
        .song_url_dirty_and_grey
        .store(true, Ordering::SeqCst);
    let r_grey = env
        .send(
            Request::get("/resolve?id=445566")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_grey.status(), StatusCode::OK);
    let grey_json = resp_json(r_grey).await;
    assert_eq!(grey_json["success"], json!(true));
    assert_eq!(grey_json["is_grey_unlocked"], json!(true));
    assert_eq!(grey_json["url"], json!("https://unlocked.example.com/445566.mp3"));

    // 3b. VIP 30s freeTrialInfo triggers unblock, decodes &amp;, and preserves vkey/hdnts without &_t
    env.mock
        .song_url_dirty_and_grey
        .store(false, Ordering::SeqCst);
    let r_vip = env
        .send(
            Request::get("/resolve?id=778899")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_vip.status(), StatusCode::OK);
    let vip_json = resp_json(r_vip).await;
    assert_eq!(vip_json["success"], json!(true));
    assert_eq!(
        vip_json["url"],
        json!("https://ak-hk.stream.music.joox.com/full.mp3?vkey=XYZ&hdnts=exp=999")
    );
    let r_vip_vrc = env
        .send(
            Request::get("/play/vrc?id=778899")
                .header(header::USER_AGENT, "NSPlayer/12.0")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_vip_vrc.status(), StatusCode::FOUND);
    assert_eq!(
        r_vip_vrc.headers().get(header::LOCATION).unwrap(),
        "https://ak-hk.stream.music.joox.com/full.mp3?vkey=XYZ&hdnts=exp=999"
    );

    // 4. Cached MP4 Range 206 streaming + /video/cache/info (no server path leaked) + /video/cache/clear
    let token = env.login("TestInitPass123!").await;
    fs::create_dir_all(env.state.config.video_cache_dir()).unwrap();
    let fake_mp4 = env
        .state
        .config
        .video_cache_dir()
        .join("333444_standard_lyrics.mp4");
    let mut mp4_data = vec![b'A'; 1024 * 1024 + 64]; // > 1MB valid cache threshold
    mp4_data[0..8].copy_from_slice(b"FTYPMP42");
    fs::write(&fake_mp4, &mp4_data).unwrap();

    let r_vid = env
        .send(
            Request::get("/video?id=333444&mv=0")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::RANGE, "bytes=0-7")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_vid.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r_vid.headers().get(header::CONTENT_RANGE).unwrap(),
        &format!("bytes 0-7/{}", mp4_data.len())
    );
    assert_eq!(resp_bytes(r_vid).await, b"FTYPMP42");

    let r_info = env
        .send(
            Request::get("/video/cache/info")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_info.status(), StatusCode::OK);
    let info_bytes = resp_bytes(r_info).await;
    let info_text = String::from_utf8(info_bytes).unwrap();
    assert!(!info_text.contains("video_cache"), "must not expose server path");
    let info_json: Value = serde_json::from_str(&info_text).unwrap();
    assert_eq!(info_json["files"], json!(1));

    let r_clear = env
        .send(
            Request::post("/video/cache/clear")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_clear.status(), StatusCode::OK);
    assert!(!fake_mp4.exists());

    // 5. Bili QR + Poll + Info + Logout + User Binding CRUD
    let r_bqr = env
        .send(
            Request::get("/bili/login/qr")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bqr.status(), StatusCode::OK);
    let bqr_json = resp_json(r_bqr).await;
    assert!(bqr_json["qr_img"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));

    let r_bpoll = env
        .send(
            Request::get("/bili/login/poll?qr_key=testkey123")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bpoll.status(), StatusCode::OK);
    assert!(env.state.bili_cookies.load_cookie(false).is_some());

    let r_binfo = env
        .send(
            Request::get("/bili/login/info")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_binfo.status(), StatusCode::OK);
    assert_eq!(resp_json(r_binfo).await["uname"], json!("BiliTester"));

    let r_bdel = env
        .send(
            Request::delete("/bili/login")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bdel.status(), StatusCode::OK);
    assert!(env.state.bili_cookies.load_cookie(false).is_none());

    // User binding CRUD + 403 check
    assert_eq!(
        env.send(
            Request::get("/api/user_binding?user=alice")
                .body(Body::empty())
                .unwrap()
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        env.send(
            Request::post("/api/user_binding?user=alice&song_id=12345&mv=1")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap()
        )
        .await
        .status(),
        StatusCode::OK
    );
    let r_get_bind = env
        .send(
            Request::get("/api/user_binding?user=alice")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(resp_json(r_get_bind).await["data"]["song_id"], json!(12345));
    let r_del_bind = env
        .send(
            Request::delete("/api/user_binding?user=alice")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(resp_json(r_del_bind).await["code"], json!(200));

    // /play redirects with 307
    env.mock
        .song_url_dirty_and_grey
        .store(false, Ordering::SeqCst);
    let r_play = env
        .send(
            Request::get("/play?id=123456")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_play.status(), StatusCode::TEMPORARY_REDIRECT);
}

// ==================== Test 15: Additional Routes, Cookies, SMS Rate Limit & UI ====================
#[tokio::test]
async fn test_15_additional_routes_cookies_and_sms_rate_limit() {
    let env = TestEnv::new().await;

    // Unauthenticated GET / returns login page
    let r_login_page = env
        .send(Request::get("/").body(Body::empty()).unwrap())
        .await;
    assert_eq!(r_login_page.status(), StatusCode::OK);
    let login_html = String::from_utf8(resp_bytes(r_login_page).await).unwrap();
    assert!(login_html.contains("loginForm"));

    // Login over HTTPS forwarded proto sets Secure + HttpOnly + SameSite=Lax and clears access_password
    let r_verify = env
        .send(
            Request::post("/auth/verify")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-forwarded-proto", "https")
                .body(Body::from(r#"{"password":"TestInitPass123!"}"#))
                .unwrap(),
        )
        .await;
    assert_eq!(r_verify.status(), StatusCode::OK);
    let set_cookies: Vec<String> = r_verify
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    assert!(set_cookies.iter().any(|c| {
        c.starts_with("access_token=")
            && c.contains("HttpOnly")
            && c.contains("SameSite=Lax")
            && c.contains("Secure")
    }));
    assert!(set_cookies
        .iter()
        .any(|c| c.starts_with("access_password=") && c.contains("Max-Age=0")));

    let token = resp_json(r_verify).await["token"]
        .as_str()
        .unwrap()
        .to_string();

    // Authenticated GET / returns main index page
    let r_index = env
        .send(
            Request::get("/")
                .header(header::COOKIE, format!("access_token={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_index.status(), StatusCode::OK);
    let index_html = String::from_utf8(resp_bytes(r_index).await).unwrap();
    assert!(index_html.contains("searchInput"));

    // SMS send rate limit (3/60s -> 4th is 429)
    for _ in 0..3 {
        let r = env
            .send(
                Request::post("/login/sms/send")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"phone":"13800138000"}"#))
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status(), StatusCode::OK);
    }
    let r_sms_429 = env
        .send(
            Request::post("/login/sms/send")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"phone":"13800138000"}"#))
                .unwrap(),
        )
        .await;
    assert_eq!(r_sms_429.status(), StatusCode::TOO_MANY_REQUESTS);

    // SMS verify & password login strip cookie and persist it
    let r_sms_v = env
        .send(
            Request::post("/login/sms/verify")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"phone":"13800138000","captcha":"1234"}"#))
                .unwrap(),
        )
        .await;
    assert_eq!(r_sms_v.status(), StatusCode::OK);
    let sv_json = resp_json(r_sms_v).await;
    assert_eq!(sv_json["has_cookie"], json!(true));
    assert!(sv_json.get("cookie").is_none());

    // /user/info works once cookie is persisted
    let r_uinfo = env
        .send(
            Request::get("/user/info")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_uinfo.status(), StatusCode::OK);
    assert_eq!(
        resp_json(r_uinfo).await["profile"]["nickname"],
        json!("TestUser")
    );

    // /search, /song/detail, /play/direct, /playlist/detail
    let r_search = env
        .send(
            Request::get("/search?keywords=demo")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_search.status(), StatusCode::OK);
    assert_eq!(resp_json(r_search).await["songs"][0]["id"], json!(222333));

    let r_detail = env
        .send(
            Request::get("/song/detail?id=123456")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_detail.status(), StatusCode::OK);
    let detail_json = resp_json(r_detail).await;
    assert_eq!(detail_json["songs"][0]["playSuccess"], json!(true));

    let r_direct = env
        .send(
            Request::get("/play/direct?id=123456")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_direct.status(), StatusCode::OK);
    let direct_json = resp_json(r_direct).await;
    assert_eq!(direct_json["success"], json!(true));
    assert_eq!(direct_json["song_name"], json!("Demo Song"));
}

