//! 可观测性指标编码层（`21-可观测性与Grafana` §2.3 的实现落点）。
//!
//! # 为什么单独一个 crate
//!
//! 两条观测面（内建 `/api/system`、`/api/stats` 与 Prometheus `/metrics`）**必须
//! 同源**：21§1 写明「两者数据源相同（都读运行态快照），口径必须一致」。若
//! `/api/stats` 在 `httpd` 里自己数一遍、`/metrics` 在别处再数一遍，两边对不上
//! 时运维会先怀疑录制坏了，而不是怀疑统计口径。
//!
//! 因此这里只做一件事：接收一个**运行态快照**（[`Snapshot`]），同时产出
//! - Prometheus text（[`Snapshot::prometheus`]）
//! - `/api/system` 与 `/api/stats` 的 JSON（[`Snapshot::system_json`] / [`Snapshot::stats_json`]）
//!
//! 依赖方向 `httpd → observe → config`，本 crate 不碰网络、不碰磁盘、不起线程，
//! 因此可以纯函数测试。
//!
//! # 指标命名
//!
//! 前缀 `vigilrec_`（对齐 bililive 的 `bgo_`）。指标清单见 21§2.1，新增指标必须
//! 先在文档登记再落到这里——`crates/config` 的 `PipelineMetrics` 只覆盖管道内部
//! 计数，**房间维度与磁盘维度的指标只能在这里拼**（它们来自运行态注册表，不是
//! 原子计数器）。

pub mod api;
pub mod prometheus;
pub mod room_state;
pub mod snapshot;

pub use api::{stats_json, system_json};
pub use prometheus::{escape_label, render, room_label, STATE_CODE};
pub use room_state::RoomState;
pub use snapshot::{
    DiskSample, ErrorCount, FallbackCount, LayerErrorCount, NotifyCount, RetryCount, RoomSample,
    Snapshot, DEFAULT_ROOM_LABEL_LEN, MAX_ROOM_LABEL_LEN,
};

/// 指标前缀（`21§2.1`）。
pub const METRIC_PREFIX: &str = "vigilrec_";
