//! 指标注册表 + Prometheus 文本导出（对齐 `docs/2-分层设计/17-横切基础设施.md` §13.5）。
//!
//! 设计取舍：
//!
//! - **pull 模型**（每次 `/metrics` 现算）而不是 push。录制器没有常驻的
//!   collector 进程，push 需要自己维护一个 exporter 端点与重试；pull 下
//!   指标就是一组 `AtomicU64`，读失败的可能性为零。
//! - **不加标签维度**（没有 `room=` / `platform=` label）。20 路 × 9 平台的
//!   笛卡尔积会把文本响应撑到几百 KB，而真正需要按房间下钻时看 `/api/rooms`
//!   的 runtime 更直接。per-actor 的明细放在 [`ActorMetrics`] 里，只在诊断
//!   日志里打，不进 `/metrics`。
//! - **直方图桶固定**：`SEGMENT_BUCKETS` 是 6 秒分片的经验分布，动态桶会让
//!   `_bucket` 序列在重启后不可比（Prometheus 的 `histogram_quantile` 要求
//!   同一指标各实例桶边界一致）。
//! - **`level` 分级开关**：DEBUG 级别下才累加逐分片明细，避免每分片一次
//!   `fetch_add` 在 20 路并发时变成缓存行争用热点。

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::{Mutex, RwLock};

/// 分片耗时直方图桶（毫秒）。
///
/// 6 秒分片正常应在 1000ms 内下完；超过 5000ms 说明 CDN 在限速，
/// 超过 30000ms 基本等于这一片要超时重试了。桶边界取到 60000 是为了让
/// 无穷桶之前还有一档，能区分「慢」与「卡死」。
pub const SEGMENT_BUCKETS: [u64; 7] = [500, 1_000, 2_000, 5_000, 15_000, 30_000, 60_000];

/// 告警键（与 `vigilrec_config::errcode::alert_key` 同集合，这里只列指标侧
/// 需要单独计数的三个磁盘态）。
pub const ALERT_DISK_LOW: &str = "disk_low";
pub const ALERT_DISK_OK: &str = "disk_ok";
pub const ALERT_DISK_ERROR: &str = "disk_error";

/// 诊断级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MetricsLevel {
    /// 只累加关键计数（默认）。
    Info,
    /// 额外累加逐分片明细。
    Debug,
}

impl MetricsLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            MetricsLevel::Info => "info",
            MetricsLevel::Debug => "debug",
        }
    }

    /// 是否累加逐分片明细。
    pub fn tracks_segments(self) -> bool {
        matches!(self, MetricsLevel::Debug)
    }
}

/// 直方图：固定桶 + 总和 + 计数。
#[derive(Debug, Default)]
pub struct Histogram {
    /// 每个桶的累计计数（**非累计**，导出时再累加）。
    buckets: [AtomicU64; SEGMENT_BUCKETS.len()],
    /// `+Inf` 桶。
    overflow: AtomicU64,
    sum: AtomicU64,
    count: AtomicU64,
}

