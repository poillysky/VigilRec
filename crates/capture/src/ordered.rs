//! 有序落盘与断点续录（对齐 `docs/2-分层设计/10-L3录制核心.md` §7.5 / §7.6 / §7.9）。
//!
//! HLS 分片**可以乱序下载**（并发 8 路，谁先回谁先落），但**必须有序写入**——
//! fMP4 的 moof 序列一旦乱序，播放器会按 tfdt 跳帧，甚至整段丢弃。
//!
//! 所以这里管三件事：
//!
//! 1. **去重**（[`SegmentDedupe`]）：同一 seq 被重复调度（重试/回退重发）时只写一次。
//! 2. **有序插入**（[`OrderedSegments`]）：按 seq 排序，绝不倒退写已写过的 seq。
//! 3. **时间轴**（[`SegTimeline`]）：每片的起始秒数由 EXTINF 累加得出，是合并端
//!    唯一可信的时间基准（源侧 tfdt 会被 CDN 重发搞乱）。
//!
//! # 为什么 `register` 必须在 `contains` 判定之前
//!
//! 分片被跳过（永久失效）时仍要占一个时间轴位置，否则后续分片的起点会整体前移，
//! 合并出来的文件总时长比实际短。先登记再判重，跳过的片也留下它的时长空位。

use std::collections::{HashMap, HashSet, VecDeque};

use crate::stopline::INIT_CACHE_CAP;

/// 已写 seq 的环形去重容量。
pub const SEGMENT_DEDUPE_CAP: usize = 100;
/// 尾片 404 的最多重试轮数。
pub const TAIL_NOT_READY_ATTEMPTS: u32 = 3;

/// 分片去重器（按 seq）。
///
/// 只记最近 `SEGMENT_DEDUPE_CAP` 个 seq：HLS 是单调递增的流，记全量会让一个
/// 24h 长录（几万片）的 HashSet 无限增长；环形窗口足够覆盖重试与回退重发。
#[derive(Debug)]
pub struct SegmentDedupe {
    seen: HashSet<u64>,
    order: VecDeque<u64>,
    cap: usize,
    last_written: Option<u64>,
    skipped_old: u64,
    skipped_dup: u64,
}

impl SegmentDedupe {
    /// 新建。
    pub fn new(cap: usize) -> Self {
        Self {
            seen: HashSet::new(),
            order: VecDeque::new(),
            cap: cap.max(1),
            last_written: None,
            skipped_old: 0,
            skipped_dup: 0,
        }
    }

    /// 默认容量。
    pub fn with_default_cap() -> Self {
        Self::new(SEGMENT_DEDUPE_CAP)
    }

    /// 该 seq 是否应当写入。
    ///
    /// 两条拒绝理由分别计数：`skipped_old`（低于水位线的旧片，通常是源把清单
    /// 回退了）与 `skipped_dup`（窗口内已写过）。分开计是因为前者往往意味着
    /// 源侧异常，后者只是正常重试。
    pub fn should_write(&self, seq: u64) -> bool {
        if let Some(last) = self.last_written {
            if seq <= last {
                return false;
            }
        }
        !self.seen.contains(&seq)
    }

    /// 标记已写。
    pub fn mark_written(&mut self, seq: u64) {
        self.seen.insert(seq);
        self.order.push_back(seq);
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        self.last_written = Some(match self.last_written {
            Some(last) if last > seq => last,
            _ => seq,
        });
    }

    /// 记一次拒绝（供统计）。
    ///
    /// 先判窗口内重复再判水位线：`seen` 里的 seq 一定也 `<= last`，顺序反了
    /// `skipped_dup` 永远是 0（重试重发会被统计成「源回退」）。
    pub fn note_rejected(&mut self, seq: u64) {
        if self.seen.contains(&seq) {
            self.skipped_dup += 1;
        } else {
            self.skipped_old += 1;
        }
    }

    /// 水位线（最后写入的 seq）。
    pub fn last_written(&self) -> Option<u64> {
        self.last_written
    }

    /// 因「低于水位线」被拒的次数。
    pub fn skipped_old(&self) -> u64 {
        self.skipped_old
    }

    /// 因「窗口内重复」被拒的次数。
    pub fn skipped_dup(&self) -> u64 {
        self.skipped_dup
    }

