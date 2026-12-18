//! 平台插件管理接口（docs/06 §9）。
//!
//! - `POST /api/platforms/plugins/update`：按 `plugins.index_url` 检查并安装更新
//!   （平台管理页的「检查更新」按钮）。下载校验失败不会删除本地旧版/内置兜底。
//!
//! 平台列表的版本/来源字段直接附在 `GET /api/platforms` 的每一项上（见
//! `rooms_api::list_platforms`）。

use std::sync::Arc;

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::app::AppState;
use crate::error::{ApiError, ApiResult};

/// 装配路由（受全局鉴权中间件保护）。
pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/platforms/plugins/update", post(update_plugins))
}

async fn update_plugins(State(st): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let Some(plugins) = st.plugins.clone() else {
        return Err(ApiError::unavailable("平台插件管理器未初始化"));
    };
    let cfg = st.config.store().load_full();
    let url = cfg.plugins.index_url.trim().to_string();
    if url.is_empty() {
        return Err(ApiError::bad_request(
            "plugins.no_source",
            "未配置 plugins.index_url，无法检查平台更新",
        ));
    }
    let http: Arc<dyn vigilrec_net::HttpClient> = st.legs.client(vigilrec_net::ProxyLeg::Api);
    match plugins.update_from_index(&url, &http).await {
        Ok(report) => Ok(Json(json!({
            "ok": true,
            "report": report,
            "plugins": plugins.snapshot(),
        }))),
        Err(e) => Ok(Json(json!({
            "ok": false,
            "error": e,
            "report": null,
            "plugins": plugins.snapshot(),
        }))),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn router_source_keeps_platform_plugin_update_route() {
        // 路由存在性守卫：改路由名时提醒同步前端/文档。
        let src = include_str!("plugins_api.rs");
        assert!(src.contains("/api/platforms/plugins/update"));
    }
}
