use axum::{
    extract::Path,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};

pub const INDEX_HTML: &str = include_str!("../web/templates/index.html");
pub const LOGIN_HTML: &str = include_str!("../web/templates/login.html");

const CSS_LOGIN: &str = include_str!("../web/static/css/login.css");
const CSS_MAIN: &str = include_str!("../web/static/css/main.css");
const JS_APP: &str = include_str!("../web/static/js/app.js");
const JS_LOGIN: &str = include_str!("../web/static/js/login.js");

pub async fn serve_static(Path(path): Path<String>) -> Response {
    let normalized = path.trim_start_matches('/');
    let (content, content_type, no_cache) = match normalized {
        "css/login.css" => (CSS_LOGIN, "text/css; charset=utf-8", true),
        "css/main.css" => (CSS_MAIN, "text/css; charset=utf-8", true),
        "js/app.js" => (JS_APP, "application/javascript; charset=utf-8", true),
        "js/login.js" => (JS_LOGIN, "application/javascript; charset=utf-8", true),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type),
    );
    if no_cache {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, no-store, must-revalidate"),
        );
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        headers.insert(header::EXPIRES, HeaderValue::from_static("0"));
    }

    (StatusCode::OK, headers, content).into_response()
}
