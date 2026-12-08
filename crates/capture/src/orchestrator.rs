//! L6 编排层：统一 tick 引擎、周期任务调度、房间状态缓存、状态订阅与并发闸
//! （`docs/2-分层设计/15-L6编排层.md` §11，台账 O-1/O-3/O-4/O-6/O-8/O-9）。
//!
//! # 这一层解决什么
//!
//! 下层（L1~L5）各自都是「给一个房间、给我一个任务」的执行者；**谁来决定此刻该
//! 给哪个房间派什么任务**是这一层的事。500 个房间、9 个平台、每平台限速各不相同，
//! 天真的「对每个房间起一个 while 循环 sleep(interval)」会立刻把 API 打爆——因为
//! 所有循环会在同一秒醒。
//!
//! 所以本层只有四个动作：
//! 1. **统一 tick**（[`TickEngine`]）：所有房间的状态推进共用一个 30s 节拍，
//!    节拍内按房间当前状态分派，而不是每房间自己计时。
//! 2. **周期任务**（[`launcher_specs`]）：八大 launcher 各自跑自己的周期，
//!    跨天任务用 [`secs_until_midnight`] 对齐本地零点而不是「每 24 小时」。
//! 3. **状态缓存 + 合并**（[`RoomCache`]）：同一房间的并发刷新只发一次请求
//!    （coalesce），拿不到刷新权直接跳过而不排队——排队会让刷新延迟随负载线性增长。
//! 4. **状态反向推送**（[`StateHub`]）：编排端订阅缓存，不轮询 API。
//!
//! # 世代号（generation）为什么必须有
//!
//! 上一场录制刚结束、新一场已经开录，中间还飘着一个上场的状态推送。没有世代号时
//! 它会被当成本场状态写进缓存，于是「正在录」的房间被标成「已下播」，下一次 tick
//! 把它关掉——录到一半的流被自己掐断。所有推送与刷新都带 `generation`，不匹配即丢。

use std::collections::BTreeMap;

/// 统一 tick 间隔（毫秒，15§11 的「每 30s 一轮 reconcile」）。
pub const DEFAULT_TICK_INTERVAL_MS: u64 = 30_000;

/// FSM 各态超时的打断步进（毫秒，15§11 的「步进 500ms 响应」）。
pub const FSM_SLEEP_STEP_MS: u64 = 500;

/// 周期任务失败后的重试间隔（毫秒，15§11.2 的 `RETRY_INTERVAL=300s`）。
pub const RETRY_INTERVAL_MS: u64 = 300_000;

/// 周期任务最大重试次数（15§11.2 的 `MAX_RETRIES=3`）。
pub const MAX_RETRIES: u32 = 3;

/// 冷却曲线刷新并发（15§11.2 的 `CGF_REFRESH_CONCURRENCY=5`）。
pub const CGF_REFRESH_CONCURRENCY: usize = 5;

/// 一天毫秒数（跨天对齐用）。
pub const DAY_MS: u64 = 86_400_000;

/// 距离下一个**本地**零点还有多少秒。
///
/// `tz_offset_secs` 必须显式传：容器里 `TZ` 常是 UTC，按 UTC 零点跨天会让
/// 「每天 0 点刷新」在本地 8 点执行，正好撞上早高峰探测。
///
/// 已经恰好在零点时返回 `DAY_MS/1000` 而不是 0——返回 0 会让调用方的
/// `sleep(0)` 立刻返回，跨天任务在零点那一秒内被反复触发。
pub fn secs_until_midnight(now_ms: i64, tz_offset_secs: i32) -> u64 {
    let local_ms = now_ms + i64::from(tz_offset_secs) * 1000;
    // 先降到秒再取模：直接对毫秒取模 86400 得到的是「毫秒在一小时内的余数」，差 1000 倍
    let secs_of_day = local_ms.div_euclid(1000).rem_euclid(86_400);
    let remaining = 86_400 - secs_of_day;
    if remaining <= 0 || remaining >= 86_400 {
        return 86_400;
    }
    remaining as u64
}

/// 周期任务的种类（15§11.5 八大 launcher）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LauncherKind {
    /// 状态监控 / 推送订阅。
    Monitor,
    /// MOUFLON 密钥同步（PSCH 行动态抓取）。
    MouflonSync,
    /// 孤立 meta 清理（13§8.3）。
    MetaCleanup,
    /// 输出目录维护（13§8.4）。
    OutputDirMaintenance,
    /// ffmpeg / 版本自动更新检查。
    UpdateCheck,
    /// 采集负载驱动 AIMD（14§10.3）。
    PpLoadMonitor,
    /// ffmpeg 自动下载安装。
    FfmpegUpdate,
    /// 冷却曲线 / 时段预测刷新（15§11.2）。
    ScheduleRefresh,
}

impl LauncherKind {
    /// 字符串形式（日志与 `/api/launchers` 共用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Monitor => "monitor",
            Self::MouflonSync => "mouflon_sync",
            Self::MetaCleanup => "meta_cleanup",
            Self::OutputDirMaintenance => "output_dir_maintenance",
            Self::UpdateCheck => "update_check",
            Self::PpLoadMonitor => "pp_load_monitor",
            Self::FfmpegUpdate => "ffmpeg_update",
            Self::ScheduleRefresh => "schedule_refresh",
        }
    }

    /// 全部八种。
    pub fn all() -> [Self; 8] {
        [
            Self::Monitor,
            Self::MouflonSync,
            Self::MetaCleanup,
            Self::OutputDirMaintenance,
            Self::UpdateCheck,
            Self::PpLoadMonitor,
            Self::FfmpegUpdate,
            Self::ScheduleRefresh,
        ]
    }
}

/// 一个周期任务的调度规格。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LauncherSpec {
    /// 任务种类。
    pub kind: LauncherKind,
    /// 两次执行之间的间隔（毫秒）。`0` 表示**只按跨天对齐跑**（每天一次）。
    pub interval_ms: u64,
    /// 是否启动即执行一次（不等第一个间隔）。
    pub run_at_startup: bool,
    /// 是否对齐本地零点（跨天任务）。
    pub daily_at_midnight: bool,
    /// 失败重试次数上限。
    pub max_retries: u32,
}

impl LauncherSpec {
    /// 是否按固定间隔重复。
    pub fn is_interval_based(&self) -> bool {
        self.interval_ms > 0
    }

    /// 下次唤醒的等待毫秒数。
    ///
    /// 跨天任务返回「到本地零点的剩余毫秒」；间隔任务返回 `interval_ms`。
    /// 两者都设时取较小值——**先到者先醒**，跨天刷新不该被一个 6 小时的
    /// 间隔任务压住。
    pub fn next_wake_ms(&self, now_ms: i64, tz_offset_secs: i32) -> u64 {
        let mut wait = u64::MAX;
        if self.is_interval_based() {
            wait = self.interval_ms;
        }
        if self.daily_at_midnight {
            wait = wait.min(secs_until_midnight(now_ms, tz_offset_secs) * 1000);
        }
        if wait == u64::MAX {
            // 两者都没配：按 1 小时兜底而不是死循环空转
            return 3_600_000;
        }
        wait
    }
}