impl Histogram {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一个观测值（毫秒）。
    pub fn observe(&self, value_ms: u64) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum.fetch_add(value_ms, Ordering::Relaxed);
        match SEGMENT_BUCKETS.iter().position(|b| value_ms <= *b) {
            Some(i) => {
                self.buckets[i].fetch_add(1, Ordering::Relaxed);
            }
            None => {
                self.overflow.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    pub fn sum(&self) -> u64 {
        self.sum.load(Ordering::Relaxed)
    }

    /// 累计桶计数（`le=bound` 的语义是「≤ 该边界」）。
    pub fn cumulative(&self) -> Vec<(u64, u64)> {
        let mut acc = 0u64;
        let mut out = Vec::with_capacity(SEGMENT_BUCKETS.len());
        for (i, b) in SEGMENT_BUCKETS.iter().enumerate() {
            acc += self.buckets[i].load(Ordering::Relaxed);
            out.push((*b, acc));
        }
        out
    }

    pub fn overflow(&self) -> u64 {
        self.overflow.load(Ordering::Relaxed)
    }

    /// 均值（无样本返 0）。
    pub fn mean(&self) -> f64 {
        let c = self.count();
        if c == 0 {
            0.0
        } else {
            self.sum() as f64 / c as f64
        }
    }

    /// 从直方图估算分位数（线性插值，桶内均匀假设）。
    ///
    /// 只能给近似值——这正是 Prometheus 用 `histogram_quantile` 做的事。
    /// 用途是「诊断日志里打一句 p95」，不是给告警阈值用。
    pub fn quantile(&self, q: f64) -> Option<f64> {
        let total = self.count();
        if total == 0 {
            return None;
        }
        let target = (q.clamp(0.0, 1.0) * total as f64).ceil() as u64;
        let mut prev_bound = 0u64;
        for (bound, cum) in self.cumulative() {
            if cum >= target {
                // 桶内线性插值。
                let prev_cum = {
                    let idx = SEGMENT_BUCKETS.iter().position(|b| *b == bound)?;
                    if idx == 0 {
                        0
                    } else {
                        self.cumulative()[idx - 1].1
                    }
                };
                let in_bucket = cum - prev_cum;
                if in_bucket == 0 {
                    return Some(bound as f64);
                }
                let frac = (target - prev_cum) as f64 / in_bucket as f64;
                return Some(prev_bound as f64 + frac * (bound - prev_bound) as f64);
            }
            prev_bound = bound;
        }
        // 落在 +Inf：给最后一个边界值（不编造更大数）。
        Some(*SEGMENT_BUCKETS.last()? as f64)
    }

    /// 重置（热重载/重启会话时用）。
    pub fn reset(&self) {
        for b in &self.buckets {
            b.store(0, Ordering::Relaxed);
        }
        self.overflow.store(0, Ordering::Relaxed);
        self.sum.store(0, Ordering::Relaxed);
        self.count.store(0, Ordering::Relaxed);
    }
}

/// 单个 actor（房间）的诊断明细。**不进 `/metrics`**，只进诊断日志。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActorMetrics {
    pub platform: String,
    pub room_id: String,
    pub segments_ok: u64,
    pub segments_failed: u64,
    pub bytes_written: u64,
    pub stalls: u64,
    pub last_round_ms: u64,
}

impl ActorMetrics {
    pub fn new(platform: impl Into<String>, room_id: impl Into<String>) -> Self {
        Self {
            platform: platform.into(),
            room_id: room_id.into(),
            segments_ok: 0,
            segments_failed: 0,
            bytes_written: 0,
            stalls: 0,
            last_round_ms: 0,
        }
    }

    /// 分片失败率（无样本返 0）。
    pub fn failure_rate(&self) -> f64 {
        let total = self.segments_ok + self.segments_failed;
        if total == 0 {
            0.0
        } else {
            self.segments_failed as f64 / total as f64
        }
    }

    /// 是否健康（失败率 < 10% 且无 stall）。
    pub fn is_healthy(&self) -> bool {
        self.failure_rate() < 0.10 && self.stalls == 0
    }
}

/// `vigilrec_layer_errors_total{layer,code,retryable}` 的一项。
///
/// 按层聚合的失败计数：故障发生时，运维第一眼要能回答「是哪一层」。
/// `layer` 用契约层的稳定字符串（`l1_sources` / `l3a_storage` / …）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerErrorMetric {
    pub layer: String,
    pub code: String,
    pub retryable: bool,
    pub count: u64,
}

/// 全局指标注册表。
#[derive(Debug)]
pub struct PipelineMetrics {
    active_rooms: AtomicU64,
    probe_total: AtomicU64,
    probe_latency_ms: AtomicU64,
    /// 探测队列当前深度（gauge，抓取时读最近一次写入值）。
    probe_queue_depth: AtomicU64,
    round_outcome_total: AtomicU64,
    bytes_written: AtomicU64,
    segment_retry_total: AtomicU64,
    stall_total: AtomicU64,
    token_refresh_total: AtomicU64,
    task_restart_total: AtomicU64,
    ffmpeg_fallback_total: AtomicU64,
    post_completed: AtomicU64,
    post_failed: AtomicU64,
    disk_alert_low: AtomicU64,
    disk_alert_ok: AtomicU64,
    disk_alert_error: AtomicU64,
    /// 分片耗时直方图（仅 `MetricsLevel::Debug` 累加）。
    segment_duration: Histogram,
    level: Mutex<MetricsLevel>,
    /// 是否已经告警过磁盘低（避免每轮采样都推一条通知）。
    disk_low_latched: AtomicBool,
    actors: Mutex<Vec<ActorMetrics>>,
    /// 按 `(layer, code, retryable)` 聚合的分层失败计数。
    layer_errors: Mutex<BTreeMap<(String, String, bool), u64>>,
}