    /// 断点续录：从已落盘的最后一个 seq 恢复水位线。
    ///
    /// **不预填 `seen`**：`.idx` 里可能有几万条，预填既费内存又会把窗口挤爆；
    /// 只要水位线对，`seq <= last` 这条判断就足以拦住所有旧片。
    pub fn resume_from(&mut self, last_seq: Option<u64>) {
        self.seen.clear();
        self.order.clear();
        self.last_written = last_seq;
    }

    /// 会话轮转：清空。
    pub fn reset(&mut self) {
        self.seen.clear();
        self.order.clear();
        self.last_written = None;
    }
}

impl Default for SegmentDedupe {
    fn default() -> Self {
        Self::with_default_cap()
    }
}

/// init 段缓存（按 URL）。
///
/// `EXT-X-MAP` 的 init 段在整场直播里通常只有一两个，但每个会话都要用它打头。
/// 缓存失败结果**不缓存**：第一次取失败可能是瞬时网络问题，缓存住就永远缺 init。
#[derive(Debug, Default)]
pub struct InitCache {
    slots: HashMap<String, Vec<u8>>,
    order: VecDeque<String>,
    cap: usize,
}

impl InitCache {
    /// 新建。
    pub fn new(cap: usize) -> Self {
        Self {
            slots: HashMap::new(),
            order: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    /// 默认容量（`INIT_CACHE_CAP=16`）。
    pub fn with_default_cap() -> Self {
        Self::new(INIT_CACHE_CAP)
    }

    /// 取已缓存的 init 字节。
    pub fn get(&self, url: &str) -> Option<&[u8]> {
        self.slots.get(url).map(Vec::as_slice)
    }

    /// 存入（已存在则忽略，避免每次重下都覆盖同一份）。
    pub fn put(&mut self, url: impl Into<String>, bytes: Vec<u8>) {
        let url = url.into();
        if self.slots.contains_key(&url) || bytes.is_empty() {
            return;
        }
        self.slots.insert(url.clone(), bytes);
        self.order.push_back(url);
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.slots.remove(&old);
            }
        }
    }

    /// 取第一份（按插入顺序）。
    ///
    /// 写盘时只需要「那份 init」，多份 init（`EXT-X-MAP` 变过）由分片自己
    /// 按 seq 顺序触发重写——见 `session::SessionRunner::flush_ready`。
    pub fn first(&self) -> Option<(&str, &[u8])> {
        let key = self.order.front()?;
        let bytes = self.slots.get(key)?;
        Some((key.as_str(), bytes.as_slice()))
    }

    /// 已缓存条数。
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// 是否空。
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// 清空。
    pub fn clear(&mut self) {
        self.slots.clear();
        self.order.clear();
    }
}

/// 分片时间轴（seq → 起始秒）。
///
/// 只增不减：`register` 单调推进 `end`，`renumber`（源换编号）保留 `end`，
/// 只有 `reset`（会话轮转）才清零。
#[derive(Debug, Default, Clone)]
pub struct SegTimeline {
    offsets: HashMap<u64, f64>,
    end: f64,
}

impl SegTimeline {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一个分片，返回它的起始秒。
    ///
    /// **重复 seq 返回已登记的起点，不推进时间轴**：重试下载同一片不能让它占两个
    /// 时长位，否则总时长会随重试次数膨胀。
    pub fn register(&mut self, seq: u64, duration_secs: f64) -> f64 {
        if let Some(start) = self.offsets.get(&seq) {
            return *start;
        }
        let start = self.end;
        self.offsets.insert(seq, start);
        if duration_secs.is_finite() && duration_secs > 0.0 {
            self.end += duration_secs;
        }
        start
    }

    /// 登记一个被跳过的分片（占位，不进 offsets）。
    ///
    /// 缺口片没有数据，但它占的时长必须留在时间轴上，否则后面的片起点整体前移。
    pub fn reserve_gap(&mut self, duration_secs: f64) {
        if duration_secs.is_finite() && duration_secs > 0.0 {
            self.end += duration_secs;
        }
    }

    /// 起点。
    pub fn start_of(&self, seq: u64) -> Option<f64> {
        self.offsets.get(&seq).copied()
    }

    /// 累计时长（秒）。
    pub fn end(&self) -> f64 {
        self.end
    }

    /// 已登记片数。
    pub fn len(&self) -> usize {
        self.offsets.len()
    }

    /// 是否空。
    pub fn is_empty(&self) -> bool {
        self.offsets.is_empty()
    }