/// 八大 launcher 的默认规格。
///
/// 间隔来源：
/// - `monitor` 跟随 tick 节拍（30s），启动即跑（首轮要立刻拿到全部房间状态）；
/// - `mouflon_sync` / `schedule_refresh` 跨天对齐本地零点（密钥与冷却曲线按天更新），
///   同时启动即跑一次（否则首次启动要等到零点才有密钥，HLS 直播全下不了）；
/// - `meta_cleanup` 每小时（13§8.3 的「启动即执行一次，之后每小时」）；
/// - `output_dir_maintenance` 每天零点（13§8.4）；
/// - `update_check` / `ffmpeg_update` 每天零点，但**启动不跑**——刚起来就下载
///   几十 MB 的 ffmpeg 会把首轮录制挤在带宽后面；
/// - `pp_load_monitor` 500ms，与 `LoadSampler` 的采样节拍一致。
pub fn launcher_specs() -> Vec<LauncherSpec> {
    vec![
        LauncherSpec {
            kind: LauncherKind::Monitor,
            interval_ms: DEFAULT_TICK_INTERVAL_MS,
            run_at_startup: true,
            daily_at_midnight: false,
            max_retries: MAX_RETRIES,
        },
        LauncherSpec {
            kind: LauncherKind::MouflonSync,
            interval_ms: 0,
            run_at_startup: true,
            daily_at_midnight: true,
            max_retries: MAX_RETRIES,
        },
        LauncherSpec {
            kind: LauncherKind::MetaCleanup,
            interval_ms: 3_600_000,
            run_at_startup: true,
            daily_at_midnight: false,
            max_retries: MAX_RETRIES,
        },
        LauncherSpec {
            kind: LauncherKind::OutputDirMaintenance,
            interval_ms: 0,
            run_at_startup: false,
            daily_at_midnight: true,
            max_retries: MAX_RETRIES,
        },
        LauncherSpec {
            kind: LauncherKind::UpdateCheck,
            interval_ms: 0,
            run_at_startup: false,
            daily_at_midnight: true,
            max_retries: MAX_RETRIES,
        },
        LauncherSpec {
            kind: LauncherKind::PpLoadMonitor,
            interval_ms: 500,
            run_at_startup: true,
            daily_at_midnight: false,
            max_retries: 0,
        },
        LauncherSpec {
            kind: LauncherKind::FfmpegUpdate,
            interval_ms: 0,
            run_at_startup: false,
            daily_at_midnight: true,
            max_retries: MAX_RETRIES,
        },
        LauncherSpec {
            kind: LauncherKind::ScheduleRefresh,
            interval_ms: 0,
            run_at_startup: true,
            daily_at_midnight: true,
            max_retries: MAX_RETRIES,
        },
    ]
}

/// 查某 launcher 的规格。
pub fn spec_of(kind: LauncherKind) -> LauncherSpec {
    launcher_specs()
        .into_iter()
        .find(|s| s.kind == kind)
        .unwrap_or(LauncherSpec {
            kind,
            interval_ms: 3_600_000,
            run_at_startup: false,
            daily_at_midnight: false,
            max_retries: MAX_RETRIES,
        })
}

/// 重试预算：记录某周期任务的连续失败与下次可重试时刻。
#[derive(Debug, Clone, Default)]
pub struct RetryBudget {
    failures: u32,
    max_retries: u32,
    next_attempt_ms: Option<i64>,
}

impl RetryBudget {
    /// 新建。
    pub fn new(max_retries: u32) -> Self {
        Self {
            failures: 0,
            max_retries,
            next_attempt_ms: None,
        }
    }

    /// 连续失败次数。
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// 是否已耗尽重试。
    pub fn exhausted(&self) -> bool {
        self.failures > self.max_retries
    }

    /// 记录一次失败，返回下次可重试时刻；已耗尽返回 `None`（等下一个正常周期）。
    ///
    /// **耗尽不是放弃**：返回 None 只是不再「立刻重试」，任务照旧按自己的周期跑。
    /// 把耗尽当永久停用会让一次网络抖动永久关掉密钥同步。
    pub fn on_failure(&mut self, now_ms: i64) -> Option<i64> {
        self.failures = self.failures.saturating_add(1);
        if self.failures > self.max_retries {
            self.next_attempt_ms = None;
            return None;
        }
        let at = now_ms + RETRY_INTERVAL_MS as i64;
        self.next_attempt_ms = Some(at);
        Some(at)
    }

    /// 记录一次成功，清空失败计数。
    pub fn on_success(&mut self) {
        self.failures = 0;
        self.next_attempt_ms = None;
    }

    /// 此刻是否该重试。
    pub fn due(&self, now_ms: i64) -> bool {
        matches!(self.next_attempt_ms, Some(at) if now_ms >= at)
    }
}

/// 统一 tick 引擎：所有房间共用一个节拍。
///
/// 为什么不是每房间自己的定时器：500 个房间各起一个 `sleep(interval)` 会在
/// 同一毫秒集体醒来（它们都是启动时创建的），形成每 30s 一次的请求尖峰。
/// 共用节拍 + 节拍内按平台轮转，尖峰被摊平成均匀序列。
#[derive(Debug, Clone)]
pub struct TickEngine {
    interval_ms: u64,
    last_tick_ms: i64,
    ticks: u64,
    seed: u64,
}

impl TickEngine {
    /// 新建；`interval_ms` 为 0 时回落默认值（0 间隔会把 CPU 打满）。
    pub fn new(interval_ms: u64, start_ms: i64) -> Self {
        Self {
            interval_ms: if interval_ms == 0 {
                DEFAULT_TICK_INTERVAL_MS
            } else {
                interval_ms
            },
            last_tick_ms: start_ms,
            ticks: 0,
            seed: 0x9E37_79B9_7F4A_7C15,
        }
    }

    /// 用默认间隔新建。
    pub fn with_default(start_ms: i64) -> Self {
        Self::new(DEFAULT_TICK_INTERVAL_MS, start_ms)
    }

