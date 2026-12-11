//! Actor 信箱与有序发射（16§12.7）。
//!
//! # 为什么分三件
//!
//! 录制侧三个动作的时序要求完全不同：
//!
//! 1. **信箱**（`Mailbox`）：命令（开始/停止/探测）必须串行，否则两条 `Start`
//!    交错会让同一个房间起两个会话。
//! 2. **有序发射器**（`OrderedEmitter`）：分片是**并发下载、乱序到达**的，
//!    但写盘必须按 `seq` 严格递增。发射器负责把乱序到达的片缓冲到该发的时候。
//! 3. **数据通道**（`DataChannel`）：高频、可丢。分片级数据丢一条只会让那一片
//!    重下，**阻塞生产者去等消费者则是整场录制卡住**。
//!
//! 三者混成一个组件，要么让命令丢、要么让分片乱序、要么让录制被慢消费者拖死。

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};

/// 信箱容量（16§12.7）。
pub const MAILBOX_CAPACITY: usize = 256;
/// handler 慢判定阈值（毫秒）。超过就告警——不是错误，但说明某条命令的
/// 处理路径里混进了同步 IO。
pub const SLOW_HANDLER_MS: u64 = 500;
/// 有序发射器的缓冲上限。窗口内最多能容忍多少个「前面还没到」的片。
pub const EMITTER_WINDOW: usize = 64;
/// 数据通道容量。
pub const DATA_CHANNEL_CAPACITY: usize = 1024;
/// 环形历史长度（FSM 重入检测用）。
pub const HISTORY_LEN: usize = 10;

/// 信箱投递结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxPush {
    /// 已入队。
    Accepted,
    /// 队列满，被拒。
    Full,
    /// 信箱已关闭。
    Closed,
}

impl MailboxPush {
    /// 是否成功。
    pub fn is_accepted(self) -> bool {
        matches!(self, Self::Accepted)
    }
}

/// 一条命令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    /// 命令名（`start` / `stop` / `probe` / `set_enabled` …）。
    pub kind: String,
    /// 目标房间。
    pub room: String,
    /// 参数。
    pub payload: BTreeMap<String, String>,
}

impl Command {
    /// 新建。
    pub fn new(kind: impl Into<String>, room: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            room: room.into(),
            payload: BTreeMap::new(),
        }
    }

    /// 带一个参数。
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.payload.insert(key.into(), value.into());
        self
    }
}

/// 单房间信箱。
///
/// **满时拒收而不是阻塞**：生产者通常是 HTTP handler，阻塞它等于把「点开始
/// 录制」这个请求挂住；而队列满说明该房间已经在忙，多排一条命令没有意义。
#[derive(Debug)]
pub struct Mailbox {
    inner: Mutex<VecDeque<Command>>,
    signal: Condvar,
    capacity: usize,
    closed: Mutex<bool>,
    rejected: AtomicU64,
    accepted: AtomicU64,
}

impl Mailbox {
    /// 新建（容量 0 回落 `MAILBOX_CAPACITY`）。
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(VecDeque::new()),
            signal: Condvar::new(),
            capacity: if capacity == 0 {
                MAILBOX_CAPACITY
            } else {
                capacity
            },
            closed: Mutex::new(false),
            rejected: AtomicU64::new(0),
            accepted: AtomicU64::new(0),
        }
    }

    /// 投递。
    pub fn push(&self, cmd: Command) -> MailboxPush {
        if *self.closed.lock() {
            self.rejected.fetch_add(1, Ordering::Relaxed);
            return MailboxPush::Closed;
        }
        let mut q = self.inner.lock();
        if q.len() >= self.capacity {
            drop(q);
            self.rejected.fetch_add(1, Ordering::Relaxed);
            return MailboxPush::Full;
        }
        q.push_back(cmd);
        drop(q);
        self.accepted.fetch_add(1, Ordering::Relaxed);
        self.signal.notify_one();
        MailboxPush::Accepted
    }

    /// 取一条（无货则等，`timeout_ms` 为 0 表示不等待）。
    ///
    /// 返回 `None` 表示：超时且无货，或信箱已关闭。
    pub fn pop(&self, timeout_ms: u64) -> Option<Command> {
        let deadline = vigilrec_config::clock::mono()
            + std::time::Duration::from_millis(timeout_ms.min(3_600_000));
        let mut q = self.inner.lock();
        loop {
            if let Some(cmd) = q.pop_front() {
                return Some(cmd);
            }
            if *self.closed.lock() {
                return None;
            }
            let now = vigilrec_config::clock::mono();
            if now >= deadline {
                return None;
            }
            self.signal
                .wait_for(&mut q, deadline.saturating_duration_since(now));
        }
    }

    /// 非阻塞取一条。
    pub fn try_pop(&self) -> Option<Command> {
        self.inner.lock().pop_front()
    }

    /// 当前排队条数。
    pub fn len(&self) -> usize {
        self.inner.lock().len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 关闭信箱（唤醒所有等待者）。
    pub fn close(&self) {
        *self.closed.lock() = true;
        self.signal.notify_all();
    }

    /// 是否已关闭。
    pub fn is_closed(&self) -> bool {
        *self.closed.lock()
    }

    /// 累计被拒条数。
    pub fn rejected(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }

    /// 累计接收条数。
    pub fn accepted(&self) -> u64 {
        self.accepted.load(Ordering::Relaxed)
    }
}

