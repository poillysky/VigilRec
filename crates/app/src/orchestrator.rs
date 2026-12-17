//! L6 编排层接线：reconcile 循环。
//!
//! `crates/capture/src/orchestrator.rs` 与 `schedule.rs` 提供了全部**策略**（tick
//! 节拍、探测预算、冷却曲线、退避阶梯），但它们是纯计算模块，不认识引擎、不认识
//! 配置、也不会自己去探测。**谁来真正驱动这些策略**是本文档的事——没有它，守护
//! 进程启动后不会自动开录，只有 `POST /api/rooms/{id}/start` 才动。
//!
//! ## 为什么是「每房间到期时间」而不是「每轮全量扫」
//!
//! 500 个房间每 30 秒全量探测一次 = 每秒 16 次请求，开播高峰立刻撞上平台限流。
//! 所以每个房间各自记一个 `next_due`：本轮到期的才入队，探完按结果重算下一次。
//! 这样「刚下播的房间 20 秒后再看」「限流中的房间 180 秒后再看」「私有房 5 秒后
//! 再看」全部自然落地，不需要给每个房间起独立任务。
//!
//! ## 为什么唤醒间隔是 1 秒而 tick 是 30 秒
//!
//! `TickEngine` 的 30 秒是**统计与日志的轮次边界**（`ticks()`、`advance()` 用它
//! 计数），不是睡眠粒度。真按 30 秒睡，`recorder.interval`（默认 20 秒）永远等不
//! 到——最小可达间隔被睡眠本身钉死在 30 秒。1 秒唤醒的开销是一次 `Instant::now`
//! 比较，可以忽略。
//!
//! ## 不做什么
//!
//! - **不主动停录制**：`run_room` 在流结束时自己收尾，`stopline` 处理卡死。
//!   编排层看到「房间在录」就跳过，不猜它该不该停——猜错就是掐断一场正在进行的
//!   录制，而这是不可恢复的。
//! - **不统计假阴性**：`CoolDown::on_false_negative` 需要「在线却没录到」的判据，
//!   而唯一可靠判据是事后回看录像，代价远大于收益。只在探测失败时累加失败次数。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use vigilrec_capture::{
    BackoffLadder, CancelFlag, ConcurrencyLimits, ProbeBudget, ProbeClass, ProbeRequest, TickEngine,
};

use crate::schedule::{poll_interval_for, CoolDown, ScheduleMatrix, TimeSlot, SCHEDULE_MAX_SECS};
use vigilrec_config::profile::ResolvedProfile;
use vigilrec_config::Config;
use vigilrec_sources::LiveStatus;
use vigilrec_state::room_id_for;

use crate::engine::Engine;
use vigilrec_contract::{MediaEnd, Recovery, StreamEnd};

/// 调度器唤醒间隔（毫秒）。
pub const SCHEDULER_WAKE_MS: u64 = 1_000;

/// 探测请求最长排队时间（毫秒）。超龄即弃，下一轮重排。
///
/// 拿一条等了 30 秒的探测结果去决定「要不要开录」，决定依据已经过期；而它占着
/// 队列位置让新请求进不来。
pub const MAX_PROBE_WAIT_MS: u64 = 30_000;

/// 单次探测阶段总超时（毫秒）。
///
/// 适配器卡住（DNS/代理黑洞/TLS 握手悬挂）时，若不设上限，探测任务会一直
/// 持有 `ProbeBudget` 许可，最终把该平台并发名额耗尽——现象是「整个平台
/// 不再探测」，而不是「一个房间超时」。超时折成稳定错误码 `stage_timeout`，
/// 交给退避与平台熔断处理。
///
/// 30s = 房间探测 20s + 根域探活 8s + 余量。必须大于两者之和，否则慢超时
/// 场景下根域探活会被这层截断，退化成「一律报网络错误」。
pub const PROBE_STAGE_TIMEOUT_MS: u64 = 30_000;

/// 启动被并发上限挡下后的重试间隔（毫秒）。
///
/// 不能按常规间隔重排：一场录制结束到下一场开始之间通常只有几秒空档，等 20 秒
/// 会漏掉开播头几秒——而直播录制最贵的就是头几秒。
pub const START_RETRY_MS: i64 = 3_000;

/// 主播离线（进房成功但频道里没有任何发布者）后的重试冷却。
///
/// 半糖这类平台的 `real_room_id` 是静态频道号，主播下线后探测仍会报在播；
/// 不冷却就会每轮 reconcile 都开一次录制、15 秒后失败，日志被刷满。
const OFFLINE_RETRY_MS: i64 = 5 * 60 * 1000;

/// `not_found` 进入终态（摘队）前需要的连续命中次数。
///
/// 对齐 docs/04 §2.1：单次上游抽风不能把房间永久摘掉，且两次确认之间至少间隔
/// `NotFound::backoff()`（300s），满足「≥10s」的硬口径。
pub const NOT_FOUND_CONFIRMATIONS: u32 = 2;

/// 终态房间的自动复探周期（毫秒）。
///
/// 摘队不能是永久黑名单：主播可能重建同名账号。24h 复探一次成本可忽略，
/// 又能让「账号恢复」自愈；复探命中会重新走两次确认，不会一次抽风就再次摘队。
pub const TERMINAL_RECHECK_MS: i64 = 24 * 60 * 60 * 1_000;

/// 代理降级告警的聚合窗口（毫秒）：同腿同原因在窗口内只发一条。
///
/// 之前一次失败一条事件，坏代理会让前端每十几秒弹一次「代理质量下降」；
/// 聚合后窗口内只保留第一条，其余计入日志的 `suppressed`。
/// 同一腿同原因的降级事件聚合窗口（毫秒）。
///
/// 必须大于探测轮询间隔：一轮探测在拥塞时约 70 秒才跑完，窗口若只有 60 秒，
/// 每条都刚好落在窗口外，等于没去抖（线上表现为每 70 秒刷一条「代理不可用」）。
/// 5 分钟既能压住刷屏，又能在故障持续时仍有可见性；`net` 层的连续失败阈值
/// （`DEGRADE_STREAK_THRESHOLD`）负责挡掉单次抖动。
pub const PROXY_DEGRADE_DEDUPE_MS: i64 = 300_000;

/// 上游解析连续失败后的退避：第 2 次 60s，之后翻倍，封顶 5 分钟。
///
/// 「平台列表说在线、detail 却一直非 200」时，房间不可播但也不是程序故障；
/// 不背压就会每轮 reconcile 重开一次、日志刷满，还白打上游接口。
fn upstream_backoff_ms(streak: u32) -> i64 {
    let n = streak.saturating_sub(2).min(3);
    (60_000_i64 << n).min(OFFLINE_RETRY_MS)
}

/// 启动重试退避上限（毫秒）：连续失败再多次也不超过 5 分钟。
///
/// 固定 3 秒重排会让一个持续失败的房间几分钟内堆出几十次无效启动/探测；封顶后
/// 持久化故障（平台未知、磁盘满）真正退到后台，仍保留恢复后的自愈机会。
pub const START_RETRY_MAX_MS: i64 = 5 * 60 * 1_000;

/// 房间已从配置里删掉但录制任务还在时，占用的平台槽位归到这个桶。
const UNKNOWN_PLATFORM: &str = "unknown";

/// 探测失败（网络错误、上游 5xx）后的重试间隔（毫秒）。
pub const ERROR_RETRY_MS: i64 = 10_000;

/// 凭据/登录失效（cookie_invalid）后的长暂停（毫秒）。
///
/// 对齐参考 `PAUSE_COOKIE`：token 被顶掉/过期时高频探测只会加重风控、
/// 且短时间内不会自愈，故长暂停后自动重探（不是永久停）。
pub const PAUSE_COOKIE_MS: i64 = 10 * 60 * 1_000;

/// 永久异常（上游 5xx/403 封禁/平台未知等）后的长暂停（毫秒）。
///
/// 对齐参考 `PAUSE_PERMANENT`：这类同一输入重试一万次也一样，退短了等于空转，
/// 退长一点把频率压下去，仍保留恢复后的自愈机会。
pub const PAUSE_PERMANENT_MS: i64 = 5 * 60 * 1_000;

/// 归一化后的「探测/启动失败」处理策略（对齐参考 capture `classify` → `Policy`）。
///
/// 参考把 `ActorError` 分类成 Offline/Retry/Pause/Stop 四态；VigilRec 的
/// engine 用 [`StreamEnd::recovery`] 把同样的语义**在产生点**给定，编排层只做
/// 一对一映射——这里不再有「按错误码字符串分支」的判定表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrPolicy {
    /// 退避后按 `ERROR_RETRY_MS` 重试（网络抖动、上游瞬时错误）。
    Retry,
    /// 限流：按上游 `retry_after`（秒）精确退避；无则用 `ERROR_RETRY_MS`。
    RetryAfter(u64),
    /// 凭据失效：长暂停后自动重探（`PAUSE_COOKIE_MS`）。
    PauseCookie,
    /// 永久异常：长暂停后自动重探（`PAUSE_PERMANENT_MS`）。
    PausePermanent,
    /// 解密材料损坏：本场停止（不空转）。
    Stop,
}

/// 把 engine 给出的恢复策略映射成调度动作。
///
/// 判据只有 [`StreamEnd::recovery`] 一个字段：函数体内**没有任何字符串比较**
/// （错在哪一层、该退多快，都由产生点当场表态）。
pub fn classify_start_error(end: &StreamEnd) -> ErrPolicy {
    match end.recovery {
        Recovery::Retry => ErrPolicy::Retry,
        Recovery::RetryAfter(secs) => ErrPolicy::RetryAfter(secs),
        Recovery::PauseAuth => ErrPolicy::PauseCookie,
        Recovery::PausePermanent => ErrPolicy::PausePermanent,
        Recovery::Stop => ErrPolicy::Stop,
    }
}

/// 开播预测的回看窗口（小时）：问「未来两小时内会不会开播」。
///
/// 2 小时而不是 1 小时：常规探测间隔本来就有 20~60 秒量级，窗口太窄时
/// 「概率高」只覆盖最近一小段，提前加密探测的收益抵不过多打的请求。
pub const LEARNING_LOOKAHEAD_HOURS: u8 = 2;
/// 冷热分层扫描节拍（毫秒）。
///
/// 1 小时一次：`hot_days` 是「天」级粒度，扫得更勤只会反复算同一批候选
/// （每轮都要 `list_artifacts` + 逐条 `exists`，成品上万时是纯浪费）。
pub const TIER_INTERVAL_MS: i64 = 60 * 60 * 1_000;
/// 冷热分层 boot 后首次延迟（毫秒）。
///
/// 比训练节拍晚得多：启动瞬间录制/探测正在抢磁盘，此时搬大文件会把
/// 首次录制的写入拖慢；而且刚启动时热区里通常没有「已经放了 N 天」的片子。
pub const TIER_FIRST_DELAY_MS: i64 = 5 * 60 * 1_000;

/// 预测模型首训延迟：boot 后等这么久再训第一次。
///
/// 不等启动那一刻就训，是因为刚启动时样本库可能正在被上一次进程的
/// `.jsonl` 加载填满，而训练要遍历全部样本（最多 8 万条）；错开 15 秒
/// 让探测与录制先跑起来，训练才不会和首轮 reconcile 抢 CPU。
pub const TRAIN_FIRST_DELAY_MS: i64 = 15_000;

/// 预测模型训练间隔（30 分钟）。
///
/// 样本增长很慢（每场录制一条 CDN 样本、每次开播三条 schedule 样本），
/// 训得再勤也不会有新信息，反而每轮都要遍历上万条样本做 36×4 棵树的分裂。
pub const TRAIN_INTERVAL_MS: i64 = 30 * 60 * 1_000;

// ---- 平台熔断 ----------------------------------------------------------
//
// 单个平台的风控/故障会连续打回探测。没有平台级熔断时，几十个房间会按
// 各自的退避节奏轮流撞同一堵墙，既加重风控又白耗探测预算。这里用**常量**
// 而不是新配置字段（`config.yml` 与旧实现 1:1，不许加字段）。

