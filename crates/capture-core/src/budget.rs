//! 探测预算（`docs/2-分层设计/15-L6编排层.md` §11.1，台账 O-2）——**背压核心**。
//!
//! # 为什么必须有这一层
//!
//! 千级房间同时开播时，「每房间一个定时器各自发探测请求」会在几秒内把平台 API
//! 打成 429，随后出口 IP 被拉黑、所有房间一起探测失败——**限流器本身成为故障
//! 放大器**。所以探测必须先过预算：令牌桶控速率、并发上限控在飞、公平队列控
//! 平台间不互相饿死、错峰 ±25% 把尖峰摊平。
//!
//! # 四个机制各自防什么
//!
//! | 机制 | 防的问题 |
//! |---|---|
//! | 令牌桶（`min_interval_ms`） | 瞬时请求速率，防 429 |
//! | 并发上限（`max_inflight`） | 慢响应堆积把连接池占满 |
//! | 公平队列（按平台轮转） | 一个 2000 房间的平台饿死只有 5 个房间的平台 |
//! | 错峰 ±25% | 整点对齐产生的同步尖峰 |
//!
//! # 分层预算
//!
//! `Batch`（批量状态刷新，一次拿一批房间状态）**优先于** `Single`（单房间探测）：
//! 批量层用一次请求换 N 个房间的状态，单位请求的信息量最高，卡住它等于浪费预算。
//! 反过来，单房间探测漏一轮只影响一个房间的探测延迟，代价小得多。
//!
//! # mailbox 软上限
//!
//! 队列容量 256。满了**丢弃最旧的 `Single` 请求**——丢弃即「这一轮不探测」，
//! 下一轮 reconcile 会重新入队；而堆积 5000 个请求只会让所有请求一起变慢，
//! 每个房间都拿到过期答案。

use std::collections::{BTreeMap, VecDeque};

use crate::actor::BackoffLadder;

/// mailbox 软上限（15§11.1）。
pub const PROBE_MAILBOX_CAP: usize = 256;

/// 错峰幅度 ±25%（15§11.1）。
pub const PROBE_STAGGER_RATIO: f64 = 0.25;

/// 探测类别。`Batch` 优先于 `Single`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProbeClass {
    /// 批量状态层：一次请求拿一批房间。
    Batch,
    /// 单房间探测层。
    Single,
}

impl ProbeClass {
    /// 是否高优先级。
    pub fn is_batch(self) -> bool {
        matches!(self, Self::Batch)
    }

    /// 字符串形式（事件/日志）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Batch => "batch",
            Self::Single => "single",
        }
    }
}

/// 入队被丢弃的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// mailbox 已满，这条 `Single` 被挤掉。
    MailboxFull,
    /// 同一房间同一类别已在队列里（重复入队无意义，只会让深度虚高）。
    Duplicate,
}

impl DropReason {
    /// 字符串形式。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MailboxFull => "mailbox-full",
            Self::Duplicate => "duplicate",
        }
    }
}

/// 一次探测请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeRequest {
    /// 房间 id。
    pub room_id: String,
    /// 所属平台（公平队列按它分组）。
    pub platform: String,
    /// 类别。
    pub class: ProbeClass,
    /// 入队时刻（墙钟毫秒，用于超龄判定）。
    pub enqueued_ms: u64,
}

impl ProbeRequest {
    /// 构造。
    pub fn new(room_id: impl Into<String>, platform: impl Into<String>, class: ProbeClass) -> Self {
        Self {
            room_id: room_id.into(),
            platform: platform.into(),
            class,
            enqueued_ms: 0,
        }
    }

    /// 带入队时刻。
    pub fn at(mut self, now_ms: u64) -> Self {
        self.enqueued_ms = now_ms;
        self
    }
}

/// 入队结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueOutcome {
    /// 已入队。`evicted` 非空表示为了腾位置挤掉了一条更旧的请求——**被挤掉的
    /// 那条需要由调用方补排下一轮**，否则它会静默丢掉一次探测机会。
    Accepted {
        /// 被挤掉的请求。
        evicted: Option<ProbeRequest>,
    },
    /// 未入队。
    Dropped {
        /// 原因。
        reason: DropReason,
    },
}

impl EnqueueOutcome {
    /// 是否入队成功。
    pub fn is_accepted(&self) -> bool {
        matches!(self, Self::Accepted { .. })
    }

