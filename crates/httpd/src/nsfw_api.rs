//! 通用在线房间列表端点。
//!
//! - `GET /api/platforms/nsfw/rooms?platform=chaturbate&q=&limit=60&offset=0&refresh=1`
//!
//! 只有**已实测有列表接口**的平台会命中（见 `supports_room_list`）：
//! Chaturbate 走联盟 `onlinerooms` 全量接口、Cam4 走 `directoryCams` 分页接口。
//! 其它平台返回 400 而不是空列表——空列表会被前端误读成「当前没有人在播」。
//!
//! `q` 为空时整页结果走 3s 瞬时防抖（`crate::rooms_cache`）；语义缓存由 `ListCache` 负责，`refresh=1` 强制回源。

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::error::{codes, ApiError, ApiResult};
use vigilrec_sources::adapters::{supports_room_list, RoomSummary};

/// 房间列表查询参数。
#[derive(Debug, Deserialize)]
pub struct RoomsQuery {
    /// 平台 id（小写）；必填。
    pub platform: Option<String>,
    /// 主播名/标题关键字，对当前页本地过滤。
    pub q: Option<String>,
    /// 分类标签（能力矩阵 `room_tabs` 下发；缺省 `all`）。
    pub tab: Option<String>,
    /// 地区筛选（能力矩阵 `room_regions` 下发；空 = 全部地区）。
    pub region: Option<String>,
    /// 单页条数，缺省 60，上限 120。
    pub limit: Option<u32>,
    /// 翻页偏移。
    pub offset: Option<u32>,
    /// `1` / `true` → 绕过 3s 防抖并强制回源（默认刷新用）。
    pub refresh: Option<String>,
}

/// 房间列表响应。
#[derive(Debug, Serialize)]
pub struct RoomsReply {
    pub platform: String,
    pub tab: String,
    pub offset: u32,
    pub total: u64,
    pub rooms: Vec<RoomSummary>,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/platforms/nsfw/rooms", get(list_rooms))
}

async fn list_rooms(
    State(st): State<Arc<AppState>>,
    Query(q): Query<RoomsQuery>,
) -> ApiResult<Json<RoomsReply>> {
    let platform = q.platform.unwrap_or_default().trim().to_ascii_lowercase();
    if !supports_room_list(&platform) {
        return Err(ApiError::bad_request(
            codes::NSFW_NO_ROOM_LIST,
            format!("平台 {platform} 不提供在线房间列表"),
        ));
    }
    let limit = q.limit.unwrap_or(60).clamp(1, 120);
    let offset = q.offset.unwrap_or(0);
    let tab = q
        .tab
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "all".into());
    // 地区码保留原大小写：Cam4 的 `regional` 只认大写（小写会被上游忽略）。
    let region = q.region.map(|s| s.trim().to_string()).unwrap_or_default();
    let keyword = q.q.unwrap_or_default().trim().to_lowercase();
    if keyword.is_empty() {
        // 无关键字整页结果带 3s 瞬时防抖：重复打开/切回标签页不再打上游，
        // 上游报错不缓存（见 `rooms_cache`）。
        let key = crate::rooms_cache::Key::new(&platform, &tab, limit, offset)
            .with_variant(&format!("region={region}"));
        let refresh = crate::rooms_cache::wants_refresh(q.refresh.as_deref());
        let (rooms, total) =
            crate::rooms_cache::cached(&st.nsfw_rooms_cache, key, refresh, || async {
                st.nsfw_rooms(&platform, &tab, &region, limit, offset).await
            })
            .await?;
        return Ok(Json(RoomsReply {
            platform,
            tab,
            offset,
            total,
            rooms,
        }));
    }
    // 有关键字：上游无搜索参数，跨页回溯 + 本地过滤（offset 语义改为
    // 「已展示的匹配条数」），否则用户要反复「加载更多」才可能搜到。
    let page = limit.max(1);
    let (rooms, total) = crate::room_search::collect(
        &keyword,
        limit,
        offset,
        page,
        |r: &RoomSummary, kw| {
            r.name.to_lowercase().contains(kw) || r.title.to_lowercase().contains(kw)
        },
        |p| {
            let st = st.clone();
            let platform = platform.clone();
            let tab = tab.clone();
            let region = region.clone();
            async move {
                let off = p.saturating_mul(page);
                st.nsfw_rooms(&platform, &tab, &region, page, off).await
            }
        },
    )
    .await?;
    Ok(Json(RoomsReply {
        platform,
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
    fn router_registers_nsfw_rooms_route() {
        let src = include_str!("nsfw_api.rs");
        assert!(src.contains("/api/platforms/nsfw/rooms"));
    }

    #[test]
    fn only_verified_platforms_are_listable() {
        use vigilrec_sources::adapters::supports_room_list;
        assert!(supports_room_list("chaturbate"));
        assert!(supports_room_list("cam4"));
        assert!(supports_room_list("camsoda"));
        assert!(supports_room_list("amateurtv"));
        assert!(supports_room_list("pandatv"));
        assert!(!supports_room_list("fc2"));
    }
}