    /// 源换编号：清 offsets，**保留 `end`**。
    pub fn renumber(&mut self) {
        self.offsets.clear();
    }

    /// 会话轮转：全清。
    pub fn reset(&mut self) {
        self.offsets.clear();
        self.end = 0.0;
    }
}

/// 尾片 404 的双判结论（§7.6）。
///
/// 最后一条分片 404 有**两种完全不同的含义**，混判会分别导致「永远下不完」和
/// 「整段录废」：
///
/// - 源还在写、这条刚发布但 CDN 还没同步 → 重试，**不能判流结束**；
/// - 源已下播、这条被边缘逐出 → 永久跳过，继续等只会把整个会话拖死。
///
/// 判据：是不是最后一条 + 已重试几轮。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailVerdict {
    /// 还没到重试上限，继续等（本轮返 `PendingRetry`）。
    NotReadyYet,
    /// 超过上限仍 404：当作被逐出，永久跳过。
    Evicted,
    /// 不是尾片 → 走普通失败路径（计入 `SegmentFailures`）。
    NotTail,
}

/// 判定尾片 404。
///
/// `is_tail` 由调用方按「该 seq 是不是清单里的最后一条」给出；`attempt` 是这条
/// 分片**已尝试过的次数**（含本次）。
pub fn judge_tail_404(is_tail: bool, attempt: u32) -> TailVerdict {
    if !is_tail {
        return TailVerdict::NotTail;
    }
    if attempt < TAIL_NOT_READY_ATTEMPTS {
        TailVerdict::NotReadyYet
    } else {
        TailVerdict::Evicted
    }
}

/// 有序写入决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteDecision {
    /// 可以写。
    Write,
    /// 低于水位线（源回退）或窗口内重复，跳过。
    Skip,
    /// 比已写的 seq 小但不在窗口内——说明有缺口，写之前要记账。
    WriteWithGap,
}

/// 有序写入协调器：去重 + 时间轴 + 缺口感知。
///
/// 把 [`SegmentDedupe`] 与 [`SegTimeline`] 绑在一起，因为它们必须**同进同退**：
/// 时间轴登记了但去重没标记，会让同一片占两个位置；反过来会让跳过的片不留空位。
#[derive(Debug)]
pub struct OrderedSegments {
    dedupe: SegmentDedupe,
    timeline: SegTimeline,
    /// 已被永久跳过、但时间轴上仍占位的 seq。
    reserved: HashSet<u64>,
}

impl OrderedSegments {
    /// 新建。
    pub fn new(dedupe_cap: usize) -> Self {
        Self {
            dedupe: SegmentDedupe::new(dedupe_cap),
            timeline: SegTimeline::new(),
            reserved: HashSet::new(),
        }
    }

    /// 默认容量。
    pub fn with_default_cap() -> Self {
        Self::new(SEGMENT_DEDUPE_CAP)
    }

    /// 决定是否写，并在需要时登记时间轴。
    ///
    /// `duration_secs` 是清单里的 EXTINF。重复/回退的片返回 [`WriteDecision::Skip`]
    /// 且**不占时长**（它的时间轴位置早就登记过了）。
    pub fn admit(&mut self, seq: u64, duration_secs: f64) -> WriteDecision {
        if !self.dedupe.should_write(seq) {
            self.dedupe.note_rejected(seq);
            return WriteDecision::Skip;
        }
        let decision = match self.dedupe.last_written() {
            Some(last) if seq > last + 1 => WriteDecision::WriteWithGap,
            _ => WriteDecision::Write,
        };
        self.timeline.register(seq, duration_secs);
        decision
    }

    /// 登记一个**永久失效**（重试耗尽）的分片：不写数据，但占住时长。
    ///
    /// 返回 `true` 表示本次新占位。同一片重复上报只占一次——否则重试次数会直接
    /// 变成虚增的总时长。
    pub fn skip_permanent(&mut self, seq: u64, duration_secs: f64) -> bool {
        if !self.reserved.insert(seq) {
            return false;
        }
        self.timeline.reserve_gap(duration_secs);
        self.dedupe.mark_written(seq);
        true
    }

    /// 标记已写。
    pub fn commit(&mut self, seq: u64) {
        self.dedupe.mark_written(seq);
    }

    /// 该 seq 的起始秒。
    pub fn start_of(&self, seq: u64) -> Option<f64> {
        self.timeline.start_of(seq)
    }

