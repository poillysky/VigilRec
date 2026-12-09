//! 双路缺口检测账本（对齐 `docs/2-分层设计/10-L3录制核心.md` §7.4 / §7.9）。
//!
//! 缺口是「下游观测不到的真丢失」——没听说过的分片永远不会失败、永远不会到
//! 下载器，所以只能在清单这一层记账上报。
//!
//! 两路检测，权威度不同：
//!
//! 1. **`#EXT-X-MEDIA-SEQUENCE` 覆盖（首选，权威）**
//!    该标签是发布侧「已下发条目数」计数。历次清单覆盖区间 `[ms, ms+count)`，
//!    维护单调的 `covered_end`；新清单的 `ms` 超出 `covered_end` 就是有条目滑出了
//!    窗口且我们没见过 → `lost = ms - covered_end`。
//!
//!    **源侧重编号（文件名跳号但条目一条不少）→ 覆盖无缺口，正确不报。**
//!    这是覆盖模型比「闭区间 + 在飞扣减」强的地方：不需要知道哪些在飞，因为
//!    判据是发布侧计数，天然免误报。
//!
//! 2. **文件名序号回退（无该标签时）**
//!    从相邻序号的最小正差学习 `seq_step`（实测有 +2 编号的源），
//!    `max_seq_seen` 之后的跳变按 `prev + k*step` 枚举缺失槽位。
//!
//! 缺口**不进判停计数器**（见 [`crate::stopline`]）：缺口不是 CDN 故障，
//! 既不该刷新 URL 也不该喂任何阈值，只计入 `total_failed` 统计。

/// 序号区间压缩后的一个缺口段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GapRange {
    /// 起（含）。
    pub start: u64,
    /// 止（含）。
    pub end: u64,
    /// 步长（1 表示连号全缺）。
    pub step: u64,
}

impl GapRange {
    /// 缺口条目数。
    pub fn count(&self) -> u64 {
        if self.step == 0 {
            return 0;
        }
        (self.end - self.start) / self.step + 1
    }

    /// 单条渲染：`448-452(+2)`。
    pub fn render(&self) -> String {
        if self.start == self.end {
            self.start.to_string()
        } else if self.step == 1 {
            format!("{}-{}", self.start, self.end)
        } else {
            format!("{}-{}(+{})", self.start, self.end, self.step)
        }
    }
}

/// 一次检测的结论。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GapReport {
    /// 本次新发现的缺口段。
    pub ranges: Vec<GapRange>,
    /// 本次缺失条目数（`ranges` 的 `count` 之和）。
    pub missing: u64,
    /// 本轮清单覆盖到的末端（`covered_end`）。
    pub covered_end: u64,
    /// 是否走了回退路径（无 MEDIA-SEQUENCE）。
    pub used_fallback: bool,
}

impl GapReport {
    /// 有无缺口。
    pub fn has_gap(&self) -> bool {
        self.missing > 0
    }