    /// 被挤掉的请求（未挤占时为 `None`）。
    pub fn evicted(&self) -> Option<&ProbeRequest> {
        match self {
            Self::Accepted { evicted } => evicted.as_ref(),
            Self::Dropped { .. } => None,
        }
    }
}

/// 一次探测许可。**drop 不会自动归还**——必须显式 [`ProbeBudget::release`]。
///
/// 刻意不做 RAII：探测是跨 await 的异步流程，「拿许可」和「探测结束」分处
/// 不同代码段，让一个守卫在某个 `.await` 之后隐式 drop 会变成「谁先返回谁
/// 释放」，许可数与真实在飞数悄悄错位。显式 release 让配对关系肉眼可查。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeGrant {
    /// 拿到的请求。
    pub request: ProbeRequest,
    /// 授予时刻。
    pub granted_ms: u64,
    /// 排队等待时长。
    pub waited_ms: u64,
}

/// 单平台队列。
#[derive(Debug, Default)]
struct Lane {
    queues: BTreeMap<String, VecDeque<ProbeRequest>>,
    order: VecDeque<String>,
}

impl Lane {
    /// 入队；平台首次出现时补进轮转顺序。
    fn push(&mut self, req: ProbeRequest) {
        let platform = req.platform.clone();
        if !self.queues.contains_key(&platform) {
            self.queues.insert(platform.clone(), VecDeque::new());
            self.order.push_back(platform);
        }
        if let Some(q) = self.queues.get_mut(&req.platform) {
            q.push_back(req);
        }
    }

    /// 按平台轮转弹出一个；平台队列空了就从轮转顺序里摘掉。
    fn pop(&mut self) -> Option<ProbeRequest> {
        while let Some(platform) = self.order.pop_front() {
            let Some(q) = self.queues.get_mut(&platform) else {
                continue;
            };
            let popped = q.pop_front();
            if q.is_empty() {
                self.queues.remove(&platform);
            } else {
                // 还有剩余 → 排到队尾，让其它平台先拿
                self.order.push_back(platform);
            }
            if popped.is_some() {
                return popped;
            }
        }
        None
    }

    /// 总深度。
    fn len(&self) -> usize {
        self.queues.values().map(VecDeque::len).sum()
    }

    /// 找同房间的请求（去重用）。
    fn contains(&self, room_id: &str) -> bool {
        self.queues
            .values()
            .any(|q| q.iter().any(|r| r.room_id == room_id))
    }

    /// 丢弃最旧的一条（按入队时刻；同刻按插入顺序）。
    ///
    /// 不用「某个平台的最旧」而用「全局最旧」：mailbox 满时该挤掉的是**等得最久
    /// 的那条**，它拿到的状态已经最不可信。
    fn drop_oldest(&mut self) -> Option<ProbeRequest> {
        let mut best: Option<(String, usize, u64)> = None;
        for (platform, q) in &self.queues {
            for (idx, req) in q.iter().enumerate() {
                let better = match &best {
                    None => true,
                    Some((_, _, at)) => req.enqueued_ms < *at,
                };
                if better {
                    best = Some((platform.clone(), idx, req.enqueued_ms));
                }
            }
        }
        let (platform, idx, _) = best?;
        let removed = self.queues.get_mut(&platform)?.remove(idx);
        if self.queues.get(&platform).is_some_and(|q| q.is_empty()) {
            self.queues.remove(&platform);
            self.order.retain(|p| p != &platform);
        }
        removed
    }
}

/// 每 profile 一份的探测预算。
#[derive(Debug)]
pub struct ProbeBudget {
    max_inflight: usize,
    min_interval_ms: u64,
    /// 当前可用许可（≤ `max_inflight`）。
    available: usize,
    /// 上次补充时刻。
    last_refill_ms: u64,
    /// 未满一个间隔的余量（毫秒），跨多次 tick 累积，避免丢精度。
    refill_carry_ms: u64,
    batch: Lane,
    single: Lane,
    in_flight: usize,
    /// 已发放许可总数（诊断）。
    granted_total: u64,
    /// 丢弃计数（诊断）。
    dropped_total: u64,
    /// 错峰种子（每个预算实例独立，避免所有 profile 用同一条抖动序列）。
    seed: u64,
}

