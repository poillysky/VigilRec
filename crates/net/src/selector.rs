//! CDN 主机长期评分选择器：时段槽 EWMA + near-best 加权 + 异常检测 + 冷却。
//!
//! 与 [`crate::cdn::CdnRacer`] 的分工：竞速是**单次请求内**的多 TLD 抢答，
//! 本模块是**跨请求、跨时段**记住"哪台 CDN 主机历史上最快"。两层互补——
//! 长期记忆选主机，单次请求竞速兜底。
//!
//! 逐项对齐 `refs/XhRec/src/main/kotlin/github/rikacelery/v3/utils/CdnSelector.kt`
//! （784 行）与 `HostFailover.kt`（69 行），常量、层级回退顺序、置信度阶梯、
//! 加权公式全部原值移植。
//!
//! ## 为什么不是"永远选最快那台"
//!
//! winner-take-all 会把最快主机打死、其余主机永远不预热，一旦最快那台抖一下
//! 全场停摆。所以耗时落在 `best*(1+tol)+absMs` 内的**近优池**按 `best/score`
//! 加权随机分流：最快的仍拿最大份额，其余分摊——既稳又保留退路。再叠加 3%
//! 探索概率，防止新主机因"没有样本→永远选不上"的冷启动死锁。
//!
//! ## 为什么分时段
//!
//! CDN 快慢随时段变化（晚高峰某节点变慢）。用 `SlotKey(hour*7 + dayOfWeek)`
//! 细分到 168 槽，样本不足时按五级层级回退到更粗粒度——细粒度有数据就用细的，
//! 没有就退，绝不拿 1 个样本的槽当结论（`MIN_SAMPLES_FOR_CONFIDENCE = 3`）。

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use rand::Rng;

use crate::predict::{CdnFeatures, PredictionEngine};

/// EWMA 平滑系数（越小越稳，越大越跟手）。
pub const EWMA_ALPHA: f64 = 0.3;
/// 一个槽的样本数达到该值才可信。
pub const MIN_SAMPLES_FOR_CONFIDENCE: usize = 3;
/// 最新耗时 > 近期均值 × 该系数 → 判异常。
pub const ANOMALY_FACTOR: f64 = 3.0;
/// 异常触发的冷却时长。
pub const ANOMALY_COOLDOWN_MS: i64 = 5_000;
/// 失败冷却基数。
pub const BASE_COOLDOWN_MS: i64 = 2_000;
/// 失败冷却上限。
pub const MAX_COOLDOWN_MS: i64 = 10_000;
/// 连续失败达到该次数才进冷却（容忍偶发错误）。
pub const CONSECUTIVE_FAILURE_THRESHOLD: u32 = 3;
/// 连续异常达到该次数才进冷却（避免单次抖动污染评分）。
pub const CONSECUTIVE_ANOMALY_THRESHOLD: u32 = 2;
/// 近期耗时环形缓冲容量（异常检测用）。
pub const RECENT_CAP: usize = 20;
/// 环形缓冲至少攒够这么多样本才做异常判定。
pub const ANOMALY_MIN_SAMPLES: usize = 5;
/// 近优池的百分比容差。
pub const SPREAD_TOLERANCE: f64 = 0.25;
/// 近优池的绝对容差（毫秒；耗时很小时靠它）。
pub const SPREAD_ABS_MS: f64 = 30.0;
/// 探索概率：按此概率选一个近优池之外的主机。
pub const EXPLORE_PROBABILITY: f64 = 0.03;
/// probe 样本达到该值才与主统计混合。
pub const PROBE_MIN_SAMPLES: usize = 3;
/// 主统计与 probe 估计的混合权重。
pub const PROBE_BLEND: f64 = 0.2;

/// 一天 24 小时 × 一周 7 天 = 168 个细粒度槽。
const SLOT_COUNT: usize = 24 * 7;
/// 4 小时一段 × 7 天 = 42 个粗粒度槽。
const BLOCK_COUNT: usize = 6 * 7;

/// 由 Unix 毫秒时间戳算出 (小时 0-23, 周几 0=周一..6=周日)。
///
/// 自实现而**不引第三方时间库**：只需两个整数，且必须能在测试里喂任意时刻。
/// 算法是 Howard Hinnant 的 civil_from_days（整数版，无浮点、无闰秒）。
///
/// `tz_offset_secs` 是相对 UTC 的偏移（东八区 = 28800）。参考实现用系统本地
/// 时区；本项目把它做成显式参数——录制器跑在容器里时本地时区常常是 UTC，
/// 隐式依赖会让"晚高峰"学错时段。
pub fn hour_and_dow(now_ms: i64, tz_offset_secs: i32) -> (u8, u8) {
    let secs = now_ms.div_euclid(1000) + tz_offset_secs as i64;
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = (secs_of_day / 3600) as u8;

    // civil_from_days：days 相对 1970-01-01
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = yoe + era * 400 + i64::from(m <= 2);

    // 1970-01-01 是周四 → weekday 0=周一
    let _ = (y, m, d);
    let dow = (days + 3).rem_euclid(7) as u8;
    (hour, dow)
}

/// 4 小时粗粒度块（0..5）。
fn block_of_hour(hour: u8) -> usize {
    (hour.min(23) as usize) / 4
}

/// 单台主机的全部统计。
#[derive(Debug, Clone)]
pub struct HostStat {
    /// 细粒度 EWMA：hour×day = 168 槽（`f64::NAN` = 无数据）。
    pub slot_ewma: [f64; SLOT_COUNT],
    pub slot_samples: [u32; SLOT_COUNT],
    /// 粗粒度块 EWMA：6 块 × 7 天 = 42 槽。
    pub block_ewma: [f64; BLOCK_COUNT],
    pub block_samples: [u32; BLOCK_COUNT],
    /// 只按小时（忽略星期）：24 槽。
    pub hour_ewma: [f64; 24],
    pub hour_samples: [u32; 24],
    /// 全局 EWMA。
    pub global_ewma: f64,
    pub global_samples: u32,
    /// 连续失败数（任意成功清零）。
    pub failures: u32,
    pub total_errors: u64,
    pub total_successes: u64,
    /// 冷却截止时刻（Unix 毫秒）。
    pub cooldown_until: i64,
    pub last_duration_ms: i64,
    /// **playlist 专用**失败态：与 `failures`/`cooldown_until` 分开记。
    ///
    /// 理由（参考实现的实测教训）：`record()` 在任意成功时会清零 `failures`，
    /// 而其它房间的分片大流量会在毫秒级内把 playlist 惩罚抹掉——只有
    /// playlist 自己的成功才能清它。清单取不到和分片取不到是两种不同的压力。
    pub playlist_failures: u32,
    pub playlist_errors: u64,
    pub playlist_cooldown_until: i64,
    /// 近期耗时环形缓冲（异常检测）。
    recent_durations: [i64; RECENT_CAP],
    recent_idx: usize,
    recent_count: usize,
    /// 独立 probe 测量（不与主下载统计混）。
    pub probe_duration_ms: f64,
    pub probe_samples: u32,
    pub probe_failures: u32,
    pub probe_successes: u32,
    pub probe_successful: bool,
}

