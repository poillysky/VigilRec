//! 鉴权中间件与 token 提取。

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::header;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::auth::extract_token;
use crate::error::{codes, ApiError};
use vigilrec_config::obs::now_wall_ms;

use super::state::AppState;

/// 鉴权中间件。
///
/// token 来源三选一：`Authorization: Bearer <t>`、`X-Auth-Token: <t>`、
/// `?token=<t>`。**必须支持 query**：浏览器的 `EventSource` 无法设置请求头，
/// 只认 header 会让「启用鉴权后 SSE 永远 401」——而 SSE 正是唯一的状态通道。
pub async fn require_auth(State(st): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let enabled = st.auth.lock().is_enabled();
    if !enabled {
        return next.run(req).await;
    }

    let token = token_from_request(&req);
    let Some(token) = token else {
        return ApiError::unauthorized(codes::AUTH_MISSING, "缺少访问令牌").into_response();
    };
    // 直播转发的只读豁免（docs/02 §3.1）：Rex 模块用 `relay.token` 拉直播间
    // 列表与封面，不开新的登录会话；只允许这两个只读路径，其余接口不认。
    if relay_read_token_allowed(&st, &req, &token) {
        return next.run(req).await;
    }
    let ip = peer_ip(&req);
    let now = i64::try_from(now_wall_ms()).unwrap_or(0);
    // 校验结果先取出来再 await：`parking_lot` 的守卫不是 `Send`，把它带过
    // `next.run(req).await` 会让整个中间件的 Future 变成非 `Send`，axum 直接
    // 拒绝这个 layer（报错只说「Service 未实现」，看不出真实原因）。
    let verdict = {
        let mut auth = st.auth.lock();
        auth.verify(&token, ip.as_deref().unwrap_or(""), now)
    };
    match verdict {
        Ok(_) => next.run(req).await,
        Err(e) => ApiError::from(e).into_response(),
    }
}

/// 转发令牌是否可用于本次只读请求。
fn relay_read_token_allowed(st: &AppState, req: &Request, token: &str) -> bool {
    if req.method() != axum::http::Method::GET && req.method() != axum::http::Method::HEAD {
        return false;
    }
    let path = req.uri().path();
    let allowed = path == "/api/relay/rooms"
        || path == "/api/cover"
        || path == "/api/platforms"
        || (path.starts_with("/api/platforms/")
            && (path.ends_with("/candidates")
                || path.ends_with("/add-options")
                || path.ends_with("/add-model")));
    if !allowed {
        return false;
    }
    let cfg = st.config.store().load_full();
    let relay_token = cfg.relay.token.trim();
    cfg.relay.enabled
        && !relay_token.is_empty()
        && crate::auth::constant_time_eq(relay_token.as_bytes(), token.as_bytes())
}

/// 从请求里取 token。
pub fn token_from_request(req: &Request) -> Option<String> {
    if let Some(t) = extract_token(
        req.headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
    ) {
        return Some(t);
    }
    if let Some(t) = req
        .headers()
        .get("x-auth-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(t.to_string());
    }
    req.uri().query().and_then(|q| {
        q.split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == "token")
            .map(|(_, v)| crate::fsguard::decode_path_param(v))
            .filter(|s| !s.is_empty())
    })
}

/// 取客户端 IP（socket 层对端地址）。
///
/// **只信 socket 层，不信 `X-Forwarded-For`**：本项目默认直接对外监听，
/// 没有可信反向代理；采信客户端自己写的头等于让攻击者用 `X-Forwarded-For: 127.0.0.1`
/// 绕过按 IP 的锁定计数。
pub(crate) fn peer_ip(req: &Request) -> Option<String> {
    req.extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip().to_string())
}