impl Default for Mailbox {
    fn default() -> Self {
        Self::new(MAILBOX_CAPACITY)
    }
}

/// handler 耗时观测器：超过阈值就记一次并给出告警文案。
#[derive(Debug)]
pub struct SlowHandlerWatch {
    threshold_ms: u64,
    slow: AtomicU64,
    total: AtomicU64,
    last_slow: Mutex<Option<(String, u64)>>,
}

impl SlowHandlerWatch {
    /// 新建。
    pub fn new(threshold_ms: u64) -> Self {
        Self {
            threshold_ms: threshold_ms.max(1),
            slow: AtomicU64::new(0),
            total: AtomicU64::new(0),
            last_slow: Mutex::new(None),
        }
    }

    /// 记录一次耗时，返回是否需要告警。
    pub fn record(&self, what: &str, elapsed_ms: u64) -> Option<String> {
        self.total.fetch_add(1, Ordering::Relaxed);
        if elapsed_ms < self.threshold_ms {
            return None;
        }
        self.slow.fetch_add(1, Ordering::Relaxed);
        *self.last_slow.lock() = Some((what.to_string(), elapsed_ms));
        Some(format!(
            "{what} 处理耗时 {elapsed_ms}ms，超过 {}ms 阈值",
            self.threshold_ms
        ))
    }

    /// 慢次数。
    pub fn slow_count(&self) -> u64 {
        self.slow.load(Ordering::Relaxed)
    }

    /// 总次数。
    pub fn total_count(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// 最近一次慢事件。
    pub fn last_slow(&self) -> Option<(String, u64)> {
        self.last_slow.lock().clone()
    }
}

impl Default for SlowHandlerWatch {
    fn default() -> Self {
        Self::new(SLOW_HANDLER_MS)
    }
}

/// 分片发射状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmitState {
    /// 已按序发射。
    Emitted,
    /// 缓冲中，等前面的片。
    Buffered,
    /// 重复（已发射过）。
    Duplicate,
    /// 太旧（低于水位线），丢弃。
    Stale,
    /// 缓冲窗口已满。
    Overflow,
}

impl EmitState {
    /// 是否被接受（发射或缓冲）。
    pub fn is_accepted(self) -> bool {
        matches!(self, Self::Emitted | Self::Buffered)
    }

    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Emitted => "emitted",
            Self::Buffered => "buffered",
            Self::Duplicate => "duplicate",
            Self::Stale => "stale",
            Self::Overflow => "overflow",
        }
    }
}

/// 有序发射器（16§12.7 的 `OrderedEmitter`）。
///
/// # 切点只认 `StreamEnd`
///
/// 收到 `CutPoint::StreamEnd` 时才把水位线之后的全部清掉并停止发射。其它
/// 「看起来像结束」的信号（播放列表消失、404）都不能当切点：播放列表短暂
/// 404 之后还会回来，提前切断会让后半段整段丢失。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CutPoint {
    /// 流真正结束。
    StreamEnd,
    /// 会话切换（`seq` 重置）。
    SessionBoundary {
        /// 新会话的起始 `seq`。
        next_seq: u64,
    },
}