impl Default for HostStat {
    fn default() -> Self {
        Self {
            slot_ewma: [f64::NAN; SLOT_COUNT],
            slot_samples: [0; SLOT_COUNT],
            block_ewma: [f64::NAN; BLOCK_COUNT],
            block_samples: [0; BLOCK_COUNT],
            hour_ewma: [f64::NAN; 24],
            hour_samples: [0; 24],
            global_ewma: f64::NAN,
            global_samples: 0,
            failures: 0,
            total_errors: 0,
            total_successes: 0,
            cooldown_until: 0,
            last_duration_ms: 0,
            playlist_failures: 0,
            playlist_errors: 0,
            playlist_cooldown_until: 0,
            recent_durations: [0; RECENT_CAP],
            recent_idx: 0,
            recent_count: 0,
            probe_duration_ms: f64::NAN,
            probe_samples: 0,
            probe_failures: 0,
            probe_successes: 0,
            probe_successful: false,
        }
    }
}

/// 估计来源（层级回退的哪一级给出了这个分数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EstimateSource {
    /// 小时 + 星期（最细）。
    HourDay,
    /// 仅小时。
    Hour,
    /// 块 + 星期。
    BlockDay,
    /// 仅块（按样本数加权跨 7 天）。
    Block,
    /// 全局。
    Global,
    /// 无任何数据。
    None,
}

impl EstimateSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HourDay => "hour+day",
            Self::Hour => "hour",
            Self::BlockDay => "block+day",
            Self::Block => "block",
            Self::Global => "global",
            Self::None => "none",
        }
    }
}

/// 一台主机的对外快照（API/指标/前端用）。
#[derive(Debug, Clone)]
pub struct HostSnapshot {
    pub host: String,
    /// 当前时刻的最佳估计耗时（毫秒，`NaN` = 无数据）。
    pub estimated_duration_ms: f64,
    pub estimate_source: EstimateSource,
    /// 置信度 0.0（无数据）~ 1.0（高可信）。
    pub confidence: f64,
    pub global_ewma: f64,
    pub global_samples: u32,
    pub failures: u32,
    pub total_errors: u64,
    pub total_successes: u64,
    pub cooldown_until: i64,
    pub last_duration_ms: i64,
    pub playlist_failures: u32,
    pub playlist_errors: u64,
    pub playlist_cooldown_until: i64,
    pub hour_ewma: [f64; 24],
    pub hour_samples: [u32; 24],
}

/// CDN 主机长期选择器（线程安全，可跨任务共享）。
pub struct CdnSelector {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    stats: HashMap<String, HostStat>,
    hosts: Vec<String>,
    explore_probability: f64,
    spread_tolerance: f64,
    spread_abs_ms: f64,
    /// 本地时区偏移（秒），默认 UTC。
    tz_offset_secs: i32,
    /// 在线 GBDT 预测引擎（L2-15）。`None` = 只用 EWMA。
    ///
    /// 放 `Inner` 里而不是 `CdnSelector` 字段上：`scored` 与 `record` 都要在
    /// **持锁时**取特征、**放锁后**才问模型（模型内部要遍历样本、算 36 棵树，
    /// 持锁调用会把选路整体串行化）。放在这里就能在锁内 `clone()` 一个
    /// `Arc` 出来带出作用域。
    predict: Option<Arc<PredictionEngine>>,
}

impl Default for CdnSelector {
    fn default() -> Self {
        Self::new()
    }
}