/// 连续失败多少次后打开平台熔断。
pub const BREAKER_FAIL_THRESHOLD: u32 = 5;
/// 熔断冷却时长（毫秒）：冷却结束后只放行一个半开探针。
pub const BREAKER_OPEN_MS: i64 = 60_000;
/// 熔断冷却上限（毫秒）：连续半开失败按 2 倍递增至此。
pub const BREAKER_MAX_OPEN_MS: i64 = 300_000;
/// 触发平台熔断所需的最少失败房间数（单房间故障走房间级退避，不连坐平台）。
pub const BREAKER_MIN_ROOMS: usize = 2;
/// 同一房间同一告警键的推送去重窗口（毫秒）。
pub const ALERT_DEDUPE_MS: i64 = 30 * 60 * 1_000;
/// 告警去重表条目的最大保留时长（毫秒）。
const ALERT_DEDUPE_KEEP_MS: i64 = 24 * 60 * 60 * 1_000;
/// 探测错误退避上限（毫秒）。
pub const ERROR_RETRY_MAX_MS: i64 = 5 * 60 * 1_000;

/// 探测错误退避：`ERROR_RETRY_MS` 起步按连续失败次数翻倍，封顶 5 分钟；
/// 若房间处于高错误率降载态，再取降载间隔（300s 级）。
pub fn probe_retry_delay_ms(consecutive_failures: u32, degraded_secs: Option<u64>) -> i64 {
    let shifts = consecutive_failures.saturating_sub(1).min(20);
    let exp = ERROR_RETRY_MS
        .saturating_mul(1_i64 << shifts)
        .min(ERROR_RETRY_MAX_MS);
    let degraded_ms = degraded_secs
        .and_then(|s| i64::try_from(s).ok())
        .and_then(|s| s.checked_mul(1_000))
        .unwrap_or(0);
    exp.max(degraded_ms)
}

/// 给跨层阶段加总超时；超时折成稳定错误码 `stage_timeout`。
///
/// 只包 `Result<_, StreamEnd>`：这是 engine 边界的统一形状，超时后上游退避/
/// 熔断逻辑无需知道具体是哪一段卡住。
async fn stage_timeout<T, F>(timeout_ms: u64, fut: F) -> Result<T, StreamEnd>
where
    F: std::future::Future<Output = Result<T, StreamEnd>>,
{
    match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), fut).await {
        Ok(result) => result,
        // 超时不是任何真实业务错误：归兜底层（不可重试、`unclassified`），
        // 恢复策略保持「退避重试」，与旧行为一致。
        Err(_) => Err(StreamEnd::infra(
            MediaEnd::Transient,
            "stage_timeout",
            format!("阶段超时（{timeout_ms}ms）"),
        )),
    }
}

/// 平台熔断状态机。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BreakerState {
    /// 正常放行。
    Closed,
    /// 熔断中，`until_ms` 前不放行。
    Open { until_ms: i64 },
    /// 半开：只放行一个探针探测恢复情况。
    HalfOpen { since_ms: i64 },
}

/// 平台级熔断器。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlatformBreaker {
    state: BreakerState,
    consecutive_failures: u32,
    /// 本轮连续失败中涉及的房间集合：单房间故障不允许拉整个平台陪葬。
    failing_rooms: BTreeSet<String>,
    /// 同一次熔断周期内的半开失败次数（决定冷却递增）。
    reopens: u32,
    /// 当前冷却时长（毫秒），半开失败后翻倍。
    cooldown_ms: i64,
}

impl Default for PlatformBreaker {
    fn default() -> Self {
        Self {
            state: BreakerState::Closed,
            consecutive_failures: 0,
            failing_rooms: BTreeSet::new(),
            reopens: 0,
            cooldown_ms: BREAKER_OPEN_MS,
        }
    }
}

impl PlatformBreaker {
    /// 本次是否允许探测。`true` 时调用方必须消费一次结果（成功/失败）。
    fn allow(&mut self, now: i64) -> bool {
        match self.state {
            BreakerState::Closed => true,
            BreakerState::Open { until_ms } => {
                if now >= until_ms {
                    // 冷却结束：进入半开，放行一个探针。
                    self.state = BreakerState::HalfOpen { since_ms: now };
                    true
                } else {
                    false
                }
            }
            BreakerState::HalfOpen { since_ms } => {
                // 半开探针可能因预算排不上/任务丢失而迟迟无结果。超过一个冷却
                // 周期就再放行一次，避免熔断器永久卡死。
                if now.saturating_sub(since_ms) >= self.cooldown_ms {
                    self.state = BreakerState::HalfOpen { since_ms: now };
                    true
                } else {
                    false
                }
            }
        }
    }

    /// 记录一次成功：立即闭合并复位冷却升级。
    fn record_success(&mut self) {
        self.state = BreakerState::Closed;
        self.consecutive_failures = 0;
        self.failing_rooms.clear();
        self.reopens = 0;
        self.cooldown_ms = BREAKER_OPEN_MS;
    }

    /// 记录一次失败。返回 `true` 表示**本次刚刚打开/重新打开**（供调用方记日志）。
    fn record_failure(&mut self, room_id: &str, now: i64) -> bool {
        // Open 期间的迟到结果不改状态，避免反复顺延冷却。
        if matches!(self.state, BreakerState::Open { .. }) {
            return false;
        }
        let was_closed = matches!(self.state, BreakerState::Closed);
        let was_half_open = matches!(self.state, BreakerState::HalfOpen { .. });
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.failing_rooms.insert(room_id.to_string());
        if was_half_open {
            // 半开失败 = 恢复尝试失败：冷却时间翻倍，封顶 5 分钟，只通知一次由外层去重。
            self.reopens = self.reopens.saturating_add(1);
            self.cooldown_ms = self.cooldown_ms.saturating_mul(2).min(BREAKER_MAX_OPEN_MS);
            self.state = BreakerState::Open {
                until_ms: now.saturating_add(self.cooldown_ms),
            };
            return true;
        }
        if was_closed
            && self.consecutive_failures >= BREAKER_FAIL_THRESHOLD
            && self.failing_rooms.len() >= BREAKER_MIN_ROOMS
        {
            self.cooldown_ms = BREAKER_OPEN_MS;
            self.state = BreakerState::Open {
                until_ms: now.saturating_add(self.cooldown_ms),
            };
            return true;
        }
        false
    }

    #[cfg(test)]
    fn is_open(&self) -> bool {
        matches!(self.state, BreakerState::Open { .. })
    }
}

/// 这类错误是否计入平台熔断。
///
/// 只计「重试可能自愈」的错误：配置缺失（房间被删、平台未知）与凭据失效
/// 是房间/账号维度的问题，不该把同平台其它房间一起停掉。
fn counts_toward_breaker(end: &StreamEnd) -> bool {
    matches!(
        classify_start_error(end),
        ErrPolicy::Retry | ErrPolicy::RetryAfter(_)
    )
}

/// 编排参数（从配置 + profile 派生一次）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerConfig {
    /// 常规轮询间隔（秒）。
    pub base_secs: u64,
    /// 低活跃时段的最大间隔（秒）。
    pub max_secs: u64,
    /// 串行启动闸门（毫秒，0 = 不等待）。
    pub gate_ms: i64,
    /// 全局并发录制上限（来自 `recorder.max_concurrent`）。
    pub max_concurrent: usize,
    /// 单平台公平份额；由全局上限按已配置平台数分摊，防止单平台洪峰饿死别家。
    pub per_platform_max: usize,
}

impl SchedulerConfig {
    /// 从配置与 profile 派生。
    pub fn from_config(cfg: &Config, profile: &ResolvedProfile) -> Self {
        let base = if profile.poll_base_sec > 0 {
            profile.poll_base_sec as u64
        } else {
            cfg.recorder.interval.max(1) as u64
        };
        let max_concurrent = cfg.recorder.max_concurrent.max(1) as usize;
        let platforms = cfg
            .rooms
            .iter()
            .map(|r| r.platform.as_str())
            .collect::<BTreeSet<_>>()
            .len()
            .max(1);
        // 向上取整：4 路 / 9 个平台 = 每平台 1 路；2 个平台 = 每平台 2 路。
        // 全局上限仍来自 recorder.max_concurrent，平台份额只是公平切分。
        let per_platform_max = max_concurrent
            .div_ceil(platforms)
            .max(1)
            .min(max_concurrent);
        Self {
            base_secs: base.max(1),
            max_secs: base.max(SCHEDULE_MAX_SECS),
            gate_ms: cfg.recorder.start_gate_seconds.max(0).saturating_mul(1_000),
            max_concurrent,
            per_platform_max,
        }
    }
}

/// 房间 id → 配置里的平台名（未找到时由调用方归到 `UNKNOWN_PLATFORM`）。
/// 平台级总开关：配置里没写该平台时视为启用。
///
/// 判据必须是「缺省即启用」而不是「缺省即停用」：`config.yml` 出厂
/// `platforms_cfg: {}`，若缺省当停用，全新部署一个房间都跑不起来，而用户
/// 根本没做过任何操作。只有显式写了 `enabled: false` 才停。
/// 配置里出现过的全部平台名：`platforms_cfg` 的键 ∪ 房间用到的平台。
///
/// 用来预建探测预算桶。两个来源都要：`platforms_cfg` 里有「已配置但暂时没房间」
/// 的平台，房间里有「用矩阵外平台名」的房间（`platforms_cfg` 里可能没有它）。
fn known_platforms(cfg: &Config) -> Vec<String> {
    let mut out: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for id in cfg.platforms_cfg.keys() {
        out.insert(id.clone());
    }
    for room in &cfg.rooms {
        out.insert(room.platform.clone());
    }
    out.into_iter().collect()
}

fn platform_enabled(cfg: &Config, platform: &str) -> bool {
    cfg.platforms_cfg
        .get(platform)
        .map(|p| p.enabled)
        .unwrap_or(true)
}

fn platform_of<'a>(cfg: &'a Config, room_id: &str) -> Option<&'a str> {
    cfg.rooms
        .iter()
        .find(|r| room_id_for(&r.url) == room_id)
        .map(|r| r.platform.as_str())
}

/// 重建准入闸：引擎在录 + 已准入但 `start_room` 尚未返回的挂起房间。
///
/// 两者按 room id 去重——HTTP 直接开录与调度器挂起可能指向同一房间，不能双算。
fn limits_for(
    sched: &SchedulerConfig,
    cfg: &Config,
    running: &[String],
    pending: &BTreeMap<String, String>,
    platform: &str,
) -> ConcurrencyLimits {
    let running_ids = running.iter().map(String::as_str).collect::<BTreeSet<_>>();
    let mut usage = Vec::with_capacity(running.len() + pending.len());
    for id in running {
        usage.push(platform_of(cfg, id).unwrap_or(UNKNOWN_PLATFORM).to_string());
    }
    for (id, platform) in pending {
        if !running_ids.contains(id.as_str()) {
            usage.push(platform.clone());
        }
    }
    // 份额按**各平台启用房间数**分配：A 1 个房间、B 19 个 → A 1 路、B 19 路，
    // 不会被均分成每平台 10 路而白空 9 个槽位。配置变化后下一轮自动生效。
    let per = crate::engine::platform_quota(cfg, platform, sched.max_concurrent);
    ConcurrencyLimits::from_running(sched.max_concurrent, per, usage)
}

/// 一次探测之后该做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextAction {
    /// 尝试开录。
    Start,
    /// 等 `secs` 秒后再探。
    Wait(u64),
    /// 停止监控（主播已删号），从待办里摘掉。
    Drop,
}

/// 按探测结果决定下一步（纯函数，便于测试）。
///
/// `busy` 是「引擎此刻在录这个房间」——在录时不再尝试启动，只按常规间隔复查
/// （复查的意义是更新面板状态与标题，不是重新开录）。
pub fn decide(status: LiveStatus, cfg: &SchedulerConfig, cool: &CoolDown) -> NextAction {
    decide_for(status, cfg, cool, cfg.base_secs)
}

/// 按**该房间实际生效**的轮询基数决定下一步。
///
/// 平台独立配置（`profiles.<id>.platform_overrides.<平台>.poll_base_sec`）让
/// 「抖音 20 秒、Stripchat 60 秒、其余跟随通用」成立；`cfg.base_secs` 是通用值，
/// 只适合没有平台信息的地方（诊断、测试）。真实调度一律走这里。
pub fn decide_for(
    status: LiveStatus,
    cfg: &SchedulerConfig,
    cool: &CoolDown,
    base_secs: u64,
) -> NextAction {
    if status.is_terminal() {
        return NextAction::Drop;
    }
    if status.is_live() {
        return NextAction::Start;
    }
    NextAction::Wait(interval_secs_for(status, cfg, cool, base_secs))
}

