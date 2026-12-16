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

/// 运行时参数：环境变量优先、内置常量兜底。
///
/// `login_ver` / `version` / `agora_app_id` 属于「服务端版本门禁」类参数（App 升级会变），
/// 允许用环境变量覆盖而不用改代码；协议常量（AES key、route 盐、字段号）不在此列。
/// 运行时 Kiwi 网关参数（由 `config.kiwi` 同步，鲍鱼/多彩共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiwiNet {
    pub host: String,
    pub port: u16,
    pub legacy_host: String,
    pub legacy_port: u16,
    pub bootstrap_host: String,
    pub bootstrap_port: u16,
}

impl Default for KiwiNet {
    fn default() -> Self {
        Self {
            host: vigilrec_config::model::KIWI_HOST_DEFAULT.to_string(),
            port: vigilrec_config::model::KIWI_PORT_DEFAULT,
            legacy_host: vigilrec_config::model::KIWI_LEGACY_HOST_DEFAULT.to_string(),
            legacy_port: vigilrec_config::model::KIWI_LEGACY_PORT_DEFAULT,
            bootstrap_host: vigilrec_config::model::KIWI_BOOTSTRAP_HOST_DEFAULT.to_string(),
            bootstrap_port: vigilrec_config::model::KIWI_BOOTSTRAP_PORT_DEFAULT,
        }
    }
}

impl KiwiNet {
    /// 从全局配置读取网关参数；空值/0 端口回落内置默认。
    pub fn from_config(cfg: &vigilrec_config::Config) -> Self {
        let d = Self::default();
        let pick = |v: &str, def: &str| {
            let s = v.trim();
            if s.is_empty() {
                def.to_string()
            } else {
                s.to_string()
            }
        };
        let pick_port = |p: u16, def: u16| if p == 0 { def } else { p };
        Self {
            host: pick(&cfg.kiwi.host, &d.host),
            port: pick_port(cfg.kiwi.port, d.port),
            legacy_host: pick(&cfg.kiwi.legacy_host, &d.legacy_host),
            legacy_port: pick_port(cfg.kiwi.legacy_port, d.legacy_port),
            bootstrap_host: pick(&cfg.kiwi.bootstrap_host, &d.bootstrap_host),
            bootstrap_port: pick_port(cfg.kiwi.bootstrap_port, d.bootstrap_port),
        }
    }
}

static NET: std::sync::OnceLock<std::sync::RwLock<KiwiNet>> = std::sync::OnceLock::new();

fn net_cell() -> &'static std::sync::RwLock<KiwiNet> {
    NET.get_or_init(|| std::sync::RwLock::new(KiwiNet::default()))
}

/// 取当前生效的 Kiwi 网关参数（读锁快照）。
pub(crate) fn net() -> KiwiNet {
    net_cell().read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// 更新运行期 Kiwi 网关参数（配置热更新/适配器入口同步调用）。
pub fn configure_net(net: KiwiNet) {
    let changed = {
        let mut g = net_cell().write().unwrap_or_else(|e| e.into_inner());
        if *g == net {
            false
        } else {
            *g = net;
            true
        }
    };
    if changed {
        bootstrap::reset_pool();
    }
}

/// 从配置同步 Kiwi 网关参数（配置加载/更新入口调用）。
pub fn sync_from_config(cfg: &vigilrec_config::Config) {
    configure_net(KiwiNet::from_config(cfg));
}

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
