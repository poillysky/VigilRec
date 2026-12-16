//! `AppState`、控制接缝与路由装配（`docs/2-分层设计/16-L7接入层.md` §12）。
//!
//! # 控制接缝
//!
//! 接入层不认识录制引擎，只认识 [`RoomControl`] / [`PostControl`] 两个 trait。
//! 依赖方向是 `app → httpd`（`docs/1-架构/03-目录结构.md` §2），若 `httpd` 直接持有
//! `capture::SessionRunner`，装配顺序就被焊死在 crate 图里——单测要拉起整套录制栈，
//! 而路由测试真正关心的只是「房间不存在时返 404」。
//!
//! 未接引擎时用 [`NoopControl`]，端点统一返 503 `unavailable`（**不是 500**）：
//! 500 会让前端以为后端崩了并弹重试，而这里只是「功能还没装好」。
//!
//! # 鉴权白名单
//!
//! `GET /api/info` 与 `/api/auth/*` 必须在鉴权层之外：前端要先知道 `api_version`
//! 才能决定用哪套协议，要先能登录才能拿到 token。把它们塞进受保护路由会让
//! 「启用鉴权后前端连版本号都读不到」——首次配置就锁死。
//!
//! # 文件组织（审计 C-01）
//!
//! 原单文件 3,416 行按职责拆开，**只移动不改变行为**：
//!
//! - [`types`]：协议常量与对外视图（probe 结果、运行态派生视图）
//! - [`registry`]：房间运行态注册表（内存态 + redb `rooms` 只读缓存）
//! - [`control`]：`RoomControl` / `PostControl` 控制接缝
//! - [`state`]：`AppState` 与注入/热重载入口
//! - [`reload`]：配置变更后的通知/代理/域水位热重载
//! - [`router`]：路由注册与鉴权分层
//! - [`mw`]：鉴权中间件与 token 提取
//! - [`handlers`]：按域拆分的处理器（system / config / auth / site / sse）

mod control;
mod handlers;
mod mw;
mod registry;
mod reload;
mod router;
mod state;
mod types;

#[cfg(test)]
mod router_tests;
#[cfg(test)]
mod tests;

pub use control::{NoopControl, PlatformOps, PostControl, RoomControl, RoomPrecheck};
pub use handlers::config::settings_ia;
pub use handlers::sse::{
    bus_frame, fs_change_frame, heartbeat_frame, no_content, platforms_frame, rooms_frame,
    settings_frame, snapshot_frame, status_name,
};
#[allow(unused_imports)]
pub(crate) use handlers::system::uptime_ms;
pub use mw::{require_auth, token_from_request};
pub use registry::{RoomMeta, RuntimeRegistry};
pub use reload::{reload_ech, reload_proxy};
pub use router::{build_router, DEFAULT_METRICS_PATH};
pub use state::{default_readiness, AppState};
pub use types::{
    AgoraSignTestResult, ErrorBriefView, ProbeResult, RecorderProgressView, RoomRuntimeView,
    StreamPlanTag, API_VERSION, PLATFORM_MATRIX_VERSION, SERVICE_NAME,
};