impl CutPoint {
    /// 是否终止整个发射器。
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::StreamEnd)
    }
}

/// 有序发射器。
#[derive(Debug)]
pub struct OrderedEmitter {
    inner: Mutex<EmitterInner>,
    emitted: AtomicU64,
    duplicates: AtomicU64,
    stale: AtomicU64,
    overflow: AtomicU64,
}

#[derive(Debug)]
struct EmitterInner {
    next: u64,
    buffer: BTreeMap<u64, Vec<u8>>,
    window: usize,
    cut: bool,
    skipped: BTreeMap<u64, String>,
}

impl OrderedEmitter {
    /// 从 `start_seq` 开始。
    pub fn new(start_seq: u64) -> Self {
        Self::with_window(start_seq, EMITTER_WINDOW)
    }

    /// 指定缓冲窗口。
    pub fn with_window(start_seq: u64, window: usize) -> Self {
        Self {
            inner: Mutex::new(EmitterInner {
                next: start_seq,
                buffer: BTreeMap::new(),
                window: window.max(1),
                cut: false,
                skipped: BTreeMap::new(),
            }),
            emitted: AtomicU64::new(0),
            duplicates: AtomicU64::new(0),
            stale: AtomicU64::new(0),
            overflow: AtomicU64::new(0),
        }
    }

    /// 推入一片，返回可立即发射的片（按 `seq` 升序，可能为空也可能多片）。
    ///
    /// **返回多片**是关键：`seq=5` 先到被缓冲，`seq=4` 后到时应当一次性吐出
    /// `4,5` 两片，而不是只吐 4 让调用方再问一次。
    pub fn push(&self, seq: u64, data: Vec<u8>) -> (EmitState, Vec<(u64, Vec<u8>)>) {
        let mut g = self.inner.lock();
        if g.cut {
            self.stale.fetch_add(1, Ordering::Relaxed);
            return (EmitState::Stale, Vec::new());
        }
        if seq < g.next {
            self.stale.fetch_add(1, Ordering::Relaxed);
            return (EmitState::Stale, Vec::new());
        }
        if g.buffer.contains_key(&seq) {
            self.duplicates.fetch_add(1, Ordering::Relaxed);
            return (EmitState::Duplicate, Vec::new());
        }
        // 水位线之后但窗口撑不住：`seq - next` 超过窗口说明前面丢了太多片，
        // 再等下去只会一直卡着——按「前面已失效」推进水位线。
        if seq.saturating_sub(g.next) >= g.window as u64 {
            let window = g.window;
            let reason = format!("发射窗口溢出（窗口 {window}）");
            for missing in g.next..seq {
                g.skipped.insert(missing, reason.clone());
            }
            g.buffer.clear();
            g.next = seq;
            self.overflow.fetch_add(1, Ordering::Relaxed);
        }
        g.buffer.insert(seq, data);
        let out = Self::drain(&mut g);
        let state = if out.iter().any(|(s, _)| *s == seq) {
            EmitState::Emitted
        } else {
            EmitState::Buffered
        };
        self.emitted.fetch_add(out.len() as u64, Ordering::Relaxed);
        (state, out)
    }

    fn drain(g: &mut EmitterInner) -> Vec<(u64, Vec<u8>)> {
        let mut out: Vec<(u64, Vec<u8>)> = Vec::new();
        while let Some(data) = g.buffer.remove(&g.next) {
            out.push((g.next, data));
            g.next += 1;
        }
        out
    }

    /// 标记某片永久失效（下载失败），推进水位线。
    pub fn skip(&self, seq: u64, reason: impl Into<String>) -> Vec<(u64, Vec<u8>)> {
        let mut g = self.inner.lock();
        if seq < g.next {
            return Vec::new();
        }
        g.skipped.insert(seq, reason.into());
        g.buffer.remove(&seq);
        // 跳过的正是水位线那一片时水位线必须自己往前挪：否则 `drain` 永远
        // 卡在一个「不会再来」的 seq 上，后面的片全在缓冲里等到溢出。
        if seq == g.next {
            g.next += 1;
        }
        let out = Self::drain(&mut g);
        self.emitted.fetch_add(out.len() as u64, Ordering::Relaxed);
        out
    }