    /// 间隔（毫秒）。
    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }

    /// 已跑过的节拍数。
    pub fn ticks(&self) -> u64 {
        self.ticks
    }

    /// 上次节拍时刻。
    pub fn last_tick_ms(&self) -> i64 {
        self.last_tick_ms
    }

    /// 此刻是否该跑一轮。
    pub fn due(&self, now_ms: i64) -> bool {
        now_ms.saturating_sub(self.last_tick_ms) >= self.interval_ms as i64
    }

    /// 记一轮节拍并返回间隔内应跑的轮数。
    ///
    /// **时钟回拨时不补跑**：`now < last` 只把基准拉回当前并返回 0。补跑会让
    /// 一次 NTP 校正触发几十轮 reconcile，每轮都要打一遍平台 API。
    /// 反过来，长时间挂起（如休眠 2 小时）也**不补跑 240 轮**，最多跑 1 轮——
    /// 房间状态是「当前快照」而不是「待处理事件」，补跑没有意义。
    pub fn advance(&mut self, now_ms: i64) -> u32 {
        if now_ms < self.last_tick_ms {
            self.last_tick_ms = now_ms;
            return 0;
        }
        let elapsed = now_ms - self.last_tick_ms;
        let interval = self.interval_ms as i64;
        if elapsed < interval {
            return 0;
        }
        self.last_tick_ms = now_ms;
        self.ticks = self.ticks.saturating_add(1);
        1
    }

    /// 下一轮应醒的时刻。
    pub fn next_tick_ms(&self) -> i64 {
        self.last_tick_ms + self.interval_ms as i64
    }

    /// 节拍内的错峰偏移（±25%，由稳定 PRNG 给出）。
    ///
    /// 用**确定性** PRNG 而不是随机数：同一房间每轮拿到相同偏移，请求序列可复现，
    /// 排查「为什么这个房间总在 12:00:03 被探测」时能直接对上。
    pub fn stagger_offset_ms(&mut self) -> i64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        let unit = (self.seed % 10_001) as f64 / 10_000.0; // [0,1]
        let span = (self.interval_ms as f64 * 0.25) as i64;
        ((unit * 2.0 - 1.0) * span as f64) as i64
    }
}

/// FSM 各态的打断式等待步进。
///
/// 返回 `steps` 个 `FSM_SLEEP_STEP_MS` 的切片长度与总时长，供调用方按步轮询
/// `stop` 标志。单独提出来是因为「步进多久」在多处（开播等待、收尾等待、
/// 冷却等待）必须一致，否则某个态对停止信号的反应会明显慢于其它态。
pub fn interruptible_steps(total_ms: u64) -> (u32, u64) {
    let step = FSM_SLEEP_STEP_MS;
    let steps = total_ms.div_ceil(step).max(1) as u32;
    (steps, steps as u64 * step)
}

/// 会话退出原因（15§11.3 的 `SessionExit(EndReason)`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionExit {
    /// 到时长上限切分。
    TimeLimit,
    /// 到体积上限切分。
    SizeLimit,
    /// 主动重启录制（换源 / 换 CDN）。
    RestartRecording,
    /// 主播下播。
    StreamEnded,
    /// 用户手动停止。
    Stopped,
    /// 出错退出。
    Failed,
}

impl SessionExit {
    /// 字符串形式。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TimeLimit => "time_limit",
            Self::SizeLimit => "size_limit",
            Self::RestartRecording => "restart",
            Self::StreamEnded => "stream_ended",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }

    /// 退出后是否**保留** `lastIndex`（续切片号）。
    ///
    /// 这是「同一场续切 vs 新一场重编号」的分界：到点切、到量切、换源重启都还是
    /// 同一场直播，片号必须接着数（否则 `-P01` 会覆盖上一次的 `-P01`）；下播、
    /// 手动停、出错则新一场从 `P01` 重来。
    pub fn keeps_last_index(self) -> bool {
        matches!(
            self,
            Self::TimeLimit | Self::SizeLimit | Self::RestartRecording
        )
    }

    /// 退出后是否属于「本场已结束」。
    pub fn ends_session(self) -> bool {
        !self.keeps_last_index()
    }
}

/// `lastIndex` 按 token 分别记账（15§11.3 的「语义陷阱」）。
///
/// 多路由直播（`groupShowPurchased` / `freeSpyExhausted`）会返回多组不同 token 的
/// 播放列表。如果只记一个全局片号，B 路由的第一片会被算成「第 3 片」而跳到
/// 第 3 片的时间点——用户看到的是**重复扣费**（同一段内容买两次）。
#[derive(Debug, Clone, Default)]
pub struct LastIndexLedger {
    slots: BTreeMap<String, u32>,
}

impl LastIndexLedger {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 取某 token 的下一片号（从 1 开始）。
    pub fn next_for(&self, token: &str) -> u32 {
        self.slots.get(token).copied().unwrap_or(0) + 1
    }

    /// 记录某 token 已写到第几片。
    pub fn set(&mut self, token: &str, index: u32) {
        self.slots.insert(token.to_string(), index);
    }

    /// 按退出原因决定是否清空。
    ///
    /// 保留时**一个都不清**（多路由全部续号）；清空时**全清**（新一场所有路由
    /// 都从 P01 起）。只清部分路由会让「同一场里 A 路由续号、B 路由重号」。
    pub fn apply_exit(&mut self, exit: SessionExit) {
        if exit.keeps_last_index() {
            return;
        }
        self.slots.clear();
    }

    /// 当前记录的路由数。
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// 快照（诊断用）。
    pub fn snapshot(&self) -> &BTreeMap<String, u32> {
        &self.slots
    }
}

/// 调度器四态（15§11.3 的 `Armed / Preconfiguring / Recording / Stopping`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulerPhase {
    /// 待命：等主播开播。
    Armed,
    /// 预配置：解析取流地址、准备写盘。
    Preconfiguring,
    /// 录制中。
    Recording,
    /// 收尾中。
    Stopping,
}

impl SchedulerPhase {
    /// 字符串形式。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Armed => "armed",
            Self::Preconfiguring => "preconfiguring",
            Self::Recording => "recording",
            Self::Stopping => "stopping",
        }
    }

    /// 是否占用录制槽位（预配置、录制、收尾都算）。
    pub fn holds_slot(self) -> bool {
        !matches!(self, Self::Armed)
    }
}

/// 允许的状态迁移（15§11.3 的四态环）。
pub const SCHEDULER_TRANSITIONS: &[(SchedulerPhase, SchedulerPhase)] = &[
    (SchedulerPhase::Armed, SchedulerPhase::Preconfiguring),
    (SchedulerPhase::Preconfiguring, SchedulerPhase::Recording),
    (SchedulerPhase::Preconfiguring, SchedulerPhase::Stopping),
    (SchedulerPhase::Preconfiguring, SchedulerPhase::Armed),
    (SchedulerPhase::Recording, SchedulerPhase::Stopping),
    (SchedulerPhase::Stopping, SchedulerPhase::Armed),
];

/// 迁移是否合法。
pub fn scheduler_transition_allowed(from: SchedulerPhase, to: SchedulerPhase) -> bool {
    SCHEDULER_TRANSITIONS.contains(&(from, to))
}

