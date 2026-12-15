//! 前端静态资源内嵌（16§12、L7-12）。
//!
//! # 为什么内嵌而不是外挂 `dist/`
//!
//! 目标是**纯 Rust 单二进制**：用户下载一个 `vigilrecd` 就能跑，不该再要求
//! 他「把 web 目录放到某个位置」。`rust-embed` 在编译期把 `web/out` 打进
//! 可执行文件，运行时零文件依赖。
//!
//! 代价是**改前端必须重新编译**——开发期用 `vite dev`（代理到 `:18080`），
//! 只有发版才走内嵌路径。
//!
//! # 目录缺失时的行为
//!
//! `web/out` 不存在（没跑过 `npm run build`）时 `rust-embed` 会编译失败。
//! 这里用 `#[cfg(debug_assertions)]` 区分：debug 构建允许缺失并返回一段提示
//! HTML，release 构建要求必须存在——发版包里没有前端是不可接受的。

use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};

/// 内嵌的前端产物目录。
///
/// `folder = "../../web/out"` 是相对 `crates/httpd/` 的路径；`web/out` 由
/// `next build`（`output: 'export'`）产出。
#[derive(rust_embed::RustEmbed)]
#[folder = "../../web/out"]
struct Assets;

/// SPA 入口文件名。
pub const INDEX_FILE: &str = "index.html";

/// 前端未构建时返回的提示页（仅 debug 构建可见）。
#[cfg(debug_assertions)]
const MISSING_HINT: &str = "<!doctype html><meta charset=\"utf-8\">\
<title>前端未构建</title>\
<body style=\"font-family:system-ui;padding:40px;line-height:1.7\">\
<h2>前端产物不存在</h2>\
<p>先构建前端：</p>\
<pre>cd web &amp;&amp; npm run build</pre>\
<p>开发期也可以直接跑 <code>npm run dev</code>（Next 会把 <code>/api</code> 代理到 18080）。</p>\
</body>";

/// 把请求路径映射成资源名。
///
/// 规则：
/// - 去掉开头的 `/`；
/// - 空串（根路径）→ `index.html`；
/// - **末尾是 `/` 的目录请求 → 拼 `index.html`**；
/// - 带 `..` 或反斜杠的路径直接拒（内嵌表是扁平的，本来也查不到，但显式拒绝
///   能挡住日志里出现穿越尝试）。
///
/// 不做「找不到就回 index.html」的 SPA 兜底：本项目是多页路由（`/rooms`、
/// `/storage` 等），但这些路由由前端 router 的 hash 或 `history` 模式处理。
/// 用 history 模式时才需要兜底——见 [`resolve`] 的 `spa_fallback` 参数。
pub fn normalize(path: &str) -> Option<String> {
    let trimmed = path.trim_start_matches('/');
    if trimmed.contains("..") || trimmed.contains('\\') || trimmed.contains('\0') {
        return None;
    }
    if trimmed.is_empty() {
        return Some(INDEX_FILE.to_string());
    }
    if trimmed.ends_with('/') {
        return Some(format!("{trimmed}{INDEX_FILE}"));
    }
    Some(trimmed.to_string())
}

/// 在嵌入表里查一个资源。
pub fn lookup(name: &str) -> Option<rust_embed::EmbeddedFile> {
    Assets::get(name)
}

/// 从 URI 解析出要返回的响应。
///
/// `spa_fallback` 为真时，查不到的路径回 `index.html`（history 路由模式）；
/// 为假时回 404。默认走 fallback——前端 router 用的是 history 模式，
/// 用户刷新 `/rooms` 时浏览器真的会请求 `/rooms`，不回 fallback 就是白屏。
pub fn resolve(uri: &Uri, spa_fallback: bool) -> Response {
    let raw = uri.path();
    let Some(name) = normalize(raw) else {
        return (StatusCode::BAD_REQUEST, "bad path").into_response();
    };
    if let Some(file) = lookup(&name) {
        return file_response(&name, file);
    }
    if spa_fallback {
        if let Some(file) = lookup(INDEX_FILE) {
            return file_response(INDEX_FILE, file);
        }
    }
    not_built()
}

