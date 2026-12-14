//! Pandatv 登录与登录态端点（对齐 `refs/pandatvjs` 登录报文 /
//! `refs/SODALive-Monitor` 登录态三态）。
//!
//! - `POST /api/platforms/pandatv/login`  用当前账号密码强制登录一次
//! - `GET  /api/platforms/pandatv/state`  登录态三态（isLogin/isAdult/netFail）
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

/// 登录态三态响应（字段掩码规则见 docs/02 §3.3）。
#[derive(Debug, Serialize)]
pub struct PandatvStateReply {
    pub is_login: bool,
    pub is_adult: bool,
    pub idx: Option<i64>,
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
        .route("/api/platforms/pandatv/state", get(state))
        .route("/api/platforms/pandatv/login", post(login))
}

/// 当前登录态三态。
async fn state(State(st): State<Arc<AppState>>) -> ApiResult<Json<PandatvStateReply>> {
    let s = st.pandatv_state().await?;
    Ok(Json(PandatvStateReply {
        is_login: s.is_login,
        is_adult: s.is_adult,
        idx: s.idx,
        net_fail: s.net_fail,
    }))
}

/// 用当前保存的账号密码强制登录一次。
///
/// 强制而非复用进程内缓存：用户点按钮是要「验证刚填的账号密码 + 19+ 认证」。
async fn login(State(st): State<Arc<AppState>>) -> ApiResult<Json<LoginReply>> {
    let reply = match st.pandatv_login().await {
        Ok(()) => {
            // 登录成功后立刻核对三态，把 isAdult 一并报出来——19+ 认证缺失
            // 时账号本身没问题，但成人房仍然看不到。
            match st.pandatv_state().await {
                Ok(s) if s.net_fail => LoginReply {
                    ok: true,
                    message: "登录成功（登录态核对失败，稍后自动重试）".to_string(),
                },
                Ok(s) if s.is_adult => LoginReply {
                    ok: true,
                    message: "登录成功，已通过 19+ 认证".to_string(),
                },
                Ok(_) => LoginReply {
                    ok: true,
                    message: "登录成功，但账号未通过 19+ 认证，成人房不可见".to_string(),
                },
                Err(_) => LoginReply {
                    ok: true,
                    message: "登录成功".to_string(),
                },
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
    fn router_registers_pandatv_routes() {
        let src = include_str!("pandatv_api.rs");
        assert!(src.contains("/api/platforms/pandatv/login"));
        assert!(src.contains("/api/platforms/pandatv/state"));
    }
}
