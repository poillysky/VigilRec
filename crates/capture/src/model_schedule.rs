//! 开播规律学习器（`docs/2-分层设计/08-L2网络层.md` §5.2.2 的 schedule 侧特征来源，
//! 台账 L2-15）。
//!
//! 逐项对齐 `refs/XhRec/src/main/kotlin/github/rikacelery/v3/utils/ModelSchedule.kt`
//! （323 行）。
//!
//! # 为什么需要它
//!
//! GBDT 的开播二分类要 9 维特征，其中 `hour_hist`/`weekday_hist`/`weekend_hist`
//! 三维来自「这个房间历史上几点开播」的直方图。直方图本身不依赖模型，但**模型的
//! 训练样本要靠它提特征**——没有它，`record_room_went_live` 的三维只能填 0，
//! 模型学到的就只有 `hour`/`room_hash`，等于退化成"全局几点开播最多"。
//!
//! # 三条实现约束
//!
//! 1. **`raw_stats` 与 `predict_*` 必须分开**：`raw_stats` 只返回
//!    `total_count`/`last_start_time`，**绝不问模型**。参考实现的注释写得很直白
//!    （`ModelSchedule.kt:131`）：`snapshot()` 会调 `getNextPredictedHour()` 再问
//!    ML，如果提特征时走 `snapshot()` 就形成环——模型预测 → 提特征 → 模型预测。
//! 2. **时间戳非正数直接丢弃**：`record(0)` 会算出 1970 年 1 月 1 日 0 点，
//!    在直方图上给「0 点」凭空加一个样本，且 `last_start_time=0` 会让
//!    `hours_since_last` 算出 20000 天，钳到 720 后所有房间同值。
//! 3. **清理按 `last_start_time` 而不是 `ts`**：一个房间可能一年没播，它的
//!    直方图对预测已无意义，但保留着会让 `rooms` 无限增长。
//!
//! # 与 `schedule.rs` 的分工
//!
//! `schedule.rs` 的 `ScheduleMatrix` 是**7×48 的活跃度矩阵**（外部喂进来的，
//! 用于算探测间隔）；本模块是**按房间累计的 24 小时直方图**（自己边跑边学，
//! 用于喂 GBDT 与给出 `next_predicted_hour`）。两者不互相替代：矩阵管"现在该
//! 多久探一次"，本模块管"这个房间大概几点播"。

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;

use vigilrec_net::predict::{
    PredictionEngine, ScheduleFeatures, ScheduleHistograms, MAX_HOURS_SINCE_LAST,
};

/// 每房间保留的最近开播时刻数（环形缓冲）。
pub const RECENT_TIMES_CAP: usize = 100;

/// 房间统计的最大保留年龄（30 天）。
pub const MAX_SAMPLE_AGE_MS: i64 = 30 * 24 * 3_600_000;

/// 直方图预测的有效概率下限（参考实现 `> 0.05`）。
///
/// 比 [`vigilrec_net::predict::MIN_USEFUL_PROBABILITY`]（0.08）低：这里的
/// 分母是**该房间自己的**开播次数，一个只在凌晨 3 点播的房间 3 点概率就是 1.0；
/// 而 GBDT 输出的是经过全样本校准的概率，量纲不同。用 0.05 是因为 24 小时均匀
/// 分布时每小时 0.042，**高于它才说明真的有时段偏好**。
pub const MIN_HISTOGRAM_PROBABILITY: f64 = 0.05;

/// 一个房间的开播统计。
#[derive(Debug, Clone)]
pub struct RoomStats {
    /// 24 小时直方图（全部天）。
    pub hour_counts: [u64; 24],
    /// 总开播次数。
    pub total_count: u64,
    /// 最近一次开播时刻（Unix 毫秒，0 = 从未）。
    pub last_start_time: i64,
    /// 工作日 24 小时直方图。
    pub weekday_counts: [u64; 24],
    /// 周末 24 小时直方图。
    pub weekend_counts: [u64; 24],
    /// 最近开播时刻环形缓冲。
    pub recent_times: [i64; RECENT_TIMES_CAP],
    /// 环形缓冲写指针。
    pub recent_idx: usize,
    /// 环形缓冲已填数量。
    pub recent_count: usize,
}