impl PipelineMetrics {
    pub fn new() -> Self {
        Self {
            active_rooms: AtomicU64::new(0),
            probe_total: AtomicU64::new(0),
            probe_latency_ms: AtomicU64::new(0),
            probe_queue_depth: AtomicU64::new(0),
            round_outcome_total: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            segment_retry_total: AtomicU64::new(0),
            stall_total: AtomicU64::new(0),
            token_refresh_total: AtomicU64::new(0),
            task_restart_total: AtomicU64::new(0),
            ffmpeg_fallback_total: AtomicU64::new(0),
            post_completed: AtomicU64::new(0),
            post_failed: AtomicU64::new(0),
            disk_alert_low: AtomicU64::new(0),
            disk_alert_ok: AtomicU64::new(0),
            disk_alert_error: AtomicU64::new(0),
            segment_duration: Histogram::new(),
            level: Mutex::new(MetricsLevel::Info),
            disk_low_latched: AtomicBool::new(false),
            actors: Mutex::new(Vec::new()),
            layer_errors: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn level(&self) -> MetricsLevel {
        *self.level.lock()
    }

    pub fn set_level(&self, level: MetricsLevel) {
        *self.level.lock() = level;
    }

    // ---- 计数器 ----------------------------------------------------------

    /// 当前活跃房间数（+1）。调用方在房间进入 Recording 时调。
    pub fn room_started(&self) {
        self.active_rooms.fetch_add(1, Ordering::Relaxed);
    }

    /// 房间退出（饱和减，不会变负）。
    pub fn room_stopped(&self) {
        let _ = self
            .active_rooms
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
    }

    pub fn active_rooms(&self) -> u64 {
        self.active_rooms.load(Ordering::Relaxed)
    }

    pub fn record_probe(&self, latency_ms: u64) {
        self.probe_total.fetch_add(1, Ordering::Relaxed);
        self.probe_latency_ms
            .fetch_add(latency_ms, Ordering::Relaxed);
    }

    pub fn probe_total(&self) -> u64 {
        self.probe_total.load(Ordering::Relaxed)
    }

    /// 记录探测队列深度（编排层每轮写一次；gauge 语义，覆盖不累加）。
    pub fn record_probe_queue_depth(&self, depth: usize) {
        self.probe_queue_depth
            .store(u64::try_from(depth).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// 探测队列深度。
    pub fn probe_queue_depth(&self) -> u64 {
        self.probe_queue_depth.load(Ordering::Relaxed)
    }

    /// 平均探测延迟（无样本返 0）。
    pub fn probe_avg_ms(&self) -> f64 {
        let n = self.probe_total();
        if n == 0 {
            0.0
        } else {
            self.probe_latency_ms.load(Ordering::Relaxed) as f64 / n as f64
        }
    }

    pub fn record_round(&self) {
        self.round_outcome_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn round_total(&self) -> u64 {
        self.round_outcome_total.load(Ordering::Relaxed)
    }

    pub fn record_bytes(&self, bytes: u64) {
        self.bytes_written.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written.load(Ordering::Relaxed)
    }

    pub fn record_segment_retry(&self) {
        self.segment_retry_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn segment_retries(&self) -> u64 {
        self.segment_retry_total.load(Ordering::Relaxed)
    }

    pub fn record_stall(&self) {
        self.stall_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stalls(&self) -> u64 {
        self.stall_total.load(Ordering::Relaxed)
    }

    pub fn record_token_refresh(&self) {
        self.token_refresh_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn token_refreshes(&self) -> u64 {
        self.token_refresh_total.load(Ordering::Relaxed)
    }

    pub fn record_task_restart(&self) {
        self.task_restart_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn task_restarts(&self) -> u64 {
        self.task_restart_total.load(Ordering::Relaxed)
    }

    pub fn record_ffmpeg_fallback(&self) {
        self.ffmpeg_fallback_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn ffmpeg_fallbacks(&self) -> u64 {
        self.ffmpeg_fallback_total.load(Ordering::Relaxed)
    }

    pub fn record_post(&self, ok: bool) {
        if ok {
            self.post_completed.fetch_add(1, Ordering::Relaxed);
        } else {
            self.post_failed.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn post_completed(&self) -> u64 {
        self.post_completed.load(Ordering::Relaxed)
    }

    pub fn post_failed(&self) -> u64 {
        self.post_failed.load(Ordering::Relaxed)
    }

    /// 记录分片耗时。仅在 `Debug` 级别下进直方图。
    pub fn record_segment_duration(&self, ms: u64) {
        if self.level().tracks_segments() {
            self.segment_duration.observe(ms);
        }
    }

    pub fn segment_duration(&self) -> &Histogram {
        &self.segment_duration
    }

    /// 记录一次磁盘水位告警。
    ///
    /// **低水位去抖**：`low` 只在「从非低变低」时计数一次，否则每 30s 一轮
    /// 采样会让 `disk_alert_low` 线性增长，告警平台按「次数」聚合时会误判
    /// 成磁盘在反复抖动。
    pub fn record_disk_level(&self, low: bool) {
        if low {
            let was = self.disk_low_latched.swap(true, Ordering::Relaxed);
            if !was {
                self.disk_alert_low.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            let was = self.disk_low_latched.swap(false, Ordering::Relaxed);
            if was {
                self.disk_alert_ok.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn record_disk_error(&self) {
        self.disk_alert_error.fetch_add(1, Ordering::Relaxed);
    }

    pub fn disk_alert_counts(&self) -> (u64, u64, u64) {
        (
            self.disk_alert_low.load(Ordering::Relaxed),
            self.disk_alert_ok.load(Ordering::Relaxed),
            self.disk_alert_error.load(Ordering::Relaxed),
        )
    }

    /// 是否处于磁盘低水位（锁存态）。
    pub fn disk_low(&self) -> bool {
        self.disk_low_latched.load(Ordering::Relaxed)
    }

    // ---- 分层错误 --------------------------------------------------------

    /// 记录一次带层标签的失败。
    ///
    /// `layer` 传契约层的稳定字符串（见 `vigilrec_contract::Layer::as_str`）。
    /// 这里刻意不直接依赖 `vigilrec-contract`：`config` 是 Infra 共享内核，
    /// 保持零领域依赖，标签值由调用方给出即可。
    pub fn record_layer_error(&self, layer: &str, code: &str, retryable: bool) {
        let mut map = self.layer_errors.lock();
        *map.entry((layer.to_string(), code.to_string(), retryable))
            .or_insert(0) += 1;
    }

    /// 分层错误快照（按 `layer / code / retryable` 字典序稳定排序）。
    pub fn layer_errors(&self) -> Vec<LayerErrorMetric> {
        self.layer_errors
            .lock()
            .iter()
            .map(|((layer, code, retryable), count)| LayerErrorMetric {
                layer: layer.clone(),
                code: code.clone(),
                retryable: *retryable,
                count: *count,
            })
            .collect()
    }

    // ---- per-actor 明细 --------------------------------------------------

    /// 登记/更新一个房间的诊断明细。
    pub fn upsert_actor(&self, m: ActorMetrics) {
        let mut actors = self.actors.lock();
        match actors
            .iter_mut()
            .find(|a| a.room_id == m.room_id && a.platform == m.platform)
        {
            Some(slot) => *slot = m,
            None => actors.push(m),
        }
    }

    /// **双参** `forgetActor`（平台 + 房间）：只按房间删会在「同一房间换平台」
    /// 时留下孤儿条目，诊断日志里出现两条同名房间互相矛盾。
    pub fn forget_actor(&self, platform: &str, room_id: &str) -> bool {
        let mut actors = self.actors.lock();
        let before = actors.len();
        actors.retain(|a| !(a.platform == platform && a.room_id == room_id));
        actors.len() != before
    }

    pub fn actors(&self) -> Vec<ActorMetrics> {
        self.actors.lock().clone()
    }

    pub fn actor_count(&self) -> usize {
        self.actors.lock().len()
    }

    /// 诊断：不健康的 actor 列表（失败率 ≥ 10% 或有 stall）。
    pub fn unhealthy_actors(&self) -> Vec<ActorMetrics> {
        self.actors()
            .into_iter()
            .filter(|a| !a.is_healthy())
            .collect()
    }

    /// 打一行诊断日志（`/metrics` 之外的人工排查入口）。
    pub fn log_diagnosis(&self) {
        let bad = self.unhealthy_actors();
        if bad.is_empty() {
            tracing::debug!(
                active_rooms = self.active_rooms(),
                bytes = self.bytes_written(),
                "指标诊断：无异常房间"
            );
            return;
        }
        for a in bad {
            tracing::warn!(
                platform = %a.platform,
                room = %a.room_id,
                segments_ok = a.segments_ok,
                segments_failed = a.segments_failed,
                failure_rate = a.failure_rate(),
                stalls = a.stalls,
                last_round_ms = a.last_round_ms,
                "指标诊断：房间不健康"
            );
        }
    }

    // ---- 导出 ------------------------------------------------------------

    /// Prometheus 文本格式（`text/plain; version=0.0.4`）。
    pub fn render(&self) -> String {
        let mut s = String::with_capacity(2048);

        push_gauge(
            &mut s,
            "vigilrec_active_rooms",
            "当前正在录制的房间数",
            self.active_rooms(),
        );
        push_counter(
            &mut s,
            "vigilrec_probe_total",
            "探测总次数",
            self.probe_total(),
        );
        push_gauge(
            &mut s,
            "vigilrec_probe_latency_avg_ms",
            "平均探测延迟（毫秒，整数截断）",
            self.probe_avg_ms() as u64,
        );
        push_gauge(
            &mut s,
            "vigilrec_probe_queue_depth",
            "探测队列当前深度（持续增长说明预算/上游吞吐不足）",
            self.probe_queue_depth(),
        );
        push_counter(
            &mut s,
            "vigilrec_round_total",
            "取流轮次总数",
            self.round_total(),
        );
        push_counter(
            &mut s,
            "vigilrec_bytes_written_total",
            "已写入字节总数",
            self.bytes_written(),
        );
        push_counter(
            &mut s,
            "vigilrec_segment_retry_total",
            "分片重试总数",
            self.segment_retries(),
        );
        push_counter(
            &mut s,
            "vigilrec_stall_total",
            "卡死判定次数",
            self.stalls(),
        );
        push_counter(
            &mut s,
            "vigilrec_token_refresh_total",
            "凭据刷新次数",
            self.token_refreshes(),
        );
        push_counter(
            &mut s,
            "vigilrec_task_restart_total",
            "任务重启次数",
            self.task_restarts(),
        );
        push_counter(
            &mut s,
            "vigilrec_ffmpeg_fallback_total",
            "ffmpeg 兜底次数（零转码下异常升高说明源在转码）",
            self.ffmpeg_fallbacks(),
        );
        push_counter(
            &mut s,
            "vigilrec_post_completed_total",
            "后处理成功数",
            self.post_completed(),
        );
        push_counter(
            &mut s,
            "vigilrec_post_failed_total",
            "后处理失败数",
            self.post_failed(),
        );

        let (low, ok, err) = self.disk_alert_counts();
        push_counter(
            &mut s,
            &format!("vigilrec_alert_{ALERT_DISK_LOW}_total"),
            "磁盘低水位告警次数",
            low,
        );
        push_counter(
            &mut s,
            &format!("vigilrec_alert_{ALERT_DISK_OK}_total"),
            "磁盘恢复次数",
            ok,
        );
        push_counter(
            &mut s,
            &format!("vigilrec_alert_{ALERT_DISK_ERROR}_total"),
            "磁盘探测失败次数",
            err,
        );
        push_gauge(
            &mut s,
            "vigilrec_disk_low",
            "是否处于磁盘低水位（1=是）",
            u64::from(self.disk_low()),
        );

        // 分层错误：label 值是内部稳定字符串（层名 / 错误码），无需转义。
        let _ = writeln!(
            s,
            "# HELP vigilrec_layer_errors_total 按层/错误码累计的失败数"
        );
        let _ = writeln!(s, "# TYPE vigilrec_layer_errors_total counter");
        let layer_errors = self.layer_errors();
        if layer_errors.is_empty() {
            let _ = writeln!(
                s,
                "vigilrec_layer_errors_total{{layer=\"none\",code=\"none\",retryable=\"false\"}} 0"
            );
        } else {
            for e in &layer_errors {
                let _ = writeln!(
                    s,
                    "vigilrec_layer_errors_total{{layer=\"{}\",code=\"{}\",retryable=\"{}\"}} {}",
                    e.layer, e.code, e.retryable, e.count
                );
            }
        }

        // 直方图：三段固定序列（_bucket / _sum / _count）。
        let _ = writeln!(
            s,
            "# HELP vigilrec_segment_duration_ms 分片下载耗时（毫秒，仅 debug 级采集）"
        );
        let _ = writeln!(s, "# TYPE vigilrec_segment_duration_ms histogram");
        for (bound, cum) in self.segment_duration.cumulative() {
            let _ = writeln!(
                s,
                "vigilrec_segment_duration_ms_bucket{{le=\"{bound}\"}} {cum}"
            );
        }
        let _ = writeln!(
            s,
            "vigilrec_segment_duration_ms_bucket{{le=\"+Inf\"}} {}",
            self.segment_duration.count()
        );
        let _ = writeln!(
            s,
            "vigilrec_segment_duration_ms_sum {}",
            self.segment_duration.sum()
        );
        let _ = writeln!(
            s,
            "vigilrec_segment_duration_ms_count {}",
            self.segment_duration.count()
        );
        s
    }
}

/// 写一个 counter 指标（HELP + TYPE + 值）。
fn push_counter(s: &mut String, name: &str, help: &str, value: u64) {
    let _ = writeln!(s, "# HELP {name} {help}");
    let _ = writeln!(s, "# TYPE {name} counter");
    let _ = writeln!(s, "{name} {value}");
}

/// 写一个 gauge 指标（HELP + TYPE + 值）。
fn push_gauge(s: &mut String, name: &str, help: &str, value: u64) {
    let _ = writeln!(s, "# HELP {name} {help}");
    let _ = writeln!(s, "# TYPE {name} gauge");
    let _ = writeln!(s, "{name} {value}");
}

impl Default for PipelineMetrics {
    fn default() -> Self {
        Self::new()
    }
}

/// 进程级共享账本。
///
/// 录制链上有些组件（`AdapterCtx` / `HttpSegmentFetcher` / `PostService`）在
/// 构造时拿不到 `AppState`，但这些位置恰好是 stall / token 刷新 / 分片重试
/// 的语义源。装配层在 `Engine::new` 里用 [`set_global`] 把**与 HTTP 同一份**
/// 账本挂到这里，下游各层通过 [`global`] 累加，避免各 crate 私藏一本导致
/// `/metrics` 看到的全是 0。
static GLOBAL_METRICS: OnceLock<RwLock<Arc<PipelineMetrics>>> = OnceLock::new();

/// 取进程级账本；装配层尚未调用 [`set_global`] 时先给一个空账本兜底。
pub fn global() -> Arc<PipelineMetrics> {
    let slot = GLOBAL_METRICS.get_or_init(|| RwLock::new(Arc::new(PipelineMetrics::new())));
    let guard = slot.read();
    Arc::clone(&*guard)
}

/// 安装（或替换）进程级账本。重复调用以最后一次为准——测试里会反复装配引擎。
pub fn set_global(metrics: Arc<PipelineMetrics>) {
    let slot = GLOBAL_METRICS.get_or_init(|| RwLock::new(Arc::new(PipelineMetrics::new())));
    *slot.write() = metrics;
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn counters_start_at_zero() {
        let m = PipelineMetrics::new();
        assert_eq!(m.active_rooms(), 0);
        assert_eq!(m.probe_total(), 0);
        assert_eq!(m.bytes_written(), 0);
        assert_eq!(m.probe_avg_ms(), 0.0);
        assert_eq!(m.disk_alert_counts(), (0, 0, 0));
    }

    #[test]
    fn active_rooms_never_goes_negative() {
        let m = PipelineMetrics::new();
        m.room_stopped();
        m.room_stopped();
        assert_eq!(m.active_rooms(), 0);
        m.room_started();
        assert_eq!(m.active_rooms(), 1);
        m.room_stopped();
        assert_eq!(m.active_rooms(), 0);
    }

    #[test]
    fn probe_average_is_computed() {
        let m = PipelineMetrics::new();
        m.record_probe(100);
        m.record_probe(300);
        assert_eq!(m.probe_total(), 2);
        assert_eq!(m.probe_avg_ms(), 200.0);
    }

    #[test]
    fn segment_duration_only_recorded_in_debug() {
        let m = PipelineMetrics::new();
        assert_eq!(m.level(), MetricsLevel::Info);
        m.record_segment_duration(800);
        assert_eq!(m.segment_duration().count(), 0, "Info 级不该累加");

        m.set_level(MetricsLevel::Debug);
        m.record_segment_duration(800);
        m.record_segment_duration(250);
        assert_eq!(m.segment_duration().count(), 2);
    }

    #[test]
    fn histogram_buckets_are_cumulative() {
        let h = Histogram::new();
        h.observe(400); // <=500
        h.observe(900); // <=1000
        h.observe(900); // <=1000
        h.observe(70_000); // +Inf
        let cum = h.cumulative();
        assert_eq!(cum[0], (500, 1));
        assert_eq!(cum[1], (1_000, 3));
        assert_eq!(cum[6], (60_000, 3));
        assert_eq!(h.overflow(), 1);
        assert_eq!(h.count(), 4);
    }

    #[test]
    fn histogram_sum_and_mean() {
        let h = Histogram::new();
        h.observe(100);
        h.observe(300);
        assert_eq!(h.sum(), 400);
        assert_eq!(h.mean(), 200.0);
        assert_eq!(Histogram::new().mean(), 0.0);
    }

    #[test]
    fn histogram_quantile_interpolates() {
        let h = Histogram::new();
        for _ in 0..100 {
            h.observe(600); // 落在 (500,1000] 桶
        }
        let p95 = h.quantile(0.95).unwrap();
        assert!(
            (500.0..=1_000.0).contains(&p95),
            "p95={p95} 应落在 500~1000"
        );
        assert!(h.quantile(0.0).is_some());
        assert!(Histogram::new().quantile(0.5).is_none());
    }

    #[test]
    fn histogram_reset_clears_everything() {
        let h = Histogram::new();
        h.observe(1_000);
        h.observe(99_000);
        h.reset();
        assert_eq!(h.count(), 0);
        assert_eq!(h.sum(), 0);
        assert_eq!(h.overflow(), 0);
        assert!(h.cumulative().iter().all(|(_, c)| *c == 0));
    }

    #[test]
    fn disk_alert_is_latched_not_per_sample() {
        let m = PipelineMetrics::new();
        // 连续三次低水位只算一次告警。
        m.record_disk_level(true);
        m.record_disk_level(true);
        m.record_disk_level(true);
        assert_eq!(m.disk_alert_counts(), (1, 0, 0));
        assert!(m.disk_low());
        // 恢复一次。
        m.record_disk_level(false);
        assert_eq!(m.disk_alert_counts(), (1, 1, 0));
        assert!(!m.disk_low());
        // 再次变低 → 第二条告警。
        m.record_disk_level(true);
        assert_eq!(m.disk_alert_counts(), (2, 1, 0));
        m.record_disk_error();
        assert_eq!(m.disk_alert_counts(), (2, 1, 1));
    }

    #[test]
    fn actor_upsert_replaces_same_room() {
        let m = PipelineMetrics::new();
        let mut a = ActorMetrics::new("twitch", "r1");
        a.segments_ok = 3;
        m.upsert_actor(a);
        let mut b = ActorMetrics::new("twitch", "r1");
        b.segments_ok = 9;
        m.upsert_actor(b);
        assert_eq!(m.actor_count(), 1);
        assert_eq!(m.actors()[0].segments_ok, 9);
    }

    #[test]
    fn forget_actor_needs_both_keys() {
        let m = PipelineMetrics::new();
        m.upsert_actor(ActorMetrics::new("twitch", "r1"));
        m.upsert_actor(ActorMetrics::new("chzzk", "r1"));
        // 只给平台不匹配的房间号 → 删不到。
        assert!(!m.forget_actor("twitch", "r2"));
        assert_eq!(m.actor_count(), 2);
        assert!(m.forget_actor("twitch", "r1"));
        assert_eq!(m.actor_count(), 1);
        assert_eq!(m.actors()[0].platform, "chzzk");
    }

    #[test]
    fn actor_health_thresholds() {
        let mut a = ActorMetrics::new("twitch", "r1");
        a.segments_ok = 20;
        assert!(a.is_healthy());
        a.segments_failed = 1; // 1/21 ≈ 4.8%
        assert!(a.is_healthy());
        a.segments_failed = 5; // 5/25 = 20%
        assert!(!a.is_healthy());
        a.segments_failed = 0;
        a.stalls = 1;
        assert!(!a.is_healthy());
        // 无样本：失败率 0，但也不该被当成「完美」——这里判健康，
        // 由调用方决定「没跑过」是否要单独处理。
        assert_eq!(ActorMetrics::new("x", "y").failure_rate(), 0.0);
    }

    #[test]
    fn unhealthy_actors_are_filtered() {
        let m = PipelineMetrics::new();
        m.upsert_actor(ActorMetrics::new("twitch", "ok"));
        let mut bad = ActorMetrics::new("twitch", "bad");
        bad.segments_failed = 9;
        bad.segments_ok = 1;
        m.upsert_actor(bad);
        let un = m.unhealthy_actors();
        assert_eq!(un.len(), 1);
        assert_eq!(un[0].room_id, "bad");
    }

    #[test]
    fn render_contains_expected_series() {
        let m = PipelineMetrics::new();
        m.room_started();
        m.record_bytes(4096);
        m.record_probe(120);
        m.set_level(MetricsLevel::Debug);
        m.record_segment_duration(700);
        let text = m.render();

        assert!(text.contains("# TYPE vigilrec_active_rooms gauge"));
        assert!(text.contains("vigilrec_active_rooms 1"));
        assert!(text.contains("vigilrec_bytes_written_total 4096"));
        assert!(text.contains("vigilrec_probe_latency_avg_ms 120"));
        assert!(text.contains("# TYPE vigilrec_segment_duration_ms histogram"));
        assert!(text.contains("vigilrec_segment_duration_ms_bucket{le=\"1000\"} 1"));
        assert!(text.contains("vigilrec_segment_duration_ms_bucket{le=\"+Inf\"} 1"));
        assert!(text.contains("vigilrec_segment_duration_ms_count 1"));
        assert!(text.contains("vigilrec_alert_disk_low_total 0"));
        // 每个指标都要有 HELP/TYPE 行，否则 Prometheus 会当成无类型。
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            assert!(line.contains(' '), "格式错误：{line}");
        }
    }

    #[test]
    fn render_is_valid_after_disk_latch() {
        let m = PipelineMetrics::new();
        m.record_disk_level(true);
        let text = m.render();
        assert!(text.contains("vigilrec_disk_low 1"));
        assert!(text.contains("vigilrec_alert_disk_low_total 1"));
    }

    #[test]
    fn post_and_fallback_counters() {
        let m = PipelineMetrics::new();
        m.record_post(true);
        m.record_post(false);
        m.record_post(false);
        assert_eq!(m.post_completed(), 1);
        assert_eq!(m.post_failed(), 2);
        m.record_ffmpeg_fallback();
        assert_eq!(m.ffmpeg_fallbacks(), 1);
        m.record_task_restart();
        m.record_token_refresh();
        m.record_stall();
        m.record_segment_retry();
        m.record_round();
        assert_eq!(m.task_restarts(), 1);
        assert_eq!(m.token_refreshes(), 1);
        assert_eq!(m.stalls(), 1);
        assert_eq!(m.segment_retries(), 1);
        assert_eq!(m.round_total(), 1);
    }

    #[test]
    fn level_labels_are_stable() {
        assert_eq!(MetricsLevel::Info.as_str(), "info");
        assert_eq!(MetricsLevel::Debug.as_str(), "debug");
        assert!(!MetricsLevel::Info.tracks_segments());
        assert!(MetricsLevel::Debug.tracks_segments());
        assert!(MetricsLevel::Info < MetricsLevel::Debug);
    }

    #[test]
    fn bucket_boundaries_match_doc() {
        assert_eq!(
            SEGMENT_BUCKETS,
            [500, 1_000, 2_000, 5_000, 15_000, 30_000, 60_000]
        );
        // 桶必须严格递增，否则 cumulative() 会算错。
        for w in SEGMENT_BUCKETS.windows(2) {
            assert!(w[0] < w[1]);
        }
    }

    #[test]
    fn global_metrics_is_shared_and_replaceable() {
        let m = Arc::new(PipelineMetrics::new());
        set_global(m.clone());
        let fetched = global();
        fetched.record_segment_retry();
        assert_eq!(m.segment_retries(), 1, "global() 必须返回同一份账本");
        assert!(Arc::ptr_eq(&m, &fetched));

        // 装配层重新建引擎时允许换账本；旧账本不受影响。
        let next = Arc::new(PipelineMetrics::new());
        set_global(next.clone());
        global().record_token_refresh();
        assert_eq!(next.token_refreshes(), 1);
        assert_eq!(m.token_refreshes(), 0);
    }

    #[test]
    fn probe_queue_depth_is_a_gauge_not_a_counter() {
        let m = PipelineMetrics::new();
        assert_eq!(m.probe_queue_depth(), 0);
        m.record_probe_queue_depth(12);
        assert_eq!(m.probe_queue_depth(), 12);
        // gauge：再次写入覆盖而不是累加。
        m.record_probe_queue_depth(3);
        assert_eq!(m.probe_queue_depth(), 3);
        assert!(m.render().contains("vigilrec_probe_queue_depth 3"));
    }

    #[test]
    fn layer_errors_aggregate_by_layer_code_and_retryable() {
        let m = PipelineMetrics::new();
        m.record_layer_error("l2_protocol", "NET_TIMEOUT", true);
        m.record_layer_error("l2_protocol", "NET_TIMEOUT", true);
        m.record_layer_error("l3a_storage", "store_failed", true);
        m.record_layer_error("l4_post", "post_failed", true);
        m.record_layer_error("l3b_archive", "artifact_rejected", false);

        let got = m.layer_errors();
        assert_eq!(got.len(), 4);
        let timeout = got
            .iter()
            .find(|e| e.layer == "l2_protocol" && e.code == "NET_TIMEOUT")
            .unwrap();
        assert_eq!(timeout.count, 2);
        assert!(timeout.retryable);

        let text = m.render();
        assert!(text.contains(
            "vigilrec_layer_errors_total{layer=\"l2_protocol\",code=\"NET_TIMEOUT\",retryable=\"true\"} 2"
        ));
        assert!(text.contains(
            "vigilrec_layer_errors_total{layer=\"l3b_archive\",code=\"artifact_rejected\",retryable=\"false\"} 1"
        ));
    }

    #[test]
    fn empty_layer_errors_render_a_zero_sample() {
        let text = PipelineMetrics::new().render();
        assert!(text.contains(
            "vigilrec_layer_errors_total{layer=\"none\",code=\"none\",retryable=\"false\"} 0"
        ));
    }

    #[test]
    fn nine_wired_counters_all_render() {
        let m = PipelineMetrics::new();
        m.set_level(MetricsLevel::Debug);
        m.record_segment_retry();
        m.record_stall();
        m.record_token_refresh();
        m.record_task_restart();
        m.record_ffmpeg_fallback();
        m.record_segment_duration(700);
        m.record_disk_level(true);
        m.record_disk_error();
        let mut actor = ActorMetrics::new("baoyu", "r1");
        actor.stalls = 1;
        m.upsert_actor(actor);
        m.log_diagnosis();
        assert!(m.forget_actor("baoyu", "r1"));

        assert_eq!(m.segment_retries(), 1);
        assert_eq!(m.stalls(), 1);
        assert_eq!(m.token_refreshes(), 1);
        assert_eq!(m.task_restarts(), 1);
        assert_eq!(m.ffmpeg_fallbacks(), 1);
        assert_eq!(m.segment_duration().count(), 1);
        assert_eq!(m.disk_alert_counts(), (1, 0, 1));
        assert_eq!(m.actor_count(), 0);

        let text = m.render();
        for series in [
            "vigilrec_segment_retry_total",
            "vigilrec_stall_total",
            "vigilrec_token_refresh_total",
            "vigilrec_task_restart_total",
            "vigilrec_ffmpeg_fallback_total",
            "vigilrec_segment_duration_ms_count",
            "vigilrec_alert_disk_low_total",
            "vigilrec_alert_disk_error_total",
        ] {
            assert!(text.contains(series), "缺序列：{series}");
        }
    }
}