    /// 区间串（`448-452(+2),460`）。
    pub fn render(&self) -> String {
        self.ranges
            .iter()
            .map(GapRange::render)
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// 缺口账本。
///
/// 一个会话一个实例；轮转（新 Session）时 [`Self::reset`]，清单 URL 换新但同一
/// 流时用 [`Self::renumber`]（**保留已覆盖末端，时间轴单向推进**）。
#[derive(Debug, Clone, Default)]
pub struct GapLedger {
    covered_end: Option<u64>,
    max_seq_seen: Option<u64>,
    seq_step: Option<u64>,
    total_missing: u64,
    total_gaps: u32,
}

impl GapLedger {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 会话轮转：全部归零。
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// 清单 URL 换新：清覆盖端点与序号记忆。
    ///
    /// 对齐参考 `fetch_loop`：预热/响应式刷新换到新清单 URL 时，发布侧
    /// `MEDIA-SEQUENCE` 可能换基线；保留旧 `covered_end` 会把「新基线远大于旧
    /// 末端」误报成一大段缺口。换 URL 期间真滑出的条目在权威计数上已无法还原，
    /// 这里选择不误报。
    pub fn reset_coverage(&mut self) {
        self.covered_end = None;
        self.max_seq_seen = None;
        self.seq_step = None;
    }

    /// 源侧换基线 / 清单 URL 刷新：清序号记忆，**保留 `covered_end`**。
    ///
    /// 保留的理由：换 URL 不代表流重新开始，发布侧计数仍在推进；把 `covered_end`
    /// 清掉会把「换 URL 期间滑出的条目」漏记成非缺口。
    pub fn renumber(&mut self) {
        self.max_seq_seen = None;
        self.seq_step = None;
    }

    /// 喂一份清单快照。
    ///
    /// `media_sequence`：`#EXT-X-MEDIA-SEQUENCE`（无则 `None` 走回退）；
    /// `seqs`：清单内**按顺序**的分片序号。回退路径要从相邻序号差里学步长，
    /// 所以必须拿到整串而不是首末两个——只给首末的话，跨轮跳变会被误学成步长
    /// （正常滑窗一次跳 3 条就被当成「源按 3 编号」，之后再也报不出缺口）。
    pub fn observe(&mut self, media_sequence: Option<u64>, seqs: &[u64]) -> GapReport {
        match media_sequence {
            Some(ms) => self.observe_coverage(ms, seqs.len() as u64),
            None => self.observe_fallback(seqs),
        }
    }

    /// 覆盖路径（权威）。
    fn observe_coverage(&mut self, ms: u64, count: u64) -> GapReport {
        let new_end = ms.saturating_add(count);
        let mut report = GapReport {
            covered_end: new_end,
            ..GapReport::default()
        };

        if let Some(prev_end) = self.covered_end {
            if ms > prev_end && count > 0 {
                // 有条目滑出窗口且从未见过
                let lost = ms - prev_end;
                report.ranges.push(GapRange {
                    start: prev_end,
                    end: ms - 1,
                    step: 1,
                });
                report.missing = lost;
                self.total_missing = self.total_missing.saturating_add(lost);
                self.total_gaps = self.total_gaps.saturating_add(1);
            }
        }

        // covered_end 单调
        self.covered_end = Some(match self.covered_end {
            Some(prev) => prev.max(new_end),
            None => new_end,
        });
        report.covered_end = self.covered_end.unwrap_or(new_end);
        report
    }

    /// 回退路径（无 `#EXT-X-MEDIA-SEQUENCE`）。
    fn observe_fallback(&mut self, seqs: &[u64]) -> GapReport {
        let mut report = GapReport {
            used_fallback: true,
            ..GapReport::default()
        };
        if seqs.is_empty() {
            report.covered_end = self.max_seq_seen.unwrap_or(0);
            return report;
        }
        let first_seq = seqs[0];
        let last_seq = seqs[seqs.len() - 1];

        // 学步长：**只看本快照内部的相邻差**，不看跨轮差。
        // 跨轮差会把「正常滑窗一次跳过 N 条」误学成编号步长，学歪之后缺口永远报不出来。
        for pair in seqs.windows(2) {
            let diff = pair[1].saturating_sub(pair[0]);
            if diff == 0 {
                continue;
            }
            self.seq_step = Some(match self.seq_step {
                Some(step) => step.min(diff),
                None => diff,
            });
        }

        if let Some(prev_max) = self.max_seq_seen {
            let step = self.seq_step.unwrap_or(1).max(1);
            // 从 prev_max + step 开始，按步长枚举到 first_seq 之前
            let mut expected = prev_max.saturating_add(step);
            let mut run_start: Option<u64> = None;
            let mut run_end = 0u64;
            while expected < first_seq {
                if run_start.is_none() {
                    run_start = Some(expected);
                }
                run_end = expected;
                expected = expected.saturating_add(step);
            }
            if let Some(start) = run_start {
                let count = (run_end - start) / step + 1;
                report.ranges.push(GapRange {
                    start,
                    end: run_end,
                    step,
                });
                report.missing = count;
                self.total_missing = self.total_missing.saturating_add(count);
                self.total_gaps = self.total_gaps.saturating_add(1);
            }
        }

        self.max_seq_seen = Some(match self.max_seq_seen {
            Some(prev) => prev.max(last_seq),
            None => last_seq,
        });
        report.covered_end = self.max_seq_seen.unwrap_or(last_seq);
        report
    }

    /// 覆盖末端（调试/事件字段）。
    pub fn covered_end(&self) -> Option<u64> {
        self.covered_end
    }

    /// 学到的序号步长。
    pub fn seq_step(&self) -> Option<u64> {
        self.seq_step
    }

    /// 见过的最大序号。
    pub fn max_seq_seen(&self) -> Option<u64> {
        self.max_seq_seen
    }

    /// 累计缺失条目数。
    pub fn total_missing(&self) -> u64 {
        self.total_missing
    }

    /// 累计缺口次数。
    pub fn total_gaps(&self) -> u32 {
        self.total_gaps
    }

    /// 记账一个**已观测到**的丢失分片（重试耗尽 / 被 CDN 逐出）。
    ///
    /// 与清单缺口不同：这不是「滑出窗口没看见」，而是分片确实下载失败、
    /// 不会再有数据。但对下游而言同样是缺失内容，`missing_seqs` / `gap_count`
    /// 必须计入——否则成品会显示「无缺口」而实际缺片。
    ///
    /// 调用方必须保证同一分片只记一次（`skip_permanent` 返回 `true` 时）。
    pub fn note_loss(&mut self, count: u64) {
        if count == 0 {
            return;
        }
        self.total_missing = self.total_missing.saturating_add(count);
        self.total_gaps = self.total_gaps.saturating_add(1);
    }
}

/// 把一组序号压缩成区间串（日志可读性，§7.4）。
pub fn fmt_seq_ranges(seqs: &[u64]) -> String {
    if seqs.is_empty() {
        return String::new();
    }
    let mut sorted = seqs.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut out: Vec<String> = Vec::new();
    let mut start = sorted[0];
    let mut prev = sorted[0];
    for &s in &sorted[1..] {
        if s == prev + 1 {
            prev = s;
            continue;
        }
        out.push(if start == prev {
            start.to_string()
        } else {
            format!("{start}-{prev}")
        });
        start = s;
        prev = s;
    }
    out.push(if start == prev {
        start.to_string()
    } else {
        format!("{start}-{prev}")
    });
    out.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_gap_on_first_snapshot() {
        let mut l = GapLedger::new();
        let r = l.observe(Some(100), &[100, 101, 102]);
        assert!(!r.has_gap());
        assert_eq!(l.covered_end(), Some(103));
    }

    #[test]
    fn sliding_window_without_loss_has_no_gap() {
        // 正常滑窗：上一轮覆盖 [100,103)，下一轮 [101,104)，重叠
        let mut l = GapLedger::new();
        l.observe(Some(100), &[100, 101, 102]);
        let r = l.observe(Some(101), &[101, 102, 103]);
        assert!(!r.has_gap());
        assert_eq!(l.covered_end(), Some(104));
    }

    #[test]
    fn window_jump_reports_gap() {
        // 上一轮覆盖到 103，下一轮 ms=106 → 103/104/105 滑出且没见过
        let mut l = GapLedger::new();
        l.observe(Some(100), &[100, 101, 102]);
        let r = l.observe(Some(106), &[106, 107, 108]);
        assert!(r.has_gap());
        assert_eq!(r.missing, 3);
        assert_eq!(r.render(), "103-105");
        assert_eq!(l.total_missing(), 3);
        assert_eq!(l.total_gaps(), 1);
    }

    #[test]
    fn renumbering_by_source_is_not_a_gap() {
        // 源侧重编号：文件名跳号但 ms 连续覆盖 → 不报缺口
        let mut l = GapLedger::new();
        l.observe(Some(0), &[0, 1, 2, 3, 4]);
        let r = l.observe(Some(5), &[100, 101, 102, 103, 104]);
        assert!(!r.has_gap(), "覆盖连续就不该报，哪怕序号跳到 100");
        assert_eq!(l.covered_end(), Some(10));
    }

    #[test]
    fn covered_end_is_monotonic() {
        // 清单回退到更早的窗口（源重发）不该把 covered_end 拉低
        let mut l = GapLedger::new();
        l.observe(
            Some(100),
            &[100, 101, 102, 103, 104, 105, 106, 107, 108, 109],
        );
        assert_eq!(l.covered_end(), Some(110));
        let r = l.observe(Some(102), &[102, 103, 104]);
        assert!(!r.has_gap());
        assert_eq!(l.covered_end(), Some(110));
    }

    #[test]
    fn renumber_keeps_covered_end() {
        let mut l = GapLedger::new();
        l.observe(Some(100), &[100, 101, 102]);
        assert_eq!(l.covered_end(), Some(103));
        l.renumber();
        assert_eq!(l.covered_end(), Some(103), "换 URL 不该清覆盖末端");
        // 换 URL 后 ms 从 200 起：103..199 是换 URL 期间滑出的
        let r = l.observe(Some(200), &[200, 201, 202]);
        assert!(r.has_gap());
        assert_eq!(r.missing, 97);
    }

    #[test]
    fn reset_coverage_does_not_report_false_gap_on_new_base() {
        // 换 URL 后发布侧换基线（ms 从 5000 起）：参考实现把 covered_end
        // 置空，不把 103..4999 误报成缺口。
        let mut l = GapLedger::new();
        l.observe(Some(100), &[100, 101, 102]);
        l.reset_coverage();
        assert_eq!(l.covered_end(), None);
        let r = l.observe(Some(5000), &[5000, 5001]);
        assert!(!r.has_gap(), "新基线不应报旧缺口");
        assert_eq!(l.covered_end(), Some(5002));
    }

    #[test]
    fn reset_clears_everything() {
        let mut l = GapLedger::new();
        l.observe(Some(100), &[100, 101, 102]);
        l.observe(Some(110), &[110, 111, 112]);
        assert!(l.total_missing() > 0);
        l.reset();
        assert_eq!(l.covered_end(), None);
        assert_eq!(l.total_missing(), 0);
        assert_eq!(l.total_gaps(), 0);
    }

    #[test]
    fn fallback_step_learned_within_snapshot() {
        let mut l = GapLedger::new();
        // 快照内相邻差 2 → 学出 step=2（源按 2 编号）
        let r = l.observe(None, &[10, 12, 14]);
        assert!(r.used_fallback);
        assert!(!r.has_gap());
        assert_eq!(l.seq_step(), Some(2));
        assert_eq!(l.max_seq_seen(), Some(14));
    }

    #[test]
    fn fallback_gap_with_known_step() {
        let mut l = GapLedger::new();
        l.observe(None, &[10, 11, 12]);
        assert_eq!(l.seq_step(), Some(1));
        // 下一轮从 16 起：13/14/15 缺
        let r = l.observe(None, &[16, 17, 18]);
        assert!(r.has_gap());
        assert_eq!(r.missing, 3);
        assert_eq!(r.render(), "13-15");
    }

    #[test]
    fn fallback_step_two_gap() {
        let mut l = GapLedger::new();
        l.observe(None, &[10, 12, 14]);
        assert_eq!(l.seq_step(), Some(2));
        // prev_max=14，step=2 → expected 16；本轮 first=20 → 16/18 缺
        let r = l.observe(None, &[20, 22, 24]);
        assert!(r.has_gap());
        assert_eq!(r.missing, 2);
        assert_eq!(r.render(), "16-18(+2)");
    }

    #[test]
    fn fallback_no_gap_on_contiguous() {
        let mut l = GapLedger::new();
        l.observe(None, &[10, 11, 12]);
        let r = l.observe(None, &[13, 14, 15]);
        assert!(!r.has_gap());
        assert_eq!(l.max_seq_seen(), Some(15));
    }

    #[test]
    fn sliding_window_does_not_poison_step_learning() {
        // 关键回归：正常滑窗一次跳 3 条，不能把 3 学成编号步长
        let mut l = GapLedger::new();
        l.observe(None, &[10, 11, 12]);
        l.observe(None, &[13, 14, 15]);
        assert_eq!(
            l.seq_step(),
            Some(1),
            "步长只从快照内部学，不该被跨轮跳变污染"
        );
        let r = l.observe(None, &[20, 21, 22]);
        assert!(r.has_gap());
        assert_eq!(r.missing, 4, "16..19 全缺");
    }

    #[test]
    fn fmt_ranges_compresses() {
        assert_eq!(fmt_seq_ranges(&[]), "");
        assert_eq!(fmt_seq_ranges(&[5]), "5");
        assert_eq!(fmt_seq_ranges(&[1, 2, 3]), "1-3");
        assert_eq!(fmt_seq_ranges(&[1, 2, 3, 7, 9, 10]), "1-3,7,9-10");
        // 乱序输入也要正确
        assert_eq!(fmt_seq_ranges(&[3, 1, 2]), "1-3");
        // 重复去重
        assert_eq!(fmt_seq_ranges(&[1, 1, 2]), "1-2");
    }

    #[test]
    fn gap_range_count_and_render() {
        let r = GapRange {
            start: 448,
            end: 452,
            step: 2,
        };
        assert_eq!(r.count(), 3);
        assert_eq!(r.render(), "448-452(+2)");
        let r = GapRange {
            start: 7,
            end: 7,
            step: 1,
        };
        assert_eq!(r.count(), 1);
        assert_eq!(r.render(), "7");
    }

    #[test]
    fn zero_count_snapshot_is_ignored() {
        // 空清单（还没分片）：ms 存在但没序号，不该把 covered_end 拉低也不该报缺口
        let mut l = GapLedger::new();
        l.observe(Some(100), &[100, 101, 102]);
        let r = l.observe(Some(103), &[]);
        assert!(!r.has_gap());
        assert_eq!(l.covered_end(), Some(103));
    }
}
