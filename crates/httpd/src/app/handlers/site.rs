//! 站点级处理器：版本信息、四切片快照、前端兜底。

use std::sync::Arc;

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use vigilrec_config::obs::now_wall_ms;

use crate::state::{build_snapshot, AppSnapshot};

use super::super::router::effective_metrics_path;
use super::super::state::AppState;
use super::super::types::{API_VERSION, PLATFORM_MATRIX_VERSION, SERVICE_NAME};
use super::system::metrics_response;

// ------------------------------------------------------------------ info

/// `GET /api/info`
pub(crate) async fn info(State(st): State<Arc<AppState>>) -> Json<Value> {
    let uptime_ms = i64::try_from(now_wall_ms()).unwrap_or(0) - st.started_ms;
    Json(json!({
        "name": SERVICE_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "api_version": API_VERSION,
        "build": option_env!("VIGILREC_BUILD").unwrap_or("dev"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "platform_matrix_version": PLATFORM_MATRIX_VERSION,
        "uptime_ms": uptime_ms.max(0),
        "auth_enabled": st.auth.lock().is_enabled(),
        "config_version": st.config.version(),
    }))
}

// ------------------------------------------------------------- app_state

/// `GET /api/app_state`
///
/// 四切片一次给全（契约 §1 第 3 条）：`rooms`/`platforms`/`settings`/`events`。
pub(crate) async fn app_state_handler(State(st): State<Arc<AppState>>) -> Json<AppSnapshot> {
    let cfg = st.config.store().load_full();
    let bus = st.bus.lock();
    let version = st.config.version();
    Json(build_snapshot(&cfg, Some(&bus), version))
}

/// 前端资源处理器（SPA history 路由兜底）。
///
/// 挂在公开路由的 `fallback` 上：任何非 `/api/*` 的 GET 都会走到这里。
/// `spa_fallback=true` 让 `/rooms`、`/storage` 这类前端路由刷新时能拿到
/// `index.html`——否则浏览器真的会请求 `/rooms`，后端 404，用户看到白屏。
pub(crate) async fn static_handler(
    State(st): State<Arc<AppState>>,
    uri: axum::http::Uri,
) -> Response {
    // `/api/*` 的未知路径绝不能回落到 index.html：前端拿到一坨 HTML 去
    // `JSON.parse` 会报 "Unexpected token '<'"，比 404 难查十倍。
    if uri.path().starts_with("/api/") {
        return (
            axum::http::StatusCode::NOT_FOUND,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            r#"{"error":{"code":"api.not_found","message":"接口不存在"}}"#,
        )
            .into_response();
    }
    // 指标路径按当前配置动态匹配：运行期改 `observe.metrics_path` 后
    // 下一次抓取就命中新路径，无需重启。
    let cfg = st.config.store().load_full();
    if uri.path() == effective_metrics_path(&cfg.observe.metrics_path) {
        return metrics_response(&st);
    }
    crate::assets::resolve(&uri, true)
}
