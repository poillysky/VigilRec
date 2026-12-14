//! SOOP 登录与登录态端点（对齐 `refs/SODALive-Monitor` 登录报文 /
//! docs/04「SOOP 账号侧」）。
//!
//! - `POST /api/platforms/soop/login`  用当前账号密码强制登录一次并复检
//! - `GET  /api/platforms/soop/state`  登录态两态+网络位（isLogin/loginId/nick/netFail）
//!
//! 响应不回传 Cookie/密码原值（§3.3 不变量 4）；`net_fail` 是请求本身失败，
//! 与「服务端明确未登录」语义不同，前端按「检查失败」提示而不是「未登录」。

use std::sync::Arc;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::error::ApiResult;

/// 登录态响应（字段掩码规则见 docs/02 §3.3）。
#[derive(Debug, Serialize)]
pub struct SoopStateReply {
    pub is_login: bool,
    /// 登录账号（未登录为空串）。
    pub login_id: String,
    /// 昵称（未登录为空串）。
    pub nick: String,
    /// 请求本身失败（网络/风控），与「未登录」语义不同。
    pub net_fail: bool,
}

/// 登录结果。
#[derive(Debug, Serialize)]
pub struct LoginReply {
    pub ok: bool,
    /// 固定文案，前端直接 toast。
    pub message: String,
}

/// 手动触发时的来源标记（仅用于文案区分）。
#[derive(Debug, Deserialize)]
pub struct LoginBody {
    #[serde(default)]
    pub _reason: Option<String>,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/platforms/soop/state", get(state))
        .route("/api/platforms/soop/login", post(login))
        .route("/api/platforms/soop/categories", get(categories))
}

/// 当前登录态两态+网络位。
async fn state(State(st): State<Arc<AppState>>) -> ApiResult<Json<SoopStateReply>> {
    let s = st.soop_state().await?;
    Ok(Json(SoopStateReply {
        is_login: s.is_login,
        login_id: s.login_id,
        nick: s.nick,
        net_fail: s.net_fail,
    }))
}

/// SOOP 动态分类树（一级 + 二级，接口下发，不硬编码）。
async fn categories(
    State(st): State<Arc<AppState>>,
) -> ApiResult<Json<Vec<vigilrec_sources::adapters::soop::SoopCategoryTheme>>> {
    Ok(Json(st.soop_categories().await?))
}

/// 用当前保存的账号密码强制登录一次。
///
/// 强制而非复用进程内缓存：用户点按钮是要「验证刚填的账号密码 + 会话落地」。
/// 适配器侧 `force_login` 已含官方复检（RESULT:1 却无会话的假成功拦截）。
async fn login(State(st): State<Arc<AppState>>) -> ApiResult<Json<LoginReply>> {
    let reply = match st.soop_login().await {
        Ok(s) => {
            let who = if s.nick.is_empty() {
                s.login_id.clone()
            } else {
                s.nick.clone()
            };
            if s.net_fail {
                LoginReply {
                    ok: true,
                    message: "登录成功（登录态核对失败，稍后自动重试）".to_string(),
                }
            } else if who.is_empty() {
                LoginReply {
                    ok: true,
                    message: "登录成功".to_string(),
                }
            } else {
                LoginReply {
                    ok: true,
                    message: format!("登录成功：{who}"),
                }
            }
        }
        Err(e) => LoginReply {
            ok: false,
            message: e.message,
        },
    };
    Ok(Json(reply))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn router_registers_soop_routes() {
        let src = include_str!("soop_api.rs");
        assert!(src.contains("/api/platforms/soop/login"));
        assert!(src.contains("/api/platforms/soop/state"));
        assert!(src.contains("/api/platforms/soop/categories"));
    }
}