    /// 累计时长。
    pub fn duration_secs(&self) -> f64 {
        self.timeline.end()
    }

    /// 水位线。
    pub fn last_written(&self) -> Option<u64> {
        self.dedupe.last_written()
    }

    /// 去重器引用。
    pub fn dedupe(&self) -> &SegmentDedupe {
        &self.dedupe
    }

    /// 时间轴引用。
    pub fn timeline(&self) -> &SegTimeline {
        &self.timeline
    }

    /// 断点续录：从 `.idx` 的最后一个 seq 恢复。
    pub fn resume_from(&mut self, last_seq: Option<u64>, duration_secs: f64) {
        self.dedupe.resume_from(last_seq);
        self.timeline.reset();
        if duration_secs > 0.0 {
            self.timeline.reserve_gap(duration_secs);
        }
    }

    /// 源换编号且新编号**回退**（新清单最大 seq 小于当前水位线）：
    /// 丢弃旧去重窗口与水位线，从新清单首片重新起算。
    ///
    /// 正常换 URL 不会重排 seq；只有源侧重基线才会走到这里。不校准的话
    /// `should_write` 会把新编号的每一片都当成「低于水位线的旧片」全部拒绝。
    pub fn rebaseline(&mut self, first_seq: u64) {
        self.dedupe.reset();
        if first_seq > 0 {
            self.dedupe.resume_from(Some(first_seq - 1));
        }
        // 时间轴单向推进：换编号不等于流重新开始，保留累计端点。
        self.timeline.renumber();
        self.reserved.clear();
    }

    /// 源换编号：保留累计时长。
    pub fn renumber(&mut self) {
        self.timeline.renumber();
    }

    /// 会话轮转。
    pub fn reset(&mut self) {
        self.dedupe.reset();
        self.timeline.reset();
        self.reserved.clear();
    }
}