impl ProbeBudget {
    /// 构造。`max_inflight` 钳 ≥1（0 会让所有探测永远排不上队）；`min_interval_ms`
    /// 为 0 表示不限速（只受并发上限约束）。
    pub fn new(max_inflight: usize, min_interval_ms: u64) -> Self {
        let max_inflight = max_inflight.max(1);
        Self {
            max_inflight,
            min_interval_ms,
            available: max_inflight,
            last_refill_ms: 0,
            refill_carry_ms: 0,
            batch: Lane::default(),
            single: Lane::default(),
            in_flight: 0,
            granted_total: 0,
            dropped_total: 0,
            seed: 0x9E37_79B9_7F4A_7C15,
        }
    }

    /// 从 profile 配置构造；`0` 字段按文档默认值兜底（`DEFAULT_MAX_INFLIGHT=1`、
    /// `DEFAULT_MIN_INTERVAL_MS=250`）。默认单并发 = 同平台串行探测。
    pub fn from_profile(max_inflight: i64, min_interval_ms: i64) -> Self {
        let inflight = if max_inflight > 0 {
            max_inflight as usize
        } else {
            vigilrec_config::DEFAULT_MAX_INFLIGHT as usize
        };
        let interval = if min_interval_ms > 0 {
            min_interval_ms as u64
        } else {
            vigilrec_config::DEFAULT_MIN_INTERVAL_MS as u64
        };
        Self::new(inflight, interval)
    }

    /// 并发上限。
    pub fn max_inflight(&self) -> usize {
        self.max_inflight
    }

    /// 最小间隔（毫秒）。
    pub fn min_interval_ms(&self) -> u64 {
        self.min_interval_ms
    }

    /// 当前在飞数。
    pub fn in_flight(&self) -> usize {
        self.in_flight
    }

    /// 队列总深度（两个车道之和）。
    pub fn depth(&self) -> usize {
        self.batch.len() + self.single.len()
    }

    /// 批量车道深度。
    pub fn batch_depth(&self) -> usize {
        self.batch.len()
    }

    /// 单房间车道深度。
    pub fn single_depth(&self) -> usize {
        self.single.len()
    }

    /// 累计发放许可数。
    pub fn granted_total(&self) -> u64 {
        self.granted_total
    }

    /// 累计丢弃数。
    pub fn dropped_total(&self) -> u64 {
        self.dropped_total
    }

    /// 是否已排满（mailbox 软上限）。
    pub fn is_saturated(&self) -> bool {
        self.depth() >= PROBE_MAILBOX_CAP
    }

    /// 按 `min_interval_ms` 补充许可，`±PROBE_STAGGER_RATIO` 错峰。
    ///
    /// 补充量 = `elapsed / interval`，余数留在 `refill_carry_ms` 里跨轮累积——
    /// 直接整除会丢掉不足一个间隔的时间，tick 频率高于 interval 时永远补不上。
    pub fn tick(&mut self, now_ms: u64) {
        if now_ms < self.last_refill_ms {
            // 时钟回拨：不补也不倒退，只把基准拉回当前（否则会瞬间补满一池）
            self.last_refill_ms = now_ms;
            return;
        }
        let elapsed = now_ms - self.last_refill_ms;
        self.last_refill_ms = now_ms;
        if self.min_interval_ms == 0 {
            // 不限速：令牌池始终满，只受并发上限约束
            self.available = self.max_inflight;
            return;
        }
        let total = self.refill_carry_ms + elapsed;
        let earned = (total / self.min_interval_ms) as usize;
        self.refill_carry_ms = total % self.min_interval_ms;
        if earned > 0 {
            self.available = (self.available + earned).min(self.max_inflight);
        }
    }

    /// 入队。`Batch` 走快车道，`Single` 走慢车道。
    pub fn enqueue(&mut self, req: ProbeRequest) -> EnqueueOutcome {
        let lane = match req.class {
            ProbeClass::Batch => &mut self.batch,
            ProbeClass::Single => &mut self.single,
        };
        if lane.contains(&req.room_id) {
            return EnqueueOutcome::Dropped {
                reason: DropReason::Duplicate,
            };
        }
        let mut evicted = None;
        if self.is_saturated() {
            // 满了：先挤 Single（最旧的那条）；Single 空才动 Batch
            let dropped = self
                .single
                .drop_oldest()
                .or_else(|| self.batch.drop_oldest());
            let Some(dropped) = dropped else {
                // 理论上不可能（depth>=CAP 时必有元素），保守拒绝新请求
                self.dropped_total += 1;
                return EnqueueOutcome::Dropped {
                    reason: DropReason::MailboxFull,
                };
            };
            self.dropped_total += 1;
            evicted = Some(dropped);
        }
        let lane = match req.class {
            ProbeClass::Batch => &mut self.batch,
            ProbeClass::Single => &mut self.single,
        };
        lane.push(req);
        EnqueueOutcome::Accepted { evicted }
    }