/// 房间的实时状态快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomLiveState {
    /// 是否在线。
    pub online: bool,
    /// 观众数（部分平台有）。
    pub viewers: Option<u64>,
    /// 状态时刻（墙钟毫秒）。
    pub at_ms: i64,
    /// 世代号：同一场直播内不变，换场递增。
    pub generation: u64,
}

impl RoomLiveState {
    /// 新建。
    pub fn new(online: bool, at_ms: i64, generation: u64) -> Self {
        Self {
            online,
            viewers: None,
            at_ms,
            generation,
        }
    }

    /// 带观众数。
    pub fn with_viewers(mut self, viewers: u64) -> Self {
        self.viewers = Some(viewers);
        self
    }
}

/// 刷新权票据：拿到它才有资格发请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshTicket {
    /// 房间 id。
    pub room: String,
    /// 世代号（请求发出时的世代）。
    pub generation: u64,
    /// 挂上订阅的时刻（**先于请求**，15§11.3 的 arm-before-request）。
    pub armed_ms: i64,
}

/// 房间缓存条目。
#[derive(Debug, Clone, Default)]
struct RoomEntry {
    state: Option<RoomLiveState>,
    refreshing: bool,
    generation: u64,
    last_refresh_ms: Option<i64>,
    failures: u32,
}

/// 房间状态缓存：合并并发刷新 + 只读快照（15§11.3 的 `RoomComponent`）。
///
/// 编排端读状态一律走这里，不打平台 API——500 个房间 × 30s 节拍 = 每秒 16 次请求，
/// 而实际状态变化是分钟级，中间 99% 的请求拿回同一份数据。
#[derive(Debug, Default)]
pub struct RoomCache {
    entries: BTreeMap<String, RoomEntry>,
    coalesced: u64,
    stale_dropped: u64,
}

impl RoomCache {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记房间（世代从 1 起）。
    pub fn register(&mut self, room: &str) {
        self.entries
            .entry(room.to_string())
            .or_insert_with(|| RoomEntry {
                generation: 1,
                ..RoomEntry::default()
            });
    }

    /// 已知房间数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 被合并（跳过）的刷新次数。
    pub fn coalesced(&self) -> u64 {
        self.coalesced
    }

    /// 被世代号挡掉的推送数。
    pub fn stale_dropped(&self) -> u64 {
        self.stale_dropped
    }

    /// 取刷新权。
    ///
    /// - 房间未登记：自动登记（新加的房间不该因为忘登记而永远不刷新）；
    /// - 已在刷新中：返回 `None` 并计一次 `coalesced`——**合并而不是排队**，
    ///   排队会让刷新延迟随负载线性增长；
    /// - 否则返回票据，`armed_ms` 记录「先挂订阅再发请求」的时刻。
    pub fn begin_refresh(&mut self, room: &str, now_ms: i64) -> Option<RefreshTicket> {
        self.register(room);
        let entry = self.entries.get_mut(room)?;
        if entry.refreshing {
            self.coalesced = self.coalesced.saturating_add(1);
            return None;
        }
        entry.refreshing = true;
        Some(RefreshTicket {
            room: room.to_string(),
            generation: entry.generation,
            armed_ms: now_ms,
        })
    }

    /// 归还刷新权并写入状态。
    ///
    /// 世代号不匹配的推送**丢弃**：上一场迟到的状态不能覆盖本场。
    /// 返回是否被采纳。
    pub fn finish_refresh(&mut self, ticket: &RefreshTicket, state: RoomLiveState) -> bool {
        let Some(entry) = self.entries.get_mut(&ticket.room) else {
            return false;
        };
        entry.refreshing = false;
        entry.last_refresh_ms = Some(state.at_ms);
        entry.failures = 0;
        if state.generation != ticket.generation {
            self.stale_dropped = self.stale_dropped.saturating_add(1);
            return false;
        }
        entry.state = Some(state);
        true
    }

    /// 刷新失败：归还刷新权并计失败（**不写状态**，保留上一次快照）。
    pub fn fail_refresh(&mut self, ticket: &RefreshTicket) {
        if let Some(entry) = self.entries.get_mut(&ticket.room) {
            entry.refreshing = false;
            entry.failures = entry.failures.saturating_add(1);
        }
    }

    /// 取状态快照。
    pub fn state(&self, room: &str) -> Option<&RoomLiveState> {
        self.entries.get(room)?.state.as_ref()
    }

    /// 是否在线（未知一律当离线，宁可不录也不误开）。
    pub fn is_online(&self, room: &str) -> bool {
        self.state(room).map(|s| s.online).unwrap_or(false)
    }

    /// 连续失败次数。
    pub fn failures(&self, room: &str) -> u32 {
        self.entries.get(room).map(|e| e.failures).unwrap_or(0)
    }

    /// 世代号。
    pub fn generation(&self, room: &str) -> u64 {
        self.entries.get(room).map(|e| e.generation).unwrap_or(0)
    }

    /// 开启新一场（世代号 +1，清状态）。
    pub fn next_generation(&mut self, room: &str) -> u64 {
        self.register(room);
        let entry = self.entries.get_mut(room).expect("register 之后必然存在");
        entry.generation = entry.generation.saturating_add(1);
        entry.state = None;
        entry.generation
    }

    /// 补刷清单：从未刷新过、或超过 `stale_ms`、且当前不在刷新的房间。
    ///
    /// 按 `last_refresh_ms` 升序（最旧优先），`None` 排最前——新加的房间应当
    /// 立刻被探到，而不是排在 500 个老房间后面。
    pub fn catch_up(&self, now_ms: i64, stale_ms: i64) -> Vec<String> {
        let mut out: Vec<(i64, String)> = Vec::new();
        for (room, entry) in &self.entries {
            if entry.refreshing {
                continue;
            }
            let due = match entry.last_refresh_ms {
                None => true,
                Some(at) => now_ms.saturating_sub(at) >= stale_ms,
            };
            if due {
                out.push((entry.last_refresh_ms.unwrap_or(i64::MIN), room.clone()));
            }
        }
        out.sort();
        out.into_iter().map(|(_, r)| r).collect()
    }

    /// 在线房间清单（按 id 排序）。
    pub fn online_rooms(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, e)| e.state.as_ref().is_some_and(|s| s.online))
            .map(|(r, _)| r.clone())
            .collect()
    }

    /// 丢弃某房间（房间被删除）。
    pub fn remove(&mut self, room: &str) -> bool {
        self.entries.remove(room).is_some()
    }
}

