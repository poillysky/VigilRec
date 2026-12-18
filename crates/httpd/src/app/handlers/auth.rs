//! 鉴权处理器（状态 / 首次设密 / 登录 / 登出）。

use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::AuthError;
use crate::error::{codes, ApiError, ApiResult};
use crate::events::BusEvent;
use vigilrec_config::obs::now_wall_ms;

use super::super::mw::token_from_request;
use super::super::state::AppState;

// ------------------------------------------------------------------- auth

/// `GET /api/auth/status`
pub(crate) async fn auth_status(State(st): State<Arc<AppState>>) -> Json<Value> {
    let a = st.auth.lock();
    Json(json!({
        "enabled": a.is_enabled(),
        "needs_setup": a.needs_setup(),
        "has_password": a.has_password(),
        "session_count": a.session_count(),
        // 单账号用户名：登录页预填、用户管理页展示用（旧版迁移出默认 `admin`）。
        "username": a.username(),
    }))
}

/// `POST /api/auth/setup`：首次设置账号（**免登录**，仅在尚未设置密码时可用）。
///
/// 注意 `needs_setup` 要求 `enabled && password 为空`。默认 `disabled()` 起步的
/// 实例 `needs_setup()` 恒 false，setup 会被拒。但前端"设密码即启用"的交互是
/// 走的这条：disabled 时也应允许设置账号来启用。因此这里把放行条件放宽为
/// 「尚未设密码」（`!has_password()`），设置后 `set_credentials` 自动 enable。
#[derive(Debug, Deserialize)]
pub(crate) struct SetupBody {
    #[serde(default)]
    username: String,
    password: String,
}

pub(crate) async fn auth_setup(
    State(st): State<Arc<AppState>>,
    Json(body): Json<SetupBody>,
) -> ApiResult<Json<Value>> {
    let persist_path = st.secrets_dir.join("auth_pass");
    let username;
    {
        let mut a = st.auth.lock();
        if a.has_password() {
            return Err(ApiError::conflict(
                codes::AUTH_ALREADY_SETUP,
                "账号已设置，请走登录接口",
            ));
        }
        a.set_credentials(&body.username, &body.password)?;
        username = a.username().unwrap_or_default().to_string();
        // 落盘失败只告警不阻断：内存已启用，本次运行是安全的；重启退回 disabled
        // 属于可接受降级，由用户重设。但不能静默——打 warn。
        if let Err(e) = a.persist_to(&persist_path) {
            tracing::warn!(path = %persist_path.display(), error = %e, "访问凭据落盘失败");
        }
    }
    publish_auth_changed(&st);
    Ok(Json(json!({ "ok": true, "username": username })))
}

/// `POST /api/auth/credentials`：已登录态下修改用户名+密码（**需登录**）。
///
/// 改完会清空全部会话（含当前 token），调用方需用新凭据重新登录。
pub(crate) async fn auth_update_credentials(
    State(st): State<Arc<AppState>>,
    Json(body): Json<SetupBody>,
) -> ApiResult<Json<Value>> {
    let persist_path = st.secrets_dir.join("auth_pass");
    let username;
    {
        let mut a = st.auth.lock();
        a.set_credentials(&body.username, &body.password)?;
        username = a.username().unwrap_or_default().to_string();
        if let Err(e) = a.persist_to(&persist_path) {
            tracing::warn!(path = %persist_path.display(), error = %e, "访问凭据落盘失败");
        }
    }
    publish_auth_changed(&st);
    Ok(Json(json!({ "ok": true, "username": username })))
}

/// 凭据变更后发一条系统通知（复用 `auth.password_set` 事件）。
fn publish_auth_changed(st: &Arc<AppState>) {
    let mut bus = st.bus.lock();
    let _ = bus.publish_notifiable(
        BusEvent::new(
            crate::events::EventLevel::Warn,
            crate::events::NotifyCategory::System,
            "auth.password_set",
            i64::try_from(now_wall_ms()).unwrap_or(0),
        ),
        false,
        None,
        i64::try_from(now_wall_ms()).unwrap_or(0),
    );
}

/// `POST /api/auth/login`
#[derive(Debug, Deserialize)]
pub(crate) struct LoginBody {
    #[serde(default)]
    username: String,
    password: String,
}

pub(crate) async fn auth_login(
    State(st): State<Arc<AppState>>,
    ci: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Json(body): Json<LoginBody>,
) -> ApiResult<Json<Value>> {
    let now = i64::try_from(now_wall_ms()).unwrap_or(0);
    let ip = ci.map(|c| c.0 .0.ip().to_string());
    let token = generate_token();
    let mut a = st.auth.lock();
    // 用户名不符按「密码错误」处理，不区分具体是哪一项错，避免用户名枚举。
    if a.is_enabled() && !a.username_matches(&body.username) {
        return Err(ApiError::from(AuthError::BadPassword));
    }
    let session = a.login(&body.password, ip.as_deref().unwrap_or(""), &token, now)?;
    Ok(Json(json!({
        "token": session.token,
        "expires_ms": session.expires_ms,
        "expires_in_secs": session.remaining_secs(now),
    })))
}

/// `POST /api/auth/logout`
pub(crate) async fn auth_logout(State(st): State<Arc<AppState>>, req: Request) -> Json<Value> {
    let token = token_from_request(&req);
    let mut a = st.auth.lock();
    let removed = token.map(|t| a.logout(&t)).unwrap_or(false);
    Json(json!({ "ok": removed }))
}

/// 生成会话 token。
///
/// 用操作系统 CSPRNG（`getrandom`）取 24 字节（192 位熵）再转 48 hex，与会话
/// 8h 有效期匹配且长度对齐日志。早期版本用「系统时间 + 进程号 + 单调计数器」
/// 做 blake3 摘要——那些输入对攻击者部分可预测（进程号可从 `/proc` 读），
/// 熵不足。CSPRNG 失败时退回「时间+计数器」兜底（不 panic，token 只是暂时性
/// 弱化，绝不让登录直接崩）。
pub(crate) fn generate_token() -> String {
    let mut buf = [0u8; 24];
    if getrandom::getrandom(&mut buf).is_ok() {
        let mut s = String::with_capacity(48);
        for b in buf {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
        }
        return s;
    }
    // 兜底：CSPRNG 不可用的极端情况下，仍拼出唯一 token。
    use std::sync::atomic::AtomicU64;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let nanos = vigilrec_config::clock::wall_nanos();
    let seed = format!("{}:{}:{}:{}", std::process::id(), nanos, seq, now_wall_ms());
    let a = vigilrec_state::models::room_id_for(&seed);
    let b = vigilrec_state::models::room_id_for(&format!("{seed}:salt"));
    format!("{a}{b}")[..48].to_string()
}
