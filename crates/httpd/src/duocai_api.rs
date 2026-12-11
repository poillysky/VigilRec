//! 多彩（duocai）平台的浏览端点。
//!
//! 多彩是独立平台：房间列表/详情借鲍鱼聚合网关（游客号），但登录 / JWT /
//! Agora 007e 签发 / 收流全部走多彩自己的 9875 协议（见 `adapters/duocai.rs`
//! 与 `adapters/duocai_agora.rs`），**不借鲍鱼会员**。
//!
//! 五个端点：
//! - `GET  /api/platforms/duocai/platforms`        子平台列表
//! - `GET  /api/platforms/duocai/rooms?plat=&q=`   子平台房间列表
//! - `GET  /api/platforms/duocai/state`            当前登录态（多彩自签身份）
//! - `POST /api/platforms/duocai/login`            多彩自己的游客登录一次
//! - `POST /api/platforms/duocai/guest`            多彩游客登录（同上）

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use vigilrec_sources::adapters::duocai::DuoCai;

use crate::app::AppState;
use crate::baoyu_api::RoomsQuery;
use crate::error::{ApiError, ApiResult};

/// 子平台列表响应（复用鲍鱼类型：多彩就是鲍鱼聚合平台里的 449 子平台）。
#[derive(Debug, Serialize)]
pub struct PlatformsReply {
    pub platforms: Vec<vigilrec_sources::adapters::baoyu::BaoyuSubPlatform>,
    pub member: bool,
}

/// 房间列表响应。
#[derive(Debug, Serialize)]
pub struct RoomsReply {
    pub plat: i64,
    pub rooms: Vec<vigilrec_sources::adapters::baoyu::BaoyuRoom>,
}

/// 登录态快照。
pub type DuocaiTokenState = vigilrec_sources::adapters::baoyu::TokenState;

/// 登录结果。
#[derive(Debug, Serialize)]
pub struct LoginReply {
    pub ok: bool,
    pub message: String,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/platforms/duocai/platforms", get(list_platforms))
        .route("/api/platforms/duocai/rooms", get(list_rooms))
        .route("/api/platforms/duocai/online", get(online))
        .route("/api/platforms/duocai/state", get(state))
        .route("/api/platforms/duocai/login", post(login))
        .route("/api/platforms/duocai/guest", post(guest_login))
}

/// 在线真值查询（`?ids=1,2,3`）：`f12==2`，供卡片定时刷新。
#[derive(Debug, Deserialize)]
struct OnlineQuery {
    ids: Option<String>,
}

#[derive(Debug, Serialize)]
struct OnlineReply {
    /// `real_room_id -> 是否在播`（BTreeMap 保证输出稳定，便于前端 diff）。
    online: std::collections::BTreeMap<i64, bool>,
}

async fn online(Query(q): Query<OnlineQuery>) -> ApiResult<Json<OnlineReply>> {
    let ids: Vec<i64> = q
        .ids
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .filter(|id| *id > 0)
        .take(200)
        .collect();
    let online = DuoCai::online_status(ids)
        .await
        .map_err(|e| ApiError::internal(format!("多彩在线刷新失败: {e}")))?;
    Ok(Json(OnlineReply {
        online: online.into_iter().collect(),
    }))
}

async fn list_platforms(State(st): State<Arc<AppState>>) -> ApiResult<Json<PlatformsReply>> {
    let member = st
        .config
        .store()
        .load_full()
        .platforms_cfg
        .get("duocai")
        .is_some_and(|c| !c.username.trim().is_empty() && !c.password.is_empty());
    let platforms = st.duocai_platforms().await?;
    Ok(Json(PlatformsReply { platforms, member }))
}

async fn list_rooms(
    State(st): State<Arc<AppState>>,
    Query(q): Query<RoomsQuery>,
) -> ApiResult<Json<RoomsReply>> {
    // plat=0 是伪子平台「全部（去重）」：六频道合并按 real_room_id 去重。
    let plat = q.plat.unwrap_or(0);
    if plat < 0 {
        return Err(ApiError::bad_request(
            "bad_request",
            "子平台 id 非法（?plat=6 或 ?plat=0 表示全部去重）",
        ));
    }
    let keyword = q.q.unwrap_or_default();
    let rooms = st.duocai_rooms(plat, &keyword).await?;
    // 封面自取 + 共享池：多彩封面是 `f20 → duocai-img://`（kiwi 7955 直连解密），
    // 这里把「主播名 → 多彩封面」写进名字索引，与鲍鱼列表写入的外站封面共用一张表；
    // 同名主播在两侧互相补图，本地已缓存的图直接命中，不产生外站请求。
    if st.covers.capture_rooms(&rooms, "duocai") > 0 {
        if let Err(e) = st.covers.persist_name_index(&st.state_dir) {
            tracing::warn!(error = %e, "封面名字索引落盘失败");
        }
    }
    Ok(Json(RoomsReply { plat, rooms }))
}

async fn state(State(st): State<Arc<AppState>>) -> ApiResult<Json<DuocaiTokenState>> {
    Ok(Json(st.duocai_token_state().await?))
}

async fn login(State(st): State<Arc<AppState>>) -> ApiResult<Json<LoginReply>> {
    let ok = st.duocai_login().await?;
    Ok(Json(LoginReply {
        ok,
        message: if ok {
            "登录成功，token 已缓存复用".to_string()
        } else {
            "登录未成功".to_string()
        },
    }))
}

async fn guest_login(State(st): State<Arc<AppState>>) -> ApiResult<Json<LoginReply>> {
    let ok = st.duocai_guest_login().await?;
    Ok(Json(LoginReply {
        ok,
        message: if ok {
            "游客登录成功，token 已缓存（30 分钟）".to_string()
        } else {
            "游客登录未成功".to_string()
        },
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn router_registers_duocai_routes() {
        let src = include_str!("duocai_api.rs");
        assert!(src.contains("/api/platforms/duocai/platforms"));
        assert!(src.contains("/api/platforms/duocai/rooms"));
        assert!(src.contains("/api/platforms/duocai/login"));
        assert!(src.contains("/api/platforms/duocai/guest"));
        assert!(src.contains("/api/platforms/duocai/state"));
    }
}
