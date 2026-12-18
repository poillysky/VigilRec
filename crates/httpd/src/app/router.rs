//! 路由装配与鉴权分层。

use std::sync::Arc;

use axum::routing::{get, post};
use axum::Router;

use super::handlers::auth::{
    auth_login, auth_logout, auth_setup, auth_status, auth_update_credentials,
};
use super::handlers::config::{
    get_config, get_raw_config, put_config, put_raw_config, settings_ia,
};
use super::handlers::site::{app_state_handler, info, static_handler};
use super::handlers::system::{
    healthz, readyz, stats_overview, system_disk, system_load, system_overview,
};
use super::mw::require_auth;
use super::state::AppState;

/// 默认指标路径（`21§6`）。
pub const DEFAULT_METRICS_PATH: &str = "/metrics";

/// 不可被 `observe.metrics_path` 占用的路径。
///
/// 占用它们会让探针 / 鉴权 / 静态兜底失效：`/healthz` 变成 Prometheus 文本 →
/// 编排层判死并重启；`/api/...` 变成指标 → 前端 `JSON.parse` 报错。
const RESERVED_PATHS: &[&str] = &[
    "/healthz",
    "/readyz",
    "/api/info",
    "/api/config",
    "/api/events",
    "/api/system",
    "/api/system/self_update",
    "/api/stats",
    "/api/settings/ia",
    "/api/alert/test",
];

/// 当前生效的指标路径：非法或与内建路由冲突时回退默认值。
///
/// 请求时动态判定，因此改 `observe.metrics_path` 无需重启即可生效。
pub(crate) fn effective_metrics_path(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() || !raw.starts_with('/') || RESERVED_PATHS.contains(&raw) {
        DEFAULT_METRICS_PATH.to_string()
    } else {
        raw.to_string()
    }
}

/// 装配全部路由。
///
/// 公开路由（无需鉴权）：`GET /api/info`、`/api/auth/*`。
/// 其余一律过 [`require_auth`]。
pub fn build_router(state: Arc<AppState>) -> Router {
    // 指标路径可配（`21§6`）。默认 `/metrics`；配成与内建路由撞车时回退默认值——
    // 用户把 `metrics_path` 填成 `/healthz` 会让探针变成 Prometheus 文本，
    // 编排层拿不到 `status: ok` 就把进程反复重启，而错在配置里不在进程里。
    // 实际匹配放在 `static_handler` 里做，确保运行期改路径后下一请求即生效。
    {
        let raw = state
            .config
            .store()
            .load_full()
            .observe
            .metrics_path
            .trim()
            .to_string();
        if effective_metrics_path(&raw) != raw {
            tracing::warn!("observe.metrics_path 非法或与内建路由冲突，回退 /metrics：{raw}");
        }
    }
    let public = Router::new()
        .route("/api/info", get(info))
        .route("/api/auth/status", get(auth_status))
        .route("/api/auth/setup", post(auth_setup))
        .route("/api/auth/login", post(auth_login))
        // 探针与指标**必须在鉴权层外**：k8s / Prometheus 的抓取端不带 token，
        // 挡在后面等于探针永远 401、进程被反复重启。三个端点都只回非敏感信息。
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        // 前端产物挂在兜底上，**必须在鉴权层外**：前端本身不含敏感信息
        // （凭据都在 API 后面），但把登录页也挡在鉴权后面会死锁——没有 token
        // 就取不到登录页，也就永远拿不到 token。
        // 指标路径也由兜底按当前配置动态匹配（见 `static_handler`）。
        .merge(crate::relay_api::public_router())
        .fallback(static_handler);

    let protected = Router::new()
        .route("/api/system", get(system_overview))
        .route("/api/system/load", get(system_load))
        .route("/api/system/disk", get(system_disk))
        .route("/api/stats", get(stats_overview))
        .route("/api/settings/ia", get(settings_ia))
        .route("/api/app_state", get(app_state_handler))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/raw-config", get(get_raw_config).put(put_raw_config))
        .route("/api/events", get(crate::routes_sse::events_handler))
        .route("/api/events/clear", post(crate::routes_sse::clear_events))
        .route(
            "/api/notifications",
            get(crate::routes_sse::list_notifications)
                .delete(crate::routes_sse::clear_notifications),
        )
        .route(
            "/api/notifications/read",
            post(crate::routes_sse::mark_notifications_read),
        )
        .route("/api/auth/logout", post(auth_logout))
        // 已登录态下修改用户名+密码（清空旧会话，需用新凭据重登）。
        .route("/api/auth/credentials", post(auth_update_credentials))
        .merge(crate::meta_api::router())
        .merge(crate::proxy_api::router())
        .merge(crate::diagnose_api::router())
        .merge(crate::alert_api::router())
        .merge(crate::update_api::router())
        .merge(crate::rooms_api::router())
        .merge(crate::plugins_api::router())
        .merge(crate::data_api::router())
        .merge(crate::cache_api::router())
        .merge(crate::secret_api::router())
        .merge(crate::mouflon_api::router())
        .merge(crate::platform_health_api::router())
        .merge(crate::cover_cache::router())
        .merge(crate::relay_api::router());

    // 平台专属接口统一由 `platform_api::routers()` 提供：装配层不认识平台名，
    // 新增平台只改那一张表。必须在 `.layer(require_auth)` 之前合并，否则后并进来
    // 的路由会绕过鉴权层。
    let protected = crate::platform_api::routers()
        .into_iter()
        .fold(protected, |acc, r| acc.merge(r))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_auth,
        ));

    public.merge(protected).with_state(state)
}
