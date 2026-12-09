//! 鲍鱼系 kiwi 9875 签名链路（半糖等 Agora 子平台共用）。
//!
//! 真源：`refs/girlcams/app/internal/kiwi/*.go`（旧 Go 实现的 agora 部分）。
//! 流程：8003 引导取 session → 9875 KCP/WS 登录 → `/stream/generate_agora_token`。

mod bootstrap;
mod crypto;
pub(crate) mod duocai_login;
mod pb;
mod rabbit;
mod signer;
mod ws;

pub use duocai_login::{
    guest_login as duocai_guest_login, DuocaiIdentity, APNS_CONST, DEVICE_UUID, DUOCAI_DEFAULT_UID,
};
pub use signer::{identity_path, load_identity, sign_cached, Cred, Identity, Signer, APP_ID};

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