impl Default for OrderedSegments {
    fn default() -> Self {
        Self::with_default_cap()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn dedupe_rejects_repeat_and_old() {
        let mut d = SegmentDedupe::new(4);
        assert!(d.should_write(5));
        d.mark_written(5);
        assert!(!d.should_write(5), "同 seq 不重复写");
        assert!(!d.should_write(4), "低于水位线拒绝");
        assert!(d.should_write(6));
        d.note_rejected(5);
        d.note_rejected(4);
        assert_eq!(d.skipped_dup(), 1);
        assert_eq!(d.skipped_old(), 1);
        assert_eq!(d.last_written(), Some(5));
    }

    #[test]
    fn dedupe_window_is_bounded_but_watermark_holds() {
        let mut d = SegmentDedupe::new(2);
        for seq in 0..10 {
            assert!(d.should_write(seq));
            d.mark_written(seq);
        }
        // 窗口早忘了 0..8，但水位线仍然拦住它们
        assert!(!d.should_write(3));
        assert!(d.seen.len() <= 2);
        assert_eq!(d.last_written(), Some(9));
    }

    #[test]
    fn dedupe_resume_only_needs_watermark() {
        let mut d = SegmentDedupe::with_default_cap();
        d.resume_from(Some(1234));
        assert!(!d.should_write(1234));
        assert!(!d.should_write(1000));
        assert!(d.should_write(1235));
    }

    #[test]
    fn dedupe_reset_clears_watermark() {
        let mut d = SegmentDedupe::new(4);
        d.mark_written(7);
        d.reset();
        assert_eq!(d.last_written(), None);
        assert!(d.should_write(7));
    }

    #[test]
    fn init_cache_dedupes_by_url() {
        let mut c = InitCache::new(2);
        c.put("u1", vec![1, 2, 3]);
        c.put("u1", vec![9, 9]);
        assert_eq!(c.get("u1"), Some(&[1u8, 2, 3][..]), "已存在不覆盖");
        assert!(c.get("nope").is_none());
    }

    #[test]
    fn init_cache_never_stores_empty() {
        let mut c = InitCache::new(2);
        c.put("u1", Vec::new());
        assert!(c.is_empty(), "空字节不缓存（取失败不能占位）");
    }

    #[test]
    fn init_cache_evicts_oldest() {
        let mut c = InitCache::new(2);
        c.put("a", vec![1]);
        c.put("b", vec![2]);
        c.put("c", vec![3]);
        assert!(c.get("a").is_none());
        assert!(c.get("b").is_some());
        assert!(c.get("c").is_some());
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn timeline_registers_monotonically() {
        let mut t = SegTimeline::new();
        assert_eq!(t.register(10, 2.0), 0.0);
        assert_eq!(t.register(11, 2.0), 2.0);
        assert_eq!(t.register(12, 1.5), 4.0);
        assert_eq!(t.end(), 5.5);
        assert_eq!(t.len(), 3);
    }

    #[test]
    fn timeline_repeat_does_not_advance() {
        let mut t = SegTimeline::new();
        t.register(10, 2.0);
        let again = t.register(10, 2.0);
        assert_eq!(again, 0.0);
        assert_eq!(t.end(), 2.0, "重试不能让时长翻倍");
    }

    #[test]
    fn timeline_renumber_keeps_end() {
        let mut t = SegTimeline::new();
        t.register(1, 2.0);
        t.register(2, 2.0);
        t.renumber();
        assert!(t.is_empty());
        assert_eq!(t.end(), 4.0, "换编号不代表流重新开始");
        assert_eq!(t.register(100, 2.0), 4.0);
    }

    #[test]
    fn timeline_gap_reservation_keeps_positions() {
        let mut t = SegTimeline::new();
        t.register(1, 2.0);
        t.reserve_gap(2.0);
        assert_eq!(t.register(3, 2.0), 4.0, "跳过的片仍占时长");
    }

    #[test]
    fn timeline_ignores_bad_durations() {
        let mut t = SegTimeline::new();
        t.register(1, f64::NAN);
        t.register(2, -1.0);
        t.register(3, f64::INFINITY);
        assert_eq!(t.end(), 0.0);
        assert_eq!(t.len(), 3);
    }

    #[test]
    fn ordered_admit_registers_and_commits() {
        let mut o = OrderedSegments::with_default_cap();
        assert_eq!(o.admit(1, 2.0), WriteDecision::Write);
        o.commit(1);
        assert_eq!(o.admit(2, 2.0), WriteDecision::Write);
        assert_eq!(o.start_of(2), Some(2.0));
        assert_eq!(o.duration_secs(), 4.0);
    }

    #[test]
    fn ordered_skip_with_reserve_keeps_duration() {
        let mut o = OrderedSegments::with_default_cap();
        o.admit(1, 2.0);
        o.commit(1);
        // 永久失效片：不写数据但占时长
        assert!(o.skip_permanent(2, 2.0));
        assert_eq!(o.duration_secs(), 4.0, "缺口片时长保留");
        // 同一片再报一次不会重复占位
        assert!(!o.skip_permanent(2, 2.0));
        assert_eq!(o.duration_secs(), 4.0);
        assert_eq!(o.admit(3, 2.0), WriteDecision::Write);
        assert_eq!(o.start_of(3), Some(4.0));
    }

    #[test]
    fn ordered_detects_gap_jump() {
        let mut o = OrderedSegments::with_default_cap();
        o.admit(1, 2.0);
        o.commit(1);
        assert_eq!(o.admit(5, 2.0), WriteDecision::WriteWithGap);
    }

    #[test]
    fn ordered_resume_restores_watermark() {
        let mut o = OrderedSegments::with_default_cap();
        o.resume_from(Some(500), 30.0);
        assert_eq!(o.last_written(), Some(500));
        assert_eq!(o.admit(500, 2.0), WriteDecision::Skip);
        assert_eq!(o.admit(501, 2.0), WriteDecision::Write);
        assert_eq!(o.start_of(501), Some(30.0), "续录时间轴从已有长度接上");
    }

    #[test]
    fn tail_404_needs_both_tail_and_attempts() {
        assert_eq!(judge_tail_404(false, 99), TailVerdict::NotTail);
        assert_eq!(judge_tail_404(true, 0), TailVerdict::NotReadyYet);
        assert_eq!(judge_tail_404(true, 2), TailVerdict::NotReadyYet);
        assert_eq!(judge_tail_404(true, 3), TailVerdict::Evicted);
    }

    #[test]
    fn tail_attempt_boundary_matches_const() {
        assert_eq!(
            judge_tail_404(true, TAIL_NOT_READY_ATTEMPTS - 1),
            TailVerdict::NotReadyYet
        );
        assert_eq!(
            judge_tail_404(true, TAIL_NOT_READY_ATTEMPTS),
            TailVerdict::Evicted
        );
    }
}