/// 状态订阅：编排端订阅缓存，服务端反向推送（15§11 的「状态订阅（反向推送）」）。
///
/// # 为什么是推送不是轮询
///
/// 轮询的问题不在开销而在**延迟与漏帧**：房间 12:00:01 开播、12:00:31 下播，
/// 30s 轮询有 1/30 概率整场错过。推送则由状态监控侧在变化发生时立即投递。
///
/// # 首帧必须补
///
/// 订阅者刚连上时缓存是空的，若只推增量，前端会一直显示「加载中」直到下一次
/// 状态变化——可能几十分钟。所以 [`StateHub::subscribe`] 直接把当前全量快照
/// 作为首帧塞进订阅者的待发队列。
#[derive(Debug, Default)]
pub struct StateHub {
    next_id: u64,
    subs: BTreeMap<u64, Subscriber>,
    latest: BTreeMap<String, RoomLiveState>,
    delivered: u64,
}

#[derive(Debug, Clone, Default)]
struct Subscriber {
    rooms: Option<Vec<String>>,
    pending: Vec<(String, RoomLiveState)>,
    dropped: u64,
}

/// 订阅句柄。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subscription {
    /// 订阅 id。
    pub id: u64,
}

/// 单订阅待发队列上限：慢消费者不能拖住推送方。
pub const SUBSCRIBER_QUEUE_CAP: usize = 512;

impl StateHub {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 订阅全部房间，返回句柄与首帧（当前全量快照）。
    pub fn subscribe_all(&mut self) -> (Subscription, Vec<(String, RoomLiveState)>) {
        self.subscribe(None)
    }

    /// 只订阅指定房间。
    pub fn subscribe_rooms(
        &mut self,
        rooms: Vec<String>,
    ) -> (Subscription, Vec<(String, RoomLiveState)>) {
        self.subscribe(Some(rooms))
    }

    fn subscribe(
        &mut self,
        rooms: Option<Vec<String>>,
    ) -> (Subscription, Vec<(String, RoomLiveState)>) {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        let first_frame: Vec<(String, RoomLiveState)> = self
            .latest
            .iter()
            .filter(|(room, _)| match &rooms {
                None => true,
                Some(list) => list.iter().any(|r| r == *room),
            })
            .map(|(room, st)| (room.clone(), st.clone()))
            .collect();
        self.subs.insert(
            id,
            Subscriber {
                rooms,
                pending: Vec::new(),
                dropped: 0,
            },
        );
        (Subscription { id }, first_frame)
    }

    /// 退订。
    pub fn unsubscribe(&mut self, sub: Subscription) -> bool {
        self.subs.remove(&sub.id).is_some()
    }

    /// 订阅数。
    pub fn subscribers(&self) -> usize {
        self.subs.len()
    }

    /// 已投递条数。
    pub fn delivered(&self) -> u64 {
        self.delivered
    }

    /// 某订阅因队列满被丢弃的条数。
    pub fn dropped(&self, sub: Subscription) -> u64 {
        self.subs.get(&sub.id).map(|s| s.dropped).unwrap_or(0)
    }

    /// 发布一条状态：更新权威快照并投递给所有关心它的订阅者。
    ///
    /// 返回实际入队的订阅数。**慢订阅者丢最旧而不是阻塞推送方**——推送方是
    /// 状态监控线程，阻塞它等于让所有房间的状态一起延迟。
    pub fn publish(&mut self, room: &str, state: RoomLiveState) -> usize {
        self.latest.insert(room.to_string(), state.clone());
        let mut n = 0;
        for sub in self.subs.values_mut() {
            let interested = match &sub.rooms {
                None => true,
                Some(list) => list.iter().any(|r| r == room),
            };
            if !interested {
                continue;
            }
            if sub.pending.len() >= SUBSCRIBER_QUEUE_CAP {
                sub.pending.remove(0);
                sub.dropped = sub.dropped.saturating_add(1);
            }
            sub.pending.push((room.to_string(), state.clone()));
            n += 1;
        }
        self.delivered = self.delivered.saturating_add(n as u64);
        n
    }

    /// 取走某订阅的全部待发事件。
    pub fn drain(&mut self, sub: Subscription) -> Vec<(String, RoomLiveState)> {
        match self.subs.get_mut(&sub.id) {
            Some(s) => std::mem::take(&mut s.pending),
            None => Vec::new(),
        }
    }

    /// 权威快照（`/api/rooms` 冷启动用）。
    pub fn snapshot(&self) -> &BTreeMap<String, RoomLiveState> {
        &self.latest
    }
}

/// 全局 / 平台双层并发闸（台账 O-9，02§3.2）。
///
/// # 为什么要两层
///
/// 只有全局闸时，50 个 twitch 房间会把 64 个许可全占住，同平台的其余请求排队，
/// 而 stripchat 一个都进不来——平台 A 的洪峰把平台 B 饿死。只有平台闸时，
/// 9 个平台各占 16 个就会把整机连接数推到 144，撞上运营商与目标站的连接上限。
///
/// # 顺序：先平台后全局
///
/// 先拿平台许可再拿全局许可。反过来时会出现「拿到全局许可、平台许可却满了」，
/// 只能挂着全局许可等——等于把全局并发降成了单平台并发。
#[derive(Debug, Clone)]
pub struct ConcurrencyLimits {
    global_max: usize,
    per_platform_max: usize,
    global_used: usize,
    platform_used: BTreeMap<String, usize>,
}

impl ConcurrencyLimits {
    /// 新建；两个上限都钳 ≥1（0 会让所有请求永远进不来）。
    pub fn new(global_max: usize, per_platform_max: usize) -> Self {
        Self {
            global_max: global_max.max(1),
            per_platform_max: per_platform_max.max(1),
            global_used: 0,
            platform_used: BTreeMap::new(),
        }
    }

    /// 用当前已占用槽位的平台清单重建一个闸。
    ///
    /// 调度层没有录制结束回调：每轮准入前从引擎在录集合 + 尚未落地的挂起集合
    /// 重新构造，就能让自然结束/取消自动释放槽位，同时保留 `try_acquire` 的
    /// 原子准入语义。重复平台只累加，不在这里截断——超出上限时由 `global_saturated`
    /// / `platform_saturated` 拒绝新请求。
    pub fn from_running<I, S>(global_max: usize, per_platform_max: usize, running: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut this = Self::new(global_max, per_platform_max);
        for platform in running {
            *this
                .platform_used
                .entry(platform.as_ref().to_string())
                .or_insert(0) += 1;
            this.global_used += 1;
        }
        this
    }

    /// 全局上限。
    pub fn global_max(&self) -> usize {
        self.global_max
    }

    /// 单平台上限。
    pub fn per_platform_max(&self) -> usize {
        self.per_platform_max
    }

    /// 全局占用。
    pub fn global_used(&self) -> usize {
        self.global_used
    }

    /// 某平台占用。
    pub fn platform_used(&self, platform: &str) -> usize {
        self.platform_used.get(platform).copied().unwrap_or(0)
    }

