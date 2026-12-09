//! 元数据端点（状态词表等）。
//!
//! 前端原先在 `MonitorView` 里硬编码「live_status → 中文/颜色」的 if-chain，
//! 后端新增状态时前端会静默落到「离线」。这里把词表作为唯一来源暴露，
//! 前端只做渲染映射（docs/04 §5）。

use std::sync::Arc;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::AppState;

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/meta/live-statuses", get(live_statuses))
}

/// `GET /api/meta/live-statuses`
///
/// 每项：`value`（线上值）、`group`（online/offline/pending/blocked/terminal）、
/// `online_kind`（在线二级形态，非在线为 null）、`label`、`color`。
async fn live_statuses(State(_st): State<Arc<AppState>>) -> Json<Value> {
    let list: Vec<Value> = vigilrec_sources::LiveStatus::ALL
        .iter()
        .map(|s| {
            json!({
                "value": s.as_str(),
                "group": s.group(),
                "online_kind": s.online_kind().map(|k| k.as_str()),
                "label": s.label(),
                "color": s.color(),
            })
        })
        .collect();
    Json(json!({ "items": list }))
}
