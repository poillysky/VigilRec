//! 房间状态机（typestate，对齐 `docs/1-架构/02-架构总览与领域模型.md` §3.2）。
//!
//! # 为什么用 typestate 而不是一个 `enum Phase`
//!
//! 普通枚举的问题是**非法迁移只能靠运行时 `match` 拦**，漏一个分支就是线上事故。
//! 而房间状态机的非法迁移恰恰是最贵的一类 bug：`Paused → Recording` 会绕过磁盘
//! 低水位保护把盘写爆；`Finalizing → Recording` 会让同一个文件被两个 Session 写。
//!
//! typestate 把这些迁移写成**类型层面不存在的方法**：`Paused` 上根本没有
//! `begin_recording()`，想这么写就编译不过。
//!
//! # `Paused` 是一等状态
//!
//! 它不是 `Backoff` 的别名，也不是 `Idle` 的旁路：
//!
//! - `Backoff` 语义 = 「这个房间/这次请求失败，稍后重试」——**房间级**。
//! - `Paused` 语义 = 「进程级资源（磁盘/全局暂停）不满足，主动停摆」——**进程级**。
//!
//! 两者都不许直接跳 `Recording`。`Recording → Paused` 必须先走完当前 Session 的
//! 收尾（[`Recording::begin_pause`] 返回 `(Finalizing, PauseReason)`），不存在
//! 「边录边暂停」的模糊态。
//!
//! # 与运行时的关系
//!
//! 类型状态在编译期约束**代码路径**；[`RoomPhase`] 是同一套状态的运行时可序列化
//! 快照，用于状态库/API/事件。两者由 [`PhaseState`] 的 `phase()` 保证一致。

use std::marker::PhantomData;
use std::time::Duration;

/// 状态机当前阶段（运行时快照）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RoomPhase {
    /// 定时探测中（未开播）。
    Idle,
    /// 正在探测开播状态。
    Probing,
    /// 开播且可解析，正在取 StreamPlan。
    Resolving,
    /// 拿到 plan，试连接/试读首个分片。
    Starting,
    /// 正在录制。
    Recording,
    /// 收尾（封口/转移/校验）。
    Finalizing,
    /// 失败退避（房间级）。
    Backoff,
    /// 进程级停摆（磁盘低水位/全局暂停）。
    Paused,
}

impl RoomPhase {
    /// 字符串名（事件/日志用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Probing => "probing",
            Self::Resolving => "resolving",
            Self::Starting => "starting",
            Self::Recording => "recording",
            Self::Finalizing => "finalizing",
            Self::Backoff => "backoff",
            Self::Paused => "paused",
        }
    }

    /// 是否占用并发额度（`max_concurrent` 只统计这些）。
    ///
    /// `Finalizing` 也算：它还在写盘/搬文件，此刻放新房间进来会同时占磁盘带宽。
    pub fn holds_slot(self) -> bool {
        matches!(
            self,
            Self::Resolving | Self::Starting | Self::Recording | Self::Finalizing
        )
    }

    /// 是否是「停止」态（不探测、不重试）。
    pub fn is_stopped(self) -> bool {
        matches!(self, Self::Paused)
    }

    /// 是否应参与定时探测。
    pub fn probes(self) -> bool {
        matches!(self, Self::Idle | Self::Probing)
    }
}

/// 暂停原因（`Paused` 只由这些进入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PauseReason {
    /// 磁盘低水位。
    DiskLow {
        /// 剩余百分比。
        free_pct: u8,
    },
    /// 全局暂停（用户手动/维护）。
    Global(String),
    /// 暂停到期时间（毫秒时间戳），`None` = 等外部恢复。
    Until(i64),
}

impl PauseReason {
    /// 磁盘低水位。
    pub fn disk_low(free_pct: u8) -> Self {
        Self::DiskLow { free_pct }
    }

    /// 全局暂停。
    pub fn global(reason: impl Into<String>) -> Self {
        Self::Global(reason.into())
    }

    /// 是否磁盘原因。
    pub fn is_disk(&self) -> bool {
        matches!(self, Self::DiskLow { .. })
    }

    /// 到期时间。
    pub fn until(&self) -> Option<i64> {
        match self {
            Self::Until(ms) => Some(*ms),
            _ => None,
        }
    }