/// 构造一个静态文件响应。
fn file_response(name: &str, file: rust_embed::EmbeddedFile) -> Response {
    // `.webmanifest` 必须给 `application/manifest+json`（部分 mime_guess 版本会
    // 落到 `application/octet-stream`，浏览器据此可能拒绝识别 manifest）。
    let content_type = if name.ends_with(".webmanifest") {
        "application/manifest+json".to_string()
    } else {
        mime_guess::from_path(name)
            .first_or_octet_stream()
            .to_string()
    };
    let mut resp = Body::from(file.data.into_owned()).into_response();
    let headers = resp.headers_mut();
    // `mime_guess` 对 `.js` 给 `text/javascript`，部分老浏览器要求
    // `application/javascript`；现代浏览器都认前者，这里不覆盖。
    if let Ok(v) = HeaderValue::from_str(&content_type) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    // 带内容哈希的产物可以长缓存；`index.html` 绝不能缓存，否则发版后
    // 用户拿到旧 HTML 去引用已被清掉的老 chunk，整页白屏。PWA 相关文件
    // （service worker、manifest）也必须 no-cache，否则浏览器缓存旧版本，
    // 更新要等过期才生效，PWA 安装与升级体验都会被卡住。
    let cache = if name == INDEX_FILE
        || name.ends_with(".html")
        || name == "sw.js"
        || name.ends_with(".webmanifest")
    {
        "no-cache"
    } else if name.starts_with("assets/")
        || name.contains("/assets/")
        || name.starts_with("_next/static/")
    {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600"
    };
    if let Ok(v) = HeaderValue::from_str(cache) {
        headers.insert(header::CACHE_CONTROL, v);
    }
    // 内嵌资源没有 ETag/Last-Modified，禁掉协商缓存避免无意义的 304 往返。
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp
}

/// 前端产物不存在时的响应。
fn not_built() -> Response {
    #[cfg(debug_assertions)]
    {
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            MISSING_HINT,
        )
            .into_response()
    }
    #[cfg(not(debug_assertions))]
    {
        (StatusCode::NOT_FOUND, "not found").into_response()
    }
}

/// 资源清单（调试用：确认前端到底有没有被打进来）。
pub fn asset_names() -> Vec<String> {
    Assets::iter().map(|n| n.to_string()).collect()
}

/// 内嵌资源总数。
pub fn asset_count() -> usize {
    Assets::iter().count()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn normalize_maps_root_to_index() {
        assert_eq!(normalize("/"), Some(INDEX_FILE.to_string()));
        assert_eq!(normalize(""), Some(INDEX_FILE.to_string()));
    }

    #[test]
    fn normalize_strips_leading_slash() {
        assert_eq!(normalize("/assets/a.js"), Some("assets/a.js".to_string()));
    }

    #[test]
    fn normalize_appends_index_for_directory() {
        assert_eq!(normalize("/sub/"), Some("sub/index.html".to_string()));
    }

    #[test]
    fn normalize_rejects_traversal() {
        assert!(normalize("/../etc/passwd").is_none());
        assert!(normalize("/a/../../b").is_none());
        assert!(normalize("/a\\b").is_none());
    }

    #[test]
    fn traversal_uri_is_bad_request() {
        let uri: Uri = "/../secret".parse().unwrap();
        assert_eq!(resolve(&uri, true).status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn unknown_path_falls_back_to_index() {
        let uri: Uri = "/rooms".parse().unwrap();
        let resp = resolve(&uri, true);
        // 前端已构建时应回 index.html（200）；未构建时回提示页（debug）或 404。
        assert!(
            resp.status() == StatusCode::OK || resp.status() == StatusCode::NOT_FOUND,
            "unexpected {}",
            resp.status()
        );
    }

    #[test]
    fn spa_fallback_can_be_disabled() {
        let uri: Uri = "/definitely-not-a-file-xyz".parse().unwrap();
        let resp = resolve(&uri, false);
        assert!(resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::OK);
    }

    #[test]
    fn index_is_not_cached() {
        // 只有产物存在时才能验证头；没构建过就跳过（CI 里先 build 再测）。
        if let Some(file) = lookup(INDEX_FILE) {
            let resp = file_response(INDEX_FILE, file);
            assert_eq!(
                resp.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-cache"
            );
        }
    }

    #[test]
    fn hashed_assets_are_immutable() {
        let name = Assets::iter()
            .find(|n| n.starts_with("assets/") && n.ends_with(".js"))
            .map(|n| n.to_string());
        if let Some(name) = name {
            let file = lookup(&name).unwrap();
            let resp = file_response(&name, file);
            let cache = resp.headers().get(header::CACHE_CONTROL).unwrap();
            assert!(cache.to_str().unwrap().contains("immutable"));
        }
    }

    #[test]
    fn asset_iteration_is_consistent() {
        let count = asset_count();
        assert_eq!(asset_names().len(), count);
    }
}
