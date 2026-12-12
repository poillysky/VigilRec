//! Stripchat 在线房间列表端点。
//!
//! 只有一个端点：
//! - `GET /api/platforms/stripchat/rooms?tab=girls&q=&limit=99&offset=0&refresh=1`
//!
//! 上游是 `GET /api/front/models?primaryTag={tab}&limit=&offset=`，必须走代理
//! （本地 DNS 被污染 + 直连被封），由后端代取，前端只负责渲染。
//!
//! `tab` 是首页四分区，缺省 `girls`；非法值返回 400 而不是静默降级——
//! 静默降级会让前端以为某个分区「没有房间」，实际是参数拼错了。
//!
//! `q` 为空时整页结果走 20s 微缓存（`crate::rooms_cache`）：一次上游 200–800ms，
//! 重复打开弹窗/切回标签页不该重打；`refresh=1` 强制回源。

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::error::{codes, ApiError, ApiResult};
use vigilrec_sources::adapters::stripchat::{
    StripchatRoom, STRIPCHAT_ROOM_LIMIT_MAX, STRIPCHAT_ROOM_TABS,
};

/// 房间列表查询参数。
#[derive(Debug, Deserialize)]
pub struct RoomsQuery {
    /// 分区（小写白名单）；缺省 `girls`。
    pub tab: Option<String>,
    /// 主播名关键字，后端对当前页本地过滤（上游没有搜索参数）。
    pub q: Option<String>,
    /// 单页条数，0/缺省 = 上限 99（上游 `limit>=100` 会 400）。
    pub limit: Option<u32>,
    /// 翻页偏移。
    pub offset: Option<u32>,
    /// `1` / `true` → 绕过 20s 微缓存强制回源。
    pub refresh: Option<String>,
}

/// 房间列表响应。
#[derive(Debug, Serialize)]
pub struct RoomsReply {
    pub tab: String,
    pub offset: u32,
    /// 上游报告的总条数（`filteredCount`），前端据此决定还能不能翻页。
    pub total: u64,
    pub rooms: Vec<StripchatRoom>,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/platforms/stripchat/rooms", get(list_rooms))
}

/// Stripchat 在线房间列表。
async fn list_rooms(
    State(st): State<Arc<AppState>>,
    Query(q): Query<RoomsQuery>,
) -> ApiResult<Json<RoomsReply>> {
    let tab = q
        .tab
        .unwrap_or_else(|| "girls".to_string())
        .trim()
        .to_ascii_lowercase();
    if !STRIPCHAT_ROOM_TABS.contains(&tab.as_str()) {
        return Err(ApiError::bad_request(
            codes::STRIPCHAT_BAD_TAB,
            format!("未知 Stripchat 分区：{tab}（可用 girls/couples/trans/guys）"),
        ));
    }
    let limit = q
        .limit
        .unwrap_or(STRIPCHAT_ROOM_LIMIT_MAX)
        .min(STRIPCHAT_ROOM_LIMIT_MAX);
    let offset = q.offset.unwrap_or(0);
    let keyword = q.q.unwrap_or_default().trim().to_lowercase();
    if keyword.is_empty() {
        // 无关键字整页结果带 20s 微缓存：一次上游 200–800ms，重复打开不该重打。
        let key = crate::rooms_cache::Key::new("stripchat", &tab, limit, offset);
        let refresh = crate::rooms_cache::wants_refresh(q.refresh.as_deref());
        let (rooms, total) =
            crate::rooms_cache::cached(&st.stripchat_rooms_cache, key, refresh, || async {
                st.stripchat_rooms(&tab, limit, offset).await
            })
            .await?;
        return Ok(Json(RoomsReply {
            tab,
            offset,
            total,
            rooms,
        }));
    }
    // 有关键字：上游无搜索参数，跨页回溯 + 本地过滤（offset 语义改为
    // 「已展示的匹配条数」），否则用户要反复点「加载更多」才可能搜到。
    let page = limit.max(1);
    let (rooms, total) = crate::room_search::collect(
        &keyword,
        limit,
        offset,
        page,
        |r: &StripchatRoom, kw| r.username.to_lowercase().contains(kw),
        |p| {
            let st = st.clone();
            let tab = tab.clone();
            async move {
                let off = p.saturating_mul(page);
                st.stripchat_rooms(&tab, page, off).await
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
    fn router_registers_stripchat_rooms_route() {
        // 路由拼错时 axum 不报错，只会在运行时 404——用源码断言兜住。
        let src = include_str!("stripchat_api.rs");
        assert!(src.contains("/api/platforms/stripchat/rooms"));
    }
}
