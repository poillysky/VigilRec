//! 鲍鱼系 kiwi 链路：8003 引导 → 节点池 gid67 → 登录/房间列表/token（Agora 子平台共用）。
//!
//! 真源：`refs/girlcams/app/internal/kiwi/*.go`（旧 Go 实现的 agora 部分）与
//! 参考项目 `go_ws_client.py`。
//! 流程：8003 引导取 session → 节点池 gid==67 节点（登录/WS）→ 列房间/签 token。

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
    account_login as duocai_account_login, apns_for as duocai_apns_for, device_at, device_by_apns,
    device_by_uuid, device_with_uuid as duocai_device_with_uuid, env_device_uuid,
    guest_login as duocai_guest_login, guest_login_for as duocai_guest_login_for,
    guest_login_with_uuid as duocai_guest_login_with_uuid, identity_from_jwt, identity_from_reply,
    login_body, login_mobile, login_probe, normalize_mobile, parse_login_reply, preferred_uuid,
    selected_device, sms_vcode_send, DuocaiDevice, DuocaiIdentity, DuocaiLoginReply, APNS_CONST,
    DEVICE_POOL, DEVICE_UUID, DUOCAI_DEFAULT_UID,
};
pub use route::{ROUTE_ID_KIWI_CDN, ROUTE_ID_KIWI_GO};
pub use signer::{
    identity_path, invalidate_cached, load_identity, sign_cached, Cred, Identity, Signer, APP_ID,
};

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

    /// 是否为「服务端明确拒绝当前身份」的错误（401/403 / LoginInit required /
    /// 未授权 / 身份失效）。
    ///
    /// 只有这类错误才允许触发重登换身份；超时、断连、业务码等瞬时失败一律不换
    /// （旧实现「任意失败就 relogin」会把一次网络抖动放大成换新游客身份）。
    pub(crate) fn is_identity_rejected(&self) -> bool {
        let msg = self.to_string().to_ascii_lowercase();
        const KEYS: [&str; 12] = [
            "code = 403",
            "code=403",
            "code = 401",
            "code=401",
            "forbidden",
            "unauthorized",
            "logininit",
            "未授权",
            "登录失效",
            "身份失效",
            "jwt",
            "token invalid",
        ];
        KEYS.iter().any(|k| msg.contains(k))
    }
}

#[cfg(test)]
mod tests {
    use super::KiwiError;

    #[test]
    fn identity_rejected_only_matches_explicit_server_denial() {
        // 服务端明确拒绝：403/401、Forbidden、Unauthorized、LoginInit required。
        assert!(
            KiwiError::msg(r#"多彩接口错误 {"error":"error: code = 403 reason = Forbidden"}"#)
                .is_identity_rejected()
        );
        assert!(KiwiError::msg("多彩接口错误 code=403 msg=Forbidden").is_identity_rejected());
        assert!(KiwiError::msg("LoginInit required").is_identity_rejected());
        assert!(KiwiError::msg("generate 返回 code=401 msg=Unauthorized").is_identity_rejected());
        // 瞬时失败（超时/断连/业务码）：不得触发重登换身份。
        assert!(!KiwiError::msg(
            "多彩 /room/get_info_by_ids 失败: kiwi: 未收到 /room/get_info_by_ids 的 WebSocket 响应"
        )
        .is_identity_rejected());
        assert!(
            !KiwiError::msg("多彩接口错误 code=323016 msg=获取房间列表失败 raw=0a20")
                .is_identity_rejected()
        );
        assert!(!KiwiError::msg("未收到 /login/init 的 WebSocket 响应").is_identity_rejected());
        assert!(!KiwiError::msg("WebSocket 握手超时").is_identity_rejected());
    }
}
