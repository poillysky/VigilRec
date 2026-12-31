//! 视图 DTO 与快照投影（`docs/2-分层设计/16-L7接入层.md` §12.5、
//! `docs/1-架构/04-数据模型与API契约.md` §1、§3.7）。
//!
//! # 四个切片是「视图」，不是第二份真相
//!
//! 16§12.5 说「四个 JSON：settings / streamers / mouflon_keys / pipeline」，
//! 04§1 说「`app_state` 四份 JSON（rooms/platforms/settings/events）」。两份文档
//! 口径不一致，这里按**项目红线 4** 定夺：唯一配置文件是仓库根 `config.yml`，
//! 字段与旧 `refs/girlcams/app/config.yml` 1:1。
//!
//! 于是四个切片只能是 `config.yml`（+ 运行态 + 事件缓冲）的**只读投影**，
//! 给 `/api/app_state` 与 SSE 首帧用。若真把它们当独立存储，同一份「房间列表」
//! 会有两个写入口：用户改 `config.yml` 后 JSON 里还是旧的，下次启动谁赢取决于
//! 加载顺序——这正是「配置漂移」事故的成因。
//!
//! 需要改配置一律走 [`super::ConfigEditor`]：它改的是 `Config`，落盘由
//! `vigilrec_config::save`（原子写）负责，投影下次自然跟着变。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vigilrec_config::Config;

use crate::events::{BusEvent, EventBus};

/// 快照切片名（`app_state` 的四个键）。
pub const SLICE_ROOMS: &str = "rooms";
/// 平台切片名。
pub const SLICE_PLATFORMS: &str = "platforms";
/// 设置切片名。
pub const SLICE_SETTINGS: &str = "settings";
/// 事件切片名。
pub const SLICE_EVENTS: &str = "events";

/// 首帧快照里携带的事件条数上限。
///
/// 不能把所有缓冲都塞进首帧：SSE 首帧要在一个响应里推完，事件缓冲 1024 条
/// 在慢链路上会拖到浏览器超时。历史事件交给 `GET /api/events?after=`。
pub const SNAPSHOT_EVENT_LIMIT: usize = 50;

/// 前端可见的平台项（**不含任何凭据字段**）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlatformView {
    /// 平台 id。
    pub id: String,
    /// 是否启用。
    pub enabled: bool,
    /// 是否走代理。
    pub use_proxy: bool,
    /// 是否已配置凭据（**只给布尔，不给值**）。
    pub has_credential: bool,
    /// 偏好编码。
    pub preferred_codec: String,
}

impl PlatformView {
    /// 从配置构造；`has_credential` 判据是「用户名/密码/cookie 任一非空」，
    /// 或平台已通过协议登录写入身份选择（`extra.active_identity`，如多彩短信登录/游客登录）。
    pub fn from_config(id: &str, cfg: &vigilrec_config::PlatformConfig) -> Self {
        Self {
            id: id.to_string(),
            enabled: cfg.enabled,
            use_proxy: cfg.use_proxy,
            has_credential: !cfg.username.trim().is_empty()
                || !cfg.password.trim().is_empty()
                || !cfg.cookie.trim().is_empty()
                || cfg.active_identity().is_some(),
            preferred_codec: cfg.preferred_codec.clone(),
        }
    }
}

/// 前端可见的房间项（`config.yml` 的 `rooms[]` 原样 + 运行态另推）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomView {
    /// 平台。
    pub platform: String,
    /// 直播地址。
    pub url: String,
    /// 显示名。
    pub name: String,
    /// 是否启用（`None` 视为启用）。
    pub enabled: bool,
    /// 是否重要房间。
    pub important: bool,
    /// 域 Profile（空 = 内置 default）。
    pub profile: String,
}

impl RoomView {
    /// 从 `RoomConfig` 构造。
    pub fn from_config(cfg: &vigilrec_config::RoomConfig) -> Self {
        Self {
            platform: cfg.platform.clone(),
            url: cfg.url.clone(),
            name: cfg.name.clone(),
            enabled: cfg.is_enabled(),
            important: cfg.important,
            profile: cfg.profile.clone().unwrap_or_default(),
        }
    }
}

/// 首帧全量快照（SSE `snapshot` 事件的 `payload`，也是 `GET /api/app_state` 的响应）。
///
/// # 为什么这里不叫 `version`
///
/// 这份结构会同时出现在**两条通道**上：SSE 首帧的 `payload`，以及
/// `GET /api/app_state` 的响应体。两条通道的版本语义完全不同：
///
/// - SSE 帧外层 `VersionedFrame::version` 是**帧号**（`next_frame_version()`），
///   只用于前端丢弃过期帧；
/// - `PUT /api/config` 要回传的是**乐观锁号**（`config.version()`），不符就 409。
///
/// 早期版本这个字段叫 `version`，于是同一个名字在两条通道上装了两个数
/// （帧号 1565 vs 锁号 0）。前端只能存一个 `version` ref，SSE 首帧把锁号顶掉，
/// 用户点保存就必然 `config.version_conflict`——永远存不进去。
///
/// 现在字段名固定为 `config_version`，**无论从哪条通道来都只装乐观锁号**；
/// 帧号只出现在 SSE 帧外层，两者不再有机会混淆。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSnapshot {
    /// 房间列表。
    pub rooms: Vec<RoomView>,
    /// 平台列表。
    pub platforms: Vec<PlatformView>,
    /// 设置（**已脱敏**）。
    pub settings: Value,
    /// 最近事件。
    pub events: Vec<BusEvent>,
    /// 配置乐观锁号（`config.version()`）。写接口要原样回传这个数。
    pub config_version: u64,
}

/// 从 `Config` + 事件缓冲构造快照。
///
/// `config_version` 一律传 `config.version()`（乐观锁号），**不要**传帧号：
/// 帧号属于 SSE 外层包装，见 [`AppSnapshot`] 的说明。
///
/// `settings` 用 `cfg.masked()` 序列化——`/api/app_state` 与首帧都会到浏览器，
/// 未脱敏的 `agora.token` 会出现在 DevTools 的网络面板里，等于把凭据写到用户
/// 机器的磁盘缓存上（红线 5）。
pub fn build_snapshot(cfg: &Config, bus: Option<&EventBus>, config_version: u64) -> AppSnapshot {
    let mut platforms: Vec<PlatformView> = cfg
        .platforms_cfg
        .iter()
        .map(|(id, p)| PlatformView::from_config(id, p))
        .collect();
    platforms.sort_by(|a, b| a.id.cmp(&b.id));
    let rooms: Vec<RoomView> = cfg.rooms.iter().map(RoomView::from_config).collect();
    let settings = serde_json::to_value(cfg.masked()).unwrap_or(Value::Null);
    let events = bus
        .map(|b| b.recent(SNAPSHOT_EVENT_LIMIT))
        .unwrap_or_default();
    AppSnapshot {
        rooms,
        platforms,
        settings,
        events,
        config_version,
    }
}