impl Default for RoomStats {
    fn default() -> Self {
        Self {
            hour_counts: [0; 24],
            total_count: 0,
            last_start_time: 0,
            weekday_counts: [0; 24],
            weekend_counts: [0; 24],
            recent_times: [0; RECENT_TIMES_CAP],
            recent_idx: 0,
            recent_count: 0,
        }
    }
}

impl RoomStats {
    /// 某天类型的直方图（`weekend=true` 取周末）。
    pub fn counts_for(&self, weekend: Option<bool>) -> &[u64; 24] {
        match weekend {
            Some(true) => &self.weekend_counts,
            Some(false) => &self.weekday_counts,
            None => &self.hour_counts,
        }
    }

    /// 概率分布（24 元素，和 = 1）；无样本返 `None`。
    pub fn distribution(&self, weekend: Option<bool>) -> Option<[f64; 24]> {
        let counts = self.counts_for(weekend);
        let total: u64 = counts.iter().sum();
        if total == 0 {
            return None;
        }
        let mut out = [0.0f64; 24];
        for (i, c) in counts.iter().enumerate() {
            out[i] = *c as f64 / total as f64;
        }
        Some(out)
    }

    /// 距上次开播的小时数（无历史返 `None`，由调用方填默认值）。
    pub fn hours_since_last(&self, now_ms: i64) -> Option<f64> {
        if self.last_start_time <= 0 {
            return None;
        }
        let delta = (now_ms - self.last_start_time).max(0) as f64 / 3_600_000.0;
        Some(delta.min(MAX_HOURS_SINCE_LAST))
    }
}

/// 不含 ML 推理的原始统计（**提特征专用**，见模块文档第 1 条约束）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawStats {
    /// 总开播次数。
    pub total_count: u64,
    /// 最近一次开播时刻（Unix 毫秒，0 = 从未）。
    pub last_start_time: i64,
}

/// 一个房间的对外快照（API 展示用）。
#[derive(Debug, Clone, PartialEq)]
pub struct RoomSnapshot {
    /// 房间 ID。
    pub room_id: String,
    /// 总开播次数。
    pub total_count: u64,
    /// 最近开播时刻。
    pub last_start_time: i64,
    /// 24 小时概率分布。
    pub hour_distribution: [f64; 24],
    /// 概率最高的前三个小时（`(hour, prob)`，按概率降序，概率为 0 的剔除）。
    pub top_hours: Vec<(u8, f64)>,
    /// 下一个最可能开播的小时（无有效预测则 `None`）。
    pub next_predicted_hour: Option<u8>,
    /// 环形缓冲已填数量。
    pub recent_count: usize,
}

/// 开播规律学习器（线程安全，可跨任务共享）。
///
/// `engine` 为 `None` 时纯直方图模式（不喂 GBDT 样本、不查 ML）。
#[derive(Debug)]
pub struct ModelSchedule {
    inner: Mutex<BTreeMap<String, RoomStats>>,
    engine: Mutex<Option<Arc<PredictionEngine>>>,
    tz_offset_secs: Mutex<i32>,
}