/// 带终态确认的决策：`not_found` 未达连续确认次数时只等待，不摘队。
///
/// 拆成纯函数是为了能单测「第一次 404 不摘、第二次才摘」，而不用拉起调度器。
pub fn decide_with_confirmation(
    status: LiveStatus,
    cfg: &SchedulerConfig,
    cool: &CoolDown,
    base_secs: u64,
    not_found_streak: u32,
) -> NextAction {
    if status.is_terminal() && not_found_streak < NOT_FOUND_CONFIRMATIONS {
        return NextAction::Wait(interval_secs_for(status, cfg, cool, base_secs));
    }
    decide_for(status, cfg, cool, base_secs)
}

/// 非在播状态下，下一次探测要等多久（秒）。
///
/// 三个约束取**最大**值：
/// 1. 状态自带退避（私有房 5 秒、限流 180 秒、封禁 300 秒）；
/// 2. 连续失败阶梯（`BackoffLadder`，1s→30s 指数 + 抖动）；
/// 3. 常规轮询间隔（`recorder.interval`）。
///
/// 取最大值而不是最小值：退避的意义就是「别急着再打」，取最小值会让限流状态下
/// 的 180 秒被 20 秒的常规间隔覆盖掉，等于退避从未生效。
pub fn interval_secs(status: LiveStatus, cfg: &SchedulerConfig, cool: &CoolDown) -> u64 {
    interval_secs_for(status, cfg, cool, cfg.base_secs)
}

/// [`interval_secs`] 的按平台变体；`max_secs` 随基数一起抬（基数超过全局上限时
/// 以上限为准则会让「平台配 90 秒」被 60 秒的上限压回去，等于没配）。
pub fn interval_secs_for(
    status: LiveStatus,
    cfg: &SchedulerConfig,
    cool: &CoolDown,
    base_secs: u64,
) -> u64 {
    let ladder = BackoffLadder::default();
    let from_cool = cool.next_interval_secs(base_secs, &ladder);
    // 高错误率降载（对齐 girlscam ErrWindow）：近期探测频繁出错时把间隔抬到
    // 300s 级（含抖动），比常规退避阶阶梯更狠，避免持续撞墙拖慢整条探测链路。
    // 取 max：降载是「更慢」，不能被其它较短的间隔盖回来；一旦成功率恢复，
    // `high_error_rate()` 自然转 false，间隔回落。
    let from_cool = match cool.degraded_interval_secs() {
        Some(d) => from_cool.max(d),
        None => from_cool,
    };
    match status.backoff() {
        Some(d) => d.as_secs().max(from_cool).max(1),
        None => from_cool.clamp(1, cfg.max_secs.max(base_secs).max(1)),
    }
}

/// 某房间实际生效的轮询基数（秒）：平台覆盖 → 通用 → `recorder.interval`。
///
/// 房间不在配置里（已删但还在队列）时回落 `recorder.interval`——用 0 会让
/// 退避阶梯的下界变成 1 秒，删掉的房间会以最高频率反复探测。
fn room_base_secs(cfg: &Config, room_id: &str) -> u64 {
    let room = cfg.rooms.iter().find(|r| room_id_for(&r.url) == room_id);
    match room {
        Some(r) => {
            let profile = cfg.resolve_room_profile(r);
            let base = u64::try_from(profile.poll_base_sec_for(r.platform.as_str()))
                .ok()
                .filter(|v| *v > 0)
                .unwrap_or_else(|| cfg.recorder.interval.max(1) as u64);
            // 重要房间探测间隔减半（对齐参考 `manager.rs:508 poll_interval/2`），
            // 下限 1 秒。热加载后即时生效——每次都按当前配置重算，不缓存。
            if r.important {
                (base / 2).max(1)
            } else {
                base
            }
        }
        None => cfg.recorder.interval.max(1) as u64,
    }
}

/// 常规轮询的抖动幅度（04§12.2：`recorder.interval ±20%`）。
///
/// 500 个房间按同一个整秒节拍探，开播高峰会叠成尖峰；±20% 把到期时刻摊开，
/// Average 不变但峰值削平。退避/冷却路径不抖——那是保护阈值，不是节拍。
const POLL_JITTER: f64 = 0.2;

/// 本轮之后该房间的下一次到期时刻（精确，用于退避/测试）。
fn next_due_at(now_ms: i64, secs: u64) -> i64 {
    now_ms.saturating_add(i64::try_from(secs.saturating_mul(1_000)).unwrap_or(i64::MAX))
}