    /// 尝试拿一个许可：有令牌且队列非空才授予。
    ///
    /// 顺序：`Batch` 车道优先；同车道内按平台轮转。
    pub fn try_acquire(&mut self, now_ms: u64) -> Option<ProbeGrant> {
        self.tick(now_ms);
        if self.available == 0 {
            return None;
        }
        let request = self.batch.pop().or_else(|| self.single.pop())?;
        self.available -= 1;
        self.in_flight += 1;
        self.granted_total += 1;
        let waited_ms = now_ms.saturating_sub(request.enqueued_ms);
        Some(ProbeGrant {
            request,
            granted_ms: now_ms,
            waited_ms,
        })
    }

    /// 归还一个许可（探测结束，无论成败）。
    pub fn release(&mut self) {
        if self.in_flight > 0 {
            self.in_flight -= 1;
        }
        // 归还只恢复到上限，不额外造令牌——速率仍由 tick 控制
        self.available = (self.available + 1).min(self.max_inflight);
    }

    /// 丢弃超龄请求（等待超过 `max_wait_ms`），返回被丢弃的列表。
    ///
    /// 为什么要丢：一条等了 30 秒的探测请求拿到的状态已经过期，发出去只是浪费
    /// 一次预算；而它占着队列位置让新请求进不来。丢弃后下一轮 reconcile 会重排。
    pub fn expire(&mut self, now_ms: u64, max_wait_ms: u64) -> Vec<ProbeRequest> {
        let mut out = Vec::new();
        for lane in [&mut self.batch, &mut self.single] {
            for q in lane.queues.values_mut() {
                let mut kept = VecDeque::with_capacity(q.len());
                for req in q.drain(..) {
                    if now_ms.saturating_sub(req.enqueued_ms) > max_wait_ms {
                        out.push(req);
                    } else {
                        kept.push_back(req);
                    }
                }
                *q = kept;
            }
            let empty: Vec<String> = lane
                .queues
                .iter()
                .filter(|(_, q)| q.is_empty())
                .map(|(k, _)| k.clone())
                .collect();
            for k in empty {
                lane.queues.remove(&k);
                lane.order.retain(|p| p != &k);
            }
        }
        self.dropped_total += out.len() as u64;
        out
    }

    /// 下一个探测间隔（`min_interval_ms` 加 ±25% 错峰）。
    ///
    /// 调用方用它排下一次探测，而不是直接用 `min_interval_ms`：固定间隔会让所有
    /// 房间在整点同步醒来，形成周期性尖峰。
    pub fn stagger_interval_ms(&mut self) -> u64 {
        if self.min_interval_ms == 0 {
            return 0;
        }
        let jitter = self.next_unit() * 2.0 - 1.0; // [-1, 1]
        let factor = 1.0 + jitter * PROBE_STAGGER_RATIO;
        let ms = (self.min_interval_ms as f64 * factor).max(1.0);
        ms.round() as u64
    }

    /// 用退避阶梯算出「这个房间下次探测在多久之后」。
    pub fn next_delay_ms(&self, ladder: &BackoffLadder, failures: u32, seed: u64) -> u64 {
        ladder.delay_ms(failures, seed)
    }