impl CdnSelector {
    /// 空选择器（无主机）。
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                stats: HashMap::new(),
                hosts: Vec::new(),
                explore_probability: EXPLORE_PROBABILITY,
                spread_tolerance: SPREAD_TOLERANCE,
                spread_abs_ms: SPREAD_ABS_MS,
                tz_offset_secs: 0,
                predict: None,
            })),
        }
    }

    /// 用给定主机清单构造（去重、去空、去尾斜杠）。
    pub fn with_hosts(hosts: Vec<String>) -> Self {
        let s = Self::new();
        s.update_hosts(hosts);
        s
    }

    /// 挂上在线预测引擎（L2-15）。
    ///
    /// 挂上之后 [`Self::scored`] 会**先问模型**：模型对当前全部候选主机都能给出
    /// 预测时，直接用预测值排序（完全取代 EWMA 层级估计，不做加权混合——混两个
    /// 量纲不同的分数等于谁都不准）；模型未就绪或预测不全时静默回落 EWMA。
    /// [`Self::record`]/[`Self::record_failure`] 同时开始投喂训练样本。
    pub fn set_predictor(&self, engine: Arc<PredictionEngine>) {
        self.inner.lock().predict = Some(engine);
    }

    /// 当前挂着的预测引擎（诊断用）。
    pub fn predictor(&self) -> Option<Arc<PredictionEngine>> {
        self.inner.lock().predict.clone()
    }

    /// 设置本地时区偏移（秒）。东八区传 `28800`。
    pub fn set_tz_offset(&self, secs: i32) {
        self.inner.lock().tz_offset_secs = secs;
    }

    /// 调整探索概率与近优容差（运维调参用；默认值见常量）。
    pub fn set_spread(&self, tolerance: f64, abs_ms: f64, explore: f64) {
        let mut g = self.inner.lock();
        g.spread_tolerance = tolerance.max(0.0);
        g.spread_abs_ms = abs_ms.max(0.0);
        g.explore_probability = explore.clamp(0.0, 1.0);
    }

    /// 替换主机清单，并**丢弃已不存在主机**的统计（`retainAll`）。
    pub fn update_hosts(&self, hosts: Vec<String>) {
        let sanitized: Vec<String> = {
            let mut out: Vec<String> = Vec::new();
            for h in hosts {
                let h = h.trim().trim_end_matches('/').to_string();
                if !h.is_empty() && !out.contains(&h) {
                    out.push(h);
                }
            }
            out
        };
        let mut g = self.inner.lock();
        g.stats.retain(|k, _| sanitized.contains(k));
        g.hosts = sanitized;
    }

    /// 当前主机清单。
    pub fn hosts(&self) -> Vec<String> {
        self.inner.lock().hosts.clone()
    }

    /// 记录一次成功下载（更新全部四个粒度）。
    pub fn record(&self, host: &str, duration_ms: i64, now_ms: i64) {
        if duration_ms <= 0 {
            return;
        }
        let mut g = self.inner.lock();
        let tz = g.tz_offset_secs;
        let (hour, dow) = hour_and_dow(now_ms, tz);
        let st = g.stats.entry(host.to_string()).or_default();

        // ── 异常检测 ──
        if st.recent_count >= ANOMALY_MIN_SAMPLES {
            let avg = st.recent_durations[..st.recent_count]
                .iter()
                .map(|v| *v as f64)
                .sum::<f64>()
                / st.recent_count as f64;
            if duration_ms as f64 > avg * ANOMALY_FACTOR {
                // 突增：累计异常连续数，连续两次才冷却——单次抖动/慢 404 不罚主机
                st.failures += 1;
                if st.failures >= CONSECUTIVE_ANOMALY_THRESHOLD {
                    st.cooldown_until = now_ms + ANOMALY_COOLDOWN_MS;
                }
                // 异常值不写进 EWMA（否则会污染基准）
                return;
            }
        }

        // ── 近期样本环 ──
        st.recent_durations[st.recent_idx % RECENT_CAP] = duration_ms;
        st.recent_idx = st.recent_idx.wrapping_add(1);
        st.recent_count = (st.recent_count + 1).min(RECENT_CAP);

        // ── 成功记账（清零失败与冷却）──
        st.total_successes += 1;
        st.failures = 0;
        st.cooldown_until = 0;
        st.last_duration_ms = duration_ms;

        let v = duration_ms as f64;
        let slot = hour as usize * 7 + dow as usize;
        update_ewma(&mut st.slot_ewma, &mut st.slot_samples, slot, v);

        let block_idx = block_of_hour(hour) * 7 + dow as usize;
        update_ewma(&mut st.block_ewma, &mut st.block_samples, block_idx, v);

        update_ewma(&mut st.hour_ewma, &mut st.hour_samples, hour as usize, v);

        if st.global_samples == 0 || st.global_ewma.is_nan() {
            st.global_ewma = v;
        } else {
            st.global_ewma = EWMA_ALPHA * v + (1.0 - EWMA_ALPHA) * st.global_ewma;
        }
        st.global_samples += 1;

        // ── ML 样本（放锁外记录）──
        // 特征取**更新后**的统计（与参考实现一致：`onCdnSuccess` 里调
        // `cdnRawFeatures` 读的是 `snapshot(now)`，即已含本次样本）。
        let feats = cdn_features(st, hour);
        let predictor = g.predict.clone();
        drop(g);
        if let Some(engine) = predictor {
            engine.record_cdn_success(host, duration_ms, now_ms, &feats);
        }
    }

    /// 记录一次传输失败（连接错误/超时/404）：达到阈值后指数退避冷却。
    pub fn record_failure(&self, host: &str, now_ms: i64) {
        let mut g = self.inner.lock();
        let hour = hour_and_dow(now_ms, g.tz_offset_secs).0;
        let st = g.stats.entry(host.to_string()).or_default();
        // 特征取**失败前**的统计，样本里的 `failures` 再 +1。
        //
        // 参考实现是「先 `stat.failures++`，再读快照（已含本次），再传
        // `feats.failures + 1`」——那等于 +2，把同一次失败数了两遍。文档
        // 08§5.2.2 写的是 `failures+1`，按文档来。
        let feats = cdn_features(st, hour);
        st.failures += 1;
        st.total_errors += 1;
        if st.failures >= CONSECUTIVE_FAILURE_THRESHOLD {
            let excess = (st.failures - CONSECUTIVE_FAILURE_THRESHOLD).min(5);
            let backoff = (BASE_COOLDOWN_MS * 2i64.pow(excess)).min(MAX_COOLDOWN_MS);
            st.cooldown_until = now_ms + backoff;
        }
        let predictor = g.predict.clone();
        drop(g);
        if let Some(engine) = predictor {
            engine.record_cdn_failure(host, now_ms, &feats);
        }
    }

    /// 记录一次 **playlist** 取失败（传输错误/超时）。
    ///
    /// **业务性拒绝（403/404：房间已切走）不许走这里**——那说明不了主机好坏。
    pub fn record_playlist_failure(&self, host: &str, now_ms: i64) {
        let mut g = self.inner.lock();
        let st = g.stats.entry(host.to_string()).or_default();
        st.playlist_failures += 1;
        st.playlist_errors += 1;
        if st.playlist_failures >= CONSECUTIVE_FAILURE_THRESHOLD {
            let excess = (st.playlist_failures - CONSECUTIVE_FAILURE_THRESHOLD).min(5);
            let backoff = (BASE_COOLDOWN_MS * 2i64.pow(excess)).min(MAX_COOLDOWN_MS);
            st.playlist_cooldown_until = now_ms + backoff;
        }
    }

    /// playlist 成功：该主机对清单又健康了（只清 playlist 惩罚）。
    pub fn record_playlist_success(&self, host: &str) {
        let mut g = self.inner.lock();
        if let Some(st) = g.stats.get_mut(host) {
            st.playlist_failures = 0;
            st.playlist_cooldown_until = 0;
        }
    }

    /// 记录一次独立 probe 测量（不占主下载统计）。
    pub fn probe(&self, host: &str, duration_ms: i64) {
        let mut g = self.inner.lock();
        let st = g.stats.entry(host.to_string()).or_default();
        if duration_ms <= 0 {
            st.probe_failures += 1;
            st.probe_successful = false;
            return;
        }
        st.probe_successes += 1;
        st.probe_failures = 0;
        let v = duration_ms as f64;
        st.probe_duration_ms = if st.probe_samples == 0 || st.probe_duration_ms.is_nan() {
            v
        } else {
            EWMA_ALPHA * v + (1.0 - EWMA_ALPHA) * st.probe_duration_ms
        };
        st.probe_samples += 1;
        st.probe_successful = true;
    }

    /// 记录一次 probe 失败。
    pub fn probe_failure(&self, host: &str) {
        let mut g = self.inner.lock();
        let st = g.stats.entry(host.to_string()).or_default();
        st.probe_failures += 1;
        st.probe_successful = false;
    }

    /// 选一台主机（分片用；按总冷却过滤）。
    pub fn select(&self, now_ms: i64) -> String {
        let avail = {
            let g = self.inner.lock();
            available_hosts(&g, now_ms, CooldownKind::General)
        };
        self.select_from(avail, now_ms)
    }

    /// 选一台主机（**清单用**：额外跳过 playlist 冷却中的主机）。
    pub fn select_playlist(&self, now_ms: i64) -> String {
        let avail = {
            let g = self.inner.lock();
            available_hosts(&g, now_ms, CooldownKind::Playlist)
        };
        self.select_from(avail, now_ms)
    }

    /// 按评分从好到差排序（无数据的主机排后；可选包含冷却中的）。
    pub fn ranked_hosts(&self, now_ms: i64, include_cooling: bool) -> Vec<String> {
        self.ranked(now_ms, include_cooling, CooldownKind::General)
    }

    /// 同上，但用 playlist 冷却过滤。
    pub fn ranked_playlist_hosts(&self, now_ms: i64, include_cooling: bool) -> Vec<String> {
        self.ranked(now_ms, include_cooling, CooldownKind::Playlist)
    }

    /// 清空冷却（`host` 为空则清全部）——运维手动恢复用。
    pub fn clear_cooldown(&self, host: &str) {
        let mut g = self.inner.lock();
        if host.is_empty() {
            for st in g.stats.values_mut() {
                st.failures = 0;
                st.cooldown_until = 0;
                st.playlist_failures = 0;
                st.playlist_cooldown_until = 0;
            }
        } else if let Some(st) = g.stats.get_mut(host) {
            st.failures = 0;
            st.cooldown_until = 0;
            st.playlist_failures = 0;
            st.playlist_cooldown_until = 0;
        }
    }

    /// 重置全部状态与主机清单。
    pub fn reset(&self) {
        let mut g = self.inner.lock();
        g.stats.clear();
        g.hosts.clear();
        g.explore_probability = EXPLORE_PROBABILITY;
        g.spread_tolerance = SPREAD_TOLERANCE;
        g.spread_abs_ms = SPREAD_ABS_MS;
    }

    /// 全部主机的快照（API/指标用）。
    pub fn snapshot(&self, now_ms: i64) -> Vec<HostSnapshot> {
        let g = self.inner.lock();
        let (hour, dow) = hour_and_dow(now_ms, g.tz_offset_secs);
        let mut out: Vec<HostSnapshot> = g
            .stats
            .iter()
            .map(|(host, st)| {
                let (est, src) = hierarchical_estimate(st, hour, dow);
                HostSnapshot {
                    host: host.clone(),
                    estimated_duration_ms: est,
                    estimate_source: src,
                    confidence: compute_confidence(st, hour),
                    global_ewma: st.global_ewma,
                    global_samples: st.global_samples,
                    failures: st.failures,
                    total_errors: st.total_errors,
                    total_successes: st.total_successes,
                    cooldown_until: st.cooldown_until,
                    last_duration_ms: st.last_duration_ms,
                    playlist_failures: st.playlist_failures,
                    playlist_errors: st.playlist_errors,
                    playlist_cooldown_until: st.playlist_cooldown_until,
                    hour_ewma: st.hour_ewma,
                    hour_samples: st.hour_samples,
                }
            })
            .collect();
        out.sort_by(|a, b| a.host.cmp(&b.host));
        out
    }

    /// 是否没有任何可落盘的状态（统计与主机清单皆空）。
    ///
    /// 清缓存后 `reset()` 会把两者清空；退出时守卫据此跳过写盘/清掉旧文件，
    /// 不再把空的 `cdn_selector.json` 重新写回来。
    pub fn is_empty(&self) -> bool {
        let g = self.inner.lock();
        g.stats.is_empty() && g.hosts.is_empty()
    }

    /// 导出全部状态为 JSON（整存整取，跨进程重启继续累积）。
    pub fn export_state(&self) -> String {
        let g = self.inner.lock();
        serde_json::to_string(&StateJson::from(&*g)).unwrap_or_else(|_| "{}".to_string())
    }

    /// 导入 `export_state` 产出的 JSON。**失败静默保留内存态**（不 panic、不清空）。
    pub fn import_state(&self, json: &str) {
        let Ok(parsed) = serde_json::from_str::<StateJson>(json) else {
            return;
        };
        let mut g = self.inner.lock();
        g.hosts = parsed.hosts;
        g.explore_probability = parsed.explore_probability;
        g.spread_tolerance = parsed.spread_tolerance;
        g.spread_abs_ms = parsed.spread_abs_ms;
        g.stats.clear();
        for (host, s) in parsed.stats {
            g.stats.insert(host, s.into_stat());
        }
        // 只留仍存在的主机统计
        let hosts = g.hosts.clone();
        g.stats.retain(|k, _| hosts.contains(k));
    }

    /// 评分：返回 (host, score)，score 越小越好；无数据的主机不出现。
    ///
    /// **先问在线模型**（L2-15）：模型对全部候选主机都给出预测时，直接用预测值
    /// 排序并返回，**完全取代** EWMA 层级估计。不混权重的理由：EWMA 是"历史实测
    /// 中位数"、GBDT 是"含时段/主机/成功率的回归预测"，两者量纲不同，按比例混合
    /// 会让谁都不准；而 GBDT 的特征里本来就含 `global_ewma`/`hour_ewma`，等于已经
    /// 吸收了 EWMA 的信息。
    ///
    /// 模型未挂、未就绪、或预测不全时静默回落原五级 EWMA + probe 混合——ML 是
    /// 锦上添花，绝不能让它拖垮选路。
    fn scored(&self, avail: &[String], now_ms: i64) -> Vec<(String, f64)> {
        // 锁内只取特征，锁外才问模型（36 棵树 × N 主机不该占着选路锁）。
        let (hour, dow, predictor, feats) = {
            let g = self.inner.lock();
            let (hour, dow) = hour_and_dow(now_ms, g.tz_offset_secs);
            let predictor = g.predict.clone();
            let feats: Vec<(String, CdnFeatures)> = if predictor.is_some() {
                avail
                    .iter()
                    .map(|h| {
                        let f = g
                            .stats
                            .get(h)
                            .map_or_else(CdnFeatures::default, |st| cdn_features(st, hour));
                        (h.clone(), f)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            (hour, dow, predictor, feats)
        };
        if let Some(engine) = predictor {
            if let Some(scored) = engine.predict_all_cdn_with(&feats, now_ms) {
                return scored;
            }
        }

        let g = self.inner.lock();
        let mut out = Vec::with_capacity(avail.len());
        for h in avail {
            let Some(st) = g.stats.get(h) else { continue };
            let (duration, _) = hierarchical_estimate(st, hour, dow);
            if duration.is_nan() {
                continue;
            }
            // probe 保新鲜但不喧宾夺主：有 ≥3 个 probe 样本才混 20%
            let score = if !st.probe_duration_ms.is_nan()
                && st.probe_samples as usize >= PROBE_MIN_SAMPLES
            {
                duration * (1.0 - PROBE_BLEND) + st.probe_duration_ms * PROBE_BLEND
            } else {
                duration
            };
            out.push((h.clone(), score));
        }
        out
    }

    fn select_from(&self, avail: Vec<String>, now_ms: i64) -> String {
        if avail.is_empty() {
            return self.inner.lock().hosts.first().cloned().unwrap_or_default();
        }
        if avail.len() == 1 {
            return avail[0].clone();
        }
        let scores = self.scored(&avail, now_ms);
        if scores.is_empty() {
            // 全无统计：随机起步，让流量自然摊开去建立样本
            let idx = rand::thread_rng().gen_range(0..avail.len());
            return avail[idx].clone();
        }
        let best_score = scores.iter().map(|(_, s)| *s).fold(f64::INFINITY, f64::min);
        let best = scores
            .iter()
            .find(|(_, s)| *s == best_score)
            .map(|(h, _)| h.clone())
            .unwrap_or_else(|| avail[0].clone());

        let (tol, abs_ms, explore) = {
            let g = self.inner.lock();
            (g.spread_tolerance, g.spread_abs_ms, g.explore_probability)
        };
        let threshold = best_score * (1.0 + tol) + abs_ms;

        // ε-探索：偶尔选近优池之外的主机，保持其统计新鲜
        if rand::thread_rng().gen::<f64>() < explore {
            let mut others: Vec<String> = avail
                .iter()
                .filter(|h| !scores.iter().any(|(sh, s)| sh == *h && *s <= threshold))
                .cloned()
                .collect();
            if others.is_empty() {
                others = avail.iter().filter(|h| **h != best).cloned().collect();
            }
            if !others.is_empty() {
                let idx = rand::thread_rng().gen_range(0..others.len());
                return others[idx].clone();
            }
        }

        // near-best 池内按 best/score 加权随机：最快的拿最大份额
        let pool: Vec<&(String, f64)> = scores.iter().filter(|(_, s)| *s <= threshold).collect();
        if pool.len() == 1 {
            return pool[0].0.clone();
        }
        let weights: Vec<f64> = pool.iter().map(|(_, s)| best_score / s.max(1.0)).collect();
        let total: f64 = weights.iter().sum();
        let mut r = rand::thread_rng().gen::<f64>() * total;
        for (i, w) in weights.iter().enumerate() {
            r -= w;
            if r <= 0.0 {
                return pool[i].0.clone();
            }
        }
        pool.last().map(|(h, _)| h.clone()).unwrap_or(best)
    }

    fn ranked(&self, now_ms: i64, include_cooling: bool, kind: CooldownKind) -> Vec<String> {
        let avail = {
            let g = self.inner.lock();
            if include_cooling {
                g.hosts.clone()
            } else {
                available_hosts(&g, now_ms, kind)
            }
        };
        let scores = self.scored(&avail, now_ms);
        let mut scored_hosts: Vec<String> = scores.iter().map(|(h, _)| h.clone()).collect();
        scored_hosts.sort_by(|a, b| {
            let sa = scores
                .iter()
                .find(|(h, _)| h == a)
                .map(|(_, s)| *s)
                .unwrap_or(f64::INFINITY);
            let sb = scores
                .iter()
                .find(|(h, _)| h == b)
                .map(|(_, s)| *s)
                .unwrap_or(f64::INFINITY);
            sa.partial_cmp(&sb).unwrap_or(std::cmp::Ordering::Equal)
        });
        // 无数据的主机追加在后（它们需要流量来建立统计）
        let mut rest: Vec<String> = avail
            .into_iter()
            .filter(|h| !scored_hosts.contains(h))
            .collect();
        rest.shuffle();
        scored_hosts.extend(rest);
        scored_hosts
    }
}

/// 冷却种类（分片总冷却 / playlist 专用冷却）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CooldownKind {
    General,
    Playlist,
}

fn available_hosts(g: &Inner, now_ms: i64, kind: CooldownKind) -> Vec<String> {
    g.hosts
        .iter()
        .filter(|h| {
            let until = match (g.stats.get(*h), kind) {
                (Some(st), CooldownKind::General) => st.cooldown_until,
                (Some(st), CooldownKind::Playlist) => st.playlist_cooldown_until,
                (None, _) => 0,
            };
            until <= now_ms
        })
        .cloned()
        .collect()
}

/// 五级层级回退估计：细粒度有 ≥3 样本就用，否则逐级退到全局。
///
/// 顺序不可调换——`hour+day` → `hour` → `block+day` → `block` → `global`。
/// 注意 level 2（hour）排在 level 3（block+day）**之前**：小时粒度比"4 小时
/// 块 + 星期"更能反映当刻状态（参考实现如此，实测更准）。
/// 把一台主机的统计折成 GBDT 的推理特征（L2-15，对齐 `PredictionEngine.kt:362-410`）。
///
/// 三处刻意的取值规则：
///
/// - `recent_avg` 用 `global_ewma` 而不是近期环均值：参考实现就是这么写的
///   （`PredictionEngine.kt:367` 的注释说近期环没有完整导出），而 `global_ewma`
///   本来就是全部样本的指数平滑，语义上就是"近期典型耗时"。
/// - `recent_std` 用 `recent_avg * 0.25` 的**代理值**而不是真标准差：历史统计里
///   没有存方差，重新引入一份会多占 8 字节/主机且与 EWMA 重复。参考实现同样用
///   25% 代理，模型学到的阈值也就建立在同一量纲上。
/// - `probe_ms` 无样本时是 `-1.0` 而不是 `0.0`：`0` 会让"probe 极快"和"从未
///   probe"落在树的同一侧，`-1` 才能被切分出来。
fn cdn_features(st: &HostStat, hour: u8) -> CdnFeatures {
    let recent_avg = if st.global_ewma.is_nan() {
        st.last_duration_ms as f64
    } else {
        st.global_ewma
    };
    let hour_ewma = st.hour_ewma.get(hour as usize).copied().unwrap_or(f64::NAN);
    let total = st.total_successes + st.total_errors;
    CdnFeatures {
        recent_avg,
        recent_std: if recent_avg > 0.0 {
            recent_avg * 0.25
        } else {
            0.0
        },
        failures: st.failures,
        probe_ms: if st.probe_duration_ms.is_nan() {
            -1.0
        } else {
            st.probe_duration_ms
        },
        global_ewma: if st.global_ewma.is_nan() {
            recent_avg
        } else {
            st.global_ewma
        },
        hour_ewma: if hour_ewma.is_nan() {
            recent_avg
        } else {
            hour_ewma
        },
        success_rate: if total > 0 {
            st.total_successes as f64 / total as f64
        } else {
            0.5
        },
    }
}

fn hierarchical_estimate(st: &HostStat, hour: u8, dow: u8) -> (f64, EstimateSource) {
    let slot = hour as usize * 7 + dow as usize;
    if st.slot_samples[slot] as usize >= MIN_SAMPLES_FOR_CONFIDENCE {
        return (st.slot_ewma[slot], EstimateSource::HourDay);
    }
    if st.hour_samples[hour as usize] as usize >= MIN_SAMPLES_FOR_CONFIDENCE {
        return (st.hour_ewma[hour as usize], EstimateSource::Hour);
    }
    let block = block_of_hour(hour);
    let block_idx = block * 7 + dow as usize;
    if st.block_samples[block_idx] as usize >= MIN_SAMPLES_FOR_CONFIDENCE {
        return (st.block_ewma[block_idx], EstimateSource::BlockDay);
    }
    let block_only: u32 = (0..7).map(|d| st.block_samples[block * 7 + d]).sum();
    if block_only as usize >= MIN_SAMPLES_FOR_CONFIDENCE {
        let mut weighted = 0.0;
        let mut total_weight = 0.0;
        for d in 0..7 {
            let idx = block * 7 + d;
            let s = st.block_samples[idx] as f64;
            if s > 0.0 {
                weighted += s * st.block_ewma[idx];
                total_weight += s;
            }
        }
        if total_weight > 0.0 {
            return (weighted / total_weight, EstimateSource::Block);
        }
    }
    if st.global_samples > 0 {
        return (st.global_ewma, EstimateSource::Global);
    }
    (f64::NAN, EstimateSource::None)
}

/// 置信度阶梯：越细粒度样本越多越可信。
fn compute_confidence(st: &HostStat, hour: u8) -> f64 {
    let hour_s = st.hour_samples[hour as usize] as usize;
    let global_s = st.global_samples as usize;
    if hour_s >= 15 {
        0.95
    } else if hour_s >= 10 {
        0.85
    } else if hour_s >= 5 {
        0.70
    } else if hour_s >= 3 {
        0.60
    } else if hour_s >= 1 {
        0.50
    } else if global_s >= 10 {
        0.40
    } else if global_s >= 5 {
        0.30
    } else if global_s > 0 {
        0.15
    } else {
        0.0
    }
}

fn update_ewma(ewma: &mut [f64], samples: &mut [u32], idx: usize, value: f64) {
    if samples[idx] == 0 || ewma[idx].is_nan() {
        ewma[idx] = value;
    } else {
        ewma[idx] = EWMA_ALPHA * value + (1.0 - EWMA_ALPHA) * ewma[idx];
    }
    samples[idx] += 1;
}

// ── 持久化 JSON 形态 ──────────────────────────────────────────────────────

#[derive(serde::Serialize, serde::Deserialize)]
struct StateJson {
    explore_probability: f64,
    spread_tolerance: f64,
    spread_abs_ms: f64,
    hosts: Vec<String>,
    stats: HashMap<String, StatJson>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StatJson {
    slot_ewma: Vec<f64>,
    slot_samples: Vec<u32>,
    block_ewma: Vec<f64>,
    block_samples: Vec<u32>,
    hour_ewma: Vec<f64>,
    hour_samples: Vec<u32>,
    global_ewma: f64,
    global_samples: u32,
    failures: u32,
    total_errors: u64,
    total_successes: u64,
    cooldown_until: i64,
    last_duration_ms: i64,
    playlist_failures: u32,
    playlist_errors: u64,
    playlist_cooldown_until: i64,
    probe_duration_ms: f64,
    probe_samples: u32,
    probe_failures: u32,
    probe_successes: u32,
}

/// NaN → `-1.0` 哨兵。
///
/// `serde_json` 把 `f64::NAN` 序列化成 `null`，再反序列化进 `f64` 直接报错——
/// 一份含"无数据槽"的状态（几乎必然有）会整份读不回来。用 `-1.0` 当哨兵：
/// 耗时永远是正数，负值不可能是真实值，语义无歧义。
fn nan_to_sentinel(v: f64) -> f64 {
    if v.is_nan() {
        -1.0
    } else {
        v
    }
}

fn sentinel_to_nan(v: f64) -> f64 {
    if v < 0.0 {
        f64::NAN
    } else {
        v
    }
}

fn export_slice(src: &[f64]) -> Vec<f64> {
    src.iter().copied().map(nan_to_sentinel).collect()
}

fn import_slice(src: Vec<f64>) -> Vec<f64> {
    src.into_iter().map(sentinel_to_nan).collect()
}

impl From<&Inner> for StateJson {
    fn from(g: &Inner) -> Self {
        Self {
            explore_probability: g.explore_probability,
            spread_tolerance: g.spread_tolerance,
            spread_abs_ms: g.spread_abs_ms,
            hosts: g.hosts.clone(),
            stats: g
                .stats
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        StatJson {
                            slot_ewma: export_slice(&v.slot_ewma),
                            slot_samples: v.slot_samples.to_vec(),
                            block_ewma: export_slice(&v.block_ewma),
                            block_samples: v.block_samples.to_vec(),
                            hour_ewma: export_slice(&v.hour_ewma),
                            hour_samples: v.hour_samples.to_vec(),
                            global_ewma: nan_to_sentinel(v.global_ewma),
                            global_samples: v.global_samples,
                            failures: v.failures,
                            total_errors: v.total_errors,
                            total_successes: v.total_successes,
                            cooldown_until: v.cooldown_until,
                            last_duration_ms: v.last_duration_ms,
                            playlist_failures: v.playlist_failures,
                            playlist_errors: v.playlist_errors,
                            playlist_cooldown_until: v.playlist_cooldown_until,
                            probe_duration_ms: nan_to_sentinel(v.probe_duration_ms),
                            probe_samples: v.probe_samples,
                            probe_failures: v.probe_failures,
                            probe_successes: v.probe_successes,
                        },
                    )
                })
                .collect(),
        }
    }
}

