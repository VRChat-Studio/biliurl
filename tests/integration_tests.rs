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
    failed_batches: AtomicUsize,
    cover_calls: AtomicUsize,
    bili_spi_calls: AtomicUsize,
    bili_fail_352_once: AtomicBool,
    bili_html5_fails: AtomicBool,
    bili_danmaku_pb_fails: AtomicBool,
    bili_danmaku_seg_calls: AtomicUsize,
    bili_danmaku_xml_calls: AtomicUsize,
    primary_lyrics_down: AtomicBool,
    lyric_new_down: AtomicBool,
    cover_mode: AtomicUsize, // 0 = valid jpeg, 1 = 500 error, 2 = 200 text/html
    audio_signed_url: AtomicBool,
    bili_dash_only: AtomicBool,
    song_url_dirty_and_grey: AtomicBool,
    mv_url_fail: AtomicBool,
    mv_1080_fails: AtomicBool,
    last_stream_range: std::sync::Mutex<Option<String>>,
    last_bili_stream_range: std::sync::Mutex<Option<String>>,
    last_bili_stream_referer: std::sync::Mutex<Option<String>>,
    last_bili_cover_referer: std::sync::Mutex<Option<String>>,
    last_bili_playurl_try_look: std::sync::Mutex<Option<String>>,
    last_bili_search_cookie: std::sync::Mutex<Option<String>>,
    last_bili_search_dm_list: std::sync::Mutex<Option<String>>,
    last_ncm_real_ip: std::sync::Mutex<Option<String>>,
    ncm_artist_songs_calls: AtomicUsize,
    ncm_artist_album_calls: AtomicUsize,
    ncm_album_calls: AtomicUsize,
    kugou_search_down: AtomicBool,
    base_url: std::sync::Mutex<String>,
}

async fn mock_playlist_detail(Query(q): Query<BTreeMap<String, String>>) -> Response {
    let id = q["id"].parse::<i64>().unwrap_or_default();
    let ids = match id {
        780 => return (StatusCode::BAD_GATEWAY, Json(json!({"code":200}))).into_response(),
        781 => vec![json!({"id": 800001})],
        782 => (1..=1000).chain([800001]).map(|id| json!({"id":id})).collect(),
        783 => vec![json!({"id": 800002})],
        784 => vec![json!({"id": 800003})],
        785 => vec![json!({"id": 800004})],
        786 => vec![json!({"id": 800005})],
        787 => vec![json!({})],
        788 => vec![],
        _ => vec![json!({"id": 111})],
    };
    Json(json!({"code":200, "playlist":{
        "id":id, "name":"My Playlist", "creator":{"nickname":"Tester"},
        "coverImgUrl":"https://img.example.com/pl.jpg", "playCount":123456,
        "trackCount":ids.len(), "trackIds":ids
    }})).into_response()
}

