//! 鲍鱼系 kiwi 链路：9875 登录/token，9648 多彩房间列表（Agora 子平台共用）。
//!
//! 真源：`refs/girlcams/app/internal/kiwi/*.go`（旧 Go 实现的 agora 部分）与
//! 参考项目 `go_ws_client.py`。
//! 流程：8003 引导取 session → 9875 登录 → 9648 列房间/签 token。

mod biz;
mod bootstrap;
pub mod cover;
mod crypto;
pub(crate) mod duocai_login;
pub(crate) mod duocai_room;
mod pb;
mod rabbit;
mod route;
mod signer;
mod ws;

pub use biz::{raw_biz_call, DEFAULT_TIMEOUT as BIZ_DEFAULT_TIMEOUT};
pub use duocai_login::{
    guest_login as duocai_guest_login, identity_from_jwt, login_body, login_mobile, login_probe,
    sms_vcode_send, DuocaiIdentity, APNS_CONST, DEVICE_UUID, DUOCAI_DEFAULT_UID,
};
pub use route::{ROUTE_ID_KIWI_CDN, ROUTE_ID_KIWI_GO, ROUTE_ID_LEGACY};
pub use signer::{identity_path, load_identity, sign_cached, Cred, Identity, Signer, APP_ID};
pub(crate) use ws::ENDPOINT_9648;

/// 运行时参数：环境变量优先、内置常量兜底。
///
/// `login_ver` / `version` / `agora_app_id` 属于「服务端版本门禁」类参数（App 升级会变），
/// 允许用环境变量覆盖而不用改代码；协议常量（AES key、route 盐、字段号）不在此列。
pub(crate) fn env_param(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// kiwi 链路错误。
#[derive(Debug, thiserror::Error)]
pub enum KiwiError {
    #[error("kiwi: {0}")]
    Msg(String),
    #[error("kiwi io: {0}")]
    Io(#[from] std::io::Error),
    #[error("kiwi json: {0}")]
    Json(#[from] serde_json::Error),
}

impl KiwiError {
    pub(crate) fn msg(s: impl Into<String>) -> Self {
        Self::Msg(s.into())
    }
}