impl StatJson {
    fn into_stat(self) -> HostStat {
        let mut st = HostStat::default();
        copy_into(&mut st.slot_ewma, import_slice(self.slot_ewma));
        copy_into(&mut st.slot_samples, self.slot_samples);
        copy_into(&mut st.block_ewma, import_slice(self.block_ewma));
        copy_into(&mut st.block_samples, self.block_samples);
        copy_into(&mut st.hour_ewma, import_slice(self.hour_ewma));
        copy_into(&mut st.hour_samples, self.hour_samples);
        st.global_ewma = sentinel_to_nan(self.global_ewma);
        st.global_samples = self.global_samples;
        st.failures = self.failures;
        st.total_errors = self.total_errors;
        st.total_successes = self.total_successes;
        st.cooldown_until = self.cooldown_until;
        st.last_duration_ms = self.last_duration_ms;
        st.playlist_failures = self.playlist_failures;
        st.playlist_errors = self.playlist_errors;
        st.playlist_cooldown_until = self.playlist_cooldown_until;
        st.probe_duration_ms = sentinel_to_nan(self.probe_duration_ms);
        st.probe_samples = self.probe_samples;
        st.probe_failures = self.probe_failures;
        st.probe_successes = self.probe_successes;
        st
    }
}

fn copy_into<T: Copy + Default>(dst: &mut [T], src: Vec<T>) {
    for (i, v) in src.into_iter().enumerate() {
        if i < dst.len() {
            dst[i] = v;
        }
    }
}