    /// 进程内 PRNG（xorshift），只用于抖动。
    fn next_unit(&mut self) -> f64 {
        let mut x = self.seed;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.seed = x;
        (x >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn req(room: &str, platform: &str, class: ProbeClass, at: u64) -> ProbeRequest {
        ProbeRequest::new(room, platform, class).at(at)
    }

    #[test]
    fn from_profile_falls_back_to_doc_defaults() {
        let b = ProbeBudget::from_profile(0, 0);
        assert_eq!(b.max_inflight(), 1);
        assert_eq!(b.min_interval_ms(), 250);
        let b2 = ProbeBudget::from_profile(-1, -1);
        assert_eq!(b2.max_inflight(), 1);
    }

    #[test]
    fn from_profile_honours_explicit_values() {
        let b = ProbeBudget::from_profile(2, 500);
        assert_eq!(b.max_inflight(), 2);
        assert_eq!(b.min_interval_ms(), 500);
    }

    #[test]
    fn zero_inflight_is_clamped_to_one() {
        let b = ProbeBudget::new(0, 250);
        assert_eq!(b.max_inflight(), 1);
    }

    #[test]
    fn refill_accumulates_carry_across_ticks() {
        let mut b = ProbeBudget::new(4, 100);
        // 先耗掉全部 4 个
        for i in 0..4 {
            b.enqueue(req(&format!("r{i}"), "p", ProbeClass::Single, 0));
        }
        for _ in 0..4 {
            assert!(b.try_acquire(0).is_some());
        }
        assert_eq!(b.available, 0);
        // 每 30ms tick 一次，累计到 100ms 才补 1 个
        b.tick(30);
        b.tick(60);
        assert_eq!(b.available, 0);
        b.tick(100);
        assert_eq!(b.available, 1);
    }

    #[test]
    fn tokens_never_exceed_max_inflight() {
        let mut b = ProbeBudget::new(2, 10);
        b.tick(100_000);
        assert_eq!(b.available, 2);
    }

    #[test]
    fn clock_backwards_does_not_refill_a_pool() {
        let mut b = ProbeBudget::new(4, 100);
        for i in 0..4 {
            b.enqueue(req(&format!("r{i}"), "p", ProbeClass::Single, 0));
        }
        for _ in 0..4 {
            b.try_acquire(0);
        }
        assert_eq!(b.available, 0);
        b.tick(1_000_000); // 大幅前进
        let after_forward = b.available;
        b.tick(10); // 回拨
        assert_eq!(b.available, after_forward);
    }

    #[test]
    fn batch_is_served_before_single() {
        let mut b = ProbeBudget::new(4, 0);
        b.enqueue(req("s1", "p", ProbeClass::Single, 0));
        b.enqueue(req("b1", "p", ProbeClass::Batch, 0));
        let g = b.try_acquire(0).unwrap();
        assert_eq!(g.request.room_id, "b1");
        assert_eq!(g.request.class, ProbeClass::Batch);
    }

    #[test]
    fn platforms_round_robin_so_none_starves() {
        let mut b = ProbeBudget::new(16, 0);
        // big 平台塞 5 条，small 平台 1 条
        for i in 0..5 {
            b.enqueue(req(&format!("big{i}"), "big", ProbeClass::Single, 0));
        }
        b.enqueue(req("small0", "small", ProbeClass::Single, 0));
        let mut order = Vec::new();
        while let Some(g) = b.try_acquire(0) {
            order.push(g.request.room_id);
        }
        // small0 必须在前两位出现，不能排在 5 条 big 之后
        let pos = order.iter().position(|r| r == "small0").unwrap();
        assert!(pos <= 1, "small 平台被饿死，顺序 = {order:?}");
    }

    #[test]
    fn duplicate_room_is_rejected() {
        let mut b = ProbeBudget::new(4, 0);
        assert!(b
            .enqueue(req("r1", "p", ProbeClass::Single, 0))
            .is_accepted());
        let out = b.enqueue(req("r1", "p", ProbeClass::Single, 0));
        assert_eq!(
            out,
            EnqueueOutcome::Dropped {
                reason: DropReason::Duplicate
            }
        );
        assert_eq!(b.depth(), 1);
    }

    #[test]
    fn mailbox_full_evicts_oldest_single() {
        let mut b = ProbeBudget::new(4, 0);
        for i in 0..PROBE_MODELLED_CAP_FOR_TEST {
            b.enqueue(req(&format!("r{i}"), "p", ProbeClass::Single, i as u64));
        }
        assert!(b.is_saturated());
        let out = b.enqueue(req("new", "p", ProbeClass::Single, 999));
        assert!(out.is_accepted(), "新请求应当入队");
        let e = out.evicted().expect("应当挤掉最旧请求");
        assert_eq!(e.room_id, "r0");
        assert_eq!(b.depth(), PROBE_MODELLED_CAP_FOR_TEST);
    }

    /// 测试里用一个小于软上限的规模跑挤占逻辑（不塞 256 条那么啰嗦）。
    const PROBE_MODELLED_CAP_FOR_TEST: usize = PROBE_MAILBOX_CAP;

    #[test]
    fn mailbox_full_prefers_evicting_single_over_batch() {
        let mut b = ProbeBudget::new(4, 0);
        // 先塞一条 Batch（最旧），再塞满 Single
        b.enqueue(req("batch0", "p", ProbeClass::Batch, 0));
        for i in 0..(PROBE_MAILBOX_CAP - 1) {
            b.enqueue(req(
                &format!("s{i}"),
                "p",
                ProbeClass::Single,
                (i + 1) as u64,
            ));
        }
        assert!(b.is_saturated());
        let out = b.enqueue(req("new", "p", ProbeClass::Single, 999));
        let e = out.evicted().expect("应当挤掉 Single");
        // 即使 batch0 最旧，也先挤 Single（s0）
        assert_eq!(e.room_id, "s0");
        assert_eq!(e.class, ProbeClass::Single);
    }

    #[test]
    fn acquire_requires_token() {
        let mut b = ProbeBudget::new(1, 1000);
        b.enqueue(req("r1", "p", ProbeClass::Single, 0));
        b.enqueue(req("r2", "p", ProbeClass::Single, 0));
        assert!(b.try_acquire(0).is_some());
        // 令牌用完，第二个拿不到
        assert!(b.try_acquire(0).is_none());
        assert_eq!(b.depth(), 1);
        b.release();
        b.tick(1000);
        assert!(b.try_acquire(1000).is_some());
    }

    #[test]
    fn acquire_on_empty_queue_does_not_burn_token() {
        let mut b = ProbeBudget::new(2, 0);
        assert!(b.try_acquire(0).is_none());
        assert_eq!(b.available, 2);
    }

    #[test]
    fn release_never_exceeds_cap() {
        let mut b = ProbeBudget::new(1, 0);
        b.release();
        b.release();
        assert_eq!(b.available, 1);
        assert_eq!(b.in_flight(), 0);
    }

    #[test]
    fn waited_ms_is_reported() {
        let mut b = ProbeBudget::new(1, 0);
        b.enqueue(req("r1", "p", ProbeClass::Single, 1_000));
        let g = b.try_acquire(1_500).unwrap();
        assert_eq!(g.waited_ms, 500);
    }

    #[test]
    fn expire_drops_stale_requests() {
        let mut b = ProbeBudget::new(4, 0);
        b.enqueue(req("old", "p", ProbeClass::Single, 0));
        b.enqueue(req("fresh", "p", ProbeClass::Single, 9_000));
        let dropped = b.expire(10_000, 5_000);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].room_id, "old");
        assert_eq!(b.depth(), 1);
    }

