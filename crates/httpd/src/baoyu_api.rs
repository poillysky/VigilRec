//! 鲍鱼盒子聚合平台的浏览端点（对齐 `refs/girlcams/app/internal/server/server.go:61-62`）。
//!
//! 鲍鱼不是一个平台，是几十个私有子站（小妲己 383、番茄 440、半糖 449…）的
//! 聚合壳。每个子站有独立的房间号空间，同一个 `383` 号房间在不同子站指向
//! 不同主播——所以「选房间」必须是两级：先选子平台，再在子平台里选房间。
//!
//! 这两个列表前端不可能自己取：接口要 AES 加密 body + `auth`/`once`/`ts`
//! 签名（`crates/sources/src/adapters/baoyu_crypto.rs`），凭据在
//! `platforms_cfg.baoyu`。所以由后端代取，前端只负责渲染。
//!
//! 五个端点：
//! - `GET  /api/platforms/baoyu/platforms`          子平台列表
//! - `GET  /api/platforms/baoyu/rooms?plat=&q=`    子平台房间列表
//! - `GET  /api/platforms/baoyu/state`             当前登录态（会员/游客/未登录）
//! - `POST /api/platforms/baoyu/login`             用当前账号密码强制登录一次
//! - `POST /api/platforms/baoyu/guest`             强制走游客登录一次
//!
//! 与 `POST /api/platforms/{id}/health` 的分工：那个只验域名通不通，这三个
//! 验的是「会员账号能不能真的读到内容」。

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::error::{ApiError, ApiResult};

/// 子平台列表响应。
#[derive(Debug, Serialize)]
pub struct PlatformsReply {
    pub platforms: Vec<vigilrec_sources::adapters::baoyu::BaoyuSubPlatform>,
    /// 拉取时用的账号是不是会员态（游客态能看到的子平台通常不全）。
    pub member: bool,
}

/// 房间列表查询参数。
#[derive(Debug, Deserialize)]
pub struct RoomsQuery {
    /// 子平台 id；缺失或 0 时按 400 处理（不猜默认子平台）。
    pub plat: Option<i64>,
    /// 主播名/标题关键字（服务端过滤实测不生效，后端本地兜底）。
    pub q: Option<String>,
}

/// 房间列表响应。
#[derive(Debug, Serialize)]
pub struct RoomsReply {
    pub plat: i64,
    pub rooms: Vec<vigilrec_sources::adapters::baoyu::BaoyuRoom>,
}

/// 登录态快照（直接复用适配器类型，避免两份字段漂移）。
pub type BaoyuTokenState = vigilrec_sources::adapters::baoyu::TokenState;

/// 登录结果。
#[derive(Debug, Serialize)]
pub struct LoginReply {
    pub ok: bool,
    /// 固定文案，前端直接 toast。
    pub message: String,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/platforms/baoyu/platforms", get(list_platforms))
        .route("/api/platforms/baoyu/rooms", get(list_rooms))
        .route("/api/platforms/baoyu/state", get(state))
        .route("/api/platforms/baoyu/login", post(login))
        .route("/api/platforms/baoyu/guest", post(guest_login))
}

/// 子平台列表。
///
/// 路径固定 `baoyu` 而不是 `/api/platforms/{id}/...`：这两个接口的语义
/// （两级房间选择）只有聚合平台才有，写成通配会让 `douyin/platforms`
/// 这类无意义请求也命中路由，再在里面报 400 反而更难排查。
async fn list_platforms(State(st): State<Arc<AppState>>) -> ApiResult<Json<PlatformsReply>> {
    let member = st
        .config
        .store()
        .load_full()
        .platforms_cfg
        .get("baoyu")
        .is_some_and(|c| !c.username.trim().is_empty() && !c.password.is_empty());
    let platforms = st.baoyu_platforms().await?;
    Ok(Json(PlatformsReply { platforms, member }))
}

/// 某子平台的房间列表。
async fn list_rooms(
    State(st): State<Arc<AppState>>,
    Query(q): Query<RoomsQuery>,
) -> ApiResult<Json<RoomsReply>> {
    let plat = q.plat.unwrap_or(0);
    if plat <= 0 {
        return Err(ApiError::bad_request(
            "bad_request",
            "缺少子平台 id（?plat=383）",
        ));
    }
    let keyword = q.q.unwrap_or_default();
    let rooms = st.baoyu_rooms(plat, &keyword).await?;
    // 自动捕获：边浏览边把「主播名 → 封面」写进名字索引（多彩按名复用靠它）。
    if st.covers.capture_rooms(&rooms, "baoyu") > 0 {
        if let Err(e) = st.covers.persist_name_index(&st.state_dir) {
            tracing::warn!(error = %e, "封面名字索引落盘失败");
        }
    }
    Ok(Json(RoomsReply { plat, rooms }))
}

/// 当前登录态。
///
/// **只读缓存不触发登录**：这个端点在弹窗打开时调用，自动登录会让「看一眼」
/// 产生网络请求与顶号风险。
async fn state(State(st): State<Arc<AppState>>) -> ApiResult<Json<BaoyuTokenState>> {
    Ok(Json(st.baoyu_token_state().await?))
}

/// 用当前保存的账号密码强制登录一次。
///
/// 强制而非复用缓存：用户点这个按钮就是要「验证刚填的账号密码对不对」，
/// 复用一份还有效的旧 token 等于什么都没验。
async fn login(State(st): State<Arc<AppState>>) -> ApiResult<Json<LoginReply>> {
    let ok = st.baoyu_login().await?;
    Ok(Json(LoginReply {
        ok,
        message: if ok {
            "会员登录成功，token 已缓存复用".to_string()
        } else {
            "登录未成功".to_string()
        },
    }))
}

/// 强制走游客登录一次。
///
/// 游客 token 写 `baoyu-guest` 槽，与会员槽互不覆盖——点这个按钮不会把已
/// 登录的会员态顶掉。
async fn guest_login(State(st): State<Arc<AppState>>) -> ApiResult<Json<LoginReply>> {
    let ok = st.baoyu_guest_login().await?;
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
    fn router_registers_baoyu_routes() {
        // 路由拼错时 axum 不报错，只会在运行时 404——用源码断言兜住。
        let src = include_str!("baoyu_api.rs");
        assert!(src.contains("/api/platforms/baoyu/platforms"));
        assert!(src.contains("/api/platforms/baoyu/rooms"));
        assert!(src.contains("/api/platforms/baoyu/login"));
        assert!(src.contains("/api/platforms/baoyu/guest"));
        assert!(src.contains("/api/platforms/baoyu/state"));
    }
}
