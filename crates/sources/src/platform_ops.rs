//! 平台业务操作统一层（控制面唯一入口）。
//!
//! 把「列表/候选、动态选项、登录/游客/登录态」这些平台业务操作收口成泛型函数，
//! 入参是统一查询（[`CandidateQuery`] / source 名）与 [`AdapterCtx`]，出参是统一
//! DTO（[`CandidatePage`] / [`SelectorOption`] / [`AccountSnapshot`] / [`LoginOutcome`]）。
//!
//! 约定：
//! - **平台差异只出现在本文件**（L1 层内），上层 `httpd` / `app` 完全不认平台名；
//! - 平台协议与算法仍复用各适配器现有实现，这里只做分发与归一化；
//! - 新增平台时：在 `add_model` 声明能力，在本文件补分发分支（后续可演进为
//!   `RoomDirectory` / `AccountProvider` trait 实现）。

use serde::Serialize;

mod account;
mod candidates;
mod options;
mod precheck;

pub use account::{
    account_cookie_check, account_guest, account_login, account_login_code, account_new_device,
    account_sms_code, account_state,
};
pub use candidates::candidates;
pub use options::options;
pub use precheck::{precheck_room, PrecheckOutcome};

/// 统一登录态快照（替代各平台私有 state DTO）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct AccountSnapshot {
    /// 是否支持查询登录态（否则不触发网络）。
    pub state_supported: bool,
    /// 是否支持账号/凭据强制登录。
    pub login_supported: bool,
    /// 是否支持切换游客身份。
    pub guest_supported: bool,
    /// 前端是否需要展示 username/password 表单。
    pub credential_login: bool,
    pub is_login: bool,
    /// 归一态：`member` / `guest` / `user` / `none` / `unknown`。
    pub kind: String,
    /// 前端直接展示的中文文案。
    pub label: String,
    /// 附加信息（昵称/账号等）。
    pub detail: String,
    /// 已登录账号手机号（仅支持手机号登录的平台且持久身份记录了时非空）。
    pub mobile: String,
    /// 请求本身失败（检查失败，不等于未登录）。
    pub net_fail: bool,
    /// 会员到期时间原文（仅会员态且平台提供时非空）。
    pub member_expire_at: String,
    /// 会员剩余天数（0 = 非会员/未知）。
    pub member_days: i64,
    /// 是否 VIP（会员免次）。
    pub is_vip: bool,
    /// 剩余观影次数（服务端 `view_times`，非 VIP 时 = day_views - used_views）。
    pub view_times: i64,
}

/// 登录/游客操作结果。
#[derive(Debug, Clone, Default, Serialize)]
pub struct LoginOutcome {
    pub ok: bool,
    pub message: String,
}

/// 单个 Cookie 账号的校验/余额信息（不回传 Cookie 原值）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct CookieAccountInfo {
    pub index: usize,
    pub user_id: String,
    pub username: String,
    pub coins: i64,
    pub valid: bool,
    pub error: String,
}

/// Cookie 多账号校验结果。
#[derive(Debug, Clone, Default, Serialize)]
pub struct CookieCheckOutcome {
    pub ok: bool,
    pub message: String,
    pub accounts: Vec<CookieAccountInfo>,
}