/// 常规轮询的到期时刻：基础间隔 ±20% 抖动，避免所有房间踩同一秒。
fn next_poll_due_at(now_ms: i64, secs: u64) -> i64 {
    let d = vigilrec_config::obs::jittered(std::time::Duration::from_secs(secs), POLL_JITTER);
    now_ms.saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// 启动首次探测的错峰延迟（毫秒）：按房间 id 稳定哈希摊到 `0..15s`。
///
/// 上限同时不超过房间轮询基数的一半（基数很小时不至于等超过一轮）。
fn initial_probe_jitter_ms(room_id: &str, base_secs: u64) -> i64 {
    let spread = base_secs
        .saturating_mul(1_000)
        .checked_div(2)
        .unwrap_or(15_000)
        .min(15_000);
    if spread == 0 {
        return 0;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in room_id.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    i64::try_from(hash % spread).unwrap_or(0)
}

/// 第 `failures` 次连续启动失败后的重试间隔（毫秒）。
///
/// `failures` 从 0 起：0 → [`START_RETRY_MS`]，1 → 2×，2 → 4×……封顶
/// [`START_RETRY_MAX_MS`]。移位上限 + `saturating_mul` 保证永不溢出/回绕。
fn start_retry_backoff_ms(failures: u32) -> i64 {
    // 3s × 2^20 早远超 5 分钟，封顶前已到上限；限移位防 u32 溢出。
    let shifts = failures.min(20);
    START_RETRY_MS
        .saturating_mul(1_i64 << shifts)
        .min(START_RETRY_MAX_MS)
}

/// 每房间连续启动失败计数（指数退避用）。
///
/// 与探测侧的 [`CoolDown`] 分开：冷却管「该房间下一轮什么时候探」，这里管
/// 「开录被拒后多久再试」。职责不同，不共用计数器（也不碰 P-10 后处理重试）。
#[derive(Debug, Default)]
struct StartRetryTracker {
    failures: BTreeMap<String, u32>,
}

impl StartRetryTracker {
    /// 记一次失败，返回本次退避后的重试间隔。
    fn on_failure(&mut self, room_id: &str) -> i64 {
        let n = self.failures.entry(room_id.to_string()).or_insert(0);
        let delay = start_retry_backoff_ms(*n);
        *n = n.saturating_add(1);
        delay
    }

    /// 启动成功：清零该房间的连续失败计数。
    fn on_success(&mut self, room_id: &str) {
        self.failures.remove(room_id);
    }

    /// 当前连续失败次数（测试用）。
    #[cfg(test)]
    fn failures(&self, room_id: &str) -> u32 {
        self.failures.get(room_id).copied().unwrap_or(0)
    }
}

/// 单房间调度状态。
#[derive(Debug, Clone, Default)]
struct RoomState {
    /// 下一次允许探测的时刻（墙钟毫秒）。
    next_due_ms: i64,
    /// 冷却/失败计数。
    cool: CoolDown,
    /// 连续 `not_found` 命中次数；其它状态立即清零（确认器状态）。
    not_found_streak: u32,
    /// 已确认「账号/房间不存在」并摘队的时刻（ms）。
    ///
    /// 非空即终态：保留在表中但不再探测，避免被 `collect_due` 的
    /// `or_default()` 复活；满 [`TERMINAL_RECHECK_MS`] 自动解除一次。
    terminated_at_ms: Option<i64>,
}

/// 一轮 reconcile 的统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoundReport {
    /// 本轮入队的探测数。
    pub enqueued: usize,
    /// 实际发出的探测数。
    pub probed: usize,
    /// 探测失败数。
    pub failed: usize,
    /// 因在播而尝试开录的次数。
    pub starts: usize,
    /// 成功启动的录制数。
    pub started: usize,
    /// 被并发上限挡下的次数。
    pub throttled: usize,
    /// 本轮摘掉的房间数（终态）。
    pub dropped: usize,
    /// 因邮箱满被丢弃的请求数。
    pub discarded: usize,
}

/// reconcile 调度器。
pub struct Scheduler {
    engine: Arc<Engine>,
    /// 调度参数（每轮按最新配置刷新，支持热重载）。
    cfg: parking_lot::RwLock<SchedulerConfig>,
    /// 每平台一个探测预算桶（07§4.2「平台独立配置」）。
    ///
    /// 为什么按平台分桶而不是共用一份：并发上限与最小间隔是**风控参数**，
    /// 抖音要签名、Stripchat 会 403，把它们的预算调到 1~2 时不该连带压慢
    /// 鲍鱼；共用一份时「调低抖音」等于「调低全部」，那就不叫平台级配置了。
    ///
    /// 键是平台名；没配 `platform_overrides` 的平台也各有一桶，参数取自通用值——
    /// 桶必须按平台分，只是参数可以相同，否则一个平台占满并发会饿死其他平台。
    budgets: Mutex<BTreeMap<String, ProbeBudget>>,
    rooms: Mutex<BTreeMap<String, RoomState>>,
    /// 上一轮各房间的 `enabled` 快照：用于识别「新加 / 重新启用」。
    ///
    /// 新加或 false→true 时清掉终态与退避并立即探测，否则「删了重加同 URL /
    /// 关闭再打开」会带着旧的 `terminal_at` 最长 24h 不探测。
    seen_enabled: Mutex<BTreeMap<String, bool>>,
    tick: Mutex<TickEngine>,
    schedule: Option<ScheduleMatrix>,
    /// 域磁盘生命周期（12§9.1）：任一域 Stop 即停新录制。
    ///
    /// 与接入层共享同一份（`AppState.lifecycle`），否则面板显示还有空间、
    /// 调度器却已经停录。
    lifecycle: Arc<Mutex<vigilrec_capture::LifecycleSet>>,
    /// 当前准入闸：每轮从引擎在录集合 + `pending` 重建，不依赖结束回调。
    limits: Mutex<ConcurrencyLimits>,
    /// 已准入但 `start_room` 尚未返回的房间 id → 平台名。
    ///
    /// 没有它时，两个并发 reconcile 都可能在任务落地前看到同一份在录集合而双放行。
    pending: Mutex<BTreeMap<String, String>>,
    /// 每房间连续启动失败计数（指数退避用）：失败 +1，成功清零。
    start_retries: Mutex<StartRetryTracker>,
    /// 平台级熔断状态（按平台名惰性创建）。
    breakers: Mutex<BTreeMap<String, PlatformBreaker>>,
    /// 代理降级告警去重表：`leg|reason` → 上次发布时刻（ms）。
    proxy_dedupe: Mutex<BTreeMap<String, i64>>,
    /// 房间告警去重表：`key|room` → 上次发布时刻（ms）。
    alert_dedupe: Mutex<BTreeMap<String, i64>>,
    /// 累计轮次。
    rounds: AtomicU64,
    /// 存活心跳：主循环每轮打一次，卡死时 `/healthz` 自动转 503。
    liveness: Arc<vigilrec_config::status::Liveness>,
}

impl Scheduler {
    /// 构造。`profile` 用默认 profile（探测预算与轮询基数是 profile 级参数）。
    pub fn new(
        engine: Arc<Engine>,
        cfg: &Config,
        lifecycle: Arc<Mutex<vigilrec_capture::LifecycleSet>>,
        liveness: Arc<vigilrec_config::status::Liveness>,
    ) -> Arc<Self> {
        let profile = cfg.resolve_profile(None);
        let now = Engine::ts_ms();
        // 预建所有已知平台的桶：配置里出现过的平台 + 房间实际用到的平台。
        // 懒建也能跑，但预建能让 `/api/scheduler` 这类诊断接口一启动就有完整快照。
        let mut budgets = BTreeMap::new();
        for platform in known_platforms(cfg) {
            let (inflight, interval) = profile.probe_budget_for(&platform);
            budgets.insert(platform, ProbeBudget::from_profile(inflight, interval));
        }
        let sched_cfg = SchedulerConfig::from_config(cfg, &profile);
        let limits = ConcurrencyLimits::new(sched_cfg.max_concurrent, sched_cfg.per_platform_max);
        // 恢复持久化的终态（账号不存在已摘队）与武装状态（自动录制开关）：
        // 重启后仍生效，见 docs/04 §2.1 与 docs/02 §3（武装跨重启）。
        let list = match engine.repo.list_rooms() {
            Ok(list) => list,
            Err(e) => {
                tracing::warn!(error = %e, "读取房间终态失败，按无终态启动");
                Vec::new()
            }
        };
        for rec in &list {
            if rec.armed {
                engine.set_armed(&rec.id, true);
            }
        }
        let mut rooms: BTreeMap<String, RoomState> = list
            .into_iter()
            .filter_map(|r| {
                r.terminal_at.map(|at| {
                    (
                        r.id,
                        RoomState {
                            terminated_at_ms: Some(at),
                            ..RoomState::default()
                        },
                    )
                })
            })
            .collect();
        // 启动首次探测错峰：所有房间同一瞬间到期会让重启/批量启用变成请求尖峰，
        // 容易撞平台 429 与代理超时。按房间 id 稳定哈希摊到 0..15s（确定性，
        // 便于复现），终态恢复项不受影响。
        for r in &cfg.rooms {
            if !r.is_enabled() {
                continue;
            }
            let id = room_id_for(&r.url);
            let base = room_base_secs(cfg, &id);
            rooms.entry(id.clone()).or_insert_with(|| RoomState {
                next_due_ms: now.saturating_add(initial_probe_jitter_ms(&id, base)),
                ..RoomState::default()
            });
        }
        let seen_enabled = cfg
            .rooms
            .iter()
            .map(|r| (room_id_for(&r.url), r.is_enabled()))
            .collect();
        Arc::new(Self {
            engine,
            cfg: parking_lot::RwLock::new(sched_cfg),
            budgets: Mutex::new(budgets),
            rooms: Mutex::new(rooms),
            seen_enabled: Mutex::new(seen_enabled),
            tick: Mutex::new(TickEngine::with_default(now)),
            // 时段矩阵目前没有配置来源（`ScheduleMatrix` 靠外部刷新），
            // 传 `None` 时 `poll_interval_for` 直接返回 base，行为等同「不预测」。
            schedule: None,
            lifecycle,
            limits: Mutex::new(limits),
            pending: Mutex::new(BTreeMap::new()),
            start_retries: Mutex::new(StartRetryTracker::default()),
            breakers: Mutex::new(BTreeMap::new()),
            proxy_dedupe: Mutex::new(BTreeMap::new()),
            alert_dedupe: Mutex::new(BTreeMap::new()),
            rounds: AtomicU64::new(0),
            liveness,
        })
    }

    /// 参数（诊断用）。
    pub fn config(&self) -> SchedulerConfig {
        *self.cfg.read()
    }

    /// 当前并发闸快照（诊断用）。
    pub fn concurrency_limits(&self) -> ConcurrencyLimits {
        self.limits.lock().clone()
    }

    /// 累计轮次。
    pub fn rounds(&self) -> u64 {
        self.rounds.load(Ordering::Relaxed)
    }

    /// 在飞探测数（诊断用）：所有平台桶求和。
    pub fn in_flight(&self) -> usize {
        self.budgets
            .lock()
            .values()
            .map(ProbeBudget::in_flight)
            .sum()
    }

    /// 当前探测队列深度（所有平台求和）。
    ///
    /// 持续增长说明预算或上游吞吐不足：这个值进 `/metrics` 作为
    /// `vigilrec_probe_queue_depth`，告警规则据此判定「探测在积压」。
    pub fn probe_queue_depth(&self) -> usize {
        self.budgets.lock().values().map(ProbeBudget::depth).sum()
    }

    /// 按平台名取桶，缺则按该平台的覆盖参数懒建。
    ///
    /// 用 `or_insert_with` 而不是 `expect`：房间可能在运行期被加到配置里
    /// （`PUT /api/config` 的 `rooms`），那个平台名在构造时还不存在。
    ///
    /// 参数只在**桶首次创建时**按当时配置快照计算。启动时 `Scheduler::new` 已
    /// 按 `known_platforms` 预建全部桶，所以改 `platform_overrides.<平台>.probe_*`
    /// 或通用 `probe_budget.*` 后，已存在的桶**不会**重算参数——`ProbeBudget` 的
    /// rps 是构造参数，中途换只能重建，会丢掉队列里排着的请求。因此探测并发/
    /// 最小间隔改动**需重启进程才生效**；只有运行期才加入的平台（桶尚未建）
    /// 才会用到新值。`cfg` 每轮现算只用于轮询基数，不适用于探测桶。
    fn budget_of<'a>(
        budgets: &'a mut BTreeMap<String, ProbeBudget>,
        cfg: &Config,
        platform: &str,
    ) -> &'a mut ProbeBudget {
        let profile = cfg.resolve_profile(None);
        budgets.entry(platform.to_string()).or_insert_with(|| {
            let (inflight, interval) = profile.probe_budget_for(platform);
            ProbeBudget::from_profile(inflight, interval)
        })
    }

    /// 平台熔断是否放行本次探测。
    fn breaker_allow(&self, platform: &str, now: i64) -> bool {
        self.breakers
            .lock()
            .entry(platform.to_string())
            .or_default()
            .allow(now)
    }

    /// 记录平台探测成功（闭合熔断）。
    fn breaker_success(&self, platform: &str) {
        self.breakers
            .lock()
            .entry(platform.to_string())
            .or_default()
            .record_success();
    }

    /// 记录平台探测失败；返回 `true` 表示本次刚刚打开/重新打开熔断。
    fn breaker_failure(&self, platform: &str, room_id: &str, now: i64) -> bool {
        self.breakers
            .lock()
            .entry(platform.to_string())
            .or_default()
            .record_failure(room_id, now)
    }

    /// 该平台是否配置了足够多的启用房间来启用平台级熔断。
    fn platform_has_peers(cfg: &Config, platform: &str) -> bool {
        cfg.rooms
            .iter()
            .filter(|r| r.platform == platform && r.is_enabled())
            .count()
            >= BREAKER_MIN_ROOMS
    }

    /// 告警事件去重：同键（含房间）在 `ALERT_DEDUPE_MS` 内只放行一次。
    fn alert_allowed(&self, key: &str, now: i64) -> bool {
        let mut map = self.alert_dedupe.lock();
        map.retain(|_, at| now.saturating_sub(*at) < ALERT_DEDUPE_KEEP_MS);
        if let Some(at) = map.get(key) {
            if now.saturating_sub(*at) < ALERT_DEDUPE_MS {
                return false;
            }
        }
        map.insert(key.to_string(), now);
        true
    }

    /// 主循环。取消后立即返回。
    pub async fn run(self: Arc<Self>, cancel: CancelFlag) {
        let wake = std::time::Duration::from_millis(SCHEDULER_WAKE_MS);
        let sc = self.sched();
        tracing::info!(
            base_secs = sc.base_secs,
            max_secs = sc.max_secs,
            max_concurrent = sc.max_concurrent,
            gate_ms = sc.gate_ms,
            "编排循环已启动"
        );
        // MOUFLON 密钥同步：启动即跑一次（否则首启要等到下一个间隔才有新密钥，
        // 期间所有走 MOUFLON 的台都解不开），之后按 `mouflon.sync_interval` 周期跑。
        // `sync_interval <= 0` 视为「不周期同步」，但启动那一次照跑——内置 4 条
        // 迟早会过期，Worker 配了就该用上。
        let mut next_mouflon_ms = 0i64;
        // 预测模型训练节拍：boot 后 `TRAIN_FIRST_DELAY_MS` 首训，之后每
        // `TRAIN_INTERVAL_MS`。样本不足时 `train_all` 自己跳过（返回
        // `TrainReport` 带 skip 原因），这里不需要预判门槛。
        let mut next_train_ms = Engine::ts_ms().saturating_add(TRAIN_FIRST_DELAY_MS);
        // 冷热分层节拍：见 `TIER_FIRST_DELAY_MS` / `TIER_INTERVAL_MS` 的理由。
        let mut next_tier_ms = Engine::ts_ms().saturating_add(TIER_FIRST_DELAY_MS);
        loop {
            if cancel.is_cancelled() {
                break;
            }
            // 先打心跳再干活：本轮 reconcile 若卡在 await 里，心跳停止，
            // `/healthz` 到阈值后转 503，外部据此重启而不是被假活骗住。
            self.liveness.beat();
            let now_ms = Engine::ts_ms();
            if now_ms >= next_train_ms {
                self.train_predictor(now_ms).await;
                next_train_ms = now_ms.saturating_add(TRAIN_INTERVAL_MS);
            }
            if now_ms >= next_tier_ms {
                self.run_tiering(now_ms).await;
                next_tier_ms = now_ms.saturating_add(TIER_INTERVAL_MS);
            }
            self.drain_proxy_events().await;
            if now_ms >= next_mouflon_ms {
                self.sync_mouflon().await;
                let interval_secs = self.engine.sync_interval_secs();
                next_mouflon_ms = if interval_secs > 0 {
                    now_ms.saturating_add(interval_secs.saturating_mul(1000))
                } else {
                    i64::MAX
                };
            }
            let report = self.reconcile_once().await;
            if report != RoundReport::default() {
                tracing::debug!(
                    enqueued = report.enqueued,
                    probed = report.probed,
                    failed = report.failed,
                    started = report.started,
                    throttled = report.throttled,
                    dropped = report.dropped,
                    "reconcile 完成"
                );
            }
            tokio::select! {
                _ = tokio::time::sleep(wake) => {}
                _ = cancel.cancelled() => break,
            }
        }
        tracing::info!("编排循环已停止");
    }

    /// 跑一轮冷热分层迁移（未启用时直接返回）。
    ///
    /// 决策在 `vigilrec_capture::tiering::plan_tiering`（纯函数），执行在
    /// `crate::tiering`。搬文件是阻塞 IO（跨盘复制可能几 GB），必须
    /// `spawn_blocking`——直接在 async 里跑会把 tokio worker 钉住，
    /// 期间所有探测请求一起排队。
    async fn run_tiering(&self, now_ms: i64) {
        let cfg = self.engine.store.load_full();
        if !cfg.tiering.is_enabled() {
            return;
        }
        let hot_root = self.engine.layout.archive().to_path_buf();
        let cold_root = std::path::PathBuf::from(cfg.tiering.cold_root());
        let hot_span_ms = cfg.tiering.hot_span_ms();
        let cold_min_free = cfg.tiering.min_free_bytes();
        let repo = self.engine.repo.clone();
        let result = tokio::task::spawn_blocking(move || {
            crate::tiering::run_once(
                &repo,
                &hot_root,
                &cold_root,
                hot_span_ms,
                cold_min_free,
                now_ms,
            )
        })
        .await;
        match result {
            Ok(Ok(report)) if report.touched_anything() => tracing::info!(
                planned = report.planned,
                moved = report.moved,
                bytes = report.bytes,
                failed = report.failed,
                "冷热分层迁移完成"
            ),
            Ok(Ok(report)) if report.blocked_by_space => {
                tracing::warn!(planned = report.planned, "冷区空间不足，本轮不迁移")
            }
            Ok(Ok(report)) if report.failed > 0 => {
                tracing::warn!(failed = report.failed, errors = ?report.errors, "冷热分层部分失败");
            }
            Ok(Ok(_)) => tracing::debug!("冷热分层：没有到期成品"),
            Ok(Err(e)) => tracing::warn!(error = %e, "冷热分层失败"),
            Err(e) => tracing::warn!(error = %e, "冷热分层任务异常"),
        }
    }

    /// 跑一次预测模型训练（失败只 warn，选路会继续用 EWMA 兜底）。
    ///
    /// 训练是 CPU 密集的（最多 8 万样本 × 11 特征 × 36 棵树），必须丢到
    /// `spawn_blocking`：直接在 async 任务里跑会把 tokio worker 钉住几百毫秒到
    /// 几秒，期间所有探测与 HTTP 请求一起卡住。
    async fn train_predictor(&self, now_ms: i64) {
        let Some(predictor) = self.engine.predictor().cloned() else {
            return;
        };
        let report = tokio::task::spawn_blocking(move || predictor.train_all(now_ms)).await;
        match report {
            Ok(r) if r.any() => tracing::info!(
                cdn = r.cdn_trained,
                schedule = r.schedule_trained,
                elapsed_ms = r.elapsed_ms,
                "预测模型已更新"
            ),
            Ok(r) => tracing::debug!(
                cdn = r.cdn_skip.as_deref().unwrap_or("-"),
                schedule = r.schedule_skip.as_deref().unwrap_or("-"),
                "预测模型训练跳过"
            ),
            Err(e) => tracing::warn!(error = %e, "预测模型训练任务异常"),
        }
    }

    /// 跑一次 MOUFLON 密钥同步（失败只 warn，不影响录制）。
    /// 把代理降级事件搬进事件总线。
    ///
    /// 为什么必须在编排循环里 drain：`ProxyDegradeStats` 只把事件堆在
    /// `pending` 队列（上限 `MAX_PENDING_DEGRADE_EVENTS` = 256，满了就丢），
    /// 而 `crates/notify/src/proxy_events.rs` 里那整套 `degrade_event` /
    /// `is_urgent` 在此之前**没有任何调用者**——代理从主腿掉到备份、掉到直连，
    /// 前端和通知中心一个字都看不到，22§5.2 要求的「降级必须可见」等于没做。
    ///
    /// 每一轮 drain 一次而不是每次失败就推：一轮 reconcile 里同一个坏代理
    /// 会被几十个请求同时撞上，逐次推送会把事件流刷爆。
    async fn drain_proxy_events(&self) {
        let events = self.engine.drain_proxy_degrade();
        if events.is_empty() {
            return;
        }
        let now = Engine::ts_ms();
        let mut kept = Vec::new();
        let mut suppressed = 0usize;
        {
            let mut seen = self.proxy_dedupe.lock();
            seen.retain(|_, at| now.saturating_sub(*at) < PROXY_DEGRADE_DEDUPE_MS);
            for ev in events {
                let key = format!("{}|{}", ev.leg.as_str(), ev.reason.as_str());
                match seen.get(&key) {
                    // 同腿同原因还在窗口内：只计数，不再刷事件。
                    Some(_) => suppressed += 1,
                    None => {
                        seen.insert(key, now);
                        kept.push(ev);
                    }
                }
            }
        }
        if kept.is_empty() {
            tracing::debug!(suppressed, "代理降级事件全部落在聚合窗口内");
            return;
        }
        // 诊断用明细（哪条腿/什么原因/下一步），放在 debug 级避免正常降级时刷屏；
        // 只有真正走到「发布」这步才拼，poll 型降级全被去抖挡在上面的分支。
        let detail: Vec<String> = kept
            .iter()
            .map(|e| format!("{}|{}|{}", e.leg.as_str(), e.reason.as_str(), e.step))
            .collect();
        // 紧急（direct/give_up 且非链路抖动）走通知桥：它会把事件同时写流水与通知；
        // 其余只写流水。两条通道必须二选一，否则同一事件会被写两次。
        let (urgent, rest): (Vec<_>, Vec<_>) =
            kept.into_iter().partition(vigilrec_notify::is_urgent);
        if !rest.is_empty() {
            self.engine.publish_degrade_events(&rest);
        }
        if !urgent.is_empty() {
            self.engine.alert_degrade(&urgent).await;
        }
        tracing::debug!(
            published = rest.len() + urgent.len(),
            urgent = urgent.len(),
            suppressed,
            detail = ?detail,
            "代理降级事件已入总线"
        );
    }

    async fn sync_mouflon(&self) {
        match self.engine.sync_mouflon_keys().await {
            Ok(0) => tracing::debug!("MOUFLON 密钥表无新增"),
            Ok(n) => tracing::info!(added = n, "MOUFLON 密钥同步完成"),
            // `worker_url` 没配是最常见的情况，不当错误
            Err(e) => tracing::debug!(error = %e, "MOUFLON 密钥同步跳过"),
        }
    }

    /// 当前调度参数快照（`SchedulerConfig` 是 Copy，读锁只持一瞬）。
    fn sched(&self) -> SchedulerConfig {
        *self.cfg.read()
    }

    /// 跑一轮 reconcile。
    pub async fn reconcile_once(&self) -> RoundReport {
        let mut report = RoundReport::default();
        let cfg = self.engine.store.load_full();
        // 每轮按最新配置刷新调度参数：`max_concurrent` / 轮询基数 / 启动
        // 间隔改完立即生效，不再要求重启进程。
        let profile = cfg.resolve_profile(None);
        *self.cfg.write() = SchedulerConfig::from_config(&cfg, &profile);
        let now = Engine::ts_ms();
        self.reap_orphans(&cfg, &mut report);
        let now_u64 = u64::try_from(now).unwrap_or(0);
        self.rounds.fetch_add(1, Ordering::Relaxed);
        {
            let mut tick = self.tick.lock();
            let rounds = tick.advance(now);
            if rounds > 0 {
                self.engine.metrics.record_round();
            }
        }

        // ---- 1. 收集到期房间并入队
        let due = self.collect_due(&cfg, now, &mut report);
        // 队列深度是 gauge：每轮覆盖写一次，抓取时就能看到「探测是否在积压」。
        self.engine
            .metrics
            .record_probe_queue_depth(self.probe_queue_depth());
        if due.is_empty() {
            return report;
        }

        // ---- 2. 按预算发探测
        let results = self.drain_grants(now_u64, &mut report).await;
        if results.is_empty() {
            // 一个许可都没拿到（预算被别的房间占着）：保持 next_due 不变，
            // 下一秒再试。**不改 next_due** 很重要——改了等于把到期时间推后，
            // 预算一紧张所有房间的间隔都会被悄悄拉长。
            return report;
        }

        // ---- 3. 按结果决定开录还是等待
        for (room_id, outcome) in results {
            let mut state = self.rooms.lock().get(&room_id).cloned().unwrap_or_default();
            match outcome {
                Err(end) => {
                    report.failed += 1;
                    // 探测失败必须落到运行态：否则 live_status 一直是 unknown，
                    // 前端会永远显示「检测中」，用户看不到「需登录/检测失败」。
                    // 这里用 quiet 版本，避免每轮探测失败都刷事件和日志。
                    self.engine
                        .set_error_quiet(&room_id, &end.code, &end.message);
                    // 探测失败也要落到运行态：首次探测就失败时不能一直停在空
                    // live_status；已有已知状态时 set_live(Unknown) 会保留上次值。
                    self.engine.set_live(&room_id, LiveStatus::Unknown, false);
                    // 平台级熔断：只统计「重试可能自愈」的瞬时错误；单房间故障只走
                    // 房间退避，至少两个不同房间连续失败才让整平台熔断。
                    if let Some(platform) = platform_of(&cfg, &room_id) {
                        if counts_toward_breaker(&end)
                            && Self::platform_has_peers(&cfg, platform)
                            && self.breaker_failure(platform, &room_id, now)
                        {
                            tracing::warn!(
                                platform = %platform,
                                room = %room_id,
                                code = %end.code,
                                "平台连续探测失败，熔断打开"
                            );
                            if self.alert_allowed(&format!("breaker|{platform}"), now) {
                                self.engine.push_event_detail(
                                    vigilrec_httpd::EventLevel::Warn,
                                    vigilrec_httpd::NotifyCategory::Platform,
                                    "platform.breaker_open",
                                    &room_id,
                                    &[
                                        ("platform", platform),
                                        ("code", "platform_breaker"),
                                        ("message", "平台连续探测失败，已熔断暂停该平台探测"),
                                    ],
                                );
                            }
                        }
                    }
                    // 按产生点给出的恢复策略分派（对齐参考 classify→Policy）：不再是
                    // 所有错误一律 10 秒退避——那会让 token 失效/429 限流空转并加重
                    // 风控、又让解密失败等不可恢复错误无限重试。
                    match classify_start_error(&end) {
                        ErrPolicy::Retry => {
                            state.cool.on_failure(now);
                            let wait = probe_retry_delay_ms(
                                state.cool.consecutive_failures(),
                                state.cool.degraded_interval_secs(),
                            );
                            state.next_due_ms = now.saturating_add(wait);
                            self.rooms.lock().insert(room_id, state);
                        }
                        ErrPolicy::RetryAfter(secs) => {
                            state.cool.on_failure(now);
                            let wait = if secs > 0 {
                                i64::try_from(secs)
                                    .ok()
                                    .and_then(|s| s.checked_mul(1_000))
                                    .unwrap_or(ERROR_RETRY_MS)
                            } else {
                                probe_retry_delay_ms(
                                    state.cool.consecutive_failures(),
                                    state.cool.degraded_interval_secs(),
                                )
                            };
                            state.next_due_ms = now.saturating_add(wait);
                            self.rooms.lock().insert(room_id, state);
                        }
                        ErrPolicy::PauseCookie => {
                            state.cool.on_failure(now);
                            state.next_due_ms = now.saturating_add(PAUSE_COOKIE_MS);
                            self.rooms.lock().insert(room_id.clone(), state);
                            if self.alert_allowed(&format!("cookie|{room_id}"), now) {
                                self.engine.push_event_detail(
                                    vigilrec_httpd::EventLevel::Warn,
                                    vigilrec_httpd::NotifyCategory::Platform,
                                    vigilrec_config::errcode::alert_key::COOKIE_INVALID,
                                    &room_id,
                                    &[
                                        ("code", end.code.as_str()),
                                        ("message", end.message.as_str()),
                                    ],
                                );
                            }
                        }
                        ErrPolicy::PausePermanent => {
                            state.cool.on_failure(now);
                            state.next_due_ms = now.saturating_add(PAUSE_PERMANENT_MS);
                            self.rooms.lock().insert(room_id.clone(), state);
                            if self.alert_allowed(&format!("permanent|{room_id}"), now) {
                                self.engine.push_event_detail(
                                    vigilrec_httpd::EventLevel::Warn,
                                    vigilrec_httpd::NotifyCategory::Platform,
                                    vigilrec_config::errcode::alert_key::PERMANENT_ERROR,
                                    &room_id,
                                    &[
                                        ("code", end.code.as_str()),
                                        ("message", end.message.as_str()),
                                    ],
                                );
                            }
                        }
                        ErrPolicy::Stop => {
                            // 本场停止：解除武装并进入长暂停。**保留调度状态**——
                            // 直接 remove 会让下一轮 `collect_due` 用默认状态重建并
                            // 立即重探，形成每轮重复告警的死循环。
                            self.engine.set_armed(&room_id, false);
                            state.cool.on_failure(now);
                            state.next_due_ms = now.saturating_add(PAUSE_PERMANENT_MS);
                            self.rooms.lock().insert(room_id.clone(), state);
                            // 告警键按码区分：`permission_denied`（鲍鱼游客 1003
                            // 换号后仍 1003）→ permanent_error；解密材料损坏 → decrypt_failed。
                            let key = if end.code == "permission_denied" {
                                vigilrec_config::errcode::alert_key::PERMANENT_ERROR
                            } else {
                                vigilrec_config::errcode::alert_key::DECRYPT_FAILED
                            };
                            if self.alert_allowed(&format!("stop|{}|{room_id}", end.code), now) {
                                self.engine.push_event_detail(
                                    vigilrec_httpd::EventLevel::Warn,
                                    vigilrec_httpd::NotifyCategory::Platform,
                                    key,
                                    &room_id,
                                    &[
                                        ("code", end.code.as_str()),
                                        ("message", end.message.as_str()),
                                    ],
                                );
                            }
                        }
                    }
                }
                Ok(status) => {
                    // 探测成功（含「未开播」）：平台可达，闭合熔断。
                    if let Some(platform) = platform_of(&cfg, &room_id) {
                        self.breaker_success(platform);
                    }
                    state.cool.on_success();
                    let base = room_base_secs(&cfg, &room_id);
                    // 终态确认器：`not_found` 必须连续命中 `NOT_FOUND_CONFIRMATIONS`
                    // 次才摘队，其它状态立即清零。间隔由 `interval_secs_for` 保证
                    // （NotFound 退避 300s）。
                    if status.is_terminal() {
                        state.not_found_streak = state.not_found_streak.saturating_add(1);
                    } else {
                        state.not_found_streak = 0;
                    }
                    let action = decide_with_confirmation(
                        status,
                        &self.sched(),
                        &state.cool,
                        base,
                        state.not_found_streak,
                    );
                    if matches!(action, NextAction::Wait(_)) && status.is_terminal() {
                        tracing::warn!(
                            room = %room_id,
                            streak = state.not_found_streak,
                            "探测到账号不存在，待连续确认后再摘队"
                        );
                    }
                    match action {
                        NextAction::Drop => {
                            report.dropped += 1;
                            self.engine.set_armed(&room_id, false);
                            // 保留终态而不是删掉：删掉后下一轮 `collect_due` 会用
                            // `or_default()` 重建（next_due=0）并立刻重探，形成
                            // 「确认→摘队→复活」的无限循环。落库让重启也不重探。
                            state.terminated_at_ms = Some(now);
                            if let Err(e) = self.engine.repo.set_room_terminal(&room_id, Some(now))
                            {
                                tracing::warn!(room = %room_id, error = %e, "房间终态落库失败");
                            }
                            self.rooms.lock().insert(room_id.clone(), state);
                            self.engine.push_event(
                                vigilrec_httpd::EventLevel::Warn,
                                vigilrec_httpd::NotifyCategory::Platform,
                                "room.dropped",
                                &room_id,
                            );
                        }
                        NextAction::Start => {
                            // 未武装：只监控不录（新加房间默认如此）。探测到在播
                            // 也不自动开录，等用户点「开始录制」武装后再录。
                            // 武装状态跨场次保留：用户要的是「这个主播开播就录」，
                            // 不是「只录这一场」。
                            if !self.engine.is_armed(&room_id) {
                                // 未武装：只监控不录；顺手清掉上一场软失败留下的
                                // 「重试中」，让面板回到「停止监控」口径。
                                self.engine.clear_backoff(&room_id);
                                state.next_due_ms = next_poll_due_at(now, base);
                                self.rooms.lock().insert(room_id, state);
                                continue;
                            }
                            report.starts += 1;
                            let wait = self.try_start(&room_id, now, &mut report).await;
                            state.next_due_ms = match wait {
                                Some(ms) => now.saturating_add(ms),
                                None => next_poll_due_at(now, base),
                            };
                            self.rooms.lock().insert(room_id, state);
                        }
                        NextAction::Wait(secs) => {
                            // 探测已确认不在播：清掉上一场软失败留下的「重试中」，
                            // 否则已下播的房间会一直显示在退避重试。
                            self.engine.clear_backoff(&room_id);
                            // 已不在播：武装状态**保留**（用户要的是开播就录，
                            // 不是只录这一场），下播不清除。
                            // 开播规律预测（L2-15）：模型认为「这小时很可能开播」时
                            // 提前加密探测，认为「还早」时不动。只允许**缩短**间隔——
                            // 拉长会直接错过刚开播的场次，而错过一场就永久少一份录像，
                            // 多探几次只是多几个请求。
                            let secs = match self.learning_interval(&room_id, now, base) {
                                Some(learn) => secs.min(learn),
                                None => secs,
                            };
                            state.next_due_ms = next_due_at(now, secs);
                            self.rooms.lock().insert(room_id, state);
                        }
                    }
                }
            }
        }
        report
    }

    /// 收掉「配置里已删除/已禁用，但还在录」的房间。
    ///
    /// 用户把房间删掉或关掉开关，期望是「立刻别再录了」。若只在
    /// `collect_due` 里 `continue`，那场录制会一直跑到主播下播——用户已经明确
    /// 表达了不要这个房间，继续写盘是在违背指令。
    ///
    /// 只取消不删文件：已落盘的素材归 finalize 管，删除是不可恢复的。
    fn reap_orphans(&self, cfg: &Config, report: &mut RoundReport) {
        let live: BTreeMap<String, ()> = cfg
            .rooms
            .iter()
            // 判据与 `collect_due` 必须完全一致，否则会自相残杀：这边认为该录、
            // 那边认为不该录，录制刚起来就被下一轮 reap 掐掉。
            .filter(|r| r.is_enabled() && platform_enabled(cfg, &r.platform))
            .map(|r| (room_id_for(&r.url), ()))
            .collect();
        for room_id in self.engine.running_ids() {
            if live.contains_key(&room_id) {
                continue;
            }
            if self.engine.cancel_room(&room_id) {
                report.dropped += 1;
                tracing::info!(room_id, "房间已从配置移除或禁用，停止录制");
                self.rooms.lock().remove(&room_id);
            }
        }
    }

    /// 找出到期且该探测的房间，入队。
    fn collect_due(&self, cfg: &Config, now: i64, report: &mut RoundReport) -> Vec<String> {
        let mut out = Vec::new();
        let mut rooms = self.rooms.lock();
        // 0) 唤醒：「开始监控/开始录制」后不等退避窗口，也不被终态挡住。
        //
        // 没有这一步时，房间若刚被长退避（LongOffline 300s / Pause 5~10min）或
        // 摘队（终态 24h），用户点「监控」后要等满窗口甚至 24h 才真正探测。
        for id in self.engine.take_wakes() {
            let st = rooms.entry(id.clone()).or_default();
            st.terminated_at_ms = None;
            st.not_found_streak = 0;
            st.next_due_ms = now;
            if let Err(e) = self.engine.repo.set_room_terminal(&id, None) {
                tracing::warn!(room = %id, error = %e, "唤醒时清除终态失败");
            }
        }
        // 0.1) 配置增删/启停对齐：新加或重新启用的房间清终态并立即探测；
        // 已从配置移除的房间清掉内存状态（否则删了重加仍带旧终态）。
        let current: BTreeMap<String, bool> = cfg
            .rooms
            .iter()
            .map(|r| (room_id_for(&r.url), r.is_enabled()))
            .collect();
        {
            let mut seen = self.seen_enabled.lock();
            for (id, enabled) in &current {
                if *enabled && seen.get(id).copied() != Some(true) {
                    let st = rooms.entry(id.clone()).or_default();
                    st.terminated_at_ms = None;
                    st.not_found_streak = 0;
                    st.next_due_ms = now;
                    if let Err(e) = self.engine.repo.set_room_terminal(id, None) {
                        tracing::warn!(room = %id, error = %e, "清除房间终态失败");
                    }
                }
            }
            let gone: Vec<String> = rooms
                .keys()
                .filter(|id| !current.contains_key(*id))
                .cloned()
                .collect();
            for id in gone {
                rooms.remove(&id);
                let _ = self.engine.repo.set_room_terminal(&id, None);
            }
            *seen = current;
        }
        for room in &cfg.rooms {
            if !room.is_enabled() {
                continue;
            }
            // 平台级总开关：`platforms_cfg.<id>.enabled = false` 时整平台停摆。
            //
            // 与房间级开关是**两级**关系，不是替代：平台关掉时下面所有房间都不探，
            // 但房间自己的开关仍然保留原值，重新开平台就恢复原状。这是运维在
            // 「某平台在维护/风控了」时唯一能一次停掉几十个房间的手段。
            if !platform_enabled(cfg, &room.platform) {
                continue;
            }
            let room_id = room_id_for(&room.url);
            if self.engine.is_running(&room_id) {
                // 在录：不动。面板状态由 `run_room` 自己写。
                continue;
            }
            let state = rooms.entry(room_id.clone()).or_default();
            // 终态（账号不存在已摘队）：不再探测，避免「Drop 后下一轮又被
            // `or_default()` 复活」的每 5 分钟循环。满 24h 自动解除复探一次。
            if let Some(at) = state.terminated_at_ms {
                if now.saturating_sub(at) < TERMINAL_RECHECK_MS {
                    continue;
                }
                state.terminated_at_ms = None;
                state.not_found_streak = 0;
                state.next_due_ms = now;
                if let Err(e) = self.engine.repo.set_room_terminal(&room_id, None) {
                    tracing::warn!(room = %room_id, error = %e, "解除房间终态失败");
                } else {
                    tracing::info!(room = %room_id, "终态房间到期复探，重新确认账号状态");
                }
            }
            if now < state.next_due_ms {
                continue;
            }
            // 平台熔断：冷却期内整平台不探测；冷却结束只放行一个半开探针。
            // 房间的 `next_due_ms` 保持原值，熔断一恢复就能立刻回到探测队列。
            // 单房间平台不启用平台熔断（房间级退避已足够，熔断只会自锁）。
            if Self::platform_has_peers(cfg, &room.platform)
                && !self.breaker_allow(&room.platform, now)
            {
                continue;
            }
            out.push((room_id, room.platform.clone()));
        }
        drop(rooms);

        let mut budgets = self.budgets.lock();
        let now_u64 = u64::try_from(now).unwrap_or(0);
        // 超龄请求先丢掉，否则它们会占着队列位置让新请求进不来。
        for budget in budgets.values_mut() {
            report.discarded += budget.expire(now_u64, MAX_PROBE_WAIT_MS).len();
        }
        let mut accepted = Vec::with_capacity(out.len());
        for (room_id, platform) in out {
            let req = ProbeRequest::new(room_id.clone(), platform.clone(), ProbeClass::Single)
                .at(now_u64);
            let budget = Self::budget_of(&mut budgets, cfg, &platform);
            match budget.enqueue(req) {
                vigilrec_capture::EnqueueOutcome::Accepted { evicted } => {
                    if evicted.is_some() {
                        report.discarded += 1;
                    }
                    accepted.push(room_id);
                }
                vigilrec_capture::EnqueueOutcome::Dropped { .. } => {
                    report.discarded += 1;
                }
            }
        }
        report.enqueued = accepted.len();
        accepted
    }

    /// 按预算取出许可并发探测，返回全部结果。
    async fn drain_grants(
        &self,
        now_u64: u64,
        report: &mut RoundReport,
    ) -> Vec<(String, Result<LiveStatus, StreamEnd>)> {
        let mut set = tokio::task::JoinSet::new();
        let mut out = Vec::new();
        let mut pending = 0usize;
        loop {
            // 一次锁内把所有平台的空闲许可取干：每个桶各自受自己的并发上限
            // 约束，抖音桶满了不影响鲍鱼桶继续取。许可以 `(平台, room_id)`
            // 记下来，归还时必须回到**同一个桶**——只按 room_id 还、或还到
            // 任意一个桶，会让并发计数串台（A 平台的 permit 还进 B 平台，
            // B 能超额探测而 A 永远少一个名额）。
            let mut batch: Vec<(String, String)> = Vec::new();
            {
                let mut budgets = self.budgets.lock();
                for (platform, budget) in budgets.iter_mut() {
                    while let Some(grant) = budget.try_acquire(now_u64) {
                        batch.push((platform.clone(), grant.request.room_id));
                    }
                }
            }
            for key in batch {
                pending += 1;
                let engine = self.engine.clone();
                set.spawn(async move {
                    // 阶段总超时：卡死的探测必须归还预算许可，否则一个平台会被
                    // 一个坏房间拖到「整体不探测」。
                    let status =
                        stage_timeout(PROBE_STAGE_TIMEOUT_MS, engine.probe_status(&key.1)).await;
                    (key, status)
                });
            }
            if pending == 0 {
                break;
            }
            // 泵式补发：完成一个就立刻归还许可并再取一次。旧写法等**整批**结束
            // 才继续，同平台超出并发上限的房间（例如鲍鱼第 5 个房间）必须等
            // 下一轮 reconcile（甚至被慢探测拖住），面板上会长时间停在「检测中」。
            let Some(joined) = set.join_next().await else {
                break;
            };
            pending -= 1;
            match joined {
                Ok(((platform, room_id), status)) => {
                    // 许可无论成败都要还：`ProbeBudget` 刻意不做 RAII（探测跨
                    // await，守卫隐式 drop 会让许可数与真实在飞数错位）。
                    if let Some(budget) = self.budgets.lock().get_mut(&platform) {
                        budget.release();
                    }
                    out.push((room_id, status));
                }
                Err(e) => {
                    // 任务 panic：平台与房间 id 都随任务丢了，这一笔许可不会归还。
                    // 接受这点泄漏：panic 本身是 bug，宁可少一个名额也不要猜着还错桶。
                    tracing::warn!("探测任务异常：{e}");
                    report.failed += 1;
                }
            }
        }
        report.probed = out.len();
        out
    }

    /// 尝试开录。返回 `Some(毫秒)` 表示要尽快重试（按连续失败次数指数退避）。
    async fn try_start(&self, room_id: &str, now: i64, report: &mut RoundReport) -> Option<i64> {
        // 上一场已确认「平台在线但拿不到流」→ 5 分钟内不再重开。冷却记在
        // RoomState（不能读 runtime.last_error：探测成功会清掉错误快照，且展示
        // 码会把 agora.* 收敛成 session_failed）。
        if let Some(at) = self.engine.last_no_media_at(room_id) {
            let waited = now.saturating_sub(at);
            if waited < OFFLINE_RETRY_MS {
                return Some(OFFLINE_RETRY_MS - waited);
            }
        }
        // 平台接口偶发失败 / Agora AP 临时失败（软失败）：按连续次数指数退避，
        // 第 2 次起至少 60 秒才重开，避免每轮重开、白打上游。
        if let Some(at) = self.engine.last_soft_error_at(room_id) {
            let streak = self.engine.resolve_fail_streak(room_id);
            if streak >= 2 {
                let backoff = upstream_backoff_ms(streak);
                let waited = now.saturating_sub(at);
                if waited < backoff {
                    return Some(backoff - waited);
                }
            }
        }
        // 上一场直接确认「频道内没有发布者」→ 正常未开播，冷却窗口内不重开；
        // 不写 last_error（面板不报红），只在调度侧冷却。冷却按连续次数指数退避
        // （90s→180s→…→30min），对平台永远报在线的空频道逐步拉长空拉间隔。
        if let Some(at) = self.engine.last_no_publisher_at(room_id) {
            let retry_ms = self.engine.no_publisher_retry_ms(room_id);
            let waited = now.saturating_sub(at);
            if waited < retry_ms {
                return Some(retry_ms - waited);
            }
        }
        // 上一场刚结束（主播下播/断流/失败）：30 秒内不自动重开。平台下播状态
        // 常有数十秒滞后，期间探测仍报在播，不冷却就会把同一场直播反复重开成
        // 一堆碎文件（对齐 girlcams `cooldown = 30s`）。手动开始不受此限。
        if let Some(at) = self.engine.last_session_end_at(room_id) {
            let waited = now.saturating_sub(at);
            if waited < crate::engine::SESSION_END_COOLDOWN_MS {
                return Some(crate::engine::SESSION_END_COOLDOWN_MS - waited);
            }
        }
        // 同平台的启动串行与最小间隔在引擎 `run_room` 里执行（自动/手动
        // 共用同一把平台锁），这里只做并发准入，避免两处重复计时。
        let cfg_snapshot = self.engine.store.load_full();
        let platform = platform_of(&cfg_snapshot, room_id)
            .unwrap_or(UNKNOWN_PLATFORM)
            .to_string();
        let running = self.engine.running_ids();
        let sc = self.sched();
        let admitted = {
            let mut pending = self.pending.lock();
            let mut limits = self.limits.lock();
            *limits = limits_for(&sc, &cfg_snapshot, &running, &pending, &platform);
            if limits.try_acquire(&platform) {
                pending.insert(room_id.to_string(), platform);
                true
            } else {
                false
            }
        };
        if !admitted {
            report.throttled += 1;
            return Some(self.start_retries.lock().on_failure(room_id));
        }
        // 满盘闸门（12§9.1 / docs/01 A2）：这里只判 **archive**（单根、全机共享）。
        // staging 是多根：房间按 `<platform>/<host>` 稳定哈希落根，开录前由
        // `Engine::start_room` 按 `disk_low_at(root)` 只拦落在满根上的会话，
        // 其它根继续录。等生命周期 tick 把空间腾出来，下一轮自然放行。
        if self.lifecycle.lock().archive_stopped() {
            self.pending.lock().remove(room_id);
            report.throttled += 1;
            return Some(self.start_retries.lock().on_failure(room_id));
        }
        let result = self.engine.start_room(room_id, false).await;
        // 成功时槽位由下一轮从引擎在录集合重建；失败时下一轮自然不计。
        self.pending.lock().remove(room_id);
        match result {
            Ok(()) => {
                report.started += 1;
                self.start_retries.lock().on_success(room_id);
                None
            }
            Err(e) => {
                // `room_busy` / `too_many_recordings` 是常态竞争，不该刷错误；
                // 其余（配置被删、平台未知）留痕即可，下一轮还会撞到。
                let code = e.code.as_str();
                match code {
                    "room_busy" | "too_many_recordings" => {
                        report.throttled += 1;
                        Some(self.start_retries.lock().on_failure(room_id))
                    }
                    _ => {
                        report.failed += 1;
                        // 凭据失效单独告警：用户需要在配置里更新 Cookie/Token，
                        // 而不是把它当成普通「网络/上游」错误反复重试。
                        if code == vigilrec_config::errcode::ErrCode::AuthExpired.as_str() {
                            self.engine
                                .alert(
                                    vigilrec_notify::AlertKind::CookieInvalid,
                                    room_id,
                                    &format!("平台鉴权失效，请更新 Cookie/Token：{e}"),
                                )
                                .await;
                        }
                        tracing::debug!(room_id, code, message = %e, "启动录制被拒");
                        // 持久化错误保留 base 下限，退避超过它后接管。
                        Some(self.start_retries.lock().on_failure(room_id).max(
                            room_base_secs(&self.engine.store.load_full(), room_id) as i64 * 1_000,
                        ))
                    }
                }
            }
        }
    }

    /// 按开播规律预测给出的探测间隔（未挂载学习器或模型未就绪时 `None`）。
    ///
    /// 复用 [`vigilrec_capture::schedule_poll_interval`] 的映射：它把
    /// 「活跃度」当 `0..0.8` 的连续量做 `sqrt` 插值到 `[base, max]`，而
    /// `predict_live_soon` 返回的正是「未来两小时开播概率」——语义天然对齐，
    /// 概率 0.8 以上直接按 `base` 探，概率 0 才放到 `max`。
    fn learning_interval(&self, room_id: &str, now: i64, base: u64) -> Option<u64> {
        let learning = self.engine.schedule_learning()?;
        let prob = learning.predict_live_soon(room_id, now, LEARNING_LOOKAHEAD_HOURS)?;
        let sc = self.sched();
        Some(crate::schedule::schedule_poll_interval(
            Some(prob),
            base,
            sc.max_secs.max(base),
        ))
    }

    /// 时段活跃度（供 `poll_interval_for` 用；矩阵未接时返回 `None`）。
    pub fn slot_interval(&self, now_ms: i64, tz_offset_secs: i32) -> u64 {
        let slot = TimeSlot::from_epoch_ms(now_ms, tz_offset_secs);
        let sc = self.sched();
        poll_interval_for(self.schedule.as_ref(), slot, sc.base_secs, sc.max_secs)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn cfg(base: u64) -> SchedulerConfig {
        SchedulerConfig {
            base_secs: base,
            max_secs: SCHEDULE_MAX_SECS.max(base),
            gate_ms: 0,
            max_concurrent: 2,
            per_platform_max: 1,
        }
    }

    #[test]
    fn per_platform_base_secs_override_the_common_one() {
        // 平台配 12 秒、通用 40 秒：同一状态下两者的等待必须不同，否则
        // 「平台独立配置」在调度器里等于没接。
        let c = cfg(40);
        let cool = CoolDown::default();
        assert_eq!(
            decide_for(LiveStatus::Offline, &c, &cool, 12),
            NextAction::Wait(12)
        );
        assert_eq!(
            decide_for(LiveStatus::Offline, &c, &cool, 40),
            NextAction::Wait(40)
        );
        // 平台基数超过全局 max 时按平台值走，不能被上限压回去。
        assert_eq!(
            decide_for(LiveStatus::Offline, &c, &cool, SCHEDULE_MAX_SECS + 30),
            NextAction::Wait(SCHEDULE_MAX_SECS + 30)
        );
    }

    #[test]
    fn live_status_asks_to_start() {
        let c = cfg(20);
        let cool = CoolDown::new();
        assert_eq!(decide(LiveStatus::Public, &c, &cool), NextAction::Start);
    }

    #[test]
    fn upstream_backoff_doubles_and_caps() {
        assert_eq!(upstream_backoff_ms(2), 60_000);
        assert_eq!(upstream_backoff_ms(3), 120_000);
        assert_eq!(upstream_backoff_ms(4), 240_000);
        assert_eq!(upstream_backoff_ms(5), 300_000);
        assert_eq!(upstream_backoff_ms(9), OFFLINE_RETRY_MS);
    }

    #[test]
    fn not_found_is_dropped() {
        let c = cfg(20);
        let cool = CoolDown::new();
        assert_eq!(decide(LiveStatus::NotFound, &c, &cool), NextAction::Drop);
    }

    /// 终态确认器：首次 `not_found` 只等待（不摘队），第二次才 Drop。
    #[test]
    fn not_found_needs_two_consecutive_hits_before_drop() {
        let c = cfg(20);
        let cool = CoolDown::new();
        assert_eq!(NOT_FOUND_CONFIRMATIONS, 2);
        match decide_with_confirmation(LiveStatus::NotFound, &c, &cool, 20, 1) {
            NextAction::Wait(secs) => assert!(secs >= 300, "确认等待不得短于退避：{secs}"),
            other => panic!("首次 not_found 应等待确认，得到 {other:?}"),
        }
        assert_eq!(
            decide_with_confirmation(LiveStatus::NotFound, &c, &cool, 20, 2),
            NextAction::Drop
        );
        // 非终态不受确认器影响。
        assert_eq!(
            decide_with_confirmation(LiveStatus::Public, &c, &cool, 20, 0),
            NextAction::Start
        );
    }

    #[test]
    fn offline_waits_base_interval() {
        let c = cfg(20);
        let cool = CoolDown::new();
        match decide(LiveStatus::Offline, &c, &cool) {
            NextAction::Wait(s) => assert_eq!(s, 20, "无失败时按常规间隔"),
            other => panic!("应为 Wait，得到 {other:?}"),
        }
    }

    #[test]
    fn status_backoff_dominates_base_interval() {
        let c = cfg(20);
        let cool = CoolDown::new();
        // 限流 180s / 封禁 300s / 私有房 5s：都要盖过 20s 的常规间隔
        match decide(LiveStatus::RateLimited, &c, &cool) {
            NextAction::Wait(s) => assert_eq!(s, 180),
            other => panic!("{other:?}"),
        }
        match decide(LiveStatus::Blocked, &c, &cool) {
            NextAction::Wait(s) => assert_eq!(s, 300),
            other => panic!("{other:?}"),
        }
        // 私有房 5s 比常规 20s 短，取最大后仍是 20s——退避只会拉长，不会缩短
        match decide(LiveStatus::Private, &c, &cool) {
            NextAction::Wait(s) => assert_eq!(s, 20),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn consecutive_failures_stretch_interval() {
        let c = cfg(1);
        let mut cool = CoolDown::new();
        for i in 0..6 {
            cool.on_failure(1_000 * i);
        }
        let s = interval_secs(LiveStatus::Offline, &c, &cool);
        assert!(s >= 30, "六次失败后阶梯应到 30s，得到 {s}");
    }

    #[test]
    fn next_due_never_wraps_negative() {
        assert_eq!(next_due_at(1_000, 1), 2_000);
        // ±20%：20 秒基础间隔落在 16..24 秒之间，且多次调用不会全相等。
        let samples: Vec<i64> = (0..32).map(|_| next_poll_due_at(1_000, 20)).collect();
        assert!(
            samples.iter().all(|d| (17_000..=25_000).contains(d)),
            "{samples:?}"
        );
        assert!(
            samples.iter().any(|d| *d < 21_000) && samples.iter().any(|d| *d > 21_000),
            "抖动没有摊开: {samples:?}"
        );
        assert!(next_due_at(i64::MAX - 10, u64::MAX) >= i64::MAX - 10);
    }

    #[test]
    fn scheduler_config_falls_back_to_recorder_interval() {
        let mut c = Config::default();
        c.recorder.interval = 45;
        let profile = c.resolve_profile(None);
        let sc = SchedulerConfig::from_config(&c, &profile);
        assert!(sc.base_secs >= 1);
        assert!(sc.max_concurrent >= 1);
        assert!(sc.per_platform_max >= 1);
        assert!(sc.max_secs >= sc.base_secs);
    }

    #[test]
    fn scheduler_config_derives_fair_per_platform_limit() {
        let mut c = Config::default();
        c.recorder.max_concurrent = 4;
        for (i, platform) in ["twitch", "stripchat"].iter().enumerate() {
            c.rooms.push(vigilrec_config::RoomConfig {
                platform: (*platform).to_string(),
                url: format!("https://example.test/{platform}/{i}"),
                ..Default::default()
            });
        }
        let profile = c.resolve_profile(None);
        let sc = SchedulerConfig::from_config(&c, &profile);
        assert_eq!(sc.max_concurrent, 4);
        assert_eq!(sc.per_platform_max, 2);

        let mut many = Config::default();
        many.recorder.max_concurrent = 4;
        for i in 0..9 {
            many.rooms.push(vigilrec_config::RoomConfig {
                platform: format!("platform-{i}"),
                url: format!("https://example.test/p{i}/{i}"),
                ..Default::default()
            });
        }
        let profile = many.resolve_profile(None);
        let sc = SchedulerConfig::from_config(&many, &profile);
        assert_eq!(sc.per_platform_max, 1, "9 平台 / 4 路上限应每平台 1 路");
    }

    #[test]
    fn admission_limits_seed_running_and_pending_without_double_count() {
        let twitch_url = "https://example.test/twitch/a";
        let strip_url = "https://example.test/stripchat/b";
        let mut c = Config::default();
        c.rooms.push(vigilrec_config::RoomConfig {
            platform: "twitch".to_string(),
            url: twitch_url.to_string(),
            ..Default::default()
        });
        c.rooms.push(vigilrec_config::RoomConfig {
            platform: "stripchat".to_string(),
            url: strip_url.to_string(),
            ..Default::default()
        });
        let sched = SchedulerConfig {
            max_concurrent: 4,
            per_platform_max: 1,
            ..cfg(20)
        };
        let twitch_id = room_id_for(twitch_url);
        let twitch2_id = room_id_for("https://www.twitch.tv/two");
        let strip_id = room_id_for(strip_url);
        let mut pending = BTreeMap::new();
        // 已在录的 twitch 与挂起中的同一房间不能双算；再挂起一个 twitch 和
        // 一个 stripchat，用于验证动态份额（2 个活跃平台 / 4 路 = 每平台 2 路）。
        pending.insert(twitch_id.clone(), "twitch".to_string());
        pending.insert(twitch2_id, "twitch".to_string());
        pending.insert(strip_id, "stripchat".to_string());

        let mut limits = limits_for(&sched, &c, &[twitch_id], &pending, "twitch");
        assert_eq!(limits.global_used(), 3);
        assert_eq!(limits.platform_used("twitch"), 2);
        assert_eq!(limits.platform_used("stripchat"), 1);
        assert!(!limits.try_acquire("twitch"), "平台份额已满必须挡住");
        assert!(limits.try_acquire("third"), "全局还有余量时新平台可进");
        assert_eq!(limits.global_used(), 4);
    }

    #[test]
    fn start_retry_backoff_doubles_and_caps() {
        // 2^n：3s → 6s → 12s → 24s → 48s → 96s → 192s，之后封顶 300s。
        let expected = [
            START_RETRY_MS,
            START_RETRY_MS * 2,
            START_RETRY_MS * 4,
            START_RETRY_MS * 8,
            START_RETRY_MS * 16,
            START_RETRY_MS * 32,
            START_RETRY_MS * 64,
        ];
        for (n, want) in expected.iter().enumerate() {
            assert_eq!(start_retry_backoff_ms(n as u32), *want, "第 {n} 次失败");
        }
        // 再失败也不超过 5 分钟，且不回绕成负数。
        for n in [8, 12, 20, u32::MAX] {
            assert_eq!(start_retry_backoff_ms(n), START_RETRY_MAX_MS, "n={n}");
        }
    }

    /// 平台级开关：显式 `enabled: false` 才停，缺省一律启用。
    ///
    /// 缺省当停用会让出厂 `platforms_cfg: {}` 的全新部署一个房间都跑不起来，
    /// 而用户根本没做过任何操作。
    #[test]
    fn platform_enabled_defaults_to_true_and_honours_explicit_false() {
        let mut c = Config::default();
        assert!(platform_enabled(&c, "douyin"), "缺省必须启用");
        c.platforms_cfg.insert(
            "douyin".into(),
            vigilrec_config::PlatformConfig {
                enabled: false,
                ..Default::default()
            },
        );
        assert!(!platform_enabled(&c, "douyin"));
        // 别的平台不受影响。
        assert!(platform_enabled(&c, "stripchat"));
    }

    #[test]
    fn start_retry_tracker_increments_per_room_and_resets_on_success() {
        let mut t = StartRetryTracker::default();
        assert_eq!(t.failures("a"), 0);
        assert_eq!(t.on_failure("a"), START_RETRY_MS);
        assert_eq!(t.on_failure("a"), START_RETRY_MS * 2);
        assert_eq!(t.failures("a"), 2);
        // 另一房间独立计数，不串扰。
        assert_eq!(t.on_failure("b"), START_RETRY_MS);
        assert_eq!(t.failures("a"), 2);
        // 成功清零，下次失败回到基础间隔。
        t.on_success("a");
        assert_eq!(t.failures("a"), 0);
        assert_eq!(t.on_failure("a"), START_RETRY_MS);
    }

    #[test]
    fn classify_start_error_follows_policy_table() {
        // 凭据失效 → 长暂停 cookie_invalid（不是 10 秒空转）：类别自带该策略。
        for code in ["AUTH_EXPIRED", "cookie_invalid"] {
            let e = StreamEnd::sources(MediaEnd::AuthExpired, code, "凭据失效");
            assert_eq!(
                classify_start_error(&e),
                ErrPolicy::PauseCookie,
                "code={code}"
            );
        }
        // 限流 → RetryAfter（读 retry_after 用的通道）。
        for code in ["rate_limited", "NET_RATE_LIMIT"] {
            let e = StreamEnd::sources(MediaEnd::Fatal, code, "限流")
                .with_recovery(Recovery::RetryAfter(0));
            assert_eq!(
                classify_start_error(&e),
                ErrPolicy::RetryAfter(0),
                "code={code}"
            );
        }
        // 解密材料损坏 → Stop（不空转）。
        let decrypt = StreamEnd::sources(MediaEnd::Fatal, "decrypt_failed", "材料损坏")
            .with_recovery(Recovery::Stop);
        assert_eq!(classify_start_error(&decrypt), ErrPolicy::Stop);
        // 网络/上游/探测瞬时错误 → 短退避 Retry。
        for code in [
            "network",
            "upstream",
            "probe_failed",
            "download_failed",
            "NET_TIMEOUT",
        ] {
            let e = StreamEnd::sources(MediaEnd::Transient, code, "瞬时故障");
            assert_eq!(classify_start_error(&e), ErrPolicy::Retry, "code={code}");
        }
        // 存储/IO/平台未知/房间不存在 → 长暂停。
        for code in [
            "store_failed",
            "io_failed",
            "unknown_platform",
            "room_not_found",
        ] {
            let e = StreamEnd::storage(MediaEnd::Fatal, code, "持久故障")
                .with_recovery(Recovery::PausePermanent);
            assert_eq!(
                classify_start_error(&e),
                ErrPolicy::PausePermanent,
                "code={code}"
            );
        }
        // 防回归：未知码 + `Fatal` + 缺省恢复策略 → 仍按「退避重试」，
        // 不能因为「看起来是致命错误」就凭空变成长暂停或本场停止。
        let unknown = StreamEnd::infra(MediaEnd::Fatal, "something-new", "未知故障");
        assert_eq!(classify_start_error(&unknown), ErrPolicy::Retry);
    }

    #[test]
    fn breaker_requires_multiple_rooms_and_closes_on_success() {
        let mut b = PlatformBreaker::default();
        let now = 1_000_000;
        // 单个房间连续失败到阈值也不得打开平台熔断。
        for i in 1..=BREAKER_FAIL_THRESHOLD {
            assert!(b.allow(now), "第 {i} 次失败前仍应放行");
            assert!(!b.record_failure("room-a", now), "单房间不应打开熔断");
        }
        assert!(!b.is_open());
        // 第二个房间也失败后，失败计数与房间数同时满足阈值才打开。
        assert!(b.record_failure("room-b", now), "多样本跨阈值必须打开");
        assert!(b.is_open());
        assert!(!b.allow(now), "打开后冷却期内不放行");

        // 冷却结束：进入半开，放行一个探针。
        let later = now + BREAKER_OPEN_MS;
        assert!(b.allow(later));
        assert!(!b.allow(later), "半开只放行一个探针");
        // 半开探针成功：闭合复位。
        b.record_success();
        assert!(!b.is_open());
        assert!(b.allow(later + 1));
    }

    #[test]
    fn breaker_half_open_failure_escalates_cooldown() {
        let mut b = PlatformBreaker::default();
        let now = 0;
        // 先由两个房间触发打开。
        for _ in 0..BREAKER_FAIL_THRESHOLD {
            let _ = b.record_failure("r1", now);
        }
        assert!(b.record_failure("r2", now));
        assert!(b.is_open());
        let later = now + BREAKER_OPEN_MS;
        assert!(b.allow(later), "冷却结束放行半开探针");
        assert!(b.record_failure("r1", later), "半开失败必须重新打开");
        assert!(b.is_open());
        // 冷却升级为 2 倍：1 分钟后仍封闭，2 分钟后才半开。
        assert!(!b.allow(later + 1));
        let later2 = later + BREAKER_OPEN_MS * 2;
        assert!(b.allow(later2), "冷却升级后到点才放行");
        assert!(b.record_failure("r1", later2));
        // 再翻倍至 4 倍并封顶。
        assert!(!b.allow(later2 + BREAKER_OPEN_MS * 3));
        assert!(b.allow(later2 + BREAKER_OPEN_MS * 4));
    }

    #[test]
    fn breaker_half_open_does_not_wedge_without_result() {
        let mut b = PlatformBreaker::default();
        let now = 0;
        for _ in 0..BREAKER_FAIL_THRESHOLD {
            let _ = b.record_failure("r1", now);
        }
        let _ = b.record_failure("r2", now);
        let half = now + BREAKER_OPEN_MS;
        assert!(b.allow(half));
        // 半开探针一直没结果：超过一个冷却周期后必须再放行一次，不能永久卡死。
        assert!(!b.allow(half + 1));
        assert!(b.allow(half + BREAKER_OPEN_MS));
    }

    #[test]
    fn probe_retry_delay_backs_off_exponentially_and_caps() {
        assert_eq!(probe_retry_delay_ms(1, None), ERROR_RETRY_MS);
        assert_eq!(probe_retry_delay_ms(2, None), ERROR_RETRY_MS * 2);
        assert_eq!(probe_retry_delay_ms(3, None), ERROR_RETRY_MS * 4);
        assert_eq!(probe_retry_delay_ms(100, None), ERROR_RETRY_MAX_MS);
        // 高错误率降载取更慢的那个。
        assert_eq!(
            probe_retry_delay_ms(1, Some(300)),
            300_000.max(ERROR_RETRY_MS)
        );
    }

    #[test]
    fn initial_probe_jitter_is_stable_and_bounded() {
        let id = "room-jitter-test";
        let a = initial_probe_jitter_ms(id, 120);
        let b = initial_probe_jitter_ms(id, 120);
        assert_eq!(a, b, "同一房间哈希必须稳定");
        assert!((0..=15_000).contains(&a));
        // 基数很小时不超过基数一半。
        let short = initial_probe_jitter_ms(id, 4);
        assert!((0..=2_000).contains(&short));
    }

    #[tokio::test]
    async fn stage_timeout_folds_hung_stage_into_error() {
        let r: Result<(), StreamEnd> = stage_timeout(10, async {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            Ok(())
        })
        .await;
        let end = r.expect_err("超时必须被折成错误");
        assert_eq!(end.code, "stage_timeout");
        // 超时不属于任何业务层：归兜底层，恢复策略保持「退避重试」。
        assert_eq!(end.layer, vigilrec_contract::Layer::Infra);
        assert_eq!(classify_start_error(&end), ErrPolicy::Retry);

        // 正常完成不被误伤。
        let ok = stage_timeout(1_000, async { Ok::<_, StreamEnd>(7) }).await;
        assert_eq!(ok.unwrap(), 7);
    }

    #[test]
    fn only_transient_errors_count_toward_breaker() {
        for code in ["network", "upstream", "probe_failed", "NET_TIMEOUT"] {
            let e = StreamEnd::sources(MediaEnd::Transient, code, "瞬时故障");
            assert!(counts_toward_breaker(&e), "{code} 应计入");
        }
        for e in [
            StreamEnd::control(MediaEnd::Fatal, "unknown_platform", "平台未知")
                .with_recovery(Recovery::PausePermanent),
            StreamEnd::control(MediaEnd::Fatal, "room_not_found", "房间不存在")
                .with_recovery(Recovery::PausePermanent),
            StreamEnd::sources(MediaEnd::AuthExpired, "AUTH_EXPIRED", "凭据失效"),
            StreamEnd::sources(MediaEnd::Fatal, "decrypt_failed", "材料损坏")
                .with_recovery(Recovery::Stop),
        ] {
            assert!(!counts_toward_breaker(&e), "{} 不该计入", e.code);
        }
    }

    #[test]
    fn important_room_halves_poll_base() {
        let mut c = Config::default();
        c.recorder.interval = 40;
        c.rooms.push(vigilrec_config::RoomConfig {
            platform: "stripchat".to_string(),
            url: "https://example.test/sc/important".to_string(),
            important: true,
            ..Default::default()
        });
        let id = room_id_for("https://example.test/sc/important");
        // 重要房间：40s → 20s（减半）。
        assert_eq!(room_base_secs(&c, &id), 20);
        // 非重要：保持 40s。
        let mut c2 = Config::default();
        c2.recorder.interval = 40;
        c2.rooms.push(vigilrec_config::RoomConfig {
            platform: "stripchat".to_string(),
            url: "https://example.test/sc/normal".to_string(),
            important: false,
            ..Default::default()
        });
        let id2 = room_id_for("https://example.test/sc/normal");
        assert_eq!(room_base_secs(&c2, &id2), 40);
    }
}