    /// 应用切点。
    pub fn apply_cut(&self, cut: CutPoint) -> Vec<u64> {
        let mut g = self.inner.lock();
        match cut {
            CutPoint::StreamEnd => {
                let leftover: Vec<u64> = g.buffer.keys().copied().collect();
                g.buffer.clear();
                g.cut = true;
                leftover
            }
            CutPoint::SessionBoundary { next_seq } => {
                // 会话切换不是结束：旧会话残留的片全部作废，水位线跳到新起点。
                let leftover: Vec<u64> = g.buffer.keys().copied().collect();
                g.buffer.clear();
                g.next = next_seq;
                leftover
            }
        }
    }

    /// 下一个期望的 `seq`。
    pub fn next_seq(&self) -> u64 {
        self.inner.lock().next
    }

    /// 缓冲中的片数。
    pub fn buffered(&self) -> usize {
        self.inner.lock().buffer.len()
    }

    /// 是否已终止。
    pub fn is_cut(&self) -> bool {
        self.inner.lock().cut
    }

    /// 被跳过的片（`seq` → 原因）。
    pub fn skipped(&self) -> BTreeMap<u64, String> {
        self.inner.lock().skipped.clone()
    }

    /// 累计发射片数。
    pub fn emitted(&self) -> u64 {
        self.emitted.load(Ordering::Relaxed)
    }

    /// 重复片数。
    pub fn duplicates(&self) -> u64 {
        self.duplicates.load(Ordering::Relaxed)
    }

    /// 过旧片数。
    pub fn stale(&self) -> u64 {
        self.stale.load(Ordering::Relaxed)
    }

    /// 窗口溢出次数。
    pub fn overflow(&self) -> u64 {
        self.overflow.load(Ordering::Relaxed)
    }
}

/// 数据通道投递结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelSend {
    /// 已入队。
    Accepted,
    /// 队列满，**丢弃**（不阻塞生产者）。
    Dropped,
    /// 通道已关闭。
    Closed,
}

impl ChannelSend {
    /// 是否成功入队。
    pub fn is_accepted(self) -> bool {
        matches!(self, Self::Accepted)
    }
}

/// 高频可丢数据通道（`DataChannel`）。
///
/// **满就丢并计数，绝不阻塞**：生产者是下载任务，阻塞它等于让整场录制停住
/// 去等一个慢消费者（通常是前端预览）。丢掉的片会在下一轮清单里重下。
#[derive(Debug)]
pub struct DataChannel<T> {
    inner: Mutex<VecDeque<T>>,
    signal: Condvar,
    capacity: usize,
    closed: Mutex<bool>,
    dropped: AtomicU64,
    sent: AtomicU64,
}

impl<T> DataChannel<T> {
    /// 新建（容量 0 回落 `DATA_CHANNEL_CAPACITY`）。
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(VecDeque::new()),
            signal: Condvar::new(),
            capacity: if capacity == 0 {
                DATA_CHANNEL_CAPACITY
            } else {
                capacity
            },
            closed: Mutex::new(false),
            dropped: AtomicU64::new(0),
            sent: AtomicU64::new(0),
        }
    }

    /// 投递（满则丢）。
    pub fn try_send(&self, item: T) -> ChannelSend {
        if *self.closed.lock() {
            return ChannelSend::Closed;
        }
        let mut q = self.inner.lock();
        if q.len() >= self.capacity {
            drop(q);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return ChannelSend::Dropped;
        }
        q.push_back(item);
        drop(q);
        self.sent.fetch_add(1, Ordering::Relaxed);
        self.signal.notify_one();
        ChannelSend::Accepted
    }

    /// 取一条（`timeout_ms` 为 0 表示不等待）。
    pub fn recv(&self, timeout_ms: u64) -> Option<T> {
        let deadline = vigilrec_config::clock::mono()
            + std::time::Duration::from_millis(timeout_ms.min(3_600_000));
        let mut q = self.inner.lock();
        loop {
            if let Some(item) = q.pop_front() {
                return Some(item);
            }
            if *self.closed.lock() {
                return None;
            }
            let now = vigilrec_config::clock::mono();
            if now >= deadline {
                return None;
            }
            self.signal
                .wait_for(&mut q, deadline.saturating_duration_since(now));
        }
    }

    /// 非阻塞取一条。
    pub fn try_recv(&self) -> Option<T> {
        self.inner.lock().pop_front()
    }

    /// 当前排队数。
    pub fn len(&self) -> usize {
        self.inner.lock().len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 关闭并唤醒所有等待者。
    pub fn close(&self) {
        *self.closed.lock() = true;
        self.signal.notify_all();
    }

    /// 是否已关闭。
    pub fn is_closed(&self) -> bool {
        *self.closed.lock()
    }

    /// 被丢弃条数。
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// 成功入队条数。
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }
}