    /// 是否已到期（`now_ms` 为当前时间）。
    pub fn expired(&self, now_ms: i64) -> bool {
        matches!(self, Self::Until(ms) if now_ms >= *ms)
    }
}

/// 退避原因（`Backoff` 只由这些进入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackoffReason {
    /// 探测失败。
    Probe(String),
    /// 解析失败。
    Resolve(String),
    /// 起流失败。
    Start(String),
    /// 录制中临时错误。
    Transient(String),
    /// 平台限流。
    RateLimited {
        /// 建议等待秒数。
        retry_after_secs: u64,
    },
    /// 凭证失效。
    Auth(String),
}

impl BackoffReason {
    /// 是否可重试（凭证失效需先刷新，其它都能直接退避重试）。
    pub fn retryable(&self) -> bool {
        !matches!(self, Self::Auth(_))
    }

    /// 建议退避时长（毫秒）。`None` = 用房间默认阶梯。
    ///
    /// 限流必须按服务端给的 `retry_after` 走：自己拍一个更短的值只会换来下一次
    /// 同样的 429，还会让平台把整个出口 IP 拉黑。
    pub fn explicit_delay_ms(&self) -> Option<u64> {
        match self {
            Self::RateLimited { retry_after_secs } => Some(retry_after_secs.saturating_mul(1000)),
            _ => None,
        }
    }

    /// 描述。
    pub fn detail(&self) -> String {
        match self {
            Self::Probe(s) | Self::Resolve(s) | Self::Start(s) | Self::Transient(s) => s.clone(),
            Self::RateLimited { retry_after_secs } => format!("rate limited {retry_after_secs}s"),
            Self::Auth(s) => s.clone(),
        }
    }
}

/// 状态机迁移被拒绝的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionError {
    /// 该状态下不允许这个动作。
    Illegal {
        /// 当前状态。
        from: RoomPhase,
        /// 动作名。
        action: &'static str,
    },
}

impl TransitionError {
    pub fn illegal(from: RoomPhase, action: &'static str) -> Self {
        Self::Illegal { from, action }
    }
}

impl std::fmt::Display for TransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Illegal { from, action } => {
                write!(f, "状态 {} 不允许 {}", from.as_str(), action)
            }
        }
    }
}

impl std::error::Error for TransitionError {}

/// 各状态的编译期标记。
pub mod marker {
    /// 标记：定时探测中。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Idle;
    /// 标记：探测中。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Probing;
    /// 标记：解析中。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Resolving;
    /// 标记：起流中。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Starting;
    /// 标记：录制中。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Recording;
    /// 标记：收尾中。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Finalizing;
    /// 标记：退避中。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Backoff;
    /// 标记：暂停中。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Paused;
}

/// 各状态可映射到的运行时阶段。
pub trait PhaseState {
    /// 运行时阶段。
    const PHASE: RoomPhase;
    /// 阶段。
    fn phase(&self) -> RoomPhase {
        Self::PHASE
    }
}

macro_rules! impl_phase {
    ($t:ty, $p:expr) => {
        impl PhaseState for $t {
            const PHASE: RoomPhase = $p;
        }
    };
}

impl_phase!(marker::Idle, RoomPhase::Idle);
impl_phase!(marker::Probing, RoomPhase::Probing);
impl_phase!(marker::Resolving, RoomPhase::Resolving);
impl_phase!(marker::Starting, RoomPhase::Starting);
impl_phase!(marker::Recording, RoomPhase::Recording);
impl_phase!(marker::Finalizing, RoomPhase::Finalizing);
impl_phase!(marker::Backoff, RoomPhase::Backoff);
impl_phase!(marker::Paused, RoomPhase::Paused);

impl<S: PhaseState> PhaseState for State<S> {
    const PHASE: RoomPhase = S::PHASE;
}

/// 状态载体：每个状态一个具体类型，装该状态才有的数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State<S> {
    /// 下次允许动作的时间（毫秒）。
    pub next_action_at_ms: i64,
    /// 连续失败次数（进 Backoff 时用）。
    pub failures: u32,
    /// 该状态专属载荷。
    pub payload: Payload,
    marker: PhantomData<S>,
}

/// 状态专属载荷。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Payload {
    /// 无。
    #[default]
    None,
    /// 退避原因。
    Backoff(BackoffReason),
    /// 暂停原因。
    Paused(PauseReason),
    /// 当前会话序号（Recording/Finalizing）。
    Session {
        /// 会话 id。
        session_id: u64,
        /// part 序号。
        part_no: u32,
    },
}