impl Default for ModelSchedule {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelSchedule {
    /// 新建（UTC、不接预测引擎）。
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(BTreeMap::new()),
            engine: Mutex::new(None),
            tz_offset_secs: Mutex::new(0),
        }
    }

    /// 设置本地时区偏移（秒）。东八区传 `28800`。
    pub fn set_tz_offset(&self, secs: i32) {
        *self.tz_offset_secs.lock() = secs;
    }

    /// 挂上预测引擎：`record` 会开始投喂 GBDT 训练样本，`predict_live_soon`
    /// 与 `next_predicted_hour` 会优先问模型。
    pub fn set_predictor(&self, engine: Arc<PredictionEngine>) {
        *self.engine.lock() = Some(engine);
    }

    /// 当前挂着的预测引擎（训练循环要拿它跑 `train_all`）。
    pub fn predictor(&self) -> Option<Arc<PredictionEngine>> {
        self.engine.lock().clone()
    }

    /// 本地时区偏移（秒）。
    pub fn tz_offset_secs(&self) -> i32 {
        *self.tz_offset_secs.lock()
    }

    /// 记录一次开播。
    ///
    /// `start_ms <= 0` 直接丢弃（见模块文档第 2 条约束）。
    pub fn record(&self, room_id: &str, start_ms: i64) {
        if start_ms <= 0 || room_id.is_empty() {
            return;
        }
        let tz = *self.tz_offset_secs.lock();
        let (hour, dow) = vigilrec_net::selector::hour_and_dow(start_ms, tz);
        let weekend = dow >= 5;

        let (feats,) = {
            let mut rooms = self.inner.lock();
            let st = rooms.entry(room_id.to_string()).or_default();
            st.hour_counts[hour as usize] += 1;
            st.total_count += 1;
            st.last_start_time = start_ms;
            if weekend {
                st.weekend_counts[hour as usize] += 1;
            } else {
                st.weekday_counts[hour as usize] += 1;
            }
            st.recent_times[st.recent_idx % RECENT_TIMES_CAP] = start_ms;
            st.recent_idx = st.recent_idx.wrapping_add(1);
            st.recent_count = (st.recent_count + 1).min(RECENT_TIMES_CAP);

            // 特征取**含本次样本**的直方图（与参考一致：`record` 先更新统计再
            // 调 `onRoomWentLive`，后者内部读 `rawStats` 拿到的是更新后的值）。
            let f = ScheduleFeatures {
                hour_hist: ratio(&st.hour_counts, hour as usize),
                weekday_hist: ratio(&st.weekday_counts, hour as usize),
                weekend_hist: ratio(&st.weekend_counts, hour as usize),
                hours_since_last: st.hours_since_last(start_ms).unwrap_or(0.0),
                total_count: st.total_count,
            };
            (f,)
        };

        let engine = self.engine.lock().clone();
        if let Some(engine) = engine {
            engine.record_room_went_live(room_id, start_ms, &feats);
        }
    }

    /// 原始统计（**不问模型**，提特征专用）。
    pub fn raw_stats(&self, room_id: &str) -> Option<RawStats> {
        self.inner.lock().get(room_id).map(|st| RawStats {
            total_count: st.total_count,
            last_start_time: st.last_start_time,
        })
    }

    /// 某房间的 24 小时概率分布（无样本返 `None`）。
    pub fn distribution(&self, room_id: &str, weekend: Option<bool>) -> Option<[f64; 24]> {
        self.inner
            .lock()
            .get(room_id)
            .and_then(|st| st.distribution(weekend))
    }

    /// 概率最高的前 `n` 个小时。
    pub fn top_hours(&self, room_id: &str, n: usize, weekend: Option<bool>) -> Vec<(u8, f64)> {
        let Some(dist) = self.distribution(room_id, weekend) else {
            return Vec::new();
        };
        let mut pairs: Vec<(u8, f64)> = dist
            .iter()
            .enumerate()
            .map(|(h, p)| (h as u8, *p))
            .filter(|(_, p)| *p > 0.0)
            .collect();
        pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        pairs.truncate(n.max(1));
        pairs
    }

    /// 未来 `lookahead_hours` 小时内开播的概率（封顶 1）。
    ///
    /// **先问模型**，模型未就绪或预测不出时回落直方图求和。
    pub fn predict_live_soon(
        &self,
        room_id: &str,
        now_ms: i64,
        lookahead_hours: u8,
    ) -> Option<f64> {
        let tz = *self.tz_offset_secs.lock();
        if let Some(engine) = self.engine.lock().clone() {
            if let Some(p) = self.ml_live_soon(&engine, room_id, now_ms, lookahead_hours) {
                return Some(p);
            }
        }
        let dist = self.distribution(room_id, None)?;
        let (hour, _) = vigilrec_net::selector::hour_and_dow(now_ms, tz);
        let mut sum = 0.0;
        for offset in 0..lookahead_hours.max(1) {
            sum += dist[((hour as usize) + (offset as usize)) % 24];
        }
        Some(sum.min(1.0))
    }

    fn ml_live_soon(
        &self,
        engine: &Arc<PredictionEngine>,
        room_id: &str,
        now_ms: i64,
        lookahead_hours: u8,
    ) -> Option<f64> {
        let raw = self.raw_stats(room_id)?;
        let st = self.inner.lock().get(room_id).cloned()?;
        engine.predict_live_soon(
            room_id,
            now_ms,
            lookahead_hours,
            &histograms(&st),
            raw_hours_since(&raw, now_ms),
            raw.total_count,
        )
    }

    /// 下一个最可能开播的小时（无有效预测返 `None`）。
    ///
    /// **先问模型**（模型阈值 `0.08`），回落直方图（阈值 `0.05`）。
    pub fn next_predicted_hour(&self, room_id: &str, now_ms: i64) -> Option<u8> {
        let tz = *self.tz_offset_secs.lock();
        if let Some(engine) = self.engine.lock().clone() {
            if let Some(st) = self.inner.lock().get(room_id).cloned() {
                let raw = RawStats {
                    total_count: st.total_count,
                    last_start_time: st.last_start_time,
                };
                if let Some(h) = engine.next_predicted_hour(
                    room_id,
                    now_ms,
                    &histograms(&st),
                    raw_hours_since(&raw, now_ms),
                    raw.total_count,
                ) {
                    return Some(h);
                }
            }
        }

        let dist = self.distribution(room_id, None)?;
        let (current, _) = vigilrec_net::selector::hour_and_dow(now_ms, tz);
        let mut best_hour: Option<u8> = None;
        let mut best_prob = 0.0f64;
        for offset in 0..24usize {
            let h = (current as usize + offset) % 24;
            if dist[h] > best_prob {
                best_prob = dist[h];
                best_hour = Some(h as u8);
            }
        }
        // 均匀分布时每小时 0.042，高于 0.05 才说明真有时段偏好。
        if best_prob > MIN_HISTOGRAM_PROBABILITY {
            best_hour
        } else {
            None
        }
    }

    /// 房间快照（API 展示用）。
    pub fn snapshot(&self, room_id: &str, now_ms: i64) -> Option<RoomSnapshot> {
        let st = self.inner.lock().get(room_id).cloned()?;
        Some(RoomSnapshot {
            room_id: room_id.to_string(),
            total_count: st.total_count,
            last_start_time: st.last_start_time,
            hour_distribution: st.distribution(None).unwrap_or([0.0; 24]),
            top_hours: self.top_hours(room_id, 3, None),
            next_predicted_hour: self.next_predicted_hour(room_id, now_ms),
            recent_count: st.recent_count,
        })
    }

    /// 已跟踪的房间 ID 列表。
    pub fn room_ids(&self) -> Vec<String> {
        self.inner.lock().keys().cloned().collect()
    }

    /// 丢弃超过 [`MAX_SAMPLE_AGE_MS`] 未开播的房间。
    pub fn cleanup(&self, now_ms: i64) -> usize {
        let cutoff = now_ms - MAX_SAMPLE_AGE_MS;
        let mut rooms = self.inner.lock();
        let before = rooms.len();
        rooms.retain(|_, st| st.last_start_time >= cutoff);
        before - rooms.len()
    }

    /// 清空全部统计（`room_id` 为空则清全部）。
    pub fn reset(&self, room_id: &str) {
        let mut rooms = self.inner.lock();
        if room_id.is_empty() {
            rooms.clear();
        } else {
            rooms.remove(room_id);
        }
    }
}