    #[test]
    fn stagger_stays_within_quarter() {
        let mut b = ProbeBudget::new(4, 1_000);
        for _ in 0..64 {
            let ms = b.stagger_interval_ms();
            assert!((750..=1250).contains(&ms), "抖动越界：{ms}");
        }
    }

    #[test]
    fn stagger_is_zero_when_unlimited() {
        let mut b = ProbeBudget::new(4, 0);
        assert_eq!(b.stagger_interval_ms(), 0);
    }

    #[test]
    fn stagger_differs_between_draws() {
        let mut b = ProbeBudget::new(4, 1_000);
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..16 {
            seen.insert(b.stagger_interval_ms());
        }
        assert!(seen.len() > 1, "抖动退化成常量");
    }

    #[test]
    fn next_delay_uses_backoff_ladder() {
        let b = ProbeBudget::new(4, 250);
        let ladder = BackoffLadder::default();
        // 阶梯只向上加抖动（base + 0..span），所以下限就是 base 本身
        assert!(b.next_delay_ms(&ladder, 0, 7) >= 1_000);
        assert!(b.next_delay_ms(&ladder, 2, 7) >= 2_000);
        // failures=5 落在阶梯第 5 档（16000）——阶梯 6 档，索引用 failures-1 钳到末位
        assert!(b.next_delay_ms(&ladder, 6, 7) >= 30_000);
    }

    #[test]
    fn counters_track_activity() {
        let mut b = ProbeBudget::new(2, 0);
        b.enqueue(req("r1", "p", ProbeClass::Single, 0));
        b.enqueue(req("r2", "p", ProbeClass::Single, 0));
        b.enqueue(req("r3", "p", ProbeClass::Single, 0));
        b.try_acquire(0);
        assert_eq!(b.granted_total(), 1);
        assert_eq!(b.in_flight(), 1);
        // 3 条入队、1 条被取走 → 剩 2
        assert_eq!(b.single_depth(), 2);
        assert_eq!(b.batch_depth(), 0);
    }

    #[test]
    fn class_ordering_and_labels() {
        assert!(ProbeClass::Batch < ProbeClass::Single);
        assert!(ProbeClass::Batch.is_batch());
        assert_eq!(ProbeClass::Single.as_str(), "single");
        assert_eq!(DropReason::MailboxFull.as_str(), "mailbox-full");
    }
}
