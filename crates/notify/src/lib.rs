//! 通知与告警分发（`docs/2-分层设计/18-通知与告警分发.md`）。
//!
//! ## 定位
//!
//! 事件由各层产生（录制核心发 `record_start`/`record_stop`、磁盘发 `disk_low`、
//! 鉴权发 `cookie_invalid`…），本 crate 负责**统一分发**：过滤 → 去重 → 并发扇出
//! → 重试，同时把事件送进应用内通知中心。
//!
//! ## 为什么单独成 crate 而不是塞进 `state` 或 `httpd`
//!
//! - 放进 `state`：`state` 是最底层存储，让 redb 的 crate 依赖 `lettre` 只为发邮件
//!   会把「存储层能否编译」与「SMTP 库是否兼容」绑在一起。
//! - 放进 `httpd`：命令行与 ZMQ 前端（`vigilrec_config::command::Frontend`）也要发
//!   告警，而它们不经 HTTP 层。
//! - 独立 crate 后依赖方向是 `app → notify → net/config`，与 03§2 的
//!   `app → httpd/capture/agora/sources → post → …` 并列，不引入环。
//!
//! ## 三条通路不要混
//!
//! | 通路 | 归属 | 实现 |
//! |---|---|---|
//! | A 状态/告警通知 | 本 crate `Dispatcher` | 事件 → 外部渠道 + 应用内通知 |
//! | B 后处理 DAG 通知节点 | `vigilrec-post` 的 DAG 节点（外部二进制） | 成品信息 + 封面图 |
//! | C 应用内通知中心 | `vigilrec-httpd` 的 `EventBus` | SSE + 未读/分类 |
//!
//! B 复用本 crate 的渠道 HTTP 客户端形态，但调度归 DAG；C 的事件缓冲在 `httpd`，
//! 本 crate 通过 `Dispatcher` 的 `on_local` 回调把事件转交过去。

pub mod channel;
pub mod channels;
pub mod dispatch;
pub mod event;
pub mod hub;
pub mod mtproto;
pub mod mtproto_upload;
pub mod proxy_events;
pub mod upload;

pub use channel::{parse_extra, Channel, ChannelError, ChannelKind, ChannelSpec, ExtraParams};
pub use channels::{body, build as build_channel, kind_label, title, Client};
pub use dispatch::{
    default_pushable, delivery_key_of, memory_dispatcher, DispatchSnapshot, DispatchStats,
    DispatchVerdict, Dispatcher, EventSink, LocalSink, QUEUE_CAP, RETRY_DELAYS_MS, SEND_TIMEOUT,
};
pub use event::{AlertKind, Event, Level};
pub use hub::NotifyHub;
pub use mtproto_upload::{protocol_route, route_for_file, DirectUploadError, DirectUploader};
pub use proxy_events::{
    degrade_event, degrade_events, drift_event, is_urgent, kind_for_key, leg_label,
};
pub use upload::{
    discord_payload_with_attachment, exceeds_limit, human_bytes, make_boundary, mime_for,
    too_large, Attachment, FormBuilder, DISCORD_ATTACHMENT_LIMIT, DISCORD_JPEG_Q_END,
    DISCORD_JPEG_Q_START, TELEGRAM_BOT_LIMIT,
};