/// 某小时在直方图中的占比（0..1，总数为 0 时返 0）。
fn ratio(counts: &[u64; 24], hour: usize) -> f64 {
    let total: u64 = counts.iter().sum();
    if total == 0 {
        return 0.0;
    }
    counts[hour] as f64 / total as f64
}

/// 三张直方图转成模型特征结构（每张各自归一化，和 = 1）。
///
/// **三张各自独立归一化**：工作日直方图的分母是工作日开播总数，周末的分母是
/// 周末总数。用同一个分母会让"这个房间只在周末播"变成工作日特征全 0、周末特征
/// 全 0.3（而不是 1.0），模型学不到"周末必播"这个强信号。
fn histograms(st: &RoomStats) -> ScheduleHistograms {
    ScheduleHistograms {
        hour: normalize(&st.hour_counts),
        weekday: normalize(&st.weekday_counts),
        weekend: normalize(&st.weekend_counts),
    }
}

/// 单张直方图归一化。
fn normalize(counts: &[u64; 24]) -> [f64; 24] {
    let total: u64 = counts.iter().sum();
    let mut out = [0.0f64; 24];
    if total == 0 {
        return out;
    }
    for (i, c) in counts.iter().enumerate() {
        out[i] = *c as f64 / total as f64;
    }
    out
}

