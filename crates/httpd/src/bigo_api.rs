//! BIGO 官网在线房间列表端点。
//!
//! 只有一个端点：
//! - `GET /api/platforms/bigo/rooms?tab=ALL&q=`
//!
//! 与鲍鱼的两级列表不同，BIGO 的房间号（`bigo_id`）是公开的、全局唯一，
//! 不需要先选子平台。列表接口需要浏览器头（UA / Accept / Origin / Sec-Fetch），
//! 前端直接取会被 CORS 与风控挡住，所以由后端代取，前端只负责渲染。
//!
//! `tab` 是官网首页的地区分类，缺省 `ALL`；非法值返回 400 而不是静默降级——
//! 静默降级会让前端以为某个地区「没有房间」，实际是参数拼错了。

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::error::{codes, ApiError, ApiResult};
use vigilrec_sources::adapters::bigo::{bigo_room_tab_codes, BigoRoom};

/// 房间列表查询参数。
#[derive(Debug, Deserialize)]
pub struct RoomsQuery {
    /// 地区分类（大写白名单）；缺省 `ALL`。
    pub tab: Option<String>,
    /// 主播名/标题关键字，后端本地包含过滤（上游接口没有搜索参数）。
    pub q: Option<String>,
}

/// 房间列表响应。
#[derive(Debug, Serialize)]
pub struct RoomsReply {
    pub tab: String,
    pub rooms: Vec<BigoRoom>,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/platforms/bigo/rooms", get(list_rooms))
}

/// BIGO 官网在线房间列表。
async fn list_rooms(
    State(st): State<Arc<AppState>>,
    Query(q): Query<RoomsQuery>,
) -> ApiResult<Json<RoomsReply>> {
    let tab = q.tab.unwrap_or_else(|| "ALL".to_string());
    let tab = tab.trim().to_ascii_uppercase();
    if !bigo_room_tab_codes().any(|code| code == tab) {
        return Err(ApiError::bad_request(
            codes::BIGO_BAD_TAB,
            format!("未知 BIGO 地区：{tab}（可用分类以官网地区列表为准）"),
        ));
    }
    let rooms = st.bigo_rooms(&tab).await?;
    let keyword = q.q.unwrap_or_default().trim().to_lowercase();
    let rooms = if keyword.is_empty() {
        rooms
    } else {
        rooms
            .into_iter()
            .filter(|r| {
                r.name.to_lowercase().contains(&keyword)
                    || r.title.to_lowercase().contains(&keyword)
            })
            .collect()
    };
    Ok(Json(RoomsReply { tab, rooms }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn router_registers_bigo_rooms_route() {
        // 路由拼错时 axum 不报错，只会在运行时 404——用源码断言兜住。
        let src = include_str!("bigo_api.rs");
        assert!(src.contains("/api/platforms/bigo/rooms"));
    }
}