    /// 某平台是否已满。
    pub fn platform_saturated(&self, platform: &str) -> bool {
        self.platform_used(platform) >= self.per_platform_max
    }

    /// 全局是否已满。
    pub fn global_saturated(&self) -> bool {
        self.global_used >= self.global_max
    }

    /// 申请一个槽位；平台先满则拒绝（**不等待**，由调用方下一轮重试）。
    pub fn try_acquire(&mut self, platform: &str) -> bool {
        if self.platform_saturated(platform) || self.global_saturated() {
            return false;
        }
        *self.platform_used.entry(platform.to_string()).or_insert(0) += 1;
        self.global_used += 1;
        true
    }

    /// 归还槽位（未持有时是 no-op，不会把计数压成负数）。
    pub fn release(&mut self, platform: &str) {
        if let Some(v) = self.platform_used.get_mut(platform) {
            if *v > 0 {
                *v -= 1;
                self.global_used = self.global_used.saturating_sub(1);
            }
            if *v == 0 {
                self.platform_used.remove(platform);
            }
        }
    }

    /// 此刻还能进几个（全局与平台取小）。
    pub fn available(&self, platform: &str) -> usize {
        let g = self.global_max.saturating_sub(self.global_used);
        let p = self
            .per_platform_max
            .saturating_sub(self.platform_used(platform));
        g.min(p)
    }

    /// 最空的平台（给「不限平台」的批量任务挑一个）。
    pub fn least_loaded(&self, candidates: &[&str]) -> Option<String> {
        candidates
            .iter()
            .max_by_key(|p| self.available(p))
            .filter(|p| self.available(p) > 0)
            .map(|p| p.to_string())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const TZ_CST: i32 = 8 * 3600;

    #[test]
    fn midnight_alignment_uses_local_time() {
        // 2024-01-01 00:00:00 UTC = 08:00 CST → 距本地零点 16 小时
        let now = 1_704_067_200_000i64;
        assert_eq!(secs_until_midnight(now, TZ_CST), 16 * 3600);
        // 同一时刻按 UTC 只有 24 小时
        assert_eq!(secs_until_midnight(now, 0), 86_400);
    }

    #[test]
    fn midnight_alignment_is_never_zero() {
        // 恰好本地零点
        let midnight_cst = 1_704_067_200_000i64 - 8 * 3_600_000;
        let s = secs_until_midnight(midnight_cst, TZ_CST);
        assert_eq!(s, 86_400);
    }

    #[test]
    fn midnight_alignment_handles_negative_epoch() {
        // 1970 之前（时钟错乱）也不应返回 0 或负数
        let s = secs_until_midnight(-1_000, 0);
        assert!((1..=86_400).contains(&s));
    }

    #[test]
    fn launcher_list_matches_doc() {
        let specs = launcher_specs();
        assert_eq!(specs.len(), 8);
        let names: Vec<&str> = specs.iter().map(|s| s.kind.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "monitor",
                "mouflon_sync",
                "meta_cleanup",
                "output_dir_maintenance",
                "update_check",
                "pp_load_monitor",
                "ffmpeg_update",
                "schedule_refresh",
            ]
        );
        assert_eq!(LauncherKind::all().len(), 8);
    }

    #[test]
    fn launcher_specs_have_sane_cadence() {
        for spec in launcher_specs() {
            assert!(
                spec.is_interval_based() || spec.daily_at_midnight,
                "{} 既没间隔也不跨天，等于永不执行",
                spec.kind.as_str()
            );
        }
        // 密钥同步与冷却曲线必须启动即跑，否则首启要等到零点
        assert!(spec_of(LauncherKind::MouflonSync).run_at_startup);
        assert!(spec_of(LauncherKind::ScheduleRefresh).run_at_startup);
        // 更新类不能启动即跑（抢带宽）
        assert!(!spec_of(LauncherKind::FfmpegUpdate).run_at_startup);
        assert!(!spec_of(LauncherKind::UpdateCheck).run_at_startup);
        // 负载监控跟随采样节拍
        assert_eq!(spec_of(LauncherKind::PpLoadMonitor).interval_ms, 500);
    }

    #[test]
    fn next_wake_takes_the_earlier_of_two() {
        let spec = LauncherSpec {
            kind: LauncherKind::MouflonSync,
            interval_ms: 6 * 3_600_000,
            run_at_startup: false,
            daily_at_midnight: true,
            max_retries: 3,
        };
        // 距零点 1 小时 → 取 1 小时而不是 6 小时
        let now = 1_704_067_200_000i64 - 8 * 3_600_000 + 23 * 3_600_000;
        assert_eq!(spec.next_wake_ms(now, TZ_CST), 3_600_000);
    }

    #[test]
    fn next_wake_without_any_cadence_falls_back() {
        let spec = LauncherSpec {
            kind: LauncherKind::Monitor,
            interval_ms: 0,
            run_at_startup: false,
            daily_at_midnight: false,
            max_retries: 0,
        };
        assert_eq!(spec.next_wake_ms(0, 0), 3_600_000);
    }

    #[test]
    fn retry_budget_counts_and_exhausts() {
        let mut b = RetryBudget::new(3);
        assert!(!b.exhausted());
        for i in 0..3 {
            assert!(b.on_failure(1_000 + i).is_some());
        }
        assert_eq!(b.failures(), 3);
        assert!(!b.exhausted());
        // 第 4 次超限
        assert!(b.on_failure(2_000).is_none());
        assert!(b.exhausted());
        // 耗尽后不再立刻重试，但成功会复位
        b.on_success();
        assert!(!b.exhausted());
        assert_eq!(b.failures(), 0);
    }

    #[test]
    fn retry_budget_due_respects_interval() {
        let mut b = RetryBudget::new(3);
        let at = b.on_failure(1_000).unwrap();
        assert_eq!(at, 1_000 + RETRY_INTERVAL_MS as i64);
        assert!(!b.due(at - 1));
        assert!(b.due(at));
    }

    #[test]
    fn tick_engine_fires_on_interval() {
        let mut e = TickEngine::new(1_000, 0);
        assert!(!e.due(999));
        assert!(e.due(1_000));
        assert_eq!(e.advance(999), 0);
        assert_eq!(e.advance(1_000), 1);
        assert_eq!(e.ticks(), 1);
        assert_eq!(e.next_tick_ms(), 2_000);
    }

    #[test]
    fn tick_engine_never_catches_up() {
        let mut e = TickEngine::new(1_000, 0);
        // 挂起 2 小时：只跑一轮，不补 7200 轮
        assert_eq!(e.advance(7_200_000), 1);
        assert_eq!(e.ticks(), 1);
    }

    #[test]
    fn tick_engine_handles_clock_rewind() {
        let mut e = TickEngine::new(1_000, 10_000);
        assert_eq!(e.advance(5_000), 0);
        assert_eq!(e.last_tick_ms(), 5_000);
        // 回拨后从新基准继续
        assert_eq!(e.advance(6_000), 1);
    }