fn raw_hours_since(raw: &RawStats, now_ms: i64) -> f64 {
    if raw.last_start_time <= 0 {
        return vigilrec_net::predict::DEFAULT_HOURS_SINCE_LAST;
    }
    let delta = (now_ms - raw.last_start_time).max(0) as f64 / 3_600_000.0;
    delta.min(MAX_HOURS_SINCE_LAST)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::float_cmp)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;

    fn tmp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vigilrec-sched-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 1970-01-01T00:00:00Z 是周四 0 点。
    #[test]
    fn record_accumulates_into_the_right_hour() {
        let m = ModelSchedule::new();
        m.record("r1", HOUR * 5); // 05:00 UTC 周四
        m.record("r1", HOUR * 5);
        m.record("r1", HOUR * 9);
        let st = m.inner.lock().get("r1").cloned().unwrap();
        assert_eq!(st.hour_counts[5], 2);
        assert_eq!(st.hour_counts[9], 1);
        assert_eq!(st.total_count, 3);
        assert_eq!(st.recent_count, 3);
        // 周四 = 工作日
        assert_eq!(st.weekday_counts[5], 2);
        assert_eq!(st.weekend_counts[5], 0);
    }

    /// 非正时间戳与空房间号直接丢弃。
    #[test]
    fn invalid_records_are_ignored() {
        let m = ModelSchedule::new();
        m.record("r1", 0);
        m.record("r1", -1);
        m.record("", HOUR);
        assert!(m.room_ids().is_empty());
    }

    /// 周末样本进 weekend 直方图。
    #[test]
    fn weekend_samples_split_correctly() {
        let m = ModelSchedule::new();
        // 1970-01-03 是周六
        m.record("r1", 2 * 86_400_000 + HOUR * 20);
        let st = m.inner.lock().get("r1").cloned().unwrap();
        assert_eq!(st.weekend_counts[20], 1);
        assert_eq!(st.weekday_counts[20], 0);
    }

    /// 分布之和为 1；无样本返 None。
    #[test]
    fn distribution_sums_to_one() {
        let m = ModelSchedule::new();
        assert_eq!(m.distribution("r1", None), None);
        m.record("r1", HOUR * 3);
        m.record("r1", HOUR * 3);
        m.record("r1", HOUR * 4);
        let dist = m.distribution("r1", None).unwrap();
        let sum: f64 = dist.iter().sum();
        assert!((sum - 1.0).abs() < 1e-12);
        assert!((dist[3] - 2.0 / 3.0).abs() < 1e-12);
        assert!((dist[4] - 1.0 / 3.0).abs() < 1e-12);
    }

    /// `top_hours` 按概率降序、剔除 0。
    #[test]
    fn top_hours_are_sorted_and_pruned() {
        let m = ModelSchedule::new();
        m.record("r1", HOUR * 3);
        m.record("r1", HOUR * 3);
        m.record("r1", HOUR * 7);
        let top = m.top_hours("r1", 3, None);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].0, 3);
        assert_eq!(top[1].0, 7);
    }

    /// 均匀分布（24 个时段各一次）判为无规律。
    #[test]
    fn uniform_histogram_has_no_prediction() {
        let m = ModelSchedule::new();
        for h in 0..24 {
            m.record("r1", HOUR * h);
        }
        let now = HOUR * 24;
        assert_eq!(m.next_predicted_hour("r1", now), None);
    }

    /// 有明显偏好时给出该小时。
    #[test]
    fn concentrated_histogram_predicts_the_hour() {
        let m = ModelSchedule::new();
        for _ in 0..10 {
            m.record("r1", HOUR * 21);
        }
        m.record("r1", HOUR * 5);
        let now = HOUR * 24;
        assert_eq!(m.next_predicted_hour("r1", now), Some(21));
    }

    /// `predict_live_soon` 求和封顶 1。
    #[test]
    fn live_soon_sums_and_caps() {
        let m = ModelSchedule::new();
        m.record("r1", HOUR * 5);
        let now = HOUR * 5;
        let p = m.predict_live_soon("r1", now, 2).unwrap();
        assert!(p <= 1.0);
        // 5 点占 100%，2 小时窗口含 5 点 → 1.0
        assert!((p - 1.0).abs() < 1e-12);
    }

    /// 无样本时 `predict_live_soon` 返 None（不猜）。
    #[test]
    fn live_soon_without_samples_is_none() {
        let m = ModelSchedule::new();
        assert_eq!(m.predict_live_soon("r1", 0, 2), None);
    }

    /// `raw_stats` 不问模型（模型未就绪也照常返回）。
    #[test]
    fn raw_stats_never_consults_the_model() {
        let engine = Arc::new(PredictionEngine::open(tmp_dir("raw"), 0));
        let m = ModelSchedule::new();
        m.set_predictor(engine);
        m.record("r1", HOUR * 5);
        let raw = m.raw_stats("r1").unwrap();
        assert_eq!(raw.total_count, 1);
        assert_eq!(raw.last_start_time, HOUR * 5);
        assert_eq!(m.raw_stats("nope"), None);
    }

    /// 挂上引擎后每次开播都投喂 1 正 2 负样本。
    #[test]
    fn record_feeds_the_predictor() {
        let engine = Arc::new(PredictionEngine::open(tmp_dir("feed"), 0));
        let m = ModelSchedule::new();
        m.set_predictor(engine.clone());
        m.record("r1", HOUR * 5);
        assert_eq!(engine.store().schedule_count(), 3);
    }

    /// 未挂引擎时 `record` 不投喂（纯直方图模式）。
    #[test]
    fn record_without_predictor_stays_histogram_only() {
        let m = ModelSchedule::new();
        m.record("r1", HOUR * 5);
        assert_eq!(m.raw_stats("r1").unwrap().total_count, 1);
    }

    /// `hours_since_last` 钳到 720 小时。
    #[test]
    fn hours_since_last_is_clamped() {
        let m = ModelSchedule::new();
        m.record("r1", HOUR);
        let st = m.inner.lock().get("r1").cloned().unwrap();
        let far = HOUR + MAX_HOURS_SINCE_LAST as i64 * HOUR * 10;
        assert_eq!(st.hours_since_last(far), Some(MAX_HOURS_SINCE_LAST));
        assert_eq!(st.hours_since_last(HOUR), Some(0.0));
    }

    /// 清理按 `last_start_time` 丢弃陈旧房间。
    #[test]
    fn cleanup_drops_stale_rooms() {
        let m = ModelSchedule::new();
        m.record("old", HOUR);
        m.record("new", MAX_SAMPLE_AGE_MS + HOUR * 2);
        let removed = m.cleanup(MAX_SAMPLE_AGE_MS + HOUR * 2);
        assert_eq!(removed, 1);
        assert_eq!(m.room_ids(), vec!["new".to_string()]);
    }

    /// `reset` 支持单房间与全清。
    #[test]
    fn reset_clears_one_or_all() {
        let m = ModelSchedule::new();
        m.record("a", HOUR);
        m.record("b", HOUR);
        m.reset("a");
        assert_eq!(m.room_ids(), vec!["b".to_string()]);
        m.reset("");
        assert!(m.room_ids().is_empty());
    }

    /// 快照带分布、top、下一预测小时。
    #[test]
    fn snapshot_exposes_everything() {
        let m = ModelSchedule::new();
        for _ in 0..5 {
            m.record("r1", HOUR * 18);
        }
        let snap = m.snapshot("r1", HOUR * 24).unwrap();
        assert_eq!(snap.room_id, "r1");
        assert_eq!(snap.total_count, 5);
        assert_eq!(snap.top_hours[0].0, 18);
        assert_eq!(snap.next_predicted_hour, Some(18));
        assert_eq!(snap.recent_count, 5);
    }
}