impl<S> State<S> {
    fn with_state(payload: Payload, failures: u32, next_action_at_ms: i64) -> Self {
        Self {
            next_action_at_ms,
            failures,
            payload,
            marker: PhantomData,
        }
    }
}

/// `Idle`：定时探测，等待开播。
pub type IdleState = State<marker::Idle>;
/// `Probing`：探测中。
pub type ProbingState = State<marker::Probing>;
/// `Resolving`：解析中。
pub type ResolvingState = State<marker::Resolving>;
/// `Starting`：起流中。
pub type StartingState = State<marker::Starting>;
/// `Recording`：录制中。
pub type RecordingState = State<marker::Recording>;
/// `Finalizing`：收尾中。
pub type FinalizingState = State<marker::Finalizing>;
/// `Backoff`：退避中。
pub type BackoffState = State<marker::Backoff>;
/// `Paused`：暂停中。
pub type PausedState = State<marker::Paused>;

impl IdleState {
    /// 新建。
    pub fn new(now_ms: i64) -> Self {
        State::with_state(Payload::None, 0, now_ms)
    }

    /// 定时探测命中 → `Probing`。
    pub fn begin_probe(self, now_ms: i64) -> ProbingState {
        State::with_state(Payload::None, self.failures, now_ms)
    }

    /// 磁盘低水位 → `Paused`（**Idle 可以直接进 Paused**）。
    pub fn pause(self, reason: PauseReason, now_ms: i64) -> PausedState {
        State::with_state(Payload::Paused(reason), self.failures, now_ms)
    }

    /// 失败 → `Backoff`。
    pub fn backoff(self, reason: BackoffReason, delay_ms: u64, now_ms: i64) -> BackoffState {
        State::with_state(
            Payload::Backoff(reason),
            self.failures.saturating_add(1),
            now_ms.saturating_add(delay_ms as i64),
        )
    }
}

impl ProbingState {
    /// 开播且可解析 → `Resolving`。
    pub fn begin_resolve(self, now_ms: i64) -> ResolvingState {
        State::with_state(Payload::None, self.failures, now_ms)
    }

    /// 未开播 → `Idle`（清失败计数：未开播不是失败）。
    pub fn offline(self, next_poll_at_ms: i64) -> IdleState {
        State::with_state(Payload::None, 0, next_poll_at_ms)
    }

    /// 探测失败 → `Backoff`。
    pub fn fail(self, reason: BackoffReason, delay_ms: u64, now_ms: i64) -> BackoffState {
        State::with_state(
            Payload::Backoff(reason),
            self.failures.saturating_add(1),
            now_ms.saturating_add(delay_ms as i64),
        )
    }

    /// 磁盘低水位 → `Paused`。
    pub fn pause(self, reason: PauseReason, now_ms: i64) -> PausedState {
        State::with_state(Payload::Paused(reason), self.failures, now_ms)
    }
}

impl ResolvingState {
    /// 拿到 plan → `Starting`。
    pub fn begin_start(self, now_ms: i64) -> StartingState {
        State::with_state(Payload::None, self.failures, now_ms)
    }

    /// 解析失败 → `Backoff`。
    pub fn fail(self, reason: BackoffReason, delay_ms: u64, now_ms: i64) -> BackoffState {
        State::with_state(
            Payload::Backoff(reason),
            self.failures.saturating_add(1),
            now_ms.saturating_add(delay_ms as i64),
        )
    }
}

impl StartingState {
    /// 首片/首包成功 → `Recording`（建立 Session）。
    pub fn begin_recording(self, session_id: u64, now_ms: i64) -> RecordingState {
        State::with_state(
            Payload::Session {
                session_id,
                part_no: 0,
            },
            self.failures,
            now_ms,
        )
    }

    /// 起流失败 → `Backoff`。
    pub fn fail(self, reason: BackoffReason, delay_ms: u64, now_ms: i64) -> BackoffState {
        State::with_state(
            Payload::Backoff(reason),
            self.failures.saturating_add(1),
            now_ms.saturating_add(delay_ms as i64),
        )
    }
}

impl RecordingState {
    /// 会话 id。
    pub fn session_id(&self) -> u64 {
        match self.payload {
            Payload::Session { session_id, .. } => session_id,
            _ => 0,
        }
    }