    #[test]
    fn tick_engine_zero_interval_falls_back() {
        assert_eq!(
            TickEngine::new(0, 0).interval_ms(),
            DEFAULT_TICK_INTERVAL_MS
        );
    }

    #[test]
    fn stagger_offset_stays_within_quarter() {
        let mut e = TickEngine::new(10_000, 0);
        for _ in 0..100 {
            let off = e.stagger_offset_ms();
            assert!(off.abs() <= 2_500, "偏移 {off} 超出 ±25%");
        }
        // 确定性：同一初始状态给同一序列
        let mut a = TickEngine::new(10_000, 0);
        let mut b = TickEngine::new(10_000, 0);
        for _ in 0..10 {
            assert_eq!(a.stagger_offset_ms(), b.stagger_offset_ms());
        }
    }

    #[test]
    fn interruptible_steps_round_up() {
        assert_eq!(interruptible_steps(0), (1, 500));
        assert_eq!(interruptible_steps(500), (1, 500));
        assert_eq!(interruptible_steps(501), (2, 1_000));
        assert_eq!(interruptible_steps(1_200), (3, 1_500));
    }

    #[test]
    fn session_exit_index_semantics() {
        for exit in [
            SessionExit::TimeLimit,
            SessionExit::SizeLimit,
            SessionExit::RestartRecording,
        ] {
            assert!(exit.keeps_last_index(), "{} 应保留片号", exit.as_str());
            assert!(!exit.ends_session());
        }
        for exit in [
            SessionExit::StreamEnded,
            SessionExit::Stopped,
            SessionExit::Failed,
        ] {
            assert!(!exit.keeps_last_index(), "{} 应重置片号", exit.as_str());
            assert!(exit.ends_session());
        }
    }

    #[test]
    fn last_index_ledger_keeps_all_routes_on_rollover() {
        let mut l = LastIndexLedger::new();
        l.set("groupShowPurchased", 3);
        l.set("freeSpyExhausted", 7);
        l.apply_exit(SessionExit::TimeLimit);
        assert_eq!(l.next_for("groupShowPurchased"), 4);
        assert_eq!(l.next_for("freeSpyExhausted"), 8);
    }

    #[test]
    fn last_index_ledger_clears_all_routes_on_new_session() {
        let mut l = LastIndexLedger::new();
        l.set("a", 3);
        l.set("b", 7);
        l.apply_exit(SessionExit::StreamEnded);
        assert!(l.is_empty());
        assert_eq!(l.next_for("a"), 1);
        assert_eq!(l.next_for("b"), 1);
    }

    #[test]
    fn last_index_starts_at_one() {
        let l = LastIndexLedger::new();
        assert_eq!(l.next_for("x"), 1);
        assert_eq!(l.len(), 0);
    }

    #[test]
    fn scheduler_phases_and_transitions() {
        assert_eq!(SchedulerPhase::Armed.as_str(), "armed");
        assert!(!SchedulerPhase::Armed.holds_slot());
        assert!(SchedulerPhase::Preconfiguring.holds_slot());
        assert!(SchedulerPhase::Recording.holds_slot());
        assert!(SchedulerPhase::Stopping.holds_slot());

        assert!(scheduler_transition_allowed(
            SchedulerPhase::Armed,
            SchedulerPhase::Preconfiguring
        ));
        assert!(scheduler_transition_allowed(
            SchedulerPhase::Stopping,
            SchedulerPhase::Armed
        ));
        // 录制不能直接回 Armed（必须先收尾）
        assert!(!scheduler_transition_allowed(
            SchedulerPhase::Recording,
            SchedulerPhase::Armed
        ));
        // 待命不能直接进录制（必须先预配置）
        assert!(!scheduler_transition_allowed(
            SchedulerPhase::Armed,
            SchedulerPhase::Recording
        ));
    }

    #[test]
    fn room_cache_coalesces_concurrent_refresh() {
        let mut c = RoomCache::new();
        let t = c.begin_refresh("r1", 1_000).unwrap();
        // 第二次拿不到
        assert!(c.begin_refresh("r1", 1_001).is_none());
        assert_eq!(c.coalesced(), 1);
        // 别的房间不受影响
        assert!(c.begin_refresh("r2", 1_002).is_some());
        c.finish_refresh(&t, RoomLiveState::new(true, 1_003, t.generation));
        assert!(c.is_online("r1"));
        // 归还后可再拿
        assert!(c.begin_refresh("r1", 1_004).is_some());
    }

    #[test]
    fn room_cache_drops_stale_generation() {
        let mut c = RoomCache::new();
        c.register("r1");
        let gen1 = c.generation("r1");
        let t1 = c.begin_refresh("r1", 1_000).unwrap();
        c.finish_refresh(&t1, RoomLiveState::new(true, 1_001, gen1));
        assert!(c.is_online("r1"));

        // 换场
        let gen2 = c.next_generation("r1");
        assert_eq!(gen2, gen1 + 1);
        assert!(!c.is_online("r1"));

        // 上一场迟到的推送（旧世代）必须被丢弃
        let t2 = c.begin_refresh("r1", 2_000).unwrap();
        assert!(!c.finish_refresh(&t2, RoomLiveState::new(true, 2_001, gen1)));
        assert_eq!(c.stale_dropped(), 1);
        assert!(!c.is_online("r1"), "迟到状态不该把新场标成在线");

        // 本场的推送被采纳
        let t3 = c.begin_refresh("r1", 2_100).unwrap();
        assert!(c.finish_refresh(&t3, RoomLiveState::new(true, 2_101, gen2)));
        assert!(c.is_online("r1"));
    }

    #[test]
    fn room_cache_keeps_last_state_on_failure() {
        let mut c = RoomCache::new();
        let t = c.begin_refresh("r1", 1_000).unwrap();
        c.finish_refresh(&t, RoomLiveState::new(true, 1_001, t.generation));
        let t2 = c.begin_refresh("r1", 2_000).unwrap();
        c.fail_refresh(&t2);
        assert_eq!(c.failures("r1"), 1);
        // 失败不清状态
        assert!(c.is_online("r1"));
        // 成功清失败计数
        let t3 = c.begin_refresh("r1", 3_000).unwrap();
        c.finish_refresh(&t3, RoomLiveState::new(true, 3_001, t3.generation));
        assert_eq!(c.failures("r1"), 0);
    }

    #[test]
    fn catch_up_prioritises_never_refreshed() {
        let mut c = RoomCache::new();
        let t = c.begin_refresh("old", 1_000).unwrap();
        c.finish_refresh(&t, RoomLiveState::new(false, 1_000, t.generation));
        c.register("fresh");
        let due = c.catch_up(10_000, 5_000);
        assert_eq!(due, vec!["fresh".to_string(), "old".to_string()]);
    }