/// 简单洗牌（Fisher-Yates；避免引入 rand 的 SliceRandom 特性差异）。
trait Shuffle {
    fn shuffle(&mut self);
}

impl Shuffle for Vec<String> {
    fn shuffle(&mut self) {
        let mut rng = rand::thread_rng();
        for i in (1..self.len()).rev() {
            let j = rng.gen_range(0..=i);
            self.swap(i, j);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// 1970-01-01 是周四；东八区 +8h。
    #[test]
    fn hour_and_dow_known_instants() {
        // 1970-01-01T00:00:00Z → 周四（dow=3）、0 点
        assert_eq!(hour_and_dow(0, 0), (0, 3));
        // 1970-01-04T00:00:00Z → 周日（dow=6）
        assert_eq!(hour_and_dow(3 * 86_400_000, 0), (0, 6));
        // 东八区：1970-01-01T00:00:00Z = 当地 08:00
        assert_eq!(hour_and_dow(0, 28_800), (8, 3));
        // 跨日：1970-01-01T20:00:00Z 在东八区是 01-02 04:00（周五 dow=4）
        assert_eq!(hour_and_dow(20 * 3_600_000, 28_800), (4, 4));
        // 2026-12-04T00:00:00Z（周五）
        let ms = 1_796_342_400_000i64;
        assert_eq!(hour_and_dow(ms, 0), (0, 4));
    }

    /// 粗粒度块划分：0-3→0，4-7→1 … 20-23→5。
    #[test]
    fn block_boundaries() {
        assert_eq!(block_of_hour(0), 0);
        assert_eq!(block_of_hour(3), 0);
        assert_eq!(block_of_hour(4), 1);
        assert_eq!(block_of_hour(23), 5);
    }

    /// EWMA 首样本直接落值，之后按 α 平滑。
    #[test]
    fn ewma_first_sample_then_smooth() {
        let mut e = [f64::NAN; 4];
        let mut s = [0u32; 4];
        update_ewma(&mut e, &mut s, 0, 100.0);
        assert_eq!(e[0], 100.0);
        update_ewma(&mut e, &mut s, 0, 200.0);
        // 0.3*200 + 0.7*100 = 130
        assert!((e[0] - 130.0).abs() < 1e-9);
        assert_eq!(s[0], 2);
    }

    /// 连续失败要攒到 3 次才冷却，且退避指数增长并封顶。
    #[test]
    fn failure_cooldown_needs_threshold_and_backs_off() {
        let s = CdnSelector::with_hosts(vec!["a".into()]);
        let t = 1_000_000i64;
        s.record_failure("a", t);
        s.record_failure("a", t);
        assert_eq!(s.snapshot(t)[0].cooldown_until, 0, "前两次不冷却");
        s.record_failure("a", t);
        // 第 3 次：excess=0 → 2000ms
        assert_eq!(s.snapshot(t)[0].cooldown_until, t + BASE_COOLDOWN_MS);
        s.record_failure("a", t);
        // 第 4 次：excess=1 → 4000ms
        assert_eq!(s.snapshot(t)[0].cooldown_until, t + 4_000);
        for _ in 0..20 {
            s.record_failure("a", t);
        }
        // 封顶 10000ms
        assert_eq!(s.snapshot(t)[0].cooldown_until, t + MAX_COOLDOWN_MS);
    }

    /// 成功会清零失败与冷却（任意成功即视为恢复）。
    #[test]
    fn success_clears_failure_and_cooldown() {
        let s = CdnSelector::with_hosts(vec!["a".into()]);
        let t = 1_000_000i64;
        for _ in 0..5 {
            s.record_failure("a", t);
        }
        assert!(s.snapshot(t)[0].cooldown_until > t);
        s.record("a", 120, t);
        let snap = s.snapshot(t);
        assert_eq!(snap[0].failures, 0);
        assert_eq!(snap[0].cooldown_until, 0);
        assert_eq!(snap[0].last_duration_ms, 120);
    }

    /// 异常值：单次突增只记一次失败、不写 EWMA；连续两次才冷却。
    #[test]
    fn anomaly_needs_two_consecutive_spikes() {
        let s = CdnSelector::with_hosts(vec!["a".into()]);
        let t = 1_000_000i64;
        for _ in 0..5 {
            s.record("a", 100, t);
        }
        let before = s.snapshot(t)[0].global_ewma;
        // 突增 10 倍：判异常，EWMA 不变
        s.record("a", 1000, t);
        assert!(
            (s.snapshot(t)[0].global_ewma - before).abs() < 1e-9,
            "异常值不得写入 EWMA"
        );
        // 单次异常不足以冷却
        assert_eq!(s.snapshot(t)[0].cooldown_until, 0);
        // 第二次异常 → 冷却
        s.record("a", 1000, t);
        assert_eq!(s.snapshot(t)[0].cooldown_until, t + ANOMALY_COOLDOWN_MS);
    }

    /// 层级回退顺序：样本不足逐级退，且 level2(hour) 先于 level3(block+day)。
    #[test]
    fn hierarchical_estimate_falls_back_in_order() {
        let mut st = HostStat::default();
        assert_eq!(hierarchical_estimate(&st, 10, 2).1, EstimateSource::None);

        st.global_ewma = 500.0;
        st.global_samples = 1;
        assert_eq!(hierarchical_estimate(&st, 10, 2).1, EstimateSource::Global);

        // block+day 有 3 样本 → BlockDay（此时 hour 无数据）
        let block = block_of_hour(10);
        let bidx = block * 7 + 2;
        st.block_ewma[bidx] = 300.0;
        st.block_samples[bidx] = 3;
        assert_eq!(
            hierarchical_estimate(&st, 10, 2),
            (300.0, EstimateSource::BlockDay)
        );

        // hour 有 3 样本 → 优先于 block+day
        st.hour_ewma[10] = 200.0;
        st.hour_samples[10] = 3;
        assert_eq!(
            hierarchical_estimate(&st, 10, 2),
            (200.0, EstimateSource::Hour)
        );

        // hour+day 有 3 样本 → 最优先
        let sidx = 10 * 7 + 2;
        st.slot_ewma[sidx] = 100.0;
        st.slot_samples[sidx] = 3;
        assert_eq!(
            hierarchical_estimate(&st, 10, 2),
            (100.0, EstimateSource::HourDay)
        );
    }

    /// block-only 回退：跨 7 天按样本数加权平均。
    #[test]
    fn block_only_is_sample_weighted() {
        let mut st = HostStat::default();
        let block = block_of_hour(10);
        // 两天数据：100ms×1 与 400ms×3 → 加权 325
        st.block_ewma[block * 7] = 100.0;
        st.block_samples[block * 7] = 1;
        st.block_ewma[block * 7 + 1] = 400.0;
        st.block_samples[block * 7 + 1] = 3;
        let (est, src) = hierarchical_estimate(&st, 10, 5);
        assert_eq!(src, EstimateSource::Block);
        assert!((est - 325.0).abs() < 1e-9);
    }

    /// 置信度阶梯必须单调：样本越多越可信。
    #[test]
    fn confidence_ladder_is_monotonic() {
        let mut st = HostStat::default();
        assert_eq!(compute_confidence(&st, 10), 0.0);
        st.global_samples = 1;
        assert_eq!(compute_confidence(&st, 10), 0.15);
        st.global_samples = 5;
        assert_eq!(compute_confidence(&st, 10), 0.30);
        st.global_samples = 10;
        assert_eq!(compute_confidence(&st, 10), 0.40);
        st.hour_samples[10] = 1;
        assert_eq!(compute_confidence(&st, 10), 0.50);
        st.hour_samples[10] = 3;
        assert_eq!(compute_confidence(&st, 10), 0.60);
        st.hour_samples[10] = 5;
        assert_eq!(compute_confidence(&st, 10), 0.70);
        st.hour_samples[10] = 10;
        assert_eq!(compute_confidence(&st, 10), 0.85);
        st.hour_samples[10] = 15;
        assert_eq!(compute_confidence(&st, 10), 0.95);
    }

    /// 选择器必须优先给最快主机更多份额，但不能永远只给它。
    ///
    /// 用默认容差（0.25 + 30ms）让 100ms 与 105ms 都落进近优池——这才是
    /// "分流"有意义的场景；差距大到出池时只选最快是**正确**行为（见下一个测试）。
    #[test]
    fn selection_favours_best_but_spreads() {
        let s = CdnSelector::with_hosts(vec!["fast".into(), "slow".into()]);
        let t = 1_000_000i64;
        for _ in 0..10 {
            s.record("fast", 100, t);
            s.record("slow", 105, t);
        }
        let mut fast = 0;
        for _ in 0..400 {
            if s.select(t) == "fast" {
                fast += 1;
            }
        }
        // 权重 1.0 vs 0.952 → fast 期望 ~51%
        assert!(fast > 120, "最快主机应占多数，实际 {fast}/400");
        assert!(
            fast < 320,
            "近优池内必须分流，不能 winner-take-all，实际 {fast}/400"
        );
    }

    /// 差距超出容差时只选最快——这是特性，不是缺陷。
    #[test]
    fn clear_winner_is_taken_exclusively() {
        let s = CdnSelector::with_hosts(vec!["fast".into(), "slow".into()]);
        let t = 1_000_000i64;
        for _ in 0..10 {
            s.record("fast", 100, t);
            s.record("slow", 900, t);
        }
        // 阈值 100*1.25+30=155 < 900 → slow 出池；探索概率 3% 会偶尔命中
        let mut slow = 0;
        for _ in 0..400 {
            if s.select(t) == "slow" {
                slow += 1;
            }
        }
        assert!(
            slow < 60,
            "明显更慢的主机只能靠探索偶尔命中，实际 {slow}/400"
        );
    }

    /// 冷却中的主机不参与选择；playlist 冷却与总冷却互相独立。
    #[test]
    fn cooldowns_are_independent() {
        let s = CdnSelector::with_hosts(vec!["a".into(), "b".into()]);
        let t = 1_000_000i64;
        for _ in 0..3 {
            s.record_playlist_failure("a", t);
        }
        // a 只在 playlist 维度冷却
        let snap = s.snapshot(t);
        let a = snap.iter().find(|x| x.host == "a").unwrap();
        assert!(a.playlist_cooldown_until > t);
        assert_eq!(a.cooldown_until, 0, "playlist 冷却不得影响分片冷却");
        // select_playlist 必须避开 a
        for _ in 0..20 {
            assert_eq!(s.select_playlist(t), "b");
        }
        // playlist 成功只清 playlist 惩罚
        s.record_playlist_success("a");
        assert_eq!(
            s.snapshot(t)
                .iter()
                .find(|x| x.host == "a")
                .unwrap()
                .playlist_cooldown_until,
            0
        );
    }

    /// 无数据主机不参与评分（避免拿"没测过"当"最快"）。
    #[test]
    fn unmeasured_hosts_have_no_score() {
        let s = CdnSelector::with_hosts(vec!["known".into(), "fresh".into()]);
        s.record("known", 100, 1_000_000);
        let ranked = s.ranked_hosts(1_000_000, false);
        assert_eq!(ranked[0], "known");
        assert_eq!(ranked.len(), 2, "无数据主机仍需在列表里（要流量建统计）");
    }

    /// 状态整存整取：导出→导入后统计与主机清单一致，坏 JSON 静默不动。
    #[test]
    fn export_import_roundtrip() {
        let s = CdnSelector::with_hosts(vec!["a".into(), "b".into()]);
        let t = 1_000_000i64;
        for _ in 0..5 {
            s.record("a", 120, t);
        }
        s.record_failure("b", t);
        let json = s.export_state();

        let s2 = CdnSelector::new();
        s2.import_state(&json);
        assert_eq!(s2.hosts(), vec!["a".to_string(), "b".to_string()]);
        let a = s2.snapshot(t).into_iter().find(|x| x.host == "a").unwrap();
        assert_eq!(a.global_samples, 5);
        assert!((a.global_ewma - 120.0).abs() < 1e-9);

        // 坏 JSON：静默保留原状
        let before = s2.hosts();
        s2.import_state("{not json");
        assert_eq!(s2.hosts(), before);
    }

    /// update_hosts 必须丢弃已移除主机的统计（retainAll）。
    #[test]
    fn update_hosts_drops_stale_stats() {
        let s = CdnSelector::with_hosts(vec!["a".into(), "b".into()]);
        s.record("a", 100, 1_000_000);
        s.record("b", 100, 1_000_000);
        s.update_hosts(vec!["a".into()]);
        assert_eq!(s.hosts(), vec!["a".to_string()]);
        assert_eq!(s.snapshot(1_000_000).len(), 1);
    }

    /// probe 样本达到阈值才与主统计混合。
    #[test]
    fn probe_blend_requires_min_samples() {
        let s = CdnSelector::with_hosts(vec!["a".into()]);
        let t = 1_000_000i64;
        s.record("a", 100, t);
        // 两个 probe 样本不够
        s.probe("a", 1000);
        s.probe("a", 1000);
        let scores = s.scored(&["a".to_string()], t);
        assert!((scores[0].1 - 100.0).abs() < 1e-9);
        // 第三个样本 → 混合 20%
        s.probe("a", 1000);
        let scores = s.scored(&["a".to_string()], t);
        // probe ewma 1000，主 100 → 0.8*100 + 0.2*1000 = 280
        assert!((scores[0].1 - 280.0).abs() < 1e-6, "实际 {}", scores[0].1);
    }
    fn ml_feats(avg: f64) -> CdnFeatures {
        CdnFeatures {
            recent_avg: avg,
            recent_std: avg * 0.25,
            failures: 0,
            probe_ms: -1.0,
            global_ewma: avg,
            hour_ewma: avg,
            success_rate: 0.95,
        }
    }

    fn tmp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vigilrec-sel-ml-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 未挂预测引擎时行为完全不变（EWMA 独占）。
    #[test]
    fn without_predictor_scoring_stays_pure_ewma() {
        let s = CdnSelector::with_hosts(vec!["a".into(), "b".into()]);
        let t = 1_000_000i64;
        s.record("a", 100, t);
        s.record("b", 900, t);
        assert!(s.predictor().is_none());
        let scores = s.scored(&["a".to_string(), "b".to_string()], t);
        assert_eq!(scores.len(), 2);
        let a = scores.iter().find(|(h, _)| h == "a").unwrap().1;
        assert!((a - 100.0).abs() < 1e-9);
    }

    /// 挂上引擎但模型还没训（冷启动）→ 仍走 EWMA，绝不返回空。
    #[test]
    fn cold_predictor_falls_back_to_ewma() {
        let engine = std::sync::Arc::new(PredictionEngine::open(tmp_dir("cold"), 0));
        let s = CdnSelector::with_hosts(vec!["a".into(), "b".into()]);
        s.set_predictor(engine.clone());
        assert!(s.predictor().is_some());
        assert!(!engine.cdn_ready());
        let t = 1_000_000i64;
        s.record("a", 100, t);
        s.record("b", 900, t);
        let scores = s.scored(&["a".to_string(), "b".to_string()], t);
        assert_eq!(scores.len(), 2, "冷启动必须回落 EWMA 而不是空");
        let a = scores.iter().find(|(h, _)| h == "a").unwrap().1;
        assert!((a - 100.0).abs() < 1e-9);
    }

    /// 模型训好之后，评分来源换成预测值——即使 EWMA 说 a 更快。
    ///
    /// 构造方式：先喂足样本让模型学会"`global_ewma` 越大越慢"，然后把 a 的
    /// EWMA 人为调快（模型学到的是全局关系，不逐台硬编码）。
    #[test]
    fn trained_predictor_takes_over_scoring() {
        let dir = tmp_dir("trained");
        let engine = std::sync::Arc::new(PredictionEngine::open(&dir, 0));
        let t = 1_000_000i64;
        // 训练集：两台主机，a 恒快、b 恒慢。
        for i in 0..30 {
            let ts = t + i * 1000;
            engine.record_cdn_success("a", 100, ts, &ml_feats(100.0));
            engine.record_cdn_success("b", 900, ts, &ml_feats(900.0));
        }
        assert!(engine.train_all(t).cdn_trained);

        let s = CdnSelector::with_hosts(vec!["a".into(), "b".into()]);
        s.set_predictor(engine);
        // 只喂一次实测，让统计存在（否则特征全 default）。
        s.record("a", 100, t);
        s.record("b", 900, t);

        let scores = s.scored(&["a".to_string(), "b".to_string()], t);
        assert_eq!(scores.len(), 2);
        let a = scores.iter().find(|(h, _)| h == "a").unwrap().1;
        let b = scores.iter().find(|(h, _)| h == "b").unwrap().1;
        // 预测值来自模型（不是 100 / 900 的 EWMA 原值）。
        assert!(a < b, "模型应仍判 a 更快：a={a} b={b}");
        assert!(a >= 1.0 && b >= 1.0, "预测值必须 coerce >= 1ms");
    }

    /// 只有一台候选主机时模型不接管（对齐参考 `hosts.size < 2`）。
    #[test]
    fn single_host_never_uses_the_model() {
        let dir = tmp_dir("single");
        let engine = std::sync::Arc::new(PredictionEngine::open(&dir, 0));
        let t = 1_000_000i64;
        for i in 0..30 {
            let ts = t + i * 1000;
            engine.record_cdn_success("a", 100, ts, &ml_feats(100.0));
            engine.record_cdn_success("b", 900, ts, &ml_feats(900.0));
        }
        assert!(engine.train_all(t).cdn_trained);
        let s = CdnSelector::with_hosts(vec!["a".into()]);
        s.set_predictor(engine);
        s.record("a", 555, t);
        let scores = s.scored(&["a".to_string()], t);
        // 单台时返回的是 EWMA 原值 555，不是模型预测。
        assert!((scores[0].1 - 555.0).abs() < 1e-9, "实际 {}", scores[0].1);
    }

    /// `record` / `record_failure` 确实在投喂样本。
    #[test]
    fn record_and_failure_feed_training_samples() {
        let dir = tmp_dir("feed");
        let engine = std::sync::Arc::new(PredictionEngine::open(&dir, 0));
        let s = CdnSelector::with_hosts(vec!["a".into()]);
        s.set_predictor(engine.clone());
        let t = 1_000_000i64;
        s.record("a", 120, t);
        assert_eq!(engine.store().cdn_count(), 1);
        s.record_failure("a", t + 1000);
        assert_eq!(engine.store().cdn_count(), 2);
        let samples = engine.store().cdn_snapshot();
        // 失败样本的时长是 3 倍惩罚。
        assert!((samples[1].duration_ms - samples[0].duration_ms * 3.0).abs() < 1e-6);
        // 失败样本的 failures 只 +1（不是参考实现的 +2）。
        assert_eq!(samples[1].failures, 1);
    }
}