impl<T> Default for DataChannel<T> {
    fn default() -> Self {
        Self::new(DATA_CHANNEL_CAPACITY)
    }
}

/// 环形历史（FSM 重入检测）。
///
/// 判据：**同一 `(from, to)` 迁移在最近 `HISTORY_LEN` 条里出现过 `repeat_limit`
/// 次以上即视为重入**。录制链路里 `Recording → Finalizing → Idle → Recording`
/// 反复出现就是「刚开录就断、断完立刻重连」的典型抖动。
#[derive(Debug)]
pub struct TransitionHistory {
    inner: Mutex<VecDeque<(String, String)>>,
    limit: usize,
    repeat_limit: usize,
    reentries: AtomicU64,
}

impl TransitionHistory {
    /// 新建。
    pub fn new(limit: usize, repeat_limit: usize) -> Self {
        Self {
            inner: Mutex::new(VecDeque::new()),
            limit: if limit == 0 { HISTORY_LEN } else { limit },
            repeat_limit: repeat_limit.max(2),
            reentries: AtomicU64::new(0),
        }
    }

    /// 记录一次迁移，返回是否判定为重入。
    pub fn record(&self, from: &str, to: &str) -> bool {
        let mut g = self.inner.lock();
        let pair = (from.to_string(), to.to_string());
        let count = g.iter().filter(|p| **p == pair).count();
        g.push_back(pair);
        while g.len() > self.limit {
            g.pop_front();
        }
        if count + 1 >= self.repeat_limit {
            drop(g);
            self.reentries.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// 最近的历史（旧→新）。
    pub fn history(&self) -> Vec<(String, String)> {
        self.inner.lock().iter().cloned().collect()
    }

    /// 重入次数。
    pub fn reentries(&self) -> u64 {
        self.reentries.load(Ordering::Relaxed)
    }

    /// 清空。
    pub fn clear(&self) {
        self.inner.lock().clear();
    }
}

impl Default for TransitionHistory {
    fn default() -> Self {
        Self::new(HISTORY_LEN, 3)
    }
}

/// 分片级命令 + 有序发射 + 数据通道的组合体，一个房间一个。
#[derive(Debug)]
pub struct RoomActor {
    /// 命令信箱。
    pub mailbox: Arc<Mailbox>,
    /// 慢处理观测。
    pub slow: Arc<SlowHandlerWatch>,
    /// 迁移历史。
    pub history: Arc<TransitionHistory>,
}

impl RoomActor {
    /// 新建。
    pub fn new() -> Self {
        Self {
            mailbox: Arc::new(Mailbox::default()),
            slow: Arc::new(SlowHandlerWatch::default()),
            history: Arc::new(TransitionHistory::default()),
        }
    }

    /// 关闭。
    pub fn shutdown(&self) {
        self.mailbox.close();
    }
}

impl Default for RoomActor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_accepts_up_to_capacity_then_rejects() {
        let m = Mailbox::new(2);
        assert_eq!(m.push(Command::new("start", "a")), MailboxPush::Accepted);
        assert_eq!(m.push(Command::new("stop", "a")), MailboxPush::Accepted);
        assert_eq!(m.push(Command::new("probe", "a")), MailboxPush::Full);
        assert_eq!(m.len(), 2);
        assert_eq!(m.rejected(), 1);
        assert_eq!(m.accepted(), 2);
    }

    #[test]
    fn mailbox_pops_in_fifo_order() {
        let m = Mailbox::new(8);
        m.push(Command::new("a", "r"));
        m.push(Command::new("b", "r"));
        assert_eq!(m.pop(0).unwrap().kind, "a");
        assert_eq!(m.pop(0).unwrap().kind, "b");
        assert!(m.pop(0).is_none());
    }

    #[test]
    fn closed_mailbox_rejects_and_wakes() {
        let m = Mailbox::new(4);
        m.close();
        assert_eq!(m.push(Command::new("x", "r")), MailboxPush::Closed);
        assert!(m.pop(10).is_none());
        assert!(m.is_closed());
    }

    #[test]
    fn zero_capacity_falls_back_to_default() {
        let m = Mailbox::new(0);
        for i in 0..MAILBOX_CAPACITY {
            assert_eq!(
                m.push(Command::new(format!("c{i}"), "r")),
                MailboxPush::Accepted
            );
        }
        assert_eq!(m.push(Command::new("x", "r")), MailboxPush::Full);
    }

    #[test]
    fn command_builder_carries_payload() {
        let c = Command::new("start", "r1").with("force", "true");
        assert_eq!(c.payload.get("force").map(String::as_str), Some("true"));
    }

    #[test]
    fn slow_watch_reports_only_above_threshold() {
        let w = SlowHandlerWatch::new(500);
        assert!(w.record("start", 100).is_none());
        let msg = w.record("stop", 800).unwrap();
        assert!(msg.contains("800ms"));
        assert_eq!(w.slow_count(), 1);
        assert_eq!(w.total_count(), 2);
        assert_eq!(w.last_slow().unwrap().0, "stop");
    }

    #[test]
    fn slow_watch_threshold_is_at_least_one() {
        let w = SlowHandlerWatch::new(0);
        assert!(w.record("x", 1).is_some());
    }

    #[test]
    fn emitter_releases_in_sequence() {
        let e = OrderedEmitter::new(0);
        assert_eq!(e.push(0, vec![0]).0, EmitState::Emitted);
        assert_eq!(e.push(1, vec![1]).0, EmitState::Emitted);
        assert_eq!(e.emitted(), 2);
        assert_eq!(e.next_seq(), 2);
    }

    #[test]
    fn out_of_order_is_buffered_then_flushed_together() {
        let e = OrderedEmitter::new(4);
        let (state, out) = e.push(6, vec![6]);
        assert_eq!(state, EmitState::Buffered);
        assert!(out.is_empty());
        let (state, out) = e.push(4, vec![4]);
        assert_eq!(state, EmitState::Emitted);
        assert_eq!(out.iter().map(|(s, _)| *s).collect::<Vec<_>>(), vec![4]);
        let (state, out) = e.push(5, vec![5]);
        assert_eq!(state, EmitState::Emitted);
        // 5 到达后连 6 一起吐。
        assert_eq!(out.iter().map(|(s, _)| *s).collect::<Vec<_>>(), vec![5, 6]);
        assert_eq!(e.next_seq(), 7);
    }

    #[test]
    fn stale_and_duplicate_are_counted() {
        let e = OrderedEmitter::new(5);
        assert_eq!(e.push(4, vec![]).0, EmitState::Stale);
        e.push(5, vec![5]);
        assert_eq!(e.push(5, vec![5]).0, EmitState::Stale);
        assert_eq!(e.stale(), 2);
    }

    #[test]
    fn duplicate_inside_buffer_is_detected() {
        let e = OrderedEmitter::new(0);
        e.push(2, vec![2]);
        assert_eq!(e.push(2, vec![2]).0, EmitState::Duplicate);
        assert_eq!(e.duplicates(), 1);
        assert_eq!(e.buffered(), 1);
    }

    #[test]
    fn skip_advances_watermark() {
        let e = OrderedEmitter::new(0);
        e.push(2, vec![2]);
        // 0 永久失效，1 也没有 → skip(0) 后仍等 1。
        assert!(e.skip(0, "404").is_empty());
        assert_eq!(e.next_seq(), 1);
        // 跳过 1 → 连 2 一起吐。
        let out = e.skip(1, "404");
        assert_eq!(out.iter().map(|(s, _)| *s).collect::<Vec<_>>(), vec![2]);
        assert_eq!(e.skipped().len(), 2);
    }

    #[test]
    fn skip_below_watermark_is_noop() {
        let e = OrderedEmitter::new(10);
        assert!(e.skip(9, "old").is_empty());
        assert!(e.skipped().is_empty());
    }

    #[test]
    fn window_overflow_advances_and_records_skips() {
        let e = OrderedEmitter::with_window(0, 4);
        let (state, out) = e.push(10, vec![10]);
        assert_eq!(state, EmitState::Emitted);
        assert_eq!(out.iter().map(|(s, _)| *s).collect::<Vec<_>>(), vec![10]);
        assert_eq!(e.overflow(), 1);
        assert_eq!(e.skipped().len(), 10);
        assert_eq!(e.next_seq(), 11);
    }

    #[test]
    fn stream_end_cuts_and_rejects_later_segments() {
        let e = OrderedEmitter::new(0);
        e.push(1, vec![1]);
        let leftover = e.apply_cut(CutPoint::StreamEnd);
        assert_eq!(leftover, vec![1]);
        assert!(e.is_cut());
        assert_eq!(e.push(2, vec![2]).0, EmitState::Stale);
        assert!(CutPoint::StreamEnd.is_terminal());
    }

    #[test]
    fn session_boundary_resets_watermark_without_cutting() {
        let e = OrderedEmitter::new(0);
        e.push(5, vec![5]);
        let leftover = e.apply_cut(CutPoint::SessionBoundary { next_seq: 100 });
        assert_eq!(leftover, vec![5]);
        assert!(!e.is_cut());
        assert_eq!(e.next_seq(), 100);
        assert_eq!(e.push(100, vec![100]).0, EmitState::Emitted);
    }

    #[test]
    fn emit_state_predicates() {
        assert!(EmitState::Emitted.is_accepted());
        assert!(EmitState::Buffered.is_accepted());
        assert!(!EmitState::Stale.is_accepted());
        assert!(!EmitState::Overflow.is_accepted());
        assert_eq!(EmitState::Duplicate.as_str(), "duplicate");
    }

    #[test]
    fn data_channel_drops_instead_of_blocking() {
        let ch: DataChannel<u8> = DataChannel::new(2);
        assert_eq!(ch.try_send(1), ChannelSend::Accepted);
        assert_eq!(ch.try_send(2), ChannelSend::Accepted);
        assert_eq!(ch.try_send(3), ChannelSend::Dropped);
        assert_eq!(ch.dropped(), 1);
        assert_eq!(ch.sent(), 2);
        assert_eq!(ch.len(), 2);
    }

    #[test]
    fn data_channel_recv_and_close() {
        let ch: DataChannel<u8> = DataChannel::new(4);
        ch.try_send(7);
        assert_eq!(ch.recv(0), Some(7));
        assert_eq!(ch.recv(0), None);
        ch.close();
        assert_eq!(ch.try_send(8), ChannelSend::Closed);
        assert!(ch.recv(10).is_none());
    }

    #[test]
    fn data_channel_zero_capacity_falls_back() {
        let ch: DataChannel<u8> = DataChannel::new(0);
        for i in 0..DATA_CHANNEL_CAPACITY {
            assert_eq!(ch.try_send(i as u8), ChannelSend::Accepted);
        }
        assert_eq!(ch.try_send(0), ChannelSend::Dropped);
    }

    #[test]
    fn transition_history_flags_reentry() {
        let h = TransitionHistory::new(10, 3);
        assert!(!h.record("Recording", "Finalizing"));
        assert!(!h.record("Finalizing", "Idle"));
        assert!(!h.record("Recording", "Finalizing"));
        // 第三次同一迁移 → 重入。
        assert!(h.record("Recording", "Finalizing"));
        assert_eq!(h.reentries(), 1);
    }

    #[test]
    fn transition_history_is_bounded() {
        let h = TransitionHistory::new(3, 99);
        for _ in 0..10 {
            h.record("A", "B");
        }
        assert_eq!(h.history().len(), 3);
        h.clear();
        assert!(h.history().is_empty());
    }

    #[test]
    fn actor_bundles_components() {
        let a = RoomActor::new();
        assert!(a.mailbox.push(Command::new("start", "r")).is_accepted());
        a.shutdown();
        assert!(a.mailbox.is_closed());
    }

    #[test]
    fn constants_match_doc() {
        const { assert!(MAILBOX_CAPACITY == 256) };
        const { assert!(SLOW_HANDLER_MS == 500) };
        const { assert!(HISTORY_LEN == 10) };
        const { assert!(EMITTER_WINDOW >= 32) };
    }
}