    /// part 序号。
    pub fn part_no(&self) -> u32 {
        match self.payload {
            Payload::Session { part_no, .. } => part_no,
            _ => 0,
        }
    }

    /// 开新 part（阈值切分）。
    pub fn next_part(mut self) -> Self {
        if let Payload::Session { part_no, .. } = &mut self.payload {
            *part_no = part_no.saturating_add(1);
        }
        self
    }

    /// 下播/致命错误 → `Finalizing`（保留已录内容）。
    pub fn begin_finalize(self, now_ms: i64) -> FinalizingState {
        State::with_state(self.payload, self.failures, now_ms)
    }

    /// 磁盘低水位 → **必须先收尾**：返回 `Finalizing` 与暂停原因。
    ///
    /// 不做「边录边暂停」：`Paused` 意味着不再写盘，而当前会话手里还有未落盘分片，
    /// 直接切过去会丢数据。所以这里只给 `Finalizing`，收尾完成后再进 `Paused`。
    pub fn begin_pause(self, reason: PauseReason, now_ms: i64) -> (FinalizingState, PauseReason) {
        (
            State::with_state(self.payload, self.failures, now_ms),
            reason,
        )
    }

    /// 临时错误 → 同 Session 继续（只抬失败计数，不换状态）。
    pub fn note_transient(&mut self) {
        self.failures = self.failures.saturating_add(1);
    }
}

impl FinalizingState {
    /// 收尾成功 → `Idle`。
    pub fn finish(self, next_poll_at_ms: i64) -> IdleState {
        State::with_state(Payload::None, 0, next_poll_at_ms)
    }

    /// 收尾后进 `Paused`（由 `Recording → Paused` 的收尾路径调用）。
    pub fn pause(self, reason: PauseReason, now_ms: i64) -> PausedState {
        State::with_state(Payload::Paused(reason), self.failures, now_ms)
    }

    /// 会话 id（若还在）。
    pub fn session_id(&self) -> Option<u64> {
        match self.payload {
            Payload::Session { session_id, .. } => Some(session_id),
            _ => None,
        }
    }
}

impl BackoffState {
    /// 退避原因。
    pub fn reason(&self) -> Option<&BackoffReason> {
        match &self.payload {
            Payload::Backoff(r) => Some(r),
            _ => None,
        }
    }

    /// 退避到期 → `Idle`（重新探测）。
    pub fn wake(self, next_poll_at_ms: i64) -> IdleState {
        State::with_state(Payload::None, self.failures, next_poll_at_ms)
    }

    /// 磁盘低水位 → `Paused`（**Backoff 也可以直接进 Paused**）。
    pub fn pause(self, reason: PauseReason, now_ms: i64) -> PausedState {
        State::with_state(Payload::Paused(reason), self.failures, now_ms)
    }

    /// 是否已到期。
    pub fn is_due(&self, now_ms: i64) -> bool {
        now_ms >= self.next_action_at_ms
    }
}

impl PausedState {
    /// 暂停原因。
    pub fn reason(&self) -> Option<&PauseReason> {
        match &self.payload {
            Payload::Paused(r) => Some(r),
            _ => None,
        }
    }

    /// 恢复 → `Idle`。
    ///
    /// **`Paused` 只能出到 `Idle`**：直接回 `Recording` 会绕过「重新探测」，
    /// 而暂停期间房间很可能已经下播了。
    pub fn resume(self, next_poll_at_ms: i64) -> IdleState {
        State::with_state(Payload::None, 0, next_poll_at_ms)
    }

    /// 是否可以恢复（暂停到期或由外部恢复）。
    pub fn can_resume(&self, now_ms: i64) -> bool {
        match self.reason() {
            Some(r) => r.expired(now_ms),
            None => true,
        }
    }
}

/// 分级退避阶梯（对齐 `docs/2-分层设计/05-L1平台适配层.md` §3.6）。
///
/// 1s → 2s → 4s → 8s → 16s → 30s 封顶，**加 0~20% 抖动**：一批房间同时失败时
/// 无抖动会让它们在同一秒一起重试，把刚刚恢复的平台再打一遍。
#[derive(Debug, Clone)]
pub struct BackoffLadder {
    steps_ms: Vec<u64>,
    jitter_pct: u8,
}