    #[test]
    fn catch_up_skips_fresh_and_in_flight() {
        let mut c = RoomCache::new();
        let t = c.begin_refresh("r1", 9_000).unwrap();
        c.finish_refresh(&t, RoomLiveState::new(false, 9_000, t.generation));
        // 未到陈旧阈值
        assert!(c.catch_up(10_000, 5_000).is_empty());
        // 到阈值但正在刷新
        let _held = c.begin_refresh("r1", 15_000).unwrap();
        assert!(c.catch_up(20_000, 5_000).is_empty());
    }

    #[test]
    fn online_rooms_are_sorted_and_filtered() {
        let mut c = RoomCache::new();
        for (room, online) in [("b", true), ("a", false), ("c", true)] {
            let t = c.begin_refresh(room, 1_000).unwrap();
            c.finish_refresh(&t, RoomLiveState::new(online, 1_000, t.generation));
        }
        assert_eq!(c.online_rooms(), vec!["b".to_string(), "c".to_string()]);
    }

    #[test]
    fn room_cache_remove_forgets_room() {
        let mut c = RoomCache::new();
        c.register("r1");
        assert_eq!(c.len(), 1);
        assert!(c.remove("r1"));
        assert!(!c.remove("r1"));
        assert!(c.is_empty());
    }

    #[test]
    fn hub_subscribe_delivers_first_frame() {
        let mut hub = StateHub::new();
        hub.publish("r1", RoomLiveState::new(true, 1_000, 1));
        hub.publish("r2", RoomLiveState::new(false, 1_001, 1));
        let (sub, first) = hub.subscribe_all();
        assert_eq!(first.len(), 2, "首帧必须是全量快照");
        assert!(hub.drain(sub).is_empty());
    }

    #[test]
    fn hub_room_filter_only_delivers_subscribed_rooms() {
        let mut hub = StateHub::new();
        let (sub, _) = hub.subscribe_rooms(vec!["r1".to_string()]);
        assert_eq!(hub.publish("r1", RoomLiveState::new(true, 1_000, 1)), 1);
        assert_eq!(hub.publish("r2", RoomLiveState::new(true, 1_001, 1)), 0);
        let got = hub.drain(sub);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "r1");
    }

    #[test]
    fn hub_unsubscribe_stops_delivery() {
        let mut hub = StateHub::new();
        let (sub, _) = hub.subscribe_all();
        assert!(hub.unsubscribe(sub));
        assert_eq!(hub.publish("r1", RoomLiveState::new(true, 1_000, 1)), 0);
        assert!(hub.drain(sub).is_empty());
        assert!(!hub.unsubscribe(sub));
    }

    #[test]
    fn hub_drops_oldest_for_slow_subscriber() {
        let mut hub = StateHub::new();
        let (sub, _) = hub.subscribe_all();
        for i in 0..(SUBSCRIBER_QUEUE_CAP + 10) {
            hub.publish("r1", RoomLiveState::new(true, i as i64, 1));
        }
        assert_eq!(hub.dropped(sub), 10);
        let got = hub.drain(sub);
        assert_eq!(got.len(), SUBSCRIBER_QUEUE_CAP);
        // 丢的是最旧的：队首应该是第 10 条
        assert_eq!(got[0].1.at_ms, 10);
    }

    #[test]
    fn hub_snapshot_reflects_latest() {
        let mut hub = StateHub::new();
        hub.publish("r1", RoomLiveState::new(true, 1_000, 1));
        hub.publish("r1", RoomLiveState::new(false, 2_000, 1));
        assert!(!hub.snapshot()["r1"].online);
    }

    #[test]
    fn concurrency_enforces_both_layers() {
        let mut l = ConcurrencyLimits::new(4, 2);
        assert!(l.try_acquire("twitch"));
        assert!(l.try_acquire("twitch"));
        // 平台满
        assert!(!l.try_acquire("twitch"));
        assert!(l.platform_saturated("twitch"));
        // 其它平台仍可进
        assert!(l.try_acquire("stripchat"));
        assert!(l.try_acquire("stripchat"));
        // 全局满
        assert!(l.global_saturated());
        assert!(!l.try_acquire("bilibili"));
        // 归还后恢复
        l.release("twitch");
        assert!(!l.global_saturated());
        assert!(l.try_acquire("bilibili"));
    }

    #[test]
    fn concurrency_release_is_saturating() {
        let mut l = ConcurrencyLimits::new(4, 2);
        l.release("never-acquired");
        assert_eq!(l.global_used(), 0);
        l.try_acquire("x");
        l.release("x");
        l.release("x");
        assert_eq!(l.global_used(), 0);
        assert_eq!(l.platform_used("x"), 0);
    }

    #[test]
    fn concurrency_zero_limits_are_clamped() {
        let mut l = ConcurrencyLimits::new(0, 0);
        assert_eq!(l.global_max(), 1);
        assert_eq!(l.per_platform_max(), 1);
        assert!(l.try_acquire("p"));
        assert!(!l.try_acquire("p"));
    }

    #[test]
    fn concurrency_from_running_seeds_both_layers() {
        let mut l = ConcurrencyLimits::from_running(4, 2, ["twitch", "twitch", "stripchat"]);
        assert_eq!(l.global_used(), 3);
        assert_eq!(l.platform_used("twitch"), 2);
        assert_eq!(l.platform_used("stripchat"), 1);
        assert!(l.platform_saturated("twitch"));
        assert!(!l.global_saturated());
        // 重建后仍按原上限准入：twitch 平台已满，stripchat 还有 1 个槽。
        assert!(!l.try_acquire("twitch"));
        assert!(l.try_acquire("stripchat"));
        assert!(l.global_saturated());
    }

    #[test]
    fn concurrency_available_and_least_loaded() {
        let mut l = ConcurrencyLimits::new(10, 4);
        l.try_acquire("a");
        l.try_acquire("a");
        l.try_acquire("b");
        assert_eq!(l.available("a"), 2);
        assert_eq!(l.available("b"), 3);
        assert_eq!(l.least_loaded(&["a", "b"]).as_deref(), Some("b"));
        // 全满时无候选
        for _ in 0..4 {
            l.try_acquire("a");
            l.try_acquire("b");
        }
        assert!(l.least_loaded(&["a", "b"]).is_none());
    }

    #[test]
    fn constants_match_doc() {
        const {
            assert!(DEFAULT_TICK_INTERVAL_MS == 30_000);
            assert!(FSM_SLEEP_STEP_MS == 500);
            assert!(RETRY_INTERVAL_MS == 300_000);
            assert!(MAX_RETRIES == 3);
            assert!(CGF_REFRESH_CONCURRENCY == 5);
        }
    }
}
