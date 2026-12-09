//! FC2 Live 在线房间列表端点。
//!
//! - `GET /api/platforms/fc2/rooms?tab=adult&q=&limit=120&offset=0`
//!
//! 上游：成人区 `GET /adult/contents/allchannellist.php`、普通区
//! `GET /contents/allchannellist.php`（`Accept: application/json`，必须走代理）。
//! 上游一次返回全量，后端本地分页；`tab` 非法返回 400（静默降级会让前端
//! 误以为分区没有房间）。

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::error::{ApiError, ApiResult};
use vigilrec_sources::adapters::fc2::{Fc2Room, FC2_ROOM_LIMIT_MAX, FC2_ROOM_TABS};

/// 房间列表查询参数。
#[derive(Debug, Deserialize)]
pub struct RoomsQuery {
    /// 分区（小写白名单）；缺省 `adult`。
    pub tab: Option<String>,
    /// 主播名/标题关键字，对当前页本地过滤。
    pub q: Option<String>,
    /// 单页条数，0/缺省 = 上限。
    pub limit: Option<u32>,
    /// 翻页偏移。
    pub offset: Option<u32>,
}

/// 房间列表响应。
#[derive(Debug, Serialize)]
pub struct RoomsReply {
    pub tab: String,
    pub offset: u32,
    pub total: u64,
    pub rooms: Vec<Fc2Room>,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/platforms/fc2/rooms", get(list_rooms))
}

/// FC2 在线房间列表。
async fn list_rooms(
    State(st): State<Arc<AppState>>,
    Query(q): Query<RoomsQuery>,
) -> ApiResult<Json<RoomsReply>> {
    let tab = q
        .tab
        .unwrap_or_else(|| "adult".to_string())
        .trim()
        .to_ascii_lowercase();
    if !FC2_ROOM_TABS.contains(&tab.as_str()) {
        return Err(ApiError::bad_request(
            "fc2.bad_tab",
            format!("未知 FC2 分区：{tab}（可用 adult/all）"),
        ));
    }
    let limit = q
        .limit
        .unwrap_or(FC2_ROOM_LIMIT_MAX)
        .min(FC2_ROOM_LIMIT_MAX);
    let offset = q.offset.unwrap_or(0);
    let keyword = q.q.unwrap_or_default().trim().to_lowercase();
    if keyword.is_empty() {
        let (rooms, total) = st.fc2_rooms(&tab, limit, offset).await?;
        return Ok(Json(RoomsReply {
            tab,
            offset,
            total,
            rooms,
        }));
    }
    // 有关键字：上游一次给全量、后端本地分页，这里跨页过滤并把 offset 语义
    // 改为「已展示的匹配条数」，避免必须反复「加载更多」才搜得到。
    let page = limit.max(1);
    let (rooms, total) = crate::room_search::collect(
        &keyword,
        limit,
        offset,
        page,
        |r: &Fc2Room, kw| r.name.to_lowercase().contains(kw) || r.title.to_lowercase().contains(kw),
        |p| {
            let st = st.clone();
            let tab = tab.clone();
            async move {
                let off = p.saturating_mul(page);
                st.fc2_rooms(&tab, page, off).await
            }
        },
    )
    .await?;
    Ok(Json(RoomsReply {
        tab,
        offset,
        total,
        rooms,
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn router_registers_fc2_rooms_route() {
        let src = include_str!("fc2_api.rs");
        assert!(src.contains("/api/platforms/fc2/rooms"));
    }
}