fn mock_playlist_batch(mock: &MockUpstreamState, ids: &str) -> Option<Response> {
    Some(match ids {
        "800001" => {
            mock.failed_batches.fetch_add(1, Ordering::SeqCst);
            (StatusCode::BAD_GATEWAY, "upstream down").into_response()
        }
        "800002" => "invalid JSON".into_response(),
        "800003" => Json(json!({"code": 500})).into_response(),
        "800004" => Json(json!({"code": 200, "songs": []})).into_response(),
        "800005" => Json(json!({"code": 200, "songs": [{"id": 42}]})).into_response(),
        _ if ids.starts_with("1,2,3,") => {
            let songs: Vec<_> = ids.split(',').map(|id| json!({"id":id.parse::<i64>().unwrap()})).collect();
            Json(json!({"code":200, "songs":songs})).into_response()
        }
        _ => return None,
    })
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
                if let Some(response) = mock_playlist_batch(&m, &ids) {
                    return response;
                }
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
                    })).into_response();
                }
                if ids == "111" {
                    return Json(json!({
                        "code": 200,
                        "songs": [{"id": 111, "name": "Song 1"}]
                    })).into_response();
                }
                if ids == "555123" {
                    return Json(json!({
                        "code": 200,
                        "songs": [{
                            "id": 555123,
                            "name": "MV Demo Song",
                            "ar": [{"name": "MV Artist"}],
                            "al": {"name": "MV Album", "picUrl": format!("{base}/img/cover.jpg")},
                            "dt": 245000,
                            "mv": 109988
                        }]
                    })).into_response();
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
                })).into_response()
            })
            .post(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                m.song_detail_calls.fetch_add(1, Ordering::SeqCst);
                let ids = q.get("ids").cloned().unwrap_or_default();
                if let Some(response) = mock_playlist_batch(&m, &ids) {
                    return response;
                }
                Json(json!({
                    "code": 200,
                    "songs": [{"id": ids.parse::<i64>().unwrap_or(111), "name": "Song 1"}]
                })).into_response()
            }),
        )
        .route(
            "/ncm/song/url/v1",
            post(|State(m): State<Arc<MockUpstreamState>>, body: String| async move {
                let mut song_id: i64 = 123456;
                let mut unblock = false;
                for (k, v) in form_urlencoded::parse(body.as_bytes()) {
                    if k == "id" {
                        song_id = v.parse().unwrap_or(123456);
                    } else if k == "unblock" {
                        unblock = v == "true";
                    }
                }
                let base = m.base_url.lock().unwrap().clone();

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
            "/ncm/mv/url",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                let id = q.get("id").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                let r = q.get("r").map(String::as_str);
                if m.mv_url_fail.load(Ordering::SeqCst) {
                    return Json(json!({"code": 200, "data": {"id": id, "code": 404, "url": ""}}));
                }
                if r == Some("1080") && m.mv_1080_fails.load(Ordering::SeqCst) {
                    return Json(json!({"code": 200, "data": {"id": id, "code": 404, "url": ""}}));
                }
                let tag = r.unwrap_or("default");
                Json(json!({
                    "code": 200,
                    "data": {
                        "id": id,
                        "code": 200,
                        "r": r.and_then(|s| s.parse::<i64>().ok()).unwrap_or(720),
                        "url": format!("https://vodkgeyttp8.vod.126.net/mv_{id}_{tag}.mp4")
                    }
                }))
            })
            .post(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                let id = q.get("id").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                let r = q.get("r").map(String::as_str);
                if m.mv_url_fail.load(Ordering::SeqCst) {
                    return Json(json!({"code": 200, "data": {"id": id, "code": 404, "url": ""}}));
                }
                if r == Some("1080") && m.mv_1080_fails.load(Ordering::SeqCst) {
                    return Json(json!({"code": 200, "data": {"id": id, "code": 404, "url": ""}}));
                }
                let tag = r.unwrap_or("default");
                Json(json!({
                    "code": 200,
                    "data": {
                        "id": id,
                        "code": 200,
                        "r": r.and_then(|s| s.parse::<i64>().ok()).unwrap_or(720),
                        "url": format!("https://vodkgeyttp8.vod.126.net/mv_{id}_{tag}.mp4")
                    }
                }))
            }),
        )
        .route(
            "/ncm/cloudsearch",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                if let Some(ip) = q.get("realIP") {
                    *m.last_ncm_real_ip.lock().unwrap() = Some(ip.clone());
                }
                let kw = q.get("keywords").map(String::as_str).unwrap_or("");
                let stype = q.get("type").map(String::as_str).unwrap_or("1");
                if stype == "100" {
                    if kw.contains("周杰伦") || kw.eq_ignore_ascii_case("jay chou") {
                        return Json(json!({
                            "code": 200,
                            "result": {
                                "artists": [{
                                    "id": 6452,
                                    "name": "周杰伦",
                                    "alias": ["Jay Chou"],
                                    "musicSize": 589
                                }]
                            }
                        }));
                    }
                    if kw == "稻香" {
                        // Simulate a tiny unrelated artist named "稻香" to verify it does not hijack song search!
                        return Json(json!({
                            "code": 200,
                            "result": {
                                "artists": [{
                                    "id": 77777,
                                    "name": "稻香",
                                    "alias": [],
                                    "musicSize": 2
                                }]
                            }
                        }));
                    }
                    return Json(json!({
                        "code": 200,
                        "result": {"artists": []}
                    }));
                }
                if kw == "__no_match__" {
                    return Json(json!({
                        "code": 200,
                        "result": {"songs": []}
                    }));
                }
                if kw == "晴天" {
                    return Json(json!({
                        "code": 200,
                        "result": {
                            "songs": [{
                                "id": 186016,
                                "name": "晴天",
                                "ar": [{"name": "周杰伦"}],
                                "al": {"name": "叶惠美", "picUrl": "https://img.example.com/qingtian.jpg"},
                                "dt": 269000,
                                "mv": 0,
                                "fee": 0
                            }]
                        }
                    }));
                }
                if kw == "周杰伦 晴天" || kw == "夜曲" || kw == "稻香" || kw == "周杰伦" {
                    // Simulate NCM hiding copyright-grey Jay Chou originals and returning covers + imposter "周杰伦."
                    return Json(json!({
                        "code": 200,
                        "result": {
                            "songs": [
                                {
                                    "id": 999001,
                                    "name": format!("{kw} (翻唱版)"),
                                    "ar": [{"id": 8888, "name": "翻唱歌手"}],
                                    "al": {"name": "翻唱合辑", "picUrl": "https://img.example.com/cover_alt.jpg"},
                                    "dt": 210000,
                                    "mv": 0,
                                    "fee": 0,
                                    "st": 0,
                                    "privilege": {"st": 0}
                                },
                                {
                                    "id": 999002,
                                    "name": format!("{kw}（正式版）"),
                                    "ar": [{"id": 51128649, "name": "周杰伦."}],
                                    "al": {"name": "假冒合辑", "picUrl": "https://img.example.com/fake.jpg"},
                                    "dt": 210000,
                                    "mv": 0,
                                    "fee": 0,
                                    "st": 0,
                                    "privilege": {"st": 0}
                                }
                            ]
                        }
                    }));
                }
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
            "/ncm/artist/songs",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                m.ncm_artist_songs_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(ip) = q.get("realIP") {
                    *m.last_ncm_real_ip.lock().unwrap() = Some(ip.clone());
                }
                let id = q.get("id").map(String::as_str).unwrap_or("");
                if id == "6452" {
                    return Json(json!({
                        "code": 200,
                        "total": 3,
                        "more": false,
                        "songs": [
                            {
                                "id": 186016,
                                "name": "晴天",
                                "ar": [{"id": 6452, "name": "周杰伦"}],
                                "al": {"id": 18905, "name": "叶惠美", "picUrl": "https://img.example.com/qingtian.jpg"},
                                "dt": 269000,
                                "mv": 0,
                                "fee": 0,
                                "pop": 100,
                                "st": -1,
                                "privilege": {"st": -200}
                            },
                            {
                                "id": 185904,
                                "name": "夜曲",
                                "ar": [{"id": 6452, "name": "周杰伦"}],
                                "al": {"id": 18896, "name": "11月的萧邦", "picUrl": "https://img.example.com/yequ.jpg"},
                                "dt": 226827,
                                "mv": 504364,
                                "fee": 0,
                                "pop": 100,
                                "st": -1,
                                "privilege": {"st": -200}
                            },
                            {
                                "id": 185709,
                                "name": "稻香",
                                "ar": [{"id": 6452, "name": "周杰伦"}],
                                "al": {"id": 18877, "name": "魔杰座", "picUrl": "https://img.example.com/daoxiang.jpg"},
                                "dt": 223000,
                                "mv": 0,
                                "fee": 0,
                                "pop": 95,
                                "st": -1,
                                "privilege": {"st": -200}
                            }
                        ]
                    }));
                }
                Json(json!({"code": 200, "total": 0, "more": false, "songs": []}))
            }),
        )
        .route(
            "/ncm/artist/album",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                m.ncm_artist_album_calls.fetch_add(1, Ordering::SeqCst);
                let id = q.get("id").map(String::as_str).unwrap_or("");
                if id == "6452" {
                    return Json(json!({
                        "code": 200,
                        "hotAlbums": [
                            {"id": 18905, "name": "叶惠美"},
                            {"id": 18896, "name": "11月的萧邦"},
                            {"id": 18877, "name": "魔杰座"}
                        ]
                    }));
                }
                Json(json!({"code": 200, "hotAlbums": []}))
            }),
        )
        .route(
            "/ncm/album",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                m.ncm_album_calls.fetch_add(1, Ordering::SeqCst);
                let id = q.get("id").map(String::as_str).unwrap_or("");
                if id == "18896" {
                    return Json(json!({
                        "code": 200,
                        "songs": [{
                            "id": 185904,
                            "name": "夜曲",
                            "ar": [{"id": 6452, "name": "周杰伦"}],
                            "al": {"id": 18896, "name": "11月的萧邦", "picUrl": "https://img.example.com/yequ.jpg"},
                            "dt": 226827,
                            "mv": 504364,
                            "fee": 0,
                            "st": -1,
                            "privilege": {"st": -200}
                        }]
                    }));
                }
                if id == "18877" {
                    return Json(json!({
                        "code": 200,
                        "songs": [{
                            "id": 185709,
                            "name": "稻香",
                            "ar": [{"id": 6452, "name": "周杰伦"}],
                            "al": {"id": 18877, "name": "魔杰座", "picUrl": "https://img.example.com/daoxiang.jpg"},
                            "dt": 223000,
                            "mv": 0,
                            "fee": 0,
                            "st": -1,
                            "privilege": {"st": -200}
                        }]
                    }));
                }
                Json(json!({"code": 200, "songs": []}))
            }),
        )
        .route(
            "/kugou/search",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                if m.kugou_search_down.load(Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"status": 0})));
                }
                let kw = q.get("keyword").map(String::as_str).unwrap_or("");
                let info = match kw {
                    "夜曲" => json!([{"songname": "夜曲", "singername": "周杰伦", "album_name": "十一月的萧邦"}]),
                    "周杰伦" => json!([{"songname": "晴天", "singername": "周杰伦", "album_name": "叶惠美"}]),
                    _ => json!([]),
                };
                (StatusCode::OK, Json(json!({"status": 1, "data": {"info": info}})))
            }),
        )
        .route(
            "/kuwo/search",
            get(|Query(q): Query<BTreeMap<String, String>>| async move {
                let kw = q.get("all").map(String::as_str).unwrap_or("");
                if kw == "稻香" {
                    return "{'HIT':'100','abslist':[{'SONGNAME':'稻香','ARTIST':'周杰伦','ALBUM':'魔杰座'}]}".to_string();
                }
                "{'HIT':'0','abslist':[]}".to_string()
            }),
        )
        .route(
            "/ncm/playlist/detail",
            get(mock_playlist_detail).post(mock_playlist_detail),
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
                m.cover_calls.fetch_add(1, Ordering::SeqCst);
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
            "/bili-api/x/frontend/finger/spi",
            get(|State(m): State<Arc<MockUpstreamState>>| async move {
                m.bili_spi_calls.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "code": 0,
                    "data": {
                        "b_3": "MOCK-BUVID3-ABCD-1234",
                        "b_4": "MOCK-BUVID4-EFGH-5678"
                    }
                }))
            }),
        )
        .route(
            "/bili-api/x/web-interface/wbi/view",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                if m.bili_fail_352_once.swap(false, Ordering::SeqCst) {
                    return Json(json!({"code": -352, "message": "风控校验失败"}));
                }
                let base = m.base_url.lock().unwrap().clone();
                let bvid_q = q.get("bvid").map(String::as_str).unwrap_or("");
                let aid_q = q.get("aid").map(String::as_str).unwrap_or("");
                if bvid_q == "BV1multiP123" || aid_q == "170001" {
                    return Json(json!({
                        "code": 0,
                        "data": {
                            "bvid": "BV1multiP123",
                            "aid": 170001,
                            "title": "多P演示视频",
                            "pic": format!("{base}/img/bili_cover.jpg"),
                            "duration": 320,
                            "cid": 555001,
                            "owner": {"name": "演示UP主"},
                            "pages": [
                                {"page": 1, "cid": 555001, "part": "第一部分", "duration": 120},
                                {"page": 2, "cid": 555002, "part": "第二部分", "duration": 200}
                            ]
                        }
                    }));
                }
                let bvid = if bvid_q.is_empty() { "BV1xx411c7mD" } else { bvid_q };
                Json(json!({
                    "code": 0,
                    "data": {
                        "bvid": bvid,
                        "aid": 880011,
                        "title": "单P测试视频",
                        "pic": "//i0.hdslb.com/bfs/archive/demo.jpg",
                        "duration": 95,
                        "cid": 999888,
                        "owner": {"name": "测试UP主"},
                        "pages": [
                            {"page": 1, "cid": 999888, "part": "正片", "duration": 95}
                        ]
                    }
                }))
            }),
        )
        .route(
            "/bili-api/x/web-interface/wbi/search/type",
            get(|State(m): State<Arc<MockUpstreamState>>, headers: HeaderMap, Query(q): Query<BTreeMap<String, String>>| async move {
                *m.last_bili_search_cookie.lock().unwrap() = headers
                    .get(header::COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                *m.last_bili_search_dm_list.lock().unwrap() = q.get("dm_img_list").cloned();

                let kw = q.get("keyword").map(String::as_str).unwrap_or("");
                if kw == "__bili_empty__" {
                    return Json(json!({"code": 0, "data": {"result": []}}));
                }
                Json(json!({
                    "code": 0,
                    "data": {
                        "result": [
                            {
                                "bvid": "BV1multiP123",
                                "aid": 170001,
                                "title": "【VRChat】<em class=\"keyword\">测试</em> &amp; 演示 &lt;HD&gt;",
                                "author": "演示UP主",
                                "pic": "//i1.hdslb.com/bfs/archive/search_cover.jpg",
                                "duration": "04:32",
                                "play": 12345,
                                "description": "简介 &quot;引号&quot; <em class=\"keyword\">高亮</em>"
                            }
                        ]
                    }
                }))
            }),
        )
        .route(
            "/img/bili_cover.jpg",
            get(|State(m): State<Arc<MockUpstreamState>>, headers: HeaderMap| async move {
                *m.last_bili_cover_referer.lock().unwrap() = headers
                    .get(header::REFERER)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "image/jpeg")],
                    b"\xff\xd8\xff\xe0BILICOVER".to_vec(),
                )
                    .into_response()
            }),
        )
        .route(
            "/bili-video/proxy.mp4",
            get(|State(m): State<Arc<MockUpstreamState>>, headers: HeaderMap| async move {
                *m.last_bili_stream_range.lock().unwrap() = headers
                    .get(header::RANGE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                *m.last_bili_stream_referer.lock().unwrap() = headers
                    .get(header::REFERER)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let mut h = HeaderMap::new();
                h.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
                h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("8"));
                h.insert(header::CONTENT_RANGE, HeaderValue::from_static("bytes 0-7/1024"));
                (StatusCode::PARTIAL_CONTENT, h, b"FTYPBILI".to_vec()).into_response()
            }),
        )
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
            "/bili-api/x/v2/dm/web/seg.so",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                m.bili_danmaku_seg_calls.fetch_add(1, Ordering::SeqCst);
                if m.bili_danmaku_pb_fails.load(Ordering::SeqCst) {
                    return (StatusCode::BAD_GATEWAY, Vec::<u8>::new()).into_response();
                }
                let seg_idx = q
                    .get("segment_index")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(1);
                if seg_idx > 1 {
                    return (StatusCode::OK, Vec::<u8>::new()).into_response();
                }
                fn put_varint(mut v: u64, out: &mut Vec<u8>) {
                    loop {
                        let mut b = (v & 0x7F) as u8;
                        v >>= 7;
                        if v != 0 {
                            b |= 0x80;
                        }
                        out.push(b);
                        if v == 0 {
                            break;
                        }
                    }
                }
                fn mk_elem(ms: u32, mode: u64, sz: u64, color: u32, text: &str, weight: u64) -> Vec<u8> {
                    let mut e = Vec::new();
                    put_varint(2 << 3, &mut e); put_varint(ms as u64, &mut e);
                    put_varint(3 << 3, &mut e); put_varint(mode, &mut e);
                    put_varint(4 << 3, &mut e); put_varint(sz, &mut e);
                    put_varint(5 << 3, &mut e); put_varint(color as u64, &mut e);
                    put_varint((7 << 3) | 2, &mut e); put_varint(text.len() as u64, &mut e);
                    e.extend_from_slice(text.as_bytes());
                    put_varint(9 << 3, &mut e); put_varint(weight, &mut e);
                    let mut wrap = Vec::new();
                    put_varint((1 << 3) | 2, &mut wrap);
                    put_varint(e.len() as u64, &mut wrap);
                    wrap.extend_from_slice(&e);
                    wrap
                }
                let mut body = Vec::new();
                body.extend_from_slice(&mk_elem(1500, 1, 25, 0xFFFFFF, "高能预警", 9));
                body.extend_from_slice(&mk_elem(3200, 5, 25, 0xFF6699, "顶部粉色弹幕", 8));
                body.extend_from_slice(&mk_elem(4800, 4, 25, 0x66CCFF, "底部蓝字", 7));
                (StatusCode::OK, body).into_response()
            }),
        )
        .route(
            "/bili-api/x/v1/dm/list.so",
            get(|State(m): State<Arc<MockUpstreamState>>| async move {
                m.bili_danmaku_xml_calls.fetch_add(1, Ordering::SeqCst);
                let xml = r#"<?xml version="1.0" encoding="UTF-8"?><i><d p="2.5,1,25,16777215,1700000000,0,abc,1,8">XML兜底弹幕 &amp; 测试</d><d p="6.0,4,25,16711680,1700000000,0,def,2,9">底部XML</d></i>"#;
                let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                std::io::Write::write_all(&mut enc, xml.as_bytes()).unwrap();
                let compressed = enc.finish().unwrap();
                (StatusCode::OK, compressed).into_response()
            }),
        )
        .route(
            "/bili-api/x/player/wbi/playurl",
            get(|State(m): State<Arc<MockUpstreamState>>, Query(q): Query<BTreeMap<String, String>>| async move {
                *m.last_bili_playurl_try_look.lock().unwrap() = q.get("try_look").cloned();
                if m.bili_dash_only.load(Ordering::SeqCst) {
                    return Json(json!({"code": 0, "data": {"dash": {"video": []}}}));
                }
                let is_html5 = q.get("platform").map(String::as_str) == Some("html5");
                if is_html5 && m.bili_html5_fails.load(Ordering::SeqCst) {
                    return Json(json!({"code": -400, "message": "html5 unavailable"}));
                }
                let base = m.base_url.lock().unwrap().clone();
                let bvid = q.get("bvid").cloned().unwrap_or_default();
                let cid = q.get("cid").cloned().unwrap_or_default();
                let url = if !is_html5 && m.bili_html5_fails.load(Ordering::SeqCst) {
                    format!("{base}/bili-video/proxy.mp4")
                } else if bvid == "BV1ab411c7mD" {
                    "https://upos.bilivideo.com/short.mp4".to_string()
                } else if bvid == "BV1multiP123" {
                    format!("https://upos.bilivideo.com/multi_{cid}.mp4")
                } else {
                    "https://upos.bilivideo.com/test.mp4".to_string()
                };
                Json(json!({
                    "code": 0,
                    "data": {
                        "quality": 80,
                        "format": "mp4",
                        "timelength": 10000,
                        "durl": [{"url": url, "backup_url": []}]
                    }
                }))
            }),
        )
        // Mock b23.tv redirect targets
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
        .route(
            "/b23/p2link",
            get(|| async {
                let mut h = HeaderMap::new();
                h.insert(
                    header::LOCATION,
                    HeaderValue::from_static("https://www.bilibili.com/video/BV1multiP123?p=2&share=1"),
                );
                (StatusCode::FOUND, h).into_response()
            }),
        )
        .route(
            "/b23/avlink",
            get(|| async {
                let mut h = HeaderMap::new();
                h.insert(
                    header::LOCATION,
                    HeaderValue::from_static("https://www.bilibili.com/video/av170001?p=2"),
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
        cfg.ncm_real_ip = Some("116.25.146.177".to_string());
        cfg.kugou_search_url = format!("{base_url}/kugou/search");
        cfg.kuwo_search_url = format!("{base_url}/kuwo/search");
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
        "/auth/change-password",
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

#[tokio::test]
async fn static_frontend_assets_have_module_mime_and_no_store() {
    let env = TestEnv::new().await;
    for path in [
        "css/main.css",
        "css/md3e.css",
        "css/login.css",
        "css/tokens.css",
        "css/base.css",
        "css/layout.css",
        "css/components.css",
        "css/features.css",
        "icons/sprite.svg",
        "js/app.js",
        "js/md3e-app.js",
        "js/vendor/material-web.js",
        "js/login.js",
        "js/core/event-bus.js",
        "js/core/store.js",
        "js/core/http.js",
        "js/core/boundary.js",
        "js/core/poller.js",
        "js/core/dom.js",
        "js/core/monet.js",
        "js/core/motion.js",
        "js/core/overlays.js",
        "js/core/storage.js",
        "js/api/index.js",
        "js/api/contracts.js",
        "js/api/rooms.js",
        "js/api/queue.js",
        "js/api/media.js",
        "js/api/auth.js",
        "js/api/ncm-account.js",
        "js/api/bili-account.js",
        "js/sources/registry.js",
        "js/sources/ncm.js",
        "js/sources/playlist.js",
        "js/sources/bilibili.js",
        "js/shell.js",
        "js/bootstrap.js",
        "js/services/room-session.js",
        "js/services/queue-commands.js",
        "js/services/admin-session.js",
        "js/features/room-stage.js",
        "js/features/queue-panel.js",
        "js/features/search-hub.js",
        "js/features/auth-admin.js",
        "js/features/ncm-account.js",
        "js/features/bili-account.js",
    ] {
        let uri = format!("/static/{path}?v=1");
        let response = env.send(Request::get(uri).body(Body::empty()).unwrap()).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let mime = if path.ends_with(".css") {
            "text/css; charset=utf-8"
        } else if path.ends_with(".svg") {
            "image/svg+xml; charset=utf-8"
        } else {
            "application/javascript; charset=utf-8"
        };
        let headers = response.headers();
        assert_eq!(headers[header::CONTENT_TYPE], mime, "{path}");
        assert_eq!(
            headers[header::CACHE_CONTROL], "no-cache, no-store, must-revalidate",
            "{path}"
        );
        assert_eq!(headers[header::PRAGMA], "no-cache", "{path}");
        assert_eq!(headers[header::EXPIRES], "0", "{path}");
        assert!(!resp_bytes(response).await.is_empty(), "{path}");
    }
    for path in ["/dev/interface", "/dev/interface/"] {
        let response = env.send(Request::get(path).body(Body::empty()).unwrap()).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-cache, no-store, must-revalidate",
            "{path}"
        );
        let body = String::from_utf8(resp_bytes(response).await).unwrap();
        assert!(body.contains("/static/css/md3e.css"), "{path}");
        assert!(body.contains("/static/js/md3e-app.js"), "{path}");
        assert!(body.contains(r#"data-slot="app""#), "{path}");
    }
    for path in ["/static/js/core/missing.js", "/static/templates/index.html"] {
        let response = env.send(Request::get(path).body(Body::empty()).unwrap()).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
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

    // Unauthenticated /auth/check -> 401 { authenticated: false }
    let r_unauth_check = env
        .send(Request::get("/auth/check").body(Body::empty()).unwrap())
        .await;
    assert_eq!(r_unauth_check.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(resp_json(r_unauth_check).await["authenticated"], json!(false));

    // ?access_hash=<valid_session_token> alias works and returns { authenticated: true }
    let r_check = env
        .send(
            Request::get(format!("/auth/check?access_hash={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_check.status(), StatusCode::OK);
    assert_eq!(resp_json(r_check).await["authenticated"], json!(true));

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
                .header(header::AUTHORIZATION, format!("Bearer {token2}"))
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
    env.state.cover_cache.invalidate(987654);
    env.mock.cover_mode.store(1, Ordering::SeqCst);
    let r_bad_cover = env
        .send(
            Request::get("/play/vrc/cover?id=987654")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bad_cover.status(), StatusCode::BAD_GATEWAY);

    env.state.cover_cache.invalidate(987654);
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

    // Plain music.126.net URL stays stable (no _t= cache-buster) after clearing audio URL cache
    env.state.audio_urls.clear();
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
    assert_eq!(
        r_plain
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap(),
        "https://m801.music.126.net/song.mp3"
    );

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

    // User binding CRUD works publicly without auth token
    assert_eq!(
        env.send(
            Request::post("/api/user_binding?user=alice&song_id=12345&mv=1")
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
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_get_bind.status(), StatusCode::OK);
    assert_eq!(resp_json(r_get_bind).await["data"]["song_id"], json!(12345));
    let r_del_bind = env
        .send(
            Request::delete("/api/user_binding?user=alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_del_bind.status(), StatusCode::OK);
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

    // Unauthenticated GET / serves main INDEX_HTML directly (no login wall!)
    let r_root_public = env
        .send(Request::get("/").body(Body::empty()).unwrap())
        .await;
    assert_eq!(r_root_public.status(), StatusCode::OK);
    let root_html = String::from_utf8(resp_bytes(r_root_public).await).unwrap();
    assert!(
        root_html.contains("VR") || root_html.contains("VRC"),
        "GET / must serve main VR Music Station INDEX_HTML without login"
    );
    assert!(!root_html.contains("loginForm"));

    // Unauthenticated GET /auth/check -> 401 { authenticated: false }
    let r_auth_unauth = env
        .send(Request::get("/auth/check").body(Body::empty()).unwrap())
        .await;
    assert_eq!(r_auth_unauth.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(resp_json(r_auth_unauth).await["authenticated"], json!(false));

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

    // Authenticated GET /auth/check -> 200 { authenticated: true }
    let r_auth_ok = env
        .send(
            Request::get("/auth/check")
                .header(header::COOKIE, format!("access_token={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_auth_ok.status(), StatusCode::OK);
    assert_eq!(resp_json(r_auth_ok).await["authenticated"], json!(true));

    // Authenticated GET / also returns main index page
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
    assert!(index_html.contains("VR") || index_html.contains("VRC"));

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

// ==================== Helpers for VRC Room Tests ====================

async fn api_post_json(env: &TestEnv, token: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let r = env
        .send(
            Request::post(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await;
    let status = r.status();
    let json = resp_json(r).await;
    (status, json)
}

async fn api_get_json(env: &TestEnv, token: &str, uri: &str) -> (StatusCode, Value) {
    let r = env
        .send(
            Request::get(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    let status = r.status();
    let json = resp_json(r).await;
    (status, json)
}

fn assert_vrc_no_store_headers(headers: &HeaderMap) {
    let cc = headers
        .get(header::CACHE_CONTROL)
        .expect("missing Cache-Control")
        .to_str()
        .unwrap()
        .to_lowercase();
    assert!(cc.contains("no-store"), "Cache-Control must contain no-store: {cc}");
    assert_eq!(
        headers
            .get("cdn-cache-control")
            .expect("missing CDN-Cache-Control")
            .to_str()
            .unwrap(),
        "no-store"
    );
    assert_eq!(
        headers
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .expect("missing CORS header")
            .to_str()
            .unwrap(),
        "*"
    );
}

// ==================== Test 16: VRC Room Lifecycle, Claim Lock, Reopen, Rate Limit & Delete ====================
#[tokio::test]
async fn test_16_vrc_room_lifecycle_claim_reopen_rate_limit_delete() {
    let env = TestEnv::new().await;

    // 1. Public Web API: create anonymous room WITHOUT any session token!
    let r_create = env
        .send(
            Request::post("/api/vrc/rooms")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
    assert_eq!(r_create.status(), StatusCode::OK);
    let created = resp_json(r_create).await;
    assert_eq!(created["ok"], json!(true));
    let room = &created["room"];
    let room_code = room["room_code"].as_str().unwrap().to_string();
    let comm_slot = room["comm_slot"].as_u64().unwrap();
    assert_eq!(room_code.len(), 4);
    assert!(comm_slot < 256);
    assert_eq!(room["claimed"], json!(false));
    assert!(room["claim_open_seconds"].as_i64().unwrap() > 0);
    assert_eq!(room["vrc_connected"], json!(false));

    // 2. First VRC join claims room -> HTTP 200 ok:true
    let r_join1 = env
        .send(
            Request::get(format!("/vrc/r/{room_code}"))
                .header("x-forwarded-for", "203.0.113.10")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_join1.status(), StatusCode::OK);
    assert_vrc_no_store_headers(r_join1.headers());
    let j1 = resp_json(r_join1).await;
    assert_eq!(j1["ok"], json!(true));
    assert_eq!(j1["roomCode"], json!(room_code));
    assert_eq!(j1["commSlot"], json!(comm_slot));
    assert!(j1["inlineLyrics"].is_object());

    // Verify claimed + vrc_connected on public Web GET (no session token)
    let r_get = env
        .send(
            Request::get(format!("/api/vrc/rooms/{room_code}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_get.status(), StatusCode::OK);
    let got = resp_json(r_get).await;
    assert_eq!(got["room"]["claimed"], json!(true));
    assert_eq!(got["room"]["vrc_connected"], json!(true));
    assert!(got["room"]["last_heartbeat_ago_sec"].is_number());

    // 3. Second VRC join rejected with HTTP 200 ok:false error:room_claimed
    let r_join2 = env
        .send(
            Request::get(format!("/vrc/r/{room_code}"))
                .header("x-forwarded-for", "203.0.113.11")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_join2.status(), StatusCode::OK);
    assert_vrc_no_store_headers(r_join2.headers());
    let j2 = resp_json(r_join2).await;
    assert_eq!(j2["ok"], json!(false));
    assert_eq!(j2["error"], json!("room_claimed"));

    // 4. Reopen room without session token -> second join now succeeds
    let r_reopen = env
        .send(
            Request::post(format!("/api/vrc/rooms/{room_code}/reopen"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
    assert_eq!(r_reopen.status(), StatusCode::OK);
    let reopened = resp_json(r_reopen).await;
    assert_eq!(reopened["room"]["claimed"], json!(false));

    let r_join3 = env
        .send(
            Request::get(format!("/vrc/r/{room_code}"))
                .header("x-forwarded-for", "203.0.113.11")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_join3.status(), StatusCode::OK);
    assert_eq!(resp_json(r_join3).await["ok"], json!(true));

    // 5. Rate limit invalid misses per IP (12/60s -> 13th returns rate_limited)
    for _ in 0..12 {
        let r_miss = env
            .send(
                Request::get("/vrc/r/9999")
                    .header("x-forwarded-for", "198.51.100.42")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(r_miss.status(), StatusCode::OK);
        let jm = resp_json(r_miss).await;
        // In the vanishingly rare case random room_code happened to be 9999, ignore
        if room_code != "9999" {
            assert_eq!(jm["ok"], json!(false));
            assert_eq!(jm["error"], json!("room_not_found"));
        }
    }
    if room_code != "9999" {
        let r_limited = env
            .send(
                Request::get("/vrc/r/9999")
                    .header("x-forwarded-for", "198.51.100.42")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(r_limited.status(), StatusCode::OK);
        let jl = resp_json(r_limited).await;
        assert_eq!(jl["ok"], json!(false));
        assert_eq!(jl["error"], json!("rate_limited"));
    }

    // 6. Delete room without session token -> 404 on Web GET, slot_inactive on VRC poll
    let r_del = env
        .send(
            Request::delete(format!("/api/vrc/rooms/{room_code}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_del.status(), StatusCode::OK);
    assert_eq!(resp_json(r_del).await["ok"], json!(true));

    let r_after = env
        .send(
            Request::get(format!("/api/vrc/rooms/{room_code}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_after.status(), StatusCode::NOT_FOUND);

    let r_poll = env
        .send(
            Request::get(format!("/vrc/s/{comm_slot}/p/0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_poll.status(), StatusCode::OK);
    let jp = resp_json(r_poll).await;
    assert_eq!(jp["ok"], json!(false));
    assert_eq!(jp["error"], json!("slot_inactive"));

    // 7. Rate limit on POST /api/vrc/rooms (30/60s per IP -> 31st returns 429)
    for _ in 0..30 {
        let r = env
            .send(
                Request::post("/api/vrc/rooms")
                    .header("x-forwarded-for", "198.51.100.77")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"username":"rl_user"}"#))
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status(), StatusCode::OK);
    }
    let r_429 = env
        .send(
            Request::post("/api/vrc/rooms")
                .header("x-forwarded-for", "198.51.100.77")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"username":"rl_user"}"#))
                .unwrap(),
        )
        .await;
    assert_eq!(r_429.status(), StatusCode::TOO_MANY_REQUESTS);
}

// ==================== Test 17: Persistent Username Queue & Restart Recovery ====================
#[tokio::test]
async fn test_17_persistent_username_queue_and_restart_recovery() {
    let env = TestEnv::new().await;
    let token = env.login("TestInitPass123!").await;

    // 1. Create room for user "alice"
    let (st, c1) = api_post_json(
        &env,
        &token,
        "/api/vrc/rooms",
        json!({"username": "alice", "audio_level": "standard"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let room1_id = c1["room"]["room_id"].as_u64().unwrap();
    let room1_code = c1["room"]["room_code"].as_str().unwrap().to_string();

    // Add 2 songs and switch play_mode to 2 (single_loop)
    let (st, added) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{room1_code}/queue/add"),
        json!({
            "mode": "append",
            "items": [
                {"song_id": 123456, "title": "Track A", "artist": "Artist A", "duration_ms": 180000},
                {"song_id": 777888, "title": "Track B", "artist": "Artist B", "duration_ms": 210000}
            ]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(added["room"]["queue"].as_array().unwrap().len(), 2);

    let (st, _) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{room1_code}/queue/control"),
        json!({"action": "set_mode", "play_mode": 2}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 2. Single-active-room rule: force_new=false returns SAME room_id and updates audio_level
    let (st, c2) = api_post_json(
        &env,
        &token,
        "/api/vrc/rooms",
        json!({"username": "alice", "force_new": false, "audio_level": "exhigh"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(c2["room"]["room_id"].as_u64().unwrap(), room1_id);
    assert_eq!(c2["room"]["audio_level"], json!("exhigh"));

    // 3. force_new=true releases old room, creates a FRESH room, and mounts alice's persistent queue!
    let (st, c3) = api_post_json(
        &env,
        &token,
        "/api/vrc/rooms",
        json!({"username": "alice", "force_new": true}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let room2_id = c3["room"]["room_id"].as_u64().unwrap();
    let room2_code = c3["room"]["room_code"].as_str().unwrap().to_string();
    assert_ne!(room2_id, room1_id);
    assert_eq!(c3["room"]["play_mode"], json!(2));
    assert_eq!(c3["room"]["current_index"], json!(0));
    assert!(c3["room"]["audio_slot"].as_i64().unwrap() >= 0);
    assert!(c3["room"]["cover_slot"].as_i64().unwrap() >= 0);
    assert_eq!(c3["room"]["queue"].as_array().unwrap().len(), 2);
    assert_eq!(c3["room"]["queue"][0]["song_id"], json!(123456));
    assert_eq!(c3["room"]["queue"][1]["song_id"], json!(777888));

    // Old room1 is released (404)
    let (st_old, _) = api_get_json(&env, &token, &format!("/api/vrc/rooms/{room1_code}")).await;
    assert_eq!(st_old, StatusCode::NOT_FOUND);

    // 4. Simulate server restart: VrcRoomManager::new(&db) restores room2 with fresh media slots
    let recovered = biliurl_rs::vrc_room::VrcRoomManager::new(&env.state.db);
    let rec_room = recovered
        .get_room_web(&env.state.db, room2_id as u16)
        .expect("room2 should recover from SQLite");
    assert_eq!(rec_room.room_code, room2_code);
    assert_eq!(rec_room.username.as_deref(), Some("alice"));
    assert_eq!(rec_room.queue.len(), 2);
    assert!(rec_room.audio_slot >= 0);
    assert!(rec_room.cover_slot >= 0);

    // 5. Bind an anonymous room to "alice" -> releases room2 and mounts alice's persistent queue
    let (_, anon) = api_post_json(&env, &token, "/api/vrc/rooms", json!({})).await;
    let anon_code = anon["room"]["room_code"].as_str().unwrap().to_string();
    let (st_bind, bound) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{anon_code}/bind_user"),
        json!({"username": "alice"}),
    )
    .await;
    assert_eq!(st_bind, StatusCode::OK);
    assert_eq!(bound["room"]["username"], json!("alice"));
    assert_eq!(bound["room"]["queue"].as_array().unwrap().len(), 2);
}

async fn queue_post(env: &TestEnv, path: &str, body: Value) -> Value {
    let (status, data) = api_post_json(env, "", path, body).await;
    assert_eq!(status, StatusCode::OK, "{path}: {data}");
    assert_eq!(data["ok"], true);
    data
}

async fn vrc_snapshot(env: &TestEnv, path: &str) -> Value {
    let resp = env
        .send(Request::get(path).body(Body::empty()).unwrap())
        .await;
    assert_eq!(resp.status(), StatusCode::OK, "{path}");
    assert_vrc_no_store_headers(resp.headers());
    let data = resp_json(resp).await;
    assert_eq!(data["ok"], true, "{path}: {data}");
    assert!(data["isPaused"].is_boolean(), "{path}: {data}");
    data
}

#[tokio::test]
async fn vrc_pause_and_play_sync_both_ways_without_reloading_media() {
    let env = TestEnv::new().await;
    let created = queue_post(&env, "/api/vrc/rooms", json!({})).await;
    let code = created["room"]["room_code"].as_str().unwrap();
    let base = format!("/api/vrc/rooms/{code}");
    let added = queue_post(
        &env,
        &format!("{base}/queue/add"),
        json!({"items":[
            {"song_id":123456,"title":"First"}, {"song_id":777888,"title":"Second"}
        ]}),
    )
    .await;
    let initial = vrc_snapshot(&env, &format!("/vrc/r/{code}")).await;
    let slot = initial["commSlot"].as_u64().unwrap();
    let mut rev = added["room"]["rev"].as_u64().unwrap();
    assert_eq!(initial["rev"], rev);
    assert_eq!(initial["isPaused"], false);
    let check_media = |snap: &Value| {
        for key in [
            "currentIndex",
            "audioSlot",
            "coverSlot",
            "prefetchIndex",
            "prefetchAudioSlot",
            "prefetchCoverSlot",
            "queue",
        ] {
            assert_eq!(snap[key], initial[key], "{key}");
        }
        assert_eq!(snap.get("inlineLyrics"), Some(&Value::Null));
        assert_eq!(snap.get("inlineDanmaku"), Some(&Value::Null));
    };

    for path in ["queue/control", "action"] {
        for (action, paused, delta) in [
            ("pause", true, 1),
            ("pause", true, 0),
            ("play", false, 1),
            ("play", false, 0),
            ("toggle_pause", true, 1),
            ("toggle_pause", false, 1),
        ] {
            let web = queue_post(&env, &format!("{base}/{path}"), json!({"action":action})).await;
            rev += delta;
            assert_eq!(web["room"]["is_paused"], paused);
            assert_eq!(web["room"]["rev"], rev);
            let poll = vrc_snapshot(&env, &format!("/vrc/s/{slot}/p/{}", rev % 2)).await;
            assert_eq!(poll["isPaused"], paused);
            assert_eq!(poll["rev"], rev);
            check_media(&poll);
        }
    }

    for (action, paused, delta) in [(18, true, 1), (18, true, 0), (19, false, 1), (19, false, 0)] {
        let snap = vrc_snapshot(&env, &format!("/vrc/s/{slot}/x/{action}")).await;
        rev += delta;
        assert_eq!(snap["isPaused"], paused);
        assert_eq!(snap["rev"], rev);
        check_media(&snap);
        let (status, web) = api_get_json(&env, "", &base).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(web["room"]["is_paused"], paused);
        assert_eq!(web["room"]["rev"], rev);
        assert_eq!(web["room"]["audio_slot"], snap["audioSlot"]);
    }

    // A command echoed by the other client must leave the version unchanged.
    let web = queue_post(&env, &format!("{base}/action"), json!({"action":"pause"})).await;
    let echoed = vrc_snapshot(&env, &format!("/vrc/s/{slot}/x/18")).await;
    assert_eq!(echoed["rev"], web["room"]["rev"]);
    assert_eq!(echoed["isPaused"], true);
    let resumed = vrc_snapshot(&env, &format!("/vrc/s/{slot}/x/19")).await;
    let web = queue_post(
        &env,
        &format!("{base}/queue/control"),
        json!({"action":"play"}),
    )
    .await;
    assert_eq!(web["room"]["rev"], resumed["rev"]);
    assert_eq!(web["room"]["is_paused"], false);
}

#[tokio::test]
async fn vrc_empty_controls_are_noops_and_idle_play_restarts_the_queue() {
    let env = TestEnv::new().await;
    let created = queue_post(&env, "/api/vrc/rooms", json!({})).await;
    let room = &created["room"];
    let code = room["room_code"].as_str().unwrap();
    let base = format!("/api/vrc/rooms/{code}/queue");
    let control = format!("{base}/control");
    let slot = room["comm_slot"].as_u64().unwrap();
    assert_eq!(room["is_paused"], false);
    for action in ["pause", "play", "toggle_pause"] {
        let web = queue_post(&env, &control, json!({"action":action})).await;
        assert_eq!(web["room"]["rev"], room["rev"]);
        assert_eq!(web["room"]["is_paused"], false);
        assert_eq!(web["room"]["current_index"], -1);
    }
    for action in [18, 19] {
        let snap = vrc_snapshot(&env, &format!("/vrc/s/{slot}/x/{action}")).await;
        assert_eq!(snap["isPaused"], false);
        assert_eq!(snap["rev"], room["rev"]);
        assert_eq!(snap["audioSlot"], -1);
    }

    queue_post(
        &env,
        &format!("{base}/add"),
        json!({"items":[
            {"song_id":123456,"title":"First"}, {"song_id":777888,"title":"Second"}
        ]}),
    )
    .await;
    queue_post(&env, &control, json!({"action":"set_mode","play_mode":0})).await;
    for web_action in [Some("play"), Some("toggle_pause"), None] {
        queue_post(&env, &format!("{base}/jump"), json!({"index":1})).await;
        let idle = vrc_snapshot(&env, &format!("/vrc/s/{slot}/x/2")).await;
        assert_eq!(idle["currentIndex"], -1);
        assert_eq!(idle["isPaused"], false);
        let rev = idle["rev"].as_u64().unwrap() + 1;
        let started = if let Some(action) = web_action {
            let web = queue_post(&env, &control, json!({"action":action})).await;
            assert_eq!(web["room"]["is_paused"], false);
            assert_eq!(web["room"]["current_index"], 0);
            assert_eq!(web["room"]["rev"], rev);
            vrc_snapshot(&env, &format!("/vrc/s/{slot}/p/0")).await
        } else {
            vrc_snapshot(&env, &format!("/vrc/s/{slot}/x/19")).await
        };
        assert_eq!(started["isPaused"], false);
        assert_eq!(started["currentIndex"], 0);
        assert_eq!(started["rev"], rev);
        assert!(started["audioSlot"].as_i64().unwrap() >= 0);
        assert!(started["coverSlot"].as_i64().unwrap() >= 0);
        assert_eq!(started["prefetchIndex"], 1);
        assert_eq!(started["inlineLyrics"]["songId"], 123456);
    }
}

#[tokio::test]
async fn active_anonymous_and_named_rooms_restore_pause_and_resume_from_sqlite() {
    let env = TestEnv::new().await;
    for username in [None, Some("alice")] {
        let created = queue_post(&env, "/api/vrc/rooms", json!({"username":username})).await;
        let room = &created["room"];
        let id = room["room_id"].as_u64().unwrap() as u16;
        let code = room["room_code"].as_str().unwrap();
        let base = format!("/api/vrc/rooms/{code}");
        queue_post(
            &env,
            &format!("{base}/queue/add"),
            json!({"items":[
                {"song_id":123456,"title":"First"}
            ]}),
        )
        .await;
        for (action, paused) in [("pause", true), ("play", false)] {
            let web = queue_post(&env, &format!("{base}/action"), json!({"action":action})).await;
            let db = DatabaseManager::new(env.state.db.db_file().clone()).unwrap();
            let restored = biliurl_rs::vrc_room::VrcRoomManager::new(&db);
            let state = restored.get_room_web(&db, id).unwrap();
            assert_eq!(state.is_paused, paused);
            assert_eq!(state.rev, web["room"]["rev"].as_u64().unwrap());
            assert_eq!(state.session_id, room["session_id"]);
            assert_eq!(state.current_index, 0);
            assert_eq!(state.queue[0].song_id, 123456);
            let snap = restored.poll_slot_vrc(&db, state.comm_slot).unwrap();
            assert_eq!(snap.is_paused, paused);
            assert_eq!(snap.rev, state.rev);
            assert!(snap.audio_slot >= 0);
        }
    }
}

#[tokio::test]
async fn test_vrc_room_audio_level_hot_switch() {
    let env = TestEnv::new().await;
    let created = queue_post(&env, "/api/vrc/rooms", json!({"username": "alice"})).await;
    let code = created["room"]["room_code"].as_str().unwrap();
    let base = format!("/api/vrc/rooms/{code}");
    let path = format!("{base}/audio_level");
    let added = queue_post(
        &env,
        &format!("{base}/queue/add"),
        json!({"mode": "append", "items": [
            {"song_id": 123456, "title": "First"},
            {"song_id": 777888, "title": "Next"}
        ]}),
    )
    .await;
    assert_eq!(added["room"]["is_paused"], false);
    let paused = queue_post(
        &env,
        &format!("{base}/queue/control"),
        json!({"action":"pause"}),
    )
    .await;
    let before = &paused["room"];
    assert_eq!(before["audio_level"], "standard");
    let (status, claimed) = api_get_json(&env, "", &format!("/vrc/r/{code}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(claimed["ok"], true);
    assert_eq!(claimed["isPaused"], true);

    let changed = queue_post(&env, &path, json!({"audio_level": "lossless"})).await;
    let room = &changed["room"];
    assert_eq!(room["audio_level"], "lossless");
    assert_eq!(room["is_paused"], true);
    assert_eq!(room["rev"], before["rev"].as_u64().unwrap() + 1);
    assert_eq!(room["claimed"], true);
    for key in [
        "room_id",
        "session_id",
        "comm_slot",
        "current_index",
        "prefetch_index",
        "queue",
    ] {
        assert_eq!(room[key], before[key], "{key}");
    }
    assert_ne!(room["audio_slot"], before["audio_slot"]);
    let comm = room["comm_slot"].as_u64().unwrap();
    let (status, poll) = api_get_json(&env, "", &format!("/vrc/s/{comm}/p/0")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(poll["rev"], room["rev"]);
    assert_eq!(poll["isPaused"], true);
    assert_eq!(poll["audioSlot"], room["audio_slot"]);
    assert_ne!(poll["prefetchAudioSlot"], claimed["prefetchAudioSlot"]);
    for key in ["audioSlot", "prefetchAudioSlot"] {
        let slot = poll[key].as_u64().unwrap() as usize;
        assert_eq!(
            env.state.vrc_rooms.get_audio_slot(slot).unwrap().level,
            "lossless"
        );
    }

    let same = queue_post(&env, &path, json!({"audio_level": "lossless"})).await;
    for key in ["audio_level", "rev", "audio_slot", "cover_slot"] {
        assert_eq!(same["room"][key], room[key], "{key}");
    }
    for invalid in [json!({"audio_level": "unknown"}), json!({})] {
        let (status, _) = api_post_json(&env, "", &path, invalid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (status, current) = api_get_json(&env, "", &base).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(current["room"]["audio_level"], "lossless");
    assert_eq!(current["room"]["rev"], room["rev"]);

    for action in [3, 4] {
        let snap = vrc_snapshot(&env, &format!("/vrc/s/{comm}/x/{action}")).await;
        assert_eq!(snap["isPaused"], true);
        assert_eq!(snap["currentSongId"], 123456);
    }
    let mode = queue_post(
        &env,
        &format!("{base}/queue/control"),
        json!({"action":"set_mode","play_mode":1}),
    )
    .await;
    assert_eq!(mode["room"]["is_paused"], true);
    let next = vrc_snapshot(&env, &format!("/vrc/s/{comm}/x/0")).await;
    assert_eq!(next["isPaused"], false);
    assert_eq!(next["currentSongId"], 777888);
    let (_, web) = api_get_json(&env, "", &base).await;
    assert_eq!(web["room"]["is_paused"], false);

    let deleted = env
        .send(Request::delete(&base).body(Body::empty()).unwrap())
        .await;
    assert_eq!(deleted.status(), StatusCode::OK);
    let (status, missing) = api_post_json(&env, "", &path, json!({"audio_level": "higher"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing["error"], "room_not_found");
}

fn assert_queue_result(data: &Value, requested: usize, accepted: usize, evicted: usize, outcome: &str) {
    assert_eq!(
        data["queue_result"],
        json!({
            "limit": 500, "requested": requested, "accepted": accepted,
            "skipped": requested - accepted, "evicted": evicted, "outcome": outcome,
        })
    );
    if data.get("imported").is_some() {
        assert_eq!(data["imported"], accepted);
    } else {
        assert_eq!(data["added"]["count"], accepted);
    }
}

#[tokio::test]
async fn playlist_replace_failure_preserves_queue_and_slots() {
    let env = TestEnv::new().await;
    let created = queue_post(&env, "/api/vrc/rooms", json!({})).await;
    let code = created["room"]["room_code"].as_str().unwrap();
    let base = format!("/api/vrc/rooms/{code}");
    let initial = queue_post(&env, &format!("{base}/queue/add"), json!({"items":[
        {"song_id":91,"title":"First"}, {"song_id":92,"title":"Second"}
    ]})).await;
    for id in 780..=788 {
        let (status, _) = api_post_json(&env, "", &format!("{base}/queue/import_playlist"), json!({
            "playlist_id":id.to_string(), "replace":true, "play_now":true
        })).await;
        let expected = if id == 788 { StatusCode::BAD_REQUEST } else { StatusCode::BAD_GATEWAY };
        assert_eq!(status, expected, "playlist {id}");
        let (status, after) = api_get_json(&env, "", &base).await;
        assert_eq!(status, StatusCode::OK);
        for key in ["queue", "rev", "current_index", "audio_slot", "cover_slot", "prefetch_index"] {
            assert_eq!(after["room"][key], initial["room"][key], "playlist {id} changed {key}");
        }
    }
    // Both the single-batch failure and the second batch of 782 reached upstream.
    assert_eq!(env.mock.failed_batches.load(Ordering::SeqCst), 2);
    let (status, _) = api_get_json(&env, "", "/playlist/tracks?id=782").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn queue_capacity_reports_actual_writes_and_preserves_playback() {
    let env = TestEnv::new().await;
    let created = queue_post(&env, "/api/vrc/rooms", json!({})).await;
    let code = created["room"]["room_code"].as_str().unwrap();
    let base = format!("/api/vrc/rooms/{code}/queue");
    let add = format!("{base}/add");
    let playlist = format!("{base}/import_playlist");
    let tracks: Vec<_> = (1..=499)
        .map(|id| json!({"song_id": id, "title": format!("Track {id}")}))
        .collect();
    let initial = queue_post(&env, &add, json!({"items": tracks})).await;
    assert_queue_result(&initial, 499, 499, 0, "added");

    let batch = json!({"items": [
        {"song_id": 500, "title": "Last", "artist": "A"},
        {"song_id": 501, "title": "Skipped"}
    ]});
    let partial = queue_post(&env, &add, batch.clone()).await;
    assert_queue_result(&partial, 2, 1, 0, "partial");
    assert_eq!(partial["room"]["queue"][499]["song_id"], 500);
    assert_eq!(partial["added"]["artist"], "A");
    let full = queue_post(&env, &add, batch).await;
    assert_queue_result(&full, 2, 0, 0, "queue_full");
    assert_eq!(full["added"]["title"], "Last");
    assert_eq!(full["room"]["rev"], partial["room"]["rev"]);
    assert_eq!(full["room"]["queue"], partial["room"]["queue"]);

    let blocked = queue_post(&env, &playlist, json!({"playlist_id":"777"})).await;
    assert_queue_result(&blocked, 1, 0, 0, "queue_full");
    assert_eq!(blocked["room"]["queue"], full["room"]["queue"]);
    assert_eq!(blocked["room"]["rev"], full["room"]["rev"].as_u64().unwrap() + 1);

    queue_post(&env, &format!("{base}/control"), json!({"action":"pause"})).await;
    let next = queue_post(&env, &add, json!({
        "mode":"play_next", "items":[{"song_id":501,"title":"Next"}]
    })).await;
    assert_queue_result(&next, 1, 1, 1, "evicted");
    assert_eq!(next["room"]["is_paused"], true);
    assert_eq!(next["room"]["current_index"], 0);
    assert_eq!(next["room"]["audio_slot"], full["room"]["audio_slot"]);
    assert_eq!(next["room"]["prefetch_index"], 1);
    assert_eq!(next["room"]["queue"][1]["song_id"], 501);
    assert_eq!(next["room"]["queue"][499]["song_id"], 499);

    let now = queue_post(&env, &add, json!({
        "mode":"play_now", "items":[{"song_id":502,"title":"Now"},{"song_id":503,"title":"Then"}]
    })).await;
    assert_queue_result(&now, 2, 2, 2, "evicted");
    assert_eq!(now["room"]["is_paused"], false);
    assert_eq!(now["room"]["queue"].as_array().unwrap().len(), 500);
    assert_eq!(now["room"]["current_index"], 1);
    assert_ne!(now["room"]["audio_slot"], next["room"]["audio_slot"]);
    assert_eq!(now["room"]["queue"][1]["song_id"], 502);
    assert_eq!(now["room"]["queue"][2]["song_id"], 503);

    // Existing policy clamps the current index when truncation removes the tail.
    let last = queue_post(&env, &format!("{base}/jump"), json!({"index":499})).await;
    queue_post(&env, &format!("{base}/control"), json!({"action":"pause"})).await;
    let tail = queue_post(&env, &add, json!({
        "mode":"play_next", "items":[{"song_id":504,"title":"Tail"}]
    })).await;
    assert_queue_result(&tail, 1, 1, 1, "evicted");
    assert_eq!(tail["room"]["is_paused"], false);
    assert_eq!(tail["room"]["current_index"], 498);
    assert_eq!(tail["room"]["queue"][499]["song_id"], 504);
    let room = &tail["room"];
    let song = room["queue"][498]["song_id"].as_i64().unwrap();
    let audio = room["audio_slot"].as_u64().unwrap() as usize;
    let cover = room["cover_slot"].as_u64().unwrap() as usize;
    assert_ne!(room["audio_slot"], last["room"]["audio_slot"]);
    assert_ne!(room["cover_slot"], last["room"]["cover_slot"]);
    assert_eq!(env.state.vrc_rooms.get_audio_slot(audio).unwrap().song_id, song);
    assert_eq!(env.state.vrc_rooms.get_cover_slot(cover).unwrap().song_id, song);
    assert_eq!(room["prefetch_index"], 499);
    let (status, vr) = api_get_json(&env, "", &format!("/vrc/r/{code}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(vr["audioSlot"], room["audio_slot"]);
    assert_eq!(vr["coverSlot"], room["cover_slot"]);
    let next_slot = vr["prefetchAudioSlot"].as_u64().unwrap() as usize;
    assert_eq!(env.state.vrc_rooms.get_audio_slot(next_slot).unwrap().song_id, 504);
    let next_cover = vr["prefetchCoverSlot"].as_u64().unwrap() as usize;
    assert_eq!(env.state.vrc_rooms.get_cover_slot(next_cover).unwrap().song_id, 504);
    assert_eq!(vr["currentSongId"], song);

    let multi = queue_post(&env, &add, json!({
        "mode":"play_next", "items":[{"song_id":505,"title":"A"},{"song_id":506,"title":"B"}]
    })).await;
    assert_queue_result(&multi, 2, 2, 2, "evicted");
    let room = &multi["room"];
    assert_eq!(room["current_index"], 497);
    let song = room["queue"][497]["song_id"].as_i64().unwrap();
    let audio = room["audio_slot"].as_u64().unwrap() as usize;
    let cover = room["cover_slot"].as_u64().unwrap() as usize;
    assert_eq!(env.state.vrc_rooms.get_audio_slot(audio).unwrap().song_id, song);
    assert_eq!(env.state.vrc_rooms.get_cover_slot(cover).unwrap().song_id, song);

    let replaced = queue_post(&env, &playlist, json!({
        "playlist_id":"777", "replace":true, "play_now":true
    })).await;
    assert_queue_result(&replaced, 1, 1, 0, "added");
    assert_eq!(replaced["room"]["queue"].as_array().unwrap().len(), 1);
    assert_eq!(replaced["room"]["current_index"], 0);
}

#[tokio::test]
async fn queue_idle_insertion_keeps_existing_restart_policy() {
    let env = TestEnv::new().await;
    for mode in ["play_next", "play_now"] {
        let created = queue_post(&env, "/api/vrc/rooms", json!({})).await;
        let code = created["room"]["room_code"].as_str().unwrap();
        let base = format!("/api/vrc/rooms/{code}/queue");
        let add = format!("{base}/add");
        queue_post(&env, &add, json!({"items":[
            {"song_id":1,"title":"A"}, {"song_id":2,"title":"B"}
        ]})).await;
        queue_post(&env, &format!("{base}/control"), json!({"action":"set_mode","play_mode":0})).await;
        queue_post(&env, &format!("{base}/jump"), json!({"index":1})).await;
        let idle = queue_post(&env, &format!("{base}/remove"), json!({"index":1})).await;
        assert_eq!(idle["room"]["current_index"], -1);
        assert_eq!(idle["room"]["queue"].as_array().unwrap().len(), 1);
        let restarted = queue_post(&env, &add, json!({
            "mode":mode, "items":[{"song_id":3,"title":"Restart"}]
        })).await;
        assert_queue_result(&restarted, 1, 1, 0, "added");
        assert_eq!(restarted["room"]["current_index"], 0);
        assert_eq!(restarted["room"]["queue"].as_array().unwrap().len(), 1);
        assert_eq!(restarted["room"]["queue"][0]["song_id"], 3);
    }
}

// ==================== Test 18: Queue CRUD (append/enrich, play_next, play_now, move, jump, remove, import_playlist) ====================
#[tokio::test]
async fn test_18_vrc_queue_crud_and_import_playlist() {
    let env = TestEnv::new().await;
    let token = env.login("TestInitPass123!").await;

    let (_, created) = api_post_json(&env, &token, "/api/vrc/rooms", json!({})).await;
    let code = created["room"]["room_code"].as_str().unwrap().to_string();

    // 1. append with missing title -> enriches via get_song_detail_cached!
    let (st, r1) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/add"),
        json!({
            "mode": "append",
            "items": [
                {"song_id": 123456},
                {"song_id": 200001, "title": "Second", "artist": "Art2", "duration_ms": 120000}
            ]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r1["room"]["current_index"], json!(0));
    assert_eq!(r1["room"]["queue"][0]["title"], json!("Demo Song"));
    assert_eq!(r1["room"]["queue"][0]["artist"], json!("Demo Artist"));
    let orig_audio_slot = r1["room"]["audio_slot"].as_i64().unwrap();

    // 2. play_next inserts at index 1 (right after current_index=0) without disrupting current audio_slot
    let (st, r2) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/add"),
        json!({
            "mode": "play_next",
            "items": [{"song_id": 300001, "title": "NextUp", "artist": "Art3", "duration_ms": 90000}]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r2["room"]["current_index"], json!(0));
    assert_eq!(r2["room"]["audio_slot"], json!(orig_audio_slot));
    assert_eq!(r2["room"]["prefetch_index"], json!(1));
    assert_eq!(r2["room"]["queue"][1]["song_id"], json!(300001));

    // 3. play_now inserts at index 1 and immediately switches current_index=1 with a NEW audio_slot
    let (st, r3) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/add"),
        json!({
            "mode": "play_now",
            "items": [{"song_id": 400001, "title": "PlayNow", "artist": "Art4", "duration_ms": 100000}]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r3["room"]["current_index"], json!(1));
    assert_eq!(r3["room"]["queue"][1]["song_id"], json!(400001));
    let play_now_audio_slot = r3["room"]["audio_slot"].as_i64().unwrap();
    assert_ne!(play_now_audio_slot, orig_audio_slot);

    // 4. move(from=3, to=0) shifts current_index from 1 -> 2 without changing audio_slot
    let (st, r4) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/move"),
        json!({"from": 3, "to": 0}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r4["room"]["current_index"], json!(2));
    assert_eq!(r4["room"]["audio_slot"], json!(play_now_audio_slot));
    assert_eq!(r4["room"]["queue"][2]["song_id"], json!(400001));

    // 5. jump(index=0) switches current_index=0 with a distinct audio_slot
    let (st, r5) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/jump"),
        json!({"index": 0}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r5["room"]["current_index"], json!(0));
    let jumped_slot = r5["room"]["audio_slot"].as_i64().unwrap();
    assert_ne!(jumped_slot, play_now_audio_slot);

    // 6. remove(index=1) keeps current_index=0 & audio_slot intact; remove(index=0) advances with fresh slot
    let (st, r6) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/remove"),
        json!({"index": 1}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r6["room"]["queue"].as_array().unwrap().len(), 3);
    assert_eq!(r6["room"]["audio_slot"], json!(jumped_slot));

    let (st, r7) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/remove"),
        json!({"index": 0}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r7["room"]["queue"].as_array().unwrap().len(), 2);
    assert_eq!(r7["room"]["current_index"], json!(0));
    assert_ne!(r7["room"]["audio_slot"].as_i64().unwrap(), jumped_slot);

    // 7. import_playlist (playlist 777 from mock -> song 111 "Song 1")
    let (st, imp) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/import_playlist"),
        json!({"playlist_id": "777", "replace": true, "play_now": true}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(imp["ok"], json!(true));
    assert_eq!(imp["imported"], json!(1));
    assert_eq!(imp["room"]["queue"].as_array().unwrap().len(), 1);
    assert_eq!(imp["room"]["queue"][0]["song_id"], json!(111));
    assert_eq!(imp["room"]["current_index"], json!(0));

    // 8. Enhanced query add (NO auth header): keyword search "晴天" with play_now
    let r_kw = env
        .send(
            Request::post(format!("/api/vrc/rooms/{code}/queue/add"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"query": "晴天", "mode": "play_now"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(r_kw.status(), StatusCode::OK);
    let kw_json = resp_json(r_kw).await;
    assert_eq!(kw_json["ok"], json!(true));
    assert_eq!(kw_json["added"]["song_id"], json!(186016));
    assert_eq!(kw_json["added"]["title"], json!("晴天"));
    assert_eq!(kw_json["added"]["artist"], json!("周杰伦"));
    assert_eq!(kw_json["room"]["current_index"], json!(1));
    assert_eq!(kw_json["room"]["queue"][1]["song_id"], json!(186016));

    // 9. Enhanced query add (NO auth header): NCM song URL
    let r_url = env
        .send(
            Request::post(format!("/api/vrc/rooms/{code}/queue/add"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"query": "https://music.163.com/#/song?id=186016"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(r_url.status(), StatusCode::OK);
    let url_json = resp_json(r_url).await;
    assert_eq!(url_json["ok"], json!(true));
    assert_eq!(url_json["added"]["song_id"], json!(186016));
    assert_eq!(url_json["added"]["title"], json!("Demo Song"));
    assert_eq!(url_json["added"]["artist"], json!("Demo Artist"));
    assert_eq!(url_json["room"]["queue"].as_array().unwrap().len(), 3);

    // 10. Query with no search results -> 404 { ok: false, detail: "未找到匹配歌曲" }
    let r_not_found = env
        .send(
            Request::post(format!("/api/vrc/rooms/{code}/queue/add"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"query": "__no_match__"}).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(r_not_found.status(), StatusCode::NOT_FOUND);
    let nf_json = resp_json(r_not_found).await;
    assert_eq!(nf_json["ok"], json!(false));
    assert_eq!(nf_json["detail"], json!("未找到匹配歌曲"));
}

// ==================== Test 19: All 6 VRC Actions (next, prev, end + prefetch promotion + 4s idempotency, mode, shuffle, clear) ====================
#[tokio::test]
async fn test_19_vrc_all_six_actions_and_end_idempotency() {
    let env = TestEnv::new().await;
    let token = env.login("TestInitPass123!").await;

    let (_, created) = api_post_json(&env, &token, "/api/vrc/rooms", json!({})).await;
    let code = created["room"]["room_code"].as_str().unwrap().to_string();
    let comm_slot = created["room"]["comm_slot"].as_u64().unwrap();

    api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/add"),
        json!({
            "mode": "append",
            "items": [
                {"song_id": 123456, "title": "S1", "artist": "A1", "duration_ms": 180000},
                {"song_id": 777888, "title": "S2", "artist": "A2", "duration_ms": 190000},
                {"song_id": 987654, "title": "S3", "artist": "A3", "duration_ms": 200000}
            ]
        }),
    )
    .await;

    // Poll phase 0 -> first poll for this audio_slot MUST include full inlineLyrics
    let r_p0 = env
        .send(
            Request::get(format!("/vrc/s/{comm_slot}/p/0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_p0.status(), StatusCode::OK);
    assert_vrc_no_store_headers(r_p0.headers());
    let snap0 = resp_json(r_p0).await;
    assert_eq!(snap0["ok"], json!(true));
    assert_eq!(snap0["currentIndex"], json!(0));
    assert_eq!(snap0["prefetchIndex"], json!(1));
    assert_eq!(snap0["inlineLyrics"]["songId"], json!(123456));
    assert_eq!(snap0["queue"].as_array().unwrap().len(), 3);

    // Steady-state second poll (phase 1, unchanged audio_slot) MUST omit inlineLyrics (null)!
    let r_p1 = env
        .send(
            Request::get(format!("/vrc/s/{comm_slot}/p/1"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_p1.status(), StatusCode::OK);
    assert_vrc_no_store_headers(r_p1.headers());
    let snap1 = resp_json(r_p1).await;
    assert_eq!(snap1["ok"], json!(true));
    assert_eq!(snap1["audioSlot"], snap0["audioSlot"]);
    assert!(
        snap1["inlineLyrics"].is_null(),
        "steady-state poll with unchanged audio_slot must omit inlineLyrics"
    );

    let pf_audio = snap0["prefetchAudioSlot"].as_i64().unwrap();
    let pf_cover = snap0["prefetchCoverSlot"].as_i64().unwrap();
    let cur_audio = snap0["audioSlot"].as_i64().unwrap();
    let cur_cover = snap0["coverSlot"].as_i64().unwrap();
    assert_ne!(pf_audio, cur_audio);
    assert_ne!(pf_cover, cur_cover);

    // Action 2 (end): MUST promote prefetchAudioSlot & prefetchCoverSlot directly into audioSlot & coverSlot!
    let r_end1 = env
        .send(
            Request::get(format!("/vrc/s/{comm_slot}/x/2"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_end1.status(), StatusCode::OK);
    let snap_end1 = resp_json(r_end1).await;
    assert_eq!(snap_end1["currentIndex"], json!(1));
    assert_eq!(snap_end1["audioSlot"], json!(pf_audio));
    assert_eq!(snap_end1["coverSlot"], json!(pf_cover));
    assert_eq!(snap_end1["prefetchIndex"], json!(2));
    assert_ne!(snap_end1["prefetchAudioSlot"], json!(pf_audio));
    assert_eq!(snap_end1["inlineLyrics"]["songId"], json!(777888));
    let rev_after_end1 = snap_end1["rev"].as_u64().unwrap();

    // Duplicate Action 2 (end) within 4s -> idempotency no-op!
    let r_end2 = env
        .send(
            Request::get(format!("/vrc/s/{comm_slot}/x/2"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_end2.status(), StatusCode::OK);
    let snap_end2 = resp_json(r_end2).await;
    assert_eq!(snap_end2["rev"], json!(rev_after_end1));
    assert_eq!(snap_end2["currentIndex"], json!(1));
    assert_eq!(snap_end2["audioSlot"], json!(pf_audio));

    // Action 0 (next) -> index 2, ALWAYS includes inlineLyrics
    let snap_next = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/x/0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_next["currentIndex"], json!(2));
    assert_ne!(snap_next["audioSlot"], json!(pf_audio));
    assert_eq!(snap_next["inlineLyrics"]["songId"], json!(987654));

    // Steady-state poll after action -> inlineLyrics is null again
    let snap_after_next_poll = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/p/0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert!(snap_after_next_poll["inlineLyrics"].is_null());

    // Web jump changes audio_slot -> next poll immediately includes inlineLyrics again!
    let (st_jmp, _) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/jump"),
        json!({"index": 0}),
    )
    .await;
    assert_eq!(st_jmp, StatusCode::OK);
    let snap_after_jump_poll = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/p/1"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_after_jump_poll["inlineLyrics"]["songId"], json!(123456));

    // Restore to index 2 before testing prev -> index 1
    let _ = env
        .send(
            Request::get(format!("/vrc/s/{comm_slot}/x/1"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;

    // Action 1 (prev) -> index 1
    let snap_prev = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/x/1"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_prev["currentIndex"], json!(1));

    // Action 3 (mode): 1 (list_loop) -> 2 (single_loop), verify prefetchIndex == currentIndex with DISTINCT slots!
    let snap_mode = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/x/3"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_mode["playMode"], json!(2));
    assert_eq!(snap_mode["prefetchIndex"], snap_mode["currentIndex"]);
    assert_ne!(snap_mode["prefetchAudioSlot"], snap_mode["audioSlot"]);
    assert_ne!(snap_mode["prefetchCoverSlot"], snap_mode["coverSlot"]);

    // Action 4 (shuffle): keeps playing the exact same currentSongId without changing audioSlot
    let playing_before_shuffle = snap_mode["currentSongId"].as_i64().unwrap();
    let audio_before_shuffle = snap_mode["audioSlot"].as_i64().unwrap();
    let snap_shuf = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/x/4"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_shuf["currentSongId"], json!(playing_before_shuffle));
    assert_eq!(snap_shuf["audioSlot"], json!(audio_before_shuffle));
    assert_eq!(snap_shuf["queue"].as_array().unwrap().len(), 3);

    // Action 5 (clear): empties queue and resets slots to -1
    let snap_clr = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/x/5"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_clr["currentIndex"], json!(-1));
    assert_eq!(snap_clr["audioSlot"], json!(-1));
    assert_eq!(snap_clr["coverSlot"], json!(-1));
    assert_eq!(snap_clr["prefetchIndex"], json!(-1));
    assert!(snap_clr["queue"].as_array().unwrap().is_empty());
}

// ==================== Test 20: 4,096 Shared Pool Active-Pin & Guaranteed Distinct Consecutive Slots ====================
#[tokio::test]
async fn test_20_shared_pool_active_pin_and_distinct_consecutive_slots() {
    let env = TestEnv::new().await;
    let token = env.login("TestInitPass123!").await;

    // Room A and Room B
    let (_, ra) = api_post_json(&env, &token, "/api/vrc/rooms", json!({})).await;
    let (_, rb) = api_post_json(&env, &token, "/api/vrc/rooms", json!({})).await;
    let code_a = ra["room"]["room_code"].as_str().unwrap().to_string();
    let code_b = rb["room"]["room_code"].as_str().unwrap().to_string();

    let (_, ra_q) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code_a}/queue/add"),
        json!({
            "mode": "append",
            "items": [
                {"song_id": 10001, "title": "A1", "artist": "Art"},
                {"song_id": 10002, "title": "A2", "artist": "Art"}
            ]
        }),
    )
    .await;
    let (_, rb_q) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code_b}/queue/add"),
        json!({
            "mode": "append",
            "items": [
                {"song_id": 90001, "title": "B1", "artist": "ArtB"},
                {"song_id": 90002, "title": "B2", "artist": "ArtB"}
            ]
        }),
    )
    .await;

    let b_audio = rb_q["room"]["audio_slot"].as_i64().unwrap() as usize;
    let b_cover = rb_q["room"]["cover_slot"].as_i64().unwrap() as usize;
    assert_eq!(
        env.state.vrc_rooms.get_audio_slot(b_audio).unwrap().song_id,
        90001
    );
    assert_eq!(
        env.state.vrc_rooms.get_cover_slot(b_cover).unwrap().song_id,
        90001
    );

    let mut prev_a_audio = ra_q["room"]["audio_slot"].as_i64().unwrap();
    let mut prev_a_cover = ra_q["room"]["cover_slot"].as_i64().unwrap();

    // Advance/jump 60 times (including same-track jumps) and verify consecutive slots are ALWAYS distinct
    // AND Room B's pinned slots are never overwritten!
    for step in 0..60 {
        let target_idx = if step % 3 == 0 { 0 } else { step % 2 };
        let (st, res) = api_post_json(
            &env,
            &token,
            &format!("/api/vrc/rooms/{code_a}/queue/jump"),
            json!({"index": target_idx}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let cur_a = res["room"]["audio_slot"].as_i64().unwrap();
        let cur_c = res["room"]["cover_slot"].as_i64().unwrap();
        assert_ne!(cur_a, prev_a_audio, "consecutive audio_slot must differ at step {step}");
        assert_ne!(cur_c, prev_a_cover, "consecutive cover_slot must differ at step {step}");
        assert_ne!(cur_a as usize, b_audio, "must not steal Room B pinned audio slot");
        assert_ne!(cur_c as usize, b_cover, "must not steal Room B pinned cover slot");
        prev_a_audio = cur_a;
        prev_a_cover = cur_c;
    }

    // Room B's pinned slots still hold song 90001 intact!
    assert_eq!(
        env.state.vrc_rooms.get_audio_slot(b_audio).unwrap().song_id,
        90001
    );
    assert_eq!(
        env.state.vrc_rooms.get_cover_slot(b_cover).unwrap().song_id,
        90001
    );
}

// ==================== Test 21: /vrc/g/s/{slot} Dual Dispatch (Player 302 vs Udon 200 Lyrics JSON) ====================
#[tokio::test]
async fn test_21_vrc_global_audio_slot_dual_dispatch() {
    let env = TestEnv::new().await;
    let token = env.login("TestInitPass123!").await;

    // 1. Empty slot -> 404 JSON with CDN-Cache-Control: no-store
    let r_empty = env
        .send(Request::get("/vrc/g/s/2047").body(Body::empty()).unwrap())
        .await;
    assert_eq!(r_empty.status(), StatusCode::NOT_FOUND);
    assert_vrc_no_store_headers(r_empty.headers());
    assert_eq!(resp_json(r_empty).await["error"], json!("slot_empty"));

    // 2. Allocate a slot via a room
    let (_, created) = api_post_json(&env, &token, "/api/vrc/rooms", json!({})).await;
    let code = created["room"]["room_code"].as_str().unwrap().to_string();
    let (_, added) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/add"),
        json!({"mode": "append", "items": [{"song_id": 123456}]}),
    )
    .await;
    let audio_slot = added["room"]["audio_slot"].as_i64().unwrap();

    // 3. Player UA -> 302 redirect to audio URL with no-store + CDN-Cache-Control + Vary
    let r_player = env
        .send(
            Request::get(format!("/vrc/g/s/{audio_slot}"))
                .header(header::USER_AGENT, "UnityVideoPlayer/2022")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_player.status(), StatusCode::FOUND);
    assert_vrc_no_store_headers(r_player.headers());
    assert_eq!(
        r_player.headers().get(header::LOCATION).unwrap(),
        "https://m801.music.126.net/song.mp3"
    );
    let vary_p = r_player
        .headers()
        .get(header::VARY)
        .unwrap()
        .to_str()
        .unwrap()
        .to_lowercase();
    assert!(vary_p.contains("user-agent") && vary_p.contains("range"));

    // 4. HEAD request -> also 302 redirect
    let r_head = env
        .send(
            Request::head(format!("/vrc/g/s/{audio_slot}"))
                .header(header::USER_AGENT, "VRChat-Udon")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_head.status(), StatusCode::FOUND);

    // 5. Udon UA -> 200 JSON lyrics with CDN-Cache-Control: no-store
    let r_udon = env
        .send(
            Request::get(format!("/vrc/g/s/{audio_slot}"))
                .header(header::USER_AGENT, "VRChat-Udon")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_udon.status(), StatusCode::OK);
    assert_vrc_no_store_headers(r_udon.headers());
    let udon_json = resp_json(r_udon).await;
    assert_eq!(udon_json["songName"], json!("Demo Song"));
    assert_eq!(udon_json["artist"], json!("Demo Artist"));
    assert_eq!(udon_json["lyric"], json!("[00:01.00]Primary LRC"));
    assert_eq!(udon_json["transLyric"], json!("[00:01.00]主源翻译"));
    assert_eq!(
        udon_json["yrcLyric"],
        json!("[1000,1500](1000,500,0)Pri(1500,500,0)mary")
    );
}

// ==================== Test 22: /vrc/g/c/{slot} CoverCache Hit & Upstream Single-Flight Dedup ====================
#[tokio::test]
async fn test_22_vrc_global_cover_slot_cache_hit_and_dedup() {
    let env = TestEnv::new().await;
    let token = env.login("TestInitPass123!").await;

    // Empty cover slot -> 404
    let r_empty = env
        .send(Request::get("/vrc/g/c/2047").body(Body::empty()).unwrap())
        .await;
    assert_eq!(r_empty.status(), StatusCode::NOT_FOUND);
    assert_vrc_no_store_headers(r_empty.headers());

    // Allocate cover slot
    let (_, created) = api_post_json(&env, &token, "/api/vrc/rooms", json!({})).await;
    let code = created["room"]["room_code"].as_str().unwrap().to_string();
    let (_, added) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{code}/queue/add"),
        json!({"mode": "append", "items": [{"song_id": 123456}]}),
    )
    .await;
    let cover_slot = added["room"]["cover_slot"].as_i64().unwrap();

    // Wait briefly for any spawned prefetch warmup, then reset counter after confirming cache or test fresh song
    // Use a dedicated fresh song_id via jump/play_now? Even better: test concurrent requests to /vrc/g/c/{cover_slot}
    // plus /play/vrc/cover?id=123456 — upstream must only have been called ONCE total across all requests!
    let mut handles = Vec::new();
    for _ in 0..8 {
        let app = env.app.clone();
        let path = format!("/vrc/g/c/{cover_slot}");
        handles.push(tokio::spawn(async move {
            let resp = app
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_vrc_no_store_headers(resp.headers());
            assert_eq!(
                resp.headers().get(header::CONTENT_TYPE).unwrap(),
                "image/jpeg"
            );
            resp_bytes(resp).await
        }));
    }

    for h in handles {
        let body = h.await.unwrap();
        assert_eq!(body, b"\xff\xd8\xff\xe0FAKEJPEG");
    }

    // Legacy /play/vrc/cover?id=123456 shares the SAME CoverCache -> still 1 upstream fetch!
    let r_legacy = env
        .send(
            Request::get("/play/vrc/cover?id=123456")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_legacy.status(), StatusCode::OK);
    assert_eq!(resp_bytes(r_legacy).await, b"\xff\xd8\xff\xe0FAKEJPEG");

    assert_eq!(
        env.mock.cover_calls.load(Ordering::SeqCst),
        1,
        "CoverCache + single-flight must deduplicate all concurrent & repeat cover requests into 1 upstream fetch"
    );
}

// ==================== Test 23: Pool Status Endpoint ====================
#[tokio::test]
async fn test_23_vrc_pool_status_endpoint() {
    let env = TestEnv::new().await;

    // Public access works without any session token!
    let r_pub = env
        .send(
            Request::get("/api/vrc/pool/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_pub.status(), StatusCode::OK);
    assert_eq!(resp_json(r_pub).await["ok"], json!(true));

    // Create a room with 2 songs (without auth) and fetch its cover so both pool pins and cover cache are populated
    let r_create = env
        .send(
            Request::post("/api/vrc/rooms")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
    assert_eq!(r_create.status(), StatusCode::OK);
    let created = resp_json(r_create).await;
    let code = created["room"]["room_code"].as_str().unwrap().to_string();
    let r_add = env
        .send(
            Request::post(format!("/api/vrc/rooms/{code}/queue/add"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "mode": "append",
                        "items": [
                            {"song_id": 123456},
                            {"song_id": 777888, "title": "Track 2", "artist": "Artist 2"}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(r_add.status(), StatusCode::OK);
    let added = resp_json(r_add).await;
    let cover_slot = added["room"]["cover_slot"].as_i64().unwrap();
    let r_cov = env
        .send(
            Request::get(format!("/vrc/g/c/{cover_slot}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_cov.status(), StatusCode::OK);

    let r_status = env
        .send(
            Request::get("/api/vrc/pool/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_status.status(), StatusCode::OK);
    let status = resp_json(r_status).await;
    assert_eq!(status["ok"], json!(true));
    assert_eq!(status["active_rooms"], json!(1));
    assert_eq!(status["comm_slots_used"], json!(1));
    assert_eq!(status["comm_slots_total"], json!(256));
    assert_eq!(status["audio_pool_total"], json!(2048));
    assert!(status["audio_pool_pinned"].as_u64().unwrap() >= 2);
    assert_eq!(status["cover_pool_total"], json!(2048));
    assert!(status["cover_pool_pinned"].as_u64().unwrap() >= 2);
    assert!(status["cover_cache_entries"].as_u64().unwrap() >= 1);
    assert!(status["cover_cache_bytes"].as_u64().unwrap() >= 12);
}

// ==================== Test 24: Bilibili Protocol Search, Info (BV/av/b23/?p=2), SPI Buvid, try_look & -352 Retry ====================
#[tokio::test]
async fn test_24_bili_search_info_spi_try_look_and_wbi_retry() {
    let env = TestEnv::new().await;

    // 1. /api/bili/search: bootstraps buvid3/buvid4 via /finger/spi, appends dm_*, strips HTML <em> & entities, parses MM:SS, normalizes // pic
    let r_search = env
        .send(
            Request::get("/api/bili/search?keywords=%E6%B5%8B%E8%AF%95&page=1&limit=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_search.status(), StatusCode::OK);
    let s_json = resp_json(r_search).await;
    assert_eq!(s_json["ok"], json!(true));
    let videos = s_json["videos"].as_array().unwrap();
    assert_eq!(videos.len(), 1);
    assert_eq!(videos[0]["bvid"], json!("BV1multiP123"));
    assert_eq!(videos[0]["title"], json!("【VRChat】测试 & 演示 <HD>"));
    assert_eq!(videos[0]["description"], json!("简介 \"引号\" 高亮"));
    assert_eq!(videos[0]["duration_ms"], json!(272_000));
    assert_eq!(
        videos[0]["pic_url"],
        json!("https://i1.hdslb.com/bfs/archive/search_cover.jpg")
    );

    assert_eq!(env.mock.bili_spi_calls.load(Ordering::SeqCst), 1);
    let sent_cookie = env
        .mock
        .last_bili_search_cookie
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_default();
    assert!(sent_cookie.contains("buvid3=MOCK-BUVID3-ABCD-1234"));
    assert!(sent_cookie.contains("buvid4=MOCK-BUVID4-EFGH-5678"));
    assert_eq!(
        env.mock.last_bili_search_dm_list.lock().unwrap().as_deref(),
        Some("[]")
    );

    // 2. /api/bili/info with BV + ?p=2, av170001, and b23.tv short URL preserving ?p=2 (and -352 retry once!)
    env.mock.bili_fail_352_once.store(true, Ordering::SeqCst);
    let r_info_p2 = env
        .send(
            Request::get("/api/bili/info?q=https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1multiP123%3Fp%3D2")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_info_p2.status(), StatusCode::OK);
    let info_p2 = resp_json(r_info_p2).await;
    assert_eq!(info_p2["ok"], json!(true));
    assert_eq!(info_p2["video"]["bvid"], json!("BV1multiP123"));
    assert_eq!(info_p2["video"]["default_page"], json!(2));
    assert_eq!(info_p2["video"]["pages"].as_array().unwrap().len(), 2);
    assert_eq!(info_p2["video"]["pages"][1]["cid"], json!(555002));
    // -352 cleared buvid cache and re-bootstrapped /finger/spi once cleanly
    assert_eq!(env.mock.bili_spi_calls.load(Ordering::SeqCst), 2);

    // av170001
    let r_info_av = env
        .send(
            Request::get("/api/bili/info?q=av170001")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_info_av.status(), StatusCode::OK);
    let info_av = resp_json(r_info_av).await;
    assert_eq!(info_av["video"]["bvid"], json!("BV1multiP123"));
    assert_eq!(info_av["video"]["aid"], json!(170001));
    assert_eq!(info_av["video"]["default_page"], json!(1));

    // b23.tv redirect preserving ?p=2 (both BV and av targets)
    let r_b23_p2 = env
        .send(
            Request::get("/api/bili/info?q=https%3A%2F%2Fb23.tv%2Fp2link")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_b23_p2.status(), StatusCode::OK);
    assert_eq!(resp_json(r_b23_p2).await["video"]["default_page"], json!(2));

    let r_b23_av = env
        .send(
            Request::get("/api/bili/info?q=https%3A%2F%2Fb23.tv%2Favlink")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_b23_av.status(), StatusCode::OK);
    let av_j = resp_json(r_b23_av).await;
    assert_eq!(av_j["video"]["bvid"], json!("BV1multiP123"));
    assert_eq!(av_j["video"]["default_page"], json!(2));

    // 3. Guest playurl MUST send try_look=1; logged-in playurl (with SESSDATA) MUST NOT send try_look
    let r_guest_play = env
        .send(
            Request::get("/play/vrc?bvid=BV1xx411c7mD")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_guest_play.status(), StatusCode::FOUND);
    assert_eq!(
        env.mock
            .last_bili_playurl_try_look
            .lock()
            .unwrap()
            .as_deref(),
        Some("1")
    );

    let mut sess_cookies = std::collections::HashMap::new();
    sess_cookies.insert("SESSDATA".to_string(), "valid_sess_xyz".to_string());
    env.state.bili_cookies.save_cookie(&sess_cookies).unwrap();
    let r_auth_play = env
        .send(
            Request::get("/play/vrc?bvid=BV1xx411c7mD")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_auth_play.status(), StatusCode::FOUND);
    assert_eq!(
        env.mock
            .last_bili_playurl_try_look
            .lock()
            .unwrap()
            .as_deref(),
        None
    );
}

// ==================== Test 25: Mixed NCM + Bilibili VR Room Playlist, Dual Dispatch, Proxy & Persistence ====================
#[tokio::test]
async fn test_25_vrc_room_mixed_ncm_bili_playlist_dual_dispatch_proxy_and_persistence() {
    let env = TestEnv::new().await;

    // 1. Create room bound to persistent username "mixed_user"
    let r_create = env
        .send(
            Request::post("/api/vrc/rooms")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"username": "mixed_user"}).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(r_create.status(), StatusCode::OK);
    let created = resp_json(r_create).await;
    let code = created["room"]["room_code"].as_str().unwrap().to_string();
    let room_id = created["room"]["room_id"].as_u64().unwrap() as u16;
    let comm_slot = created["room"]["comm_slot"].as_u64().unwrap();

    // 2. Add NCM song first
    let r_ncm = env
        .send(
            Request::post(format!("/api/vrc/rooms/{code}/queue/add"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "mode": "append",
                        "items": [{"song_id": 123456}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(r_ncm.status(), StatusCode::OK);
    let ncm_j = resp_json(r_ncm).await;
    assert_eq!(ncm_j["room"]["current_media_type"], json!("audio"));
    assert_eq!(ncm_j["room"]["queue"][0]["source"], json!("ncm"));

    // 3. Add Bilibili video via auto-detected multi-P URL (?p=2)
    let r_bili_p2 = env
        .send(
            Request::post(format!("/api/vrc/rooms/{code}/queue/add"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "mode": "append",
                        "query": "https://www.bilibili.com/video/BV1multiP123?p=2"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(r_bili_p2.status(), StatusCode::OK);
    let bili_p2_j = resp_json(r_bili_p2).await;
    assert_eq!(bili_p2_j["room"]["queue"].as_array().unwrap().len(), 2);
    assert_eq!(bili_p2_j["room"]["queue"][1]["source"], json!("bili"));
    assert_eq!(bili_p2_j["room"]["queue"][1]["bvid"], json!("BV1multiP123"));
    assert_eq!(bili_p2_j["room"]["queue"][1]["bili_page"], json!(2));
    assert_eq!(bili_p2_j["room"]["queue"][1]["bili_cid"], json!(555002));

    // 4. Add ALL pages of BV1multiP123 via import_all_pages: true
    let r_all_p = env
        .send(
            Request::post(format!("/api/vrc/rooms/{code}/queue/add"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "mode": "append",
                        "query": "BV1multiP123",
                        "import_all_pages": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(r_all_p.status(), StatusCode::OK);
    let all_p_j = resp_json(r_all_p).await;
    assert_eq!(all_p_j["added"]["count"], json!(2));
    assert_eq!(all_p_j["room"]["queue"].as_array().unwrap().len(), 4);
    assert_eq!(all_p_j["room"]["queue"][2]["bili_page"], json!(1));
    assert_eq!(all_p_j["room"]["queue"][3]["bili_page"], json!(2));

    // 5. Poll VRC snapshot on index 0 (NCM audio) -> currentMediaType="audio", prefetchMediaType="video", queue src present, inlineLyrics non-null
    let r_poll0 = env
        .send(
            Request::get(format!("/vrc/s/{comm_slot}/p/0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_poll0.status(), StatusCode::OK);
    let snap0 = resp_json(r_poll0).await;
    assert_eq!(snap0["currentMediaType"], json!("audio"));
    assert_eq!(snap0["prefetchMediaType"], json!("video"));
    assert_eq!(snap0["queue"][0]["src"], json!("ncm"));
    assert_eq!(snap0["queue"][1]["src"], json!("bili"));
    assert!(snap0["inlineLyrics"].is_object());

    // 6. Action Next -> switches to index 1 (Bilibili video P2): currentMediaType="video", inlineLyrics=null!
    let r_next = env
        .send(
            Request::get(format!("/vrc/s/{comm_slot}/x/0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_next.status(), StatusCode::OK);
    let snap_bili = resp_json(r_next).await;
    assert_eq!(snap_bili["currentIndex"], json!(1));
    assert_eq!(snap_bili["currentMediaType"], json!("video"));
    assert!(
        snap_bili["inlineLyrics"].is_null(),
        "video track snapshot must skip NCM lyrics and emit inlineLyrics: null"
    );
    let bili_audio_slot = snap_bili["audioSlot"].as_i64().unwrap();
    let bili_cover_slot = snap_bili["coverSlot"].as_i64().unwrap();

    // 7. Dual dispatch on /vrc/g/s/{bili_audio_slot}
    // 7a. Player UA -> direct 302 MP4 CDN URL (html5 mode, needs_proxy = false)
    let r_bili_player = env
        .send(
            Request::get(format!("/vrc/g/s/{bili_audio_slot}"))
                .header(header::USER_AGENT, "UnityVideoPlayer/2022")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bili_player.status(), StatusCode::FOUND);
    assert_vrc_no_store_headers(r_bili_player.headers());
    assert_eq!(
        r_bili_player.headers().get(header::LOCATION).unwrap(),
        "https://upos.bilivideo.com/multi_555002.mp4"
    );

    // 7b. Udon UA -> 200 JSON with isVideo: true, mediaType: "video", source: "bili"
    let r_bili_udon = env
        .send(
            Request::get(format!("/vrc/g/s/{bili_audio_slot}"))
                .header(header::USER_AGENT, "VRChat-Udon")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bili_udon.status(), StatusCode::OK);
    assert_vrc_no_store_headers(r_bili_udon.headers());
    let udon_j = resp_json(r_bili_udon).await;
    assert_eq!(udon_j["mediaType"], json!("video"));
    assert_eq!(udon_j["isVideo"], json!(true));
    assert_eq!(udon_j["source"], json!("bili"));
    assert_eq!(udon_j["bvid"], json!("BV1multiP123"));
    assert_eq!(udon_j["lyric"], json!(""));

    // 8. Non-html5 fallback (needs_proxy = true) -> /vrc/g/s/{slot} 302s to /vrc/g/bili_stream/{slot},
    //    and /vrc/g/bili_stream/{slot} proxies Range 206 with Referer: https://www.bilibili.com/!
    env.state.bili_streams.clear();
    env.mock.bili_html5_fails.store(true, Ordering::SeqCst);
    let r_bili_proxy_redir = env
        .send(
            Request::get(format!("/vrc/g/s/{bili_audio_slot}"))
                .header(header::HOST, "music.example.test")
                .header(header::USER_AGENT, "AVProVideo/2.8")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bili_proxy_redir.status(), StatusCode::FOUND);
    assert_eq!(
        r_bili_proxy_redir.headers().get(header::LOCATION).unwrap(),
        &format!("http://music.example.test/vrc/g/bili_stream/{bili_audio_slot}")
    );

    let r_proxy_stream = env
        .send(
            Request::get(format!("/vrc/g/bili_stream/{bili_audio_slot}"))
                .header(header::RANGE, "bytes=0-7")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_proxy_stream.status(), StatusCode::PARTIAL_CONTENT);
    assert_vrc_no_store_headers(r_proxy_stream.headers());
    assert_eq!(
        r_proxy_stream.headers().get(header::CONTENT_RANGE).unwrap(),
        "bytes 0-7/1024"
    );
    assert_eq!(resp_bytes(r_proxy_stream).await, b"FTYPBILI");
    assert_eq!(
        env.mock.last_bili_stream_range.lock().unwrap().as_deref(),
        Some("bytes=0-7")
    );
    assert_eq!(
        env.mock.last_bili_stream_referer.lock().unwrap().as_deref(),
        Some("https://www.bilibili.com/")
    );

    // 9. Bilibili cover on /vrc/g/c/{bili_cover_slot} fetches with Referer: https://www.bilibili.com/
    let r_bili_cov = env
        .send(
            Request::get(format!("/vrc/g/c/{bili_cover_slot}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_bili_cov.status(), StatusCode::OK);
    assert_vrc_no_store_headers(r_bili_cov.headers());
    assert_eq!(resp_bytes(r_bili_cov).await, b"\xff\xd8\xff\xe0BILICOVER");
    assert_eq!(
        env.mock.last_bili_cover_referer.lock().unwrap().as_deref(),
        Some("https://www.bilibili.com/")
    );

    // 10. Restart persistence: VrcRoomManager::new(&db) restores mixed NCM + Bilibili queue intact!
    let recovered = biliurl_rs::vrc_room::VrcRoomManager::new(&env.state.db);
    let rec = recovered
        .get_room_web(&env.state.db, room_id)
        .expect("mixed room must recover from SQLite");
    assert_eq!(rec.current_index, 1);
    assert_eq!(rec.current_media_type, "video");
    assert_eq!(rec.queue.len(), 4);
    assert_eq!(rec.queue[0].source, "ncm");
    assert_eq!(rec.queue[0].song_id, 123456);
    assert_eq!(rec.queue[1].source, "bili");
    assert_eq!(rec.queue[1].bvid, "BV1multiP123");
    assert_eq!(rec.queue[1].bili_cid, 555002);
    assert_eq!(rec.queue[1].bili_page, 2);

    // 11. Legacy queue items and active rooms gain the new columns without losing rows.
    let legacy_tmp = TempDir::new().unwrap();
    let legacy_path = legacy_tmp.path().join("legacy.db");
    {
        let conn = rusqlite::Connection::open(&legacy_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE vrc_rooms (
                 room_id INTEGER PRIMARY KEY,
                 comm_slot INTEGER,
                 session_id TEXT NOT NULL,
                 username TEXT,
                 audio_level TEXT NOT NULL DEFAULT 'standard',
                 claimed INTEGER NOT NULL DEFAULT 0,
                 claim_open_until REAL NOT NULL,
                 play_mode INTEGER NOT NULL DEFAULT 1,
                 current_index INTEGER NOT NULL DEFAULT -1,
                 rev INTEGER NOT NULL DEFAULT 1,
                 created_at REAL NOT NULL,
                 last_heartbeat REAL NOT NULL,
                 released_at REAL
             );
             INSERT INTO vrc_rooms (room_id, comm_slot, session_id, claim_open_until, rev, created_at, last_heartbeat)
                 VALUES (1234, 42, 'legacy', 0, 7, 0, 0);
             CREATE TABLE user_queue_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 username TEXT NOT NULL,
                 position INTEGER NOT NULL,
                 song_id INTEGER NOT NULL,
                 title TEXT NOT NULL,
                 artist TEXT NOT NULL,
                 album TEXT NOT NULL DEFAULT '',
                 duration_ms INTEGER NOT NULL DEFAULT 0,
                 pic_url TEXT NOT NULL DEFAULT '',
                 added_by TEXT NOT NULL DEFAULT '',
                 added_at REAL NOT NULL
             );
             CREATE TABLE vrc_room_queue_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 room_id INTEGER NOT NULL,
                 position INTEGER NOT NULL,
                 song_id INTEGER NOT NULL,
                 title TEXT NOT NULL,
                 artist TEXT NOT NULL,
                 album TEXT NOT NULL DEFAULT '',
                 duration_ms INTEGER NOT NULL DEFAULT 0,
                 pic_url TEXT NOT NULL DEFAULT '',
                 added_by TEXT NOT NULL DEFAULT '',
                 added_at REAL NOT NULL
             );",
        )
        .unwrap();
    }
    let migrated_db = DatabaseManager::new(legacy_path).expect("legacy DB migration must succeed");
    let mut legacy = migrated_db.load_active_vrc_rooms();
    assert_eq!(legacy.len(), 1);
    let room = &mut legacy[0];
    assert_eq!((room.room_id, room.rev), (1234, 7));
    assert!(!room.is_paused);
    room.is_paused = true;
    assert!(migrated_db.save_vrc_room(room, false));
    assert!(migrated_db.load_active_vrc_rooms()[0].is_paused);
}

// ==================== Test 26: NetEase Cloud Music MV Playback, Dual Dispatch & Persistence ====================
#[tokio::test]
async fn test_26_vrc_room_ncm_mv_playback_dual_dispatch_and_persistence() {
    let env = TestEnv::new().await;

    // 1. Create room bound to persistent username "mv_user"
    let r_create = env
        .send(
            Request::post("/api/vrc/rooms")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"username": "mv_user"}).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(r_create.status(), StatusCode::OK);
    let created = resp_json(r_create).await;
    let code = created["room"]["room_code"].as_str().unwrap().to_string();
    let room_id = created["room"]["room_id"].as_u64().unwrap() as u16;
    let comm_slot = created["room"]["comm_slot"].as_u64().unwrap();

    // 2. Song without MV (song_id=123456 has mv=0) -> 400 with "该歌曲暂无可用 MV"
    let r_no_mv = env
        .send(
            Request::post(format!("/api/vrc/rooms/{code}/queue/add"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "mode": "append",
                        "items": [{"source": "ncm_mv", "song_id": 123456}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(r_no_mv.status(), StatusCode::BAD_REQUEST);
    let no_mv_j = resp_json(r_no_mv).await;
    assert_eq!(no_mv_j["ok"], json!(false));
    assert_eq!(no_mv_j["detail"], json!("该歌曲暂无可用 MV"));

    // 3. Add ncm_mv track with song_id=555123 (auto-resolves mv_id=109988 and enriches metadata)
    let r_add_mv = env
        .send(
            Request::post(format!("/api/vrc/rooms/{code}/queue/add"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "mode": "append",
                        "items": [{"source": "ncm_mv", "song_id": 555123}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(r_add_mv.status(), StatusCode::OK);
    let mv_j = resp_json(r_add_mv).await;
    assert_eq!(mv_j["room"]["current_media_type"], json!("video"));
    assert_eq!(mv_j["room"]["queue"][0]["source"], json!("ncm_mv"));
    assert_eq!(mv_j["room"]["queue"][0]["song_id"], json!(555123));
    assert_eq!(mv_j["room"]["queue"][0]["mv_id"], json!(109988));
    assert_eq!(mv_j["room"]["queue"][0]["title"], json!("MV Demo Song"));
    assert_eq!(mv_j["room"]["queue"][0]["artist"], json!("MV Artist"));
    let mv_audio_slot = mv_j["room"]["audio_slot"].as_i64().unwrap();

    // 4. Add the SAME song_id=555123 as standard NCM audio -> coexists cleanly with distinct track_key & prefetch!
    let r_add_audio = env
        .send(
            Request::post(format!("/api/vrc/rooms/{code}/queue/add"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "mode": "append",
                        "items": [{"source": "ncm", "song_id": 555123}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(r_add_audio.status(), StatusCode::OK);

    // 5. Poll VRC snapshot -> currentMediaType="video", prefetchMediaType="audio", [MV] prefix in queue summary, inlineLyrics=null
    let r_poll = env
        .send(
            Request::get(format!("/vrc/s/{comm_slot}/p/0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_poll.status(), StatusCode::OK);
    let snap = resp_json(r_poll).await;
    assert_eq!(snap["currentMediaType"], json!("video"));
    assert_eq!(snap["prefetchMediaType"], json!("audio"));
    assert!(snap["inlineLyrics"].is_null());
    assert_eq!(snap["queue"][0]["src"], json!("ncm_mv"));
    assert_eq!(snap["queue"][0]["t"], json!("[MV] MV Demo Song"));
    assert_eq!(snap["queue"][1]["src"], json!("ncm"));
    assert_eq!(snap["queue"][1]["t"], json!("MV Demo Song"));
    assert_ne!(snap["prefetchAudioSlot"], snap["audioSlot"]);

    // 6. Dual dispatch on /vrc/g/s/{mv_audio_slot}
    // 6a. Player UA -> 302 redirect to NetEase 1080p MV MP4 with no-store + CDN-Cache-Control + Vary
    let r_player = env
        .send(
            Request::get(format!("/vrc/g/s/{mv_audio_slot}"))
                .header(header::USER_AGENT, "UnityVideoPlayer/2022")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_player.status(), StatusCode::FOUND);
    assert_vrc_no_store_headers(r_player.headers());
    assert_eq!(
        r_player.headers().get(header::LOCATION).unwrap(),
        "https://vodkgeyttp8.vod.126.net/mv_109988_1080.mp4"
    );
    let vary_hdr = r_player
        .headers()
        .get(header::VARY)
        .unwrap()
        .to_str()
        .unwrap()
        .to_lowercase();
    assert!(vary_hdr.contains("user-agent") && vary_hdr.contains("range"));

    // 6b. 1080p fails -> falls back to default mv/url?id=...
    env.state.audio_urls.invalidate("mv:109988");
    env.mock.mv_1080_fails.store(true, Ordering::SeqCst);
    let r_player_fallback_res = env
        .send(
            Request::get(format!("/vrc/g/s/{mv_audio_slot}"))
                .header(header::USER_AGENT, "AVProVideo/2.8")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_player_fallback_res.status(), StatusCode::FOUND);
    assert_eq!(
        r_player_fallback_res.headers().get(header::LOCATION).unwrap(),
        "https://vodkgeyttp8.vod.126.net/mv_109988_default.mp4"
    );
    env.mock.mv_1080_fails.store(false, Ordering::SeqCst);

    // 6c. Udon UA -> 200 JSON with isVideo: true, mediaType: "video", source: "ncm_mv", mvId: 109988
    let r_udon = env
        .send(
            Request::get(format!("/vrc/g/s/{mv_audio_slot}"))
                .header(header::USER_AGENT, "VRChat-Udon")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_udon.status(), StatusCode::OK);
    assert_vrc_no_store_headers(r_udon.headers());
    assert_eq!(
        r_udon
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .unwrap(),
        "*"
    );
    let udon_j = resp_json(r_udon).await;
    assert_eq!(udon_j["isVideo"], json!(true));
    assert_eq!(udon_j["mediaType"], json!("video"));
    assert_eq!(udon_j["source"], json!("ncm_mv"));
    assert_eq!(udon_j["mvId"], json!(109988));
    assert_eq!(udon_j["songName"], json!("MV Demo Song"));
    assert_eq!(udon_j["artist"], json!("MV Artist"));
    assert_eq!(udon_j["lyric"], json!(""));

    // 6d. MV URL resolution fails completely -> gracefully falls back to NCM audio URL so room never stalls
    env.state.audio_urls.invalidate("mv:109988");
    env.mock.mv_url_fail.store(true, Ordering::SeqCst);
    let r_fallback_audio = env
        .send(
            Request::get(format!("/vrc/g/s/{mv_audio_slot}"))
                .header(header::USER_AGENT, "UnityVideoPlayer/2022")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_fallback_audio.status(), StatusCode::FOUND);
    assert_eq!(
        r_fallback_audio.headers().get(header::LOCATION).unwrap(),
        "https://m801.music.126.net/song.mp3"
    );
    env.mock.mv_url_fail.store(false, Ordering::SeqCst);

    // 7. SQLite persistence across room restart
    let recovered = biliurl_rs::vrc_room::VrcRoomManager::new(&env.state.db);
    let rec = recovered
        .get_room_web(&env.state.db, room_id)
        .expect("ncm_mv room must recover cleanly from SQLite");
    assert_eq!(rec.current_index, 0);
    assert_eq!(rec.current_media_type, "video");
    assert_eq!(rec.queue.len(), 2);
    assert_eq!(rec.queue[0].source, "ncm_mv");
    assert_eq!(rec.queue[0].song_id, 555123);
    assert_eq!(rec.queue[0].mv_id, 109988);
    assert_eq!(rec.queue[1].source, "ncm");
    assert_eq!(rec.queue[1].song_id, 555123);
    assert_eq!(rec.queue[1].mv_id, 0);
}

#[tokio::test]
async fn test_vrc_relative_jump_plus_minus_six() {
    let env = TestEnv::new().await;
    let token = env.login("TestInitPass123!").await;

    let (_, created) = api_post_json(&env, &token, "/api/vrc/rooms", json!({})).await;
    let room_code = created["room"]["room_code"].as_str().unwrap().to_string();

    let items: Vec<_> = (0..15)
        .map(|i| {
            json!({
                "source": "ncm",
                "song_id": 1000 + i,
                "title": format!("Track {i}"),
                "artist": "Artist",
                "duration_ms": 180000
            })
        })
        .collect();

    let (st, _) = api_post_json(
        &env,
        &token,
        &format!("/api/vrc/rooms/{room_code}/queue/add"),
        json!({"mode": "append", "items": items}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let snap_join = resp_json(
        env.send(
            Request::get(format!("/vrc/r/{room_code}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_join["ok"], json!(true));
    assert_eq!(snap_join["currentIndex"], json!(0));
    let comm_slot = snap_join["commSlot"].as_u64().unwrap();
    let prefetch_audio_for_1 = snap_join["prefetchAudioSlot"].as_i64().unwrap();
    let prefetch_cover_for_1 = snap_join["prefetchCoverSlot"].as_i64().unwrap();

    // Action 6 (+1) hits prefetched index 1 -> promotes prefetch slots directly
    let snap_p1 = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/x/6"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_p1["ok"], json!(true));
    assert_eq!(snap_p1["currentIndex"], json!(1));
    assert_eq!(snap_p1["audioSlot"], json!(prefetch_audio_for_1));
    assert_eq!(snap_p1["coverSlot"], json!(prefetch_cover_for_1));

    // Action 11 (+6): 1 -> 7
    let snap_p6 = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/x/11"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_p6["ok"], json!(true));
    assert_eq!(snap_p6["currentIndex"], json!(7));

    // Action 15 (-4): 7 -> 3
    let snap_m4 = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/x/15"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_m4["ok"], json!(true));
    assert_eq!(snap_m4["currentIndex"], json!(3));

    // Action 17 (-6): 3 -> (3 - 6) mod 15 = 12 (circular wrap-around)
    let snap_m6 = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/x/17"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_m6["ok"], json!(true));
    assert_eq!(snap_m6["currentIndex"], json!(12));

    // Action 10 (+5): 12 -> (12 + 5) mod 15 = 2 (circular wrap-around)
    let snap_p5 = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/x/10"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_p5["ok"], json!(true));
    assert_eq!(snap_p5["currentIndex"], json!(2));

    // Action 12 (-1): 2 -> 1
    let snap_m1 = resp_json(
        env.send(
            Request::get(format!("/vrc/s/{comm_slot}/x/12"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(snap_m1["ok"], json!(true));
    assert_eq!(snap_m1["currentIndex"], json!(1));

    // Codes above Play are invalid, including values that overflow u8.
    for path in ["/x/20", "/x/255", "/x/256"] {
        let (status, bad) = api_get_json(&env, "", &format!("/vrc/s/{comm_slot}{path}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["error"], "invalid_action");
    }
}

#[tokio::test]
async fn test_27_bili_danmaku_protobuf_xml_fallback_and_vrc_reused_endpoints() {
    let env = TestEnv::new().await;

    // 1. Direct /api/bili/danmaku uses Protobuf seg.so primary source and caches by cid
    let r_api = env
        .send(
            Request::get("/api/bili/danmaku?bvid=BV1xx411c7mD")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_api.status(), StatusCode::OK);
    let j_api = resp_json(r_api).await;
    assert_eq!(j_api["ok"], json!(true));
    assert_eq!(j_api["source_format"], json!("protobuf"));
    assert_eq!(j_api["count"], json!(3));
    let tsv = j_api["tsv"].as_str().unwrap();
    assert!(tsv.contains("1500\t1\t25\tFFFFFF\t高能预警"));
    assert!(tsv.contains("3200\t5\t25\tFF6699\t顶部粉色弹幕"));
    assert!(tsv.contains("4800\t4\t25\t66CCFF\t底部蓝字"));
    let seg_calls_after_first = env.mock.bili_danmaku_seg_calls.load(Ordering::SeqCst);
    assert!(seg_calls_after_first >= 1);

    // 2. Reused /lyric?bvid=... hits cache (no extra seg.so calls) and returns danmaku TSV + items
    let r_lyric = env
        .send(
            Request::get("/lyric?bvid=BV1xx411c7mD")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_lyric.status(), StatusCode::OK);
    let j_lyric = resp_json(r_lyric).await;
    assert_eq!(j_lyric["code"], json!(200));
    assert_eq!(j_lyric["source"], json!("bili"));
    assert_eq!(j_lyric["danmakuCount"], json!(3));
    assert!(j_lyric["danmaku"].as_str().unwrap().contains("高能预警"));
    assert_eq!(
        env.mock.bili_danmaku_seg_calls.load(Ordering::SeqCst),
        seg_calls_after_first,
        "cached cid should not refetch seg.so"
    );

    // 3. Reused /play/vrc?bvid=...: UnityPlayer UA gets 200 JSON danmaku, AVPro UA keeps 302 redirect
    let r_vrc_str = env
        .send(
            Request::get("/play/vrc?bvid=BV1xx411c7mD")
                .header(header::USER_AGENT, "UnityPlayer/2022.3.22f1")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_vrc_str.status(), StatusCode::OK);
    let j_vrc_str = resp_json(r_vrc_str).await;
    assert_eq!(j_vrc_str["isVideo"], json!(true));
    assert_eq!(j_vrc_str["source"], json!("bili"));
    assert_eq!(j_vrc_str["danmakuCount"], json!(3));
    assert!(j_vrc_str["danmaku"].as_str().unwrap().contains("顶部粉色弹幕"));

    let r_vrc_player = env
        .send(
            Request::get("/play/vrc?bvid=BV1xx411c7mD")
                .header(header::USER_AGENT, "AVProVideo/2.8")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_vrc_player.status(), StatusCode::FOUND);

    // 4. VRC Room mode: room claim snapshot delivers inlineDanmaku, and /vrc/g/s/{slot} JSON also includes danmaku
    let r_create = env
        .send(
            Request::post("/api/vrc/rooms")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
    let room_code = resp_json(r_create).await["room"]["room_code"]
        .as_str()
        .unwrap()
        .to_string();

    let add_body = json!({
        "mode": "play_now",
        "items": [{
            "source": "bili",
            "bvid": "BV1multiP123",
            "bili_cid": 555002,
            "bili_page": 2,
            "title": "多P演示视频 P2",
            "artist": "UP测试",
            "duration_ms": 180000
        }]
    });
    let r_add = env
        .send(
            Request::post(format!("/api/vrc/rooms/{room_code}/queue/add"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(add_body.to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(r_add.status(), StatusCode::OK);

    // Force Protobuf seg.so failure for cid=555002 to verify automatic XML list.so fallback!
    env.mock.bili_danmaku_pb_fails.store(true, Ordering::SeqCst);

    let r_join = env
        .send(
            Request::get(format!("/vrc/r/{room_code}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_join.status(), StatusCode::OK);
    let snap = resp_json(r_join).await;
    assert_eq!(snap["currentMediaType"], json!("video"));
    assert_eq!(snap["currentSource"], json!("bili"));
    assert!(snap["inlineLyrics"].is_null());
    assert_eq!(snap["inlineDanmaku"]["danmakuFormat"], json!("xml"));
    assert_eq!(snap["inlineDanmaku"]["danmakuCount"], json!(2));
    assert!(snap["inlineDanmaku"]["danmaku"]
        .as_str()
        .unwrap()
        .contains("2500\t1\t25\tFFFFFF\tXML兜底弹幕 & 测试"));
    assert!(env.mock.bili_danmaku_xml_calls.load(Ordering::SeqCst) >= 1);

    let comm = snap["commSlot"].as_u64().unwrap();
    for (action, paused) in [(18, true), (19, false)] {
        let state = vrc_snapshot(&env, &format!("/vrc/s/{comm}/x/{action}")).await;
        assert_eq!(state["isPaused"], paused);
        assert_eq!(state["audioSlot"], snap["audioSlot"]);
        assert_eq!(state.get("inlineDanmaku"), Some(&Value::Null));
    }

    let audio_slot = snap["audioSlot"].as_i64().unwrap();
    let r_slot_json = env
        .send(
            Request::get(format!("/vrc/g/s/{audio_slot}"))
                .header(header::USER_AGENT, "UnityPlayer/2022.3.22f1")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_slot_json.status(), StatusCode::OK);
    let j_slot = resp_json(r_slot_json).await;
    assert_eq!(j_slot["danmakuFormat"], json!("xml"));
    assert_eq!(j_slot["danmakuCount"], json!(2));
    assert!(j_slot["danmaku"].as_str().unwrap().contains("底部XML"));
}

#[tokio::test]
async fn test_28_ncm_real_ip_and_grey_song_search_completion() {
    let env = TestEnv::new().await;

    // 1. Bare song search "夜曲": NCM cloudsearch hides original -> Kugou reverse-lookup
    //    ("十一月的萧邦" normalized to "11月的萧邦") -> NCM /artist/album + /album -> grey original #1
    let r_yequ = env
        .send(
            Request::get("/search?keywords=%E5%A4%9C%E6%9B%B2&limit=10&offset=0")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_yequ.status(), StatusCode::OK);
    let j_yequ = resp_json(r_yequ).await;
    let songs_yequ = j_yequ["songs"].as_array().unwrap();
    assert!(!songs_yequ.is_empty());
    assert_eq!(songs_yequ[0]["id"], json!(185904));
    assert_eq!(songs_yequ[0]["name"], json!("夜曲"));
    assert_eq!(songs_yequ[0]["artist"], json!("周杰伦"));
    assert_eq!(songs_yequ[0]["isGrey"], json!(true));
    assert_eq!(songs_yequ[0]["st"], json!(-200));
    assert_eq!(
        env.mock.last_ncm_real_ip.lock().unwrap().as_deref(),
        Some("116.25.146.177"),
        "NCM requests must include configured domestic realIP"
    );
    assert!(env.mock.ncm_album_calls.load(Ordering::SeqCst) >= 1);

    // 2. Artist + Song search "周杰伦 晴天": NCM type=100 -> /artist/songs -> grey original #1
    let r_jay_qt = env
        .send(
            Request::get("/search?keywords=%E5%91%A8%E6%9D%B0%E4%BC%A6%20%E6%99%B4%E5%A4%A9&limit=10&offset=0")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_jay_qt.status(), StatusCode::OK);
    let j_jay_qt = resp_json(r_jay_qt).await;
    let songs_jay_qt = j_jay_qt["songs"].as_array().unwrap();
    assert_eq!(songs_jay_qt[0]["id"], json!(186016));
    assert_eq!(songs_jay_qt[0]["name"], json!("晴天"));
    assert_eq!(songs_jay_qt[0]["isGrey"], json!(true));
    let artist_calls_first = env.mock.ncm_artist_songs_calls.load(Ordering::SeqCst);
    assert_eq!(artist_calls_first, 1);

    // 3. Pure artist search "周杰伦" hits in-memory artist catalog cache (no extra /artist/songs fetch!)
    let r_jay = env
        .send(
            Request::get("/search?keywords=%E5%91%A8%E6%9D%B0%E4%BC%A6&limit=10&offset=0")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_jay.status(), StatusCode::OK);
    let j_jay = resp_json(r_jay).await;
    let songs_jay = j_jay["songs"].as_array().unwrap();
    assert_eq!(songs_jay[0]["id"], json!(186016));
    assert_eq!(songs_jay[0]["isGrey"], json!(true));
    assert_eq!(
        env.mock.ncm_artist_songs_calls.load(Ordering::SeqCst),
        artist_calls_first,
        "artist/songs catalog must be served from RAM cache"
    );

    // 4. Bare song search "稻香" when Kugou fails -> automatically falls back to Kuwo single-quoted JSON parser
    env.mock.kugou_search_down.store(true, Ordering::SeqCst);
    let r_dx = env
        .send(
            Request::get("/search?keywords=%E7%A8%BB%E9%A6%99&limit=10&offset=0")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r_dx.status(), StatusCode::OK);
    let j_dx = resp_json(r_dx).await;
    let songs_dx = j_dx["songs"].as_array().unwrap();
    assert_eq!(songs_dx[0]["id"], json!(185709));
    assert_eq!(songs_dx[0]["name"], json!("稻香"));
    assert_eq!(songs_dx[0]["artist"], json!("周杰伦"));
    assert_eq!(songs_dx[0]["isGrey"], json!(true));
}