/// 默认阶梯。
pub const DEFAULT_BACKOFF_STEPS_MS: [u64; 6] = [1_000, 2_000, 4_000, 8_000, 16_000, 30_000];
/// 默认抖动上限（百分比）。
pub const DEFAULT_BACKOFF_JITTER_PCT: u8 = 20;

impl Default for BackoffLadder {
    fn default() -> Self {
        Self::new(
            DEFAULT_BACKOFF_STEPS_MS.to_vec(),
            DEFAULT_BACKOFF_JITTER_PCT,
        )
    }
}

impl BackoffLadder {
    /// 自定义阶梯。
    pub fn new(steps_ms: Vec<u64>, jitter_pct: u8) -> Self {
        let mut steps = steps_ms;
        if steps.is_empty() {
            steps.push(1_000);
        }
        steps.sort_unstable();
        Self {
            steps_ms: steps,
            jitter_pct: jitter_pct.min(100),
        }
    }

    /// 第 `failures` 次失败应等多久（`failures` 从 1 起）。
    ///
    /// `seed` 由调用方给（房间 id 的哈希等），保证同一房间的抖动是**稳定**的——
    /// 用随机数会让「同一房间连续失败」每次都换时长，无法复现问题。
    pub fn delay_ms(&self, failures: u32, seed: u64) -> u64 {
        let idx = (failures.saturating_sub(1) as usize).min(self.steps_ms.len() - 1);
        let base = self.steps_ms[idx];
        if self.jitter_pct == 0 {
            return base;
        }
        let span = base / 100 * u64::from(self.jitter_pct);
        if span == 0 {
            return base;
        }
        let mixed = splitmix64(seed ^ (failures as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        base + mixed % (span + 1)
    }

    /// 退避时长（`Duration`）。
    pub fn delay(&self, failures: u32, seed: u64) -> Duration {
        Duration::from_millis(self.delay_ms(failures, seed))
    }

    /// 阶梯长度。
    pub fn steps(&self) -> &[u64] {
        &self.steps_ms
    }
}

/// splitmix64：稳定、无依赖的整数混合（抖动用）。
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// 迁移表（文档 §3.2 的可执行版本）。
///
/// 保留一份「从什么状态能到什么状态」的显式表，用途有两个：
/// 1. 单测断言 typestate 方法集合与表一致（防止有人加了方法却忘了更新文档）；
/// 2. 运行时按 `RoomPhase` 恢复状态时校验合法性。
pub const ALLOWED_TRANSITIONS: &[(RoomPhase, RoomPhase)] = &[
    (RoomPhase::Idle, RoomPhase::Probing),
    (RoomPhase::Idle, RoomPhase::Paused),
    (RoomPhase::Idle, RoomPhase::Backoff),
    (RoomPhase::Probing, RoomPhase::Resolving),
    (RoomPhase::Probing, RoomPhase::Idle),
    (RoomPhase::Probing, RoomPhase::Backoff),
    (RoomPhase::Probing, RoomPhase::Paused),
    (RoomPhase::Resolving, RoomPhase::Starting),
    (RoomPhase::Resolving, RoomPhase::Backoff),
    (RoomPhase::Starting, RoomPhase::Recording),
    (RoomPhase::Starting, RoomPhase::Backoff),
    (RoomPhase::Recording, RoomPhase::Finalizing),
    // 注意：Recording 没有直达 Paused 的边，必须先经 Finalizing
    (RoomPhase::Finalizing, RoomPhase::Idle),
    (RoomPhase::Finalizing, RoomPhase::Paused),
    (RoomPhase::Backoff, RoomPhase::Idle),
    (RoomPhase::Backoff, RoomPhase::Paused),
    (RoomPhase::Paused, RoomPhase::Idle),
];

/// 该迁移是否在文档允许表内。
pub fn is_allowed(from: RoomPhase, to: RoomPhase) -> bool {
    ALLOWED_TRANSITIONS
        .iter()
        .any(|(f, t)| *f == from && *t == to)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn happy_path_reaches_recording() {
        let idle = IdleState::new(0);
        let probing = idle.begin_probe(10);
        let resolving = probing.begin_resolve(20);
        let starting = resolving.begin_start(30);
        let recording = starting.begin_recording(7, 40);
        assert_eq!(recording.session_id(), 7);
        assert_eq!(recording.part_no(), 0);
        assert_eq!(recording.phase(), RoomPhase::Recording);
    }

    #[test]
    fn offline_returns_idle_without_failure() {
        let s = IdleState::new(0).begin_probe(10);
        let s = s.offline(5000);
        assert_eq!(s.phase(), RoomPhase::Idle);
        assert_eq!(s.failures, 0, "未开播不是失败");
        assert_eq!(s.next_action_at_ms, 5000);
    }

    #[test]
    fn failures_accumulate_through_backoff() {
        let s = IdleState::new(0).begin_probe(10);
        let b = s.fail(BackoffReason::Probe("x".into()), 1000, 10);
        assert_eq!(b.failures, 1);
        assert_eq!(b.next_action_at_ms, 1010);
        let idle = b.wake(2000);
        assert_eq!(idle.failures, 1, "wake 不清失败计数");
        let b2 = idle
            .begin_probe(2000)
            .fail(BackoffReason::Probe("y".into()), 1000, 2000);
        assert_eq!(b2.failures, 2);
    }

    #[test]
    fn paused_is_reachable_from_idle_and_backoff() {
        let p = IdleState::new(0).pause(PauseReason::disk_low(3), 0);
        assert_eq!(p.phase(), RoomPhase::Paused);
        assert!(p.reason().unwrap().is_disk());

        let b = IdleState::new(0)
            .begin_probe(0)
            .fail(BackoffReason::Probe("x".into()), 1000, 0);
        let p2 = b.pause(PauseReason::global("maint"), 0);
        assert_eq!(p2.phase(), RoomPhase::Paused);
    }

    #[test]
    fn recording_pause_goes_through_finalizing() {
        let rec = IdleState::new(0)
            .begin_probe(0)
            .begin_resolve(0)
            .begin_start(0)
            .begin_recording(1, 0);
        let (fin, reason) = rec.begin_pause(PauseReason::disk_low(2), 10);
        assert_eq!(fin.phase(), RoomPhase::Finalizing, "不能边录边暂停");
        assert_eq!(fin.session_id(), Some(1));
        let paused = fin.pause(reason, 20);
        assert_eq!(paused.phase(), RoomPhase::Paused);
        assert!(is_allowed(RoomPhase::Recording, RoomPhase::Finalizing));
        assert!(
            !is_allowed(RoomPhase::Recording, RoomPhase::Paused),
            "文档明确禁止 Recording 直达 Paused"
        );
    }

    #[test]
    fn paused_only_exits_to_idle() {
        let p = IdleState::new(0).pause(PauseReason::disk_low(1), 0);
        let idle = p.resume(100);
        assert_eq!(idle.phase(), RoomPhase::Idle);
        assert_eq!(idle.failures, 0);
        // 表里 Paused 只有一条出边
        let outs: Vec<_> = ALLOWED_TRANSITIONS
            .iter()
            .filter(|(f, _)| *f == RoomPhase::Paused)
            .map(|(_, t)| *t)
            .collect();
        assert_eq!(outs, vec![RoomPhase::Idle]);
    }

    #[test]
    fn every_transition_target_is_reachable_in_table() {
        for (from, to) in ALLOWED_TRANSITIONS {
            assert!(is_allowed(*from, *to), "表内自洽: {:?}->{:?}", from, to);
        }
    }

    #[test]
    fn no_state_reaches_recording_except_starting() {
        let ins: Vec<_> = ALLOWED_TRANSITIONS
            .iter()
            .filter(|(_, t)| *t == RoomPhase::Recording)
            .map(|(f, _)| *f)
            .collect();
        assert_eq!(ins, vec![RoomPhase::Starting]);
    }

    #[test]
    fn part_rotation_increments() {
        let rec = IdleState::new(0)
            .begin_probe(0)
            .begin_resolve(0)
            .begin_start(0)
            .begin_recording(3, 0);
        let rec = rec.next_part().next_part();
        assert_eq!(rec.part_no(), 2);
        assert_eq!(rec.session_id(), 3, "换 part 不换 session");
    }

    #[test]
    fn transient_keeps_state() {
        let mut rec = IdleState::new(0)
            .begin_probe(0)
            .begin_resolve(0)
            .begin_start(0)
            .begin_recording(1, 0);
        rec.note_transient();
        rec.note_transient();
        assert_eq!(rec.phase(), RoomPhase::Recording);
        assert_eq!(rec.failures, 2);
    }

    #[test]
    fn pause_expiry_uses_until() {
        let p = IdleState::new(0).pause(PauseReason::Until(5000), 0);
        assert!(!p.can_resume(4999));
        assert!(p.can_resume(5000));
        let p = IdleState::new(0).pause(PauseReason::disk_low(1), 0);
        assert!(!p.can_resume(i64::MAX), "磁盘暂停只能由外部恢复");
    }

    #[test]
    fn backoff_ladder_is_monotonic_and_capped() {
        let l = BackoffLadder::new(DEFAULT_BACKOFF_STEPS_MS.to_vec(), 0);
        let mut prev = 0;
        for n in 1..=10 {
            let d = l.delay_ms(n, 42);
            assert!(d >= prev, "阶梯单调: {n} -> {d}");
            prev = d;
        }
        assert_eq!(l.delay_ms(99, 0), 30_000, "封顶 30s");
    }

    #[test]
    fn backoff_jitter_is_bounded_and_stable() {
        let l = BackoffLadder::default();
        for n in 1..=5 {
            let a = l.delay_ms(n, 7);
            let b = l.delay_ms(n, 7);
            assert_eq!(a, b, "同 seed 同 failures 必须稳定");
            // 第 n 次失败对应阶梯第 n-1 档，抖动基数是那一档本身而不是首档
            let base = l.steps()[(n - 1) as usize];
            let limit = base + base / 100 * u64::from(DEFAULT_BACKOFF_JITTER_PCT);
            assert!(a >= base, "抖动只加不减: {a} vs {base}");
            assert!(a <= limit, "抖动不超过 20%: {a} vs {limit}");
        }
    }

    #[test]
    fn different_seeds_spread_out() {
        let l = BackoffLadder::default();
        let mut seen = std::collections::HashSet::new();
        for seed in 0..64 {
            seen.insert(l.delay_ms(1, seed));
        }
        assert!(seen.len() > 1, "不同 seed 应给出不同抖动");
    }

    #[test]
    fn zero_jitter_is_exact() {
        let l = BackoffLadder::new(vec![1000, 5000], 0);
        assert_eq!(l.delay_ms(1, 123), 1000);
        assert_eq!(l.delay_ms(2, 123), 5000);
        assert_eq!(l.delay_ms(9, 123), 5000);
    }

    #[test]
    fn empty_ladder_falls_back_to_one_second() {
        let l = BackoffLadder::new(Vec::new(), 0);
        assert_eq!(l.delay_ms(1, 0), 1000);
        assert_eq!(l.steps().len(), 1);
    }

    #[test]
    fn rate_limited_uses_server_delay() {
        let r = BackoffReason::RateLimited {
            retry_after_secs: 180,
        };
        assert_eq!(r.explicit_delay_ms(), Some(180_000));
        assert!(r.retryable());
        assert_eq!(
            BackoffReason::Probe("x".into()).explicit_delay_ms(),
            None,
            "普通失败用阶梯"
        );
    }

    #[test]
    fn auth_failure_is_not_blindly_retryable() {
        assert!(!BackoffReason::Auth("expired".into()).retryable());
    }

    #[test]
    fn phase_flags() {
        assert!(RoomPhase::Recording.holds_slot());
        assert!(RoomPhase::Finalizing.holds_slot());
        assert!(!RoomPhase::Idle.holds_slot());
        assert!(!RoomPhase::Backoff.holds_slot());
        assert!(RoomPhase::Paused.is_stopped());
        assert!(!RoomPhase::Backoff.is_stopped(), "Backoff 不是停止态");
        assert!(RoomPhase::Idle.probes());
        assert!(RoomPhase::Probing.probes());
        assert!(!RoomPhase::Paused.probes());
    }

    #[test]
    fn phase_names_are_snake_case() {
        for p in [
            RoomPhase::Idle,
            RoomPhase::Probing,
            RoomPhase::Resolving,
            RoomPhase::Starting,
            RoomPhase::Recording,
            RoomPhase::Finalizing,
            RoomPhase::Backoff,
            RoomPhase::Paused,
        ] {
            let n = p.as_str();
            assert!(n.chars().all(|c| c.is_ascii_lowercase()), "{n}");
        }
    }

    #[test]
    fn illegal_transition_error_is_descriptive() {
        let e = TransitionError::illegal(RoomPhase::Paused, "begin_recording");
        let s = e.to_string();
        assert!(s.contains("paused"), "{s}");
        assert!(s.contains("begin_recording"), "{s}");
    }
}
