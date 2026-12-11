//! 进程内在线预测引擎（CDN 时长回归 + 开播时段二分类），
//! 对齐 `docs/2-分层设计/08-L2网络层.md` §5.2.2。
//!
//! 逐条对齐参考实现 `refs/XhRec/src/main/kotlin/github/rikacelery/v3/ml/`：
//! `Gbdt.kt`（算法，已移植为 [`crate::gbdt`]）、`PredictionEngine.kt`（特征与
//! 推理 API）、`PredictionSampleStore.kt`（环形缓冲 + 批量落盘）。
//!
//! **定位**：这不是"跑一个离线模型"，而是录制器进程内自带的在线学习闭环——
//! 边录边收样本、每 30 分钟自训练、模型落盘、重启即用、冷启动回退 EWMA。
//!
//! 三条设计契约：
//!
//! 1. **冷启动绝不阻塞、绝不瞎猜**（§5.2.2）：所有预测函数在模型未就绪时返回
//!    `None`，调用方据此回退 EWMA/直方图。返回一个"猜的"默认值会让冷启动期的
//!    选路看起来有依据，实际是噪声。
//! 2. **样本门槛同时看量与多样性**：CDN 回归要 `>=40` 条**且至少 2 台不同主机**
//!    ——只有一台主机时学不到"相对快慢"，模型退化成常数预测，接进选路反而
//!    覆盖掉本来正确的 EWMA。开播二分类要 `>=30` 条且正样本 `>=10`——正样本
//!    太少时模型学会"永远预测不开播"，`nextPredictedHour` 永远返 `None`。
//! 3. **失败也是样本**（`record_cdn_failure`）：把硬失败当成一个超大时长样本
//!    （`recent_avg * 3`，无历史则 5000ms）。回归模型也能从"失败"里学到
//!    "这台主机此刻很慢/不能用"，否则失败主机在特征里只体现为 `failures+1`，
//!    而 `failures` 在任意成功后清零，学不到持续劣化。

use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::gbdt::{Gbdt, Model, ModelSlot, Task};

/// CDN 回归样本门槛（§5.2.2）。
pub const MIN_CDN_SAMPLES: usize = 40;
/// CDN 回归要求的最少不同主机数。
pub const MIN_CDN_HOSTS: usize = 2;
/// 开播二分类样本门槛。
pub const MIN_SCHEDULE_SAMPLES: usize = 30;
/// 开播二分类要求的正样本下限。
pub const MIN_SCHEDULE_POSITIVES: usize = 10;
/// CDN 样本环形缓冲上限。
pub const MAX_CDN_SAMPLES: usize = 80_000;
/// 开播样本环形缓冲上限。
pub const MAX_SCHEDULE_SAMPLES: usize = 8_000;
/// CDN 样本脏计数达到多少才落盘（不是每条都写盘）。
pub const CDN_PERSIST_EVERY: u32 = 50;
/// 开播样本脏计数达到多少才落盘。
pub const SCHEDULE_PERSIST_EVERY: u32 = 20;
/// 样本最大年龄（30 天，毫秒）。
pub const MAX_SAMPLE_AGE_MS: i64 = 30 * 24 * 3_600_000;
/// 无历史时的 `hours_since_last` 默认值（48 小时）。
pub const DEFAULT_HOURS_SINCE_LAST: f64 = 48.0;
/// `hours_since_last` 上限（720 小时 = 30 天）。
pub const MAX_HOURS_SINCE_LAST: f64 = 720.0;
/// 开播概率低于此值视为"预测不出"（`nextPredictedHour` 返 `None`）。
pub const MIN_USEFUL_PROBABILITY: f64 = 0.08;
/// 失败样本的时长惩罚倍数（`recent_avg * 3`）。
pub const FAILURE_PENALTY_FACTOR: f64 = 3.0;
/// 无历史时失败样本的默认时长（毫秒）。
pub const FAILURE_DEFAULT_MS: f64 = 5_000.0;
/// 特征哈希取模的模数（避免高基数 ID 直接当数值特征）。
pub const FEATURE_HASH_MOD: u32 = 10_007;

/// CDN 回归的特征名（顺序即特征下标，**不可重排**——模型文件里存的是下标）。
pub const CDN_FEATURE_NAMES: [&str; 11] = [
    "hour",
    "dow",
    "is_weekend",
    "host_hash",
    "recent_avg",
    "recent_std",
    "failures",
    "probe_ms",
    "global_ewma",
    "hour_ewma",
    "success_rate",
];

/// 开播二分类的特征名（顺序即特征下标，**不可重排**）。
pub const SCHEDULE_FEATURE_NAMES: [&str; 9] = [
    "hour",
    "dow",
    "is_weekend",
    "room_hash",
    "hour_hist",
    "weekday_hist",
    "weekend_hist",
    "hours_since_last",
    "total_count_log",
];

/// 一条 CDN 回归样本。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CdnSample {
    /// 采集时刻（Unix 毫秒）。
    pub ts: i64,
    /// 主机名。
    pub host: String,
    /// 下载耗时（毫秒，越小越好）。
    pub duration_ms: f64,
    /// 小时 0-23。
    pub hour: u8,
    /// 周几 0=周一..6=周日。
    pub dow: u8,
    /// 是否周末。
    pub is_weekend: u8,
    /// 近期均值（毫秒）。
    pub recent_avg: f64,
    /// 近期标准差（毫秒）。
    pub recent_std: f64,
    /// 连续失败数。
    pub failures: u32,
    /// 独立 probe 耗时（毫秒）。
    pub probe_ms: f64,
    /// 全局 EWMA（毫秒）。
    pub global_ewma: f64,
    /// 同时段 EWMA（毫秒）。
    pub hour_ewma: f64,
    /// 成功率 0..1。
    pub success_rate: f64,
}

impl CdnSample {
    /// 转成训练用的特征向量（顺序与 [`CDN_FEATURE_NAMES`] 一致）。
    pub fn features(&self) -> Vec<f64> {
        vec![
            f64::from(self.hour),
            f64::from(self.dow),
            f64::from(self.is_weekend),
            host_hash(&self.host),
            self.recent_avg,
            self.recent_std,
            f64::from(self.failures),
            self.probe_ms,
            self.global_ewma,
            self.hour_ewma,
            self.success_rate,
        ]
    }

    /// 标签（回归目标是耗时，越小越好）。
    pub fn label(&self) -> f64 {
        self.duration_ms
    }
}

/// 开播二分类的**单小时**特征（对齐 `PredictionEngine.kt:130-160` 的
/// `scheduleFeatureVector`）。
///
/// 与 [`ScheduleSample`] 的关系：样本是"落盘的训练数据"（带 `ts`/`room_id`/
/// `went_live`），本结构是"推理时的即时特征"（不带标签、不带时间戳）。拆成两个
/// 类型是因为推理每次都要现算，若复用样本类型就得给 `ts`/`went_live` 填假值，
/// 而 `ts=0` 一旦被误存进样本文件就会污染训练集。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScheduleFeatures {
    /// 同时段开播频率（该房间 24 小时直方图在该小时的占比）。
    pub hour_hist: f64,
    /// 工作日同时段开播频率。
    pub weekday_hist: f64,
    /// 周末同时段开播频率。
    pub weekend_hist: f64,
    /// 距上次开播小时数（调用方已钳 `[0,720]`）。
    pub hours_since_last: f64,
    /// 历史开播总次数。
    pub total_count: u64,
}

impl Default for ScheduleFeatures {
    fn default() -> Self {
        Self {
            hour_hist: 0.0,
            weekday_hist: 0.0,
            weekend_hist: 0.0,
            // 无历史时 48 小时（对齐 `PredictionEngine.kt:410` 的默认值）。
            hours_since_last: DEFAULT_HOURS_SINCE_LAST,
            total_count: 0,
        }
    }
}

/// 三张 24 小时直方图（下标 = 小时，值 = 该小时的占比 0..1）。
///
/// 分开成一个类型而不是三个 `&[f64;24]` 参数：三个同型数组连排最容易传错顺序
/// （`weekday` 与 `weekend` 互换编译器不会报错，只会让模型悄悄学到错的特征）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScheduleHistograms {
    /// 全部天的直方图。
    pub hour: [f64; 24],
    /// 工作日直方图。
    pub weekday: [f64; 24],
    /// 周末直方图。
    pub weekend: [f64; 24],
}

impl Default for ScheduleHistograms {
    fn default() -> Self {
        Self {
            hour: [0.0; 24],
            weekday: [0.0; 24],
            weekend: [0.0; 24],
        }
    }
}

impl ScheduleHistograms {
    /// 取某个小时的三维直方图特征。
    pub fn at(&self, hour: usize, hours_since_last: f64, total_count: u64) -> ScheduleFeatures {
        let h = hour.min(23);
        ScheduleFeatures {
            hour_hist: self.hour[h],
            weekday_hist: self.weekday[h],
            weekend_hist: self.weekend[h],
            hours_since_last: hours_since_last.clamp(0.0, MAX_HOURS_SINCE_LAST),
            total_count,
        }
    }
}

/// 一条开播二分类样本。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleSample {
    /// 采集时刻（Unix 毫秒）。
    pub ts: i64,
    /// 房间 ID。
    pub room_id: String,
    /// 小时 0-23。
    pub hour: u8,
    /// 周几 0=周一..6=周日。
    pub dow: u8,
    /// 是否周末。
    pub is_weekend: u8,
    /// 同时段开播频率（该房间该小时的归一化直方图值）。
    pub hour_hist: f64,
    /// 工作日同时段开播频率。
    pub weekday_hist: f64,
    /// 周末同时段开播频率。
    pub weekend_hist: f64,
    /// 距上次开播小时数（已钳 `[0,720]`）。
    pub hours_since_last: f64,
    /// 历史开播总次数。
    pub total_count: u64,
    /// 1 = 该时段确实开播（正样本），0 = 弱负样本。
    pub went_live: u8,
}

impl ScheduleSample {
    /// 转成训练用的特征向量（顺序与 [`SCHEDULE_FEATURE_NAMES`] 一致）。
    pub fn features(&self) -> Vec<f64> {
        vec![
            f64::from(self.hour),
            f64::from(self.dow),
            f64::from(self.is_weekend),
            room_hash(&self.room_id),
            self.hour_hist,
            self.weekday_hist,
            self.weekend_hist,
            self.hours_since_last,
            (self.total_count as f64 + 1.0).ln(),
        ]
    }

    /// 标签（0/1）。
    pub fn label(&self) -> f64 {
        f64::from(self.went_live)
    }
}

/// 预测一台主机时需要的实时统计（来自 [`crate::selector::CdnSelector`] 的快照）。
///
/// 单独成结构而不是七个参数：调用方是选择器，它手里正好有一份 `HostStat`，
/// 七个裸参数每加一维都要改三处签名，结构体只改一处。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CdnFeatures {
    /// 近期耗时均值（毫秒）。
    pub recent_avg: f64,
    /// 近期耗时标准差（毫秒）。
    pub recent_std: f64,
    /// 连续失败数。
    pub failures: u32,
    /// 独立 probe 耗时（毫秒）。
    pub probe_ms: f64,
    /// 全局 EWMA（毫秒）。
    pub global_ewma: f64,
    /// 同时段 EWMA（毫秒）。
    pub hour_ewma: f64,
    /// 成功率 0..1。
    pub success_rate: f64,
}

impl Default for CdnFeatures {
    /// 全零 = 「这台主机没有任何历史」。用 0 而不是 `NaN`：GBDT 的比较
    /// `x <= threshold` 遇 `NaN` 恒为 false，会固定走右子树，让所有冷启动
    /// 主机共享同一条路径——那不是"无数据"，是"统一被判成最慢"。
    fn default() -> Self {
        Self {
            recent_avg: 0.0,
            recent_std: 0.0,
            failures: 0,
            // 参考实现用 `-1.0` 当「没有 probe 样本」哨兵（`PredictionEngine.kt:379`
            // 的 `if (probe.isNaN()) -1.0 else probe`）。用 0 会让「probe 极快」
            // 和「从未 probe」在树里落在同一侧。
            probe_ms: -1.0,
            global_ewma: 0.0,
            hour_ewma: 0.0,
            // 无历史时按 0.5 中性，与参考 `?: 0.5` 一致。
            success_rate: 0.5,
        }
    }
}

/// 主机名稳定哈希到 `[0, FEATURE_HASH_MOD)`。
///
/// 用 FNV-1a 而不是 `DefaultHasher`：`DefaultHasher` 的种子未承诺跨版本稳定，
/// 升级工具链后同一台主机会算出不同特征值，已训好的模型立刻失效。
pub fn host_hash(host: &str) -> f64 {
    f64::from(stable_hash(host) % FEATURE_HASH_MOD)
}

/// 房间 ID 稳定哈希到 `[0, FEATURE_HASH_MOD)`。
pub fn room_hash(room_id: &str) -> f64 {
    f64::from(stable_hash(room_id) % FEATURE_HASH_MOD)
}

fn stable_hash(raw: &str) -> u32 {
    // FNV-1a 32 位。
    let mut hash: u32 = 0x811c_9dc5;
    for byte in raw.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash & 0x7fff_ffff
}

/// 样本存储（环形缓冲 + 脏计数批量落盘）。
///
/// 落盘用 `.tmp` + `rename` 原子替换：直接覆盖目标文件时进程在写一半被 kill
/// 会留下半截 JSONL，下次启动逐行解析只剩前半段样本，训练门槛突然不够。
#[derive(Debug)]
pub struct SampleStore {
    dir: PathBuf,
    cdn: Mutex<Ring<CdnSample>>,
    schedule: Mutex<Ring<ScheduleSample>>,
}

/// 环形缓冲：满了丢最旧（§5.2.2 的 `removeAt(0)`）。
#[derive(Debug)]
struct Ring<T> {
    items: Vec<T>,
    cap: usize,
    dirty: u32,
    persist_every: u32,
}

impl<T> Ring<T> {
    fn new(cap: usize, persist_every: u32) -> Self {
        Self {
            items: Vec::new(),
            cap: cap.max(1),
            dirty: 0,
            persist_every: persist_every.max(1),
        }
    }

    /// 推入一条；返回 `true` 表示该落盘了。
    fn push(&mut self, item: T) -> bool {
        if self.items.len() >= self.cap {
            self.items.remove(0);
        }
        self.items.push(item);
        self.dirty += 1;
        if self.dirty >= self.persist_every {
            self.dirty = 0;
            true
        } else {
            false
        }
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn clear(&mut self) {
        self.items.clear();
        self.dirty = 0;
    }
}

impl SampleStore {
    /// 新建（不读盘）。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            cdn: Mutex::new(Ring::new(MAX_CDN_SAMPLES, CDN_PERSIST_EVERY)),
            schedule: Mutex::new(Ring::new(MAX_SCHEDULE_SAMPLES, SCHEDULE_PERSIST_EVERY)),
        }
    }

    /// 数据目录。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// CDN 样本文件路径。
    pub fn cdn_path(&self) -> PathBuf {
        self.dir.join("ml-cdn-samples.jsonl")
    }

    /// 开播样本文件路径。
    pub fn schedule_path(&self) -> PathBuf {
        self.dir.join("ml-schedule-samples.jsonl")
    }

    /// 从磁盘读回（只取最后 `cap` 条）。文件不存在不算错。
    pub fn load(&self) -> Result<(), String> {
        let cdn = read_jsonl::<CdnSample>(&self.cdn_path(), MAX_CDN_SAMPLES);
        let sched = read_jsonl::<ScheduleSample>(&self.schedule_path(), MAX_SCHEDULE_SAMPLES);
        {
            let mut ring = self.cdn.lock();
            ring.items = cdn;
            ring.dirty = 0;
        }
        {
            let mut ring = self.schedule.lock();
            ring.items = sched;
            ring.dirty = 0;
        }
        Ok(())
    }

    /// 记录一条 CDN 样本；到阈值自动落盘。
    pub fn record_cdn(&self, sample: CdnSample) {
        let due = self.cdn.lock().push(sample);
        if due {
            let _ = self.persist_cdn();
        }
    }

    /// 记录一条开播样本；到阈值自动落盘。
    pub fn record_schedule(&self, sample: ScheduleSample) {
        let due = self.schedule.lock().push(sample);
        if due {
            let _ = self.persist_schedule();
        }
    }

    /// CDN 样本数。
    pub fn cdn_count(&self) -> usize {
        self.cdn.lock().len()
    }

    /// 开播样本数。
    pub fn schedule_count(&self) -> usize {
        self.schedule.lock().len()
    }

    /// CDN 样本快照（训练用）。
    pub fn cdn_snapshot(&self) -> Vec<CdnSample> {
        self.cdn.lock().items.clone()
    }

    /// 开播样本快照（训练用）。
    pub fn schedule_snapshot(&self) -> Vec<ScheduleSample> {
        self.schedule.lock().items.clone()
    }

    /// 清空内存样本（`delete_files` 时连文件一起删）。
    pub fn clear(&self, delete_files: bool) {
        self.cdn.lock().clear();
        self.schedule.lock().clear();
        if delete_files {
            let _ = std::fs::remove_file(self.cdn_path());
            let _ = std::fs::remove_file(self.schedule_path());
        }
    }

    /// 立即落盘两份样本。
    pub fn flush(&self) -> Result<(), String> {
        self.persist_cdn()?;
        self.persist_schedule()
    }

    /// 丢弃超过 [`MAX_SAMPLE_AGE_MS`] 的样本。
    pub fn prune_old(&self, now_ms: i64) -> usize {
        let cutoff = now_ms - MAX_SAMPLE_AGE_MS;
        let removed = {
            let mut ring = self.cdn.lock();
            let before = ring.items.len();
            ring.items.retain(|s| s.ts >= cutoff);
            before - ring.items.len()
        };
        let removed_sched = {
            let mut ring = self.schedule.lock();
            let before = ring.items.len();
            ring.items.retain(|s| s.ts >= cutoff);
            before - ring.items.len()
        };
        removed + removed_sched
    }

    fn persist_cdn(&self) -> Result<(), String> {
        let items = self.cdn.lock().items.clone();
        write_jsonl(&self.cdn_path(), &items)
    }

    fn persist_schedule(&self) -> Result<(), String> {
        let items = self.schedule.lock().items.clone();
        write_jsonl(&self.schedule_path(), &items)
    }
}

fn read_jsonl<T: for<'de> Deserialize<'de>>(path: &Path, cap: usize) -> Vec<T> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    // 只取最后 `cap` 条：环形缓冲的语义是"最近 N 条"，历史更多没意义。
    let start = lines.len().saturating_sub(cap);
    let mut out = Vec::with_capacity(lines.len() - start);
    for line in &lines[start..] {
        // 坏行跳过而不是整体失败：一条样本损坏不该让整份历史作废。
        if let Ok(item) = serde_json::from_str::<T>(line) {
            out.push(item);
        }
    }
    out
}

fn write_jsonl<T: Serialize>(path: &Path, items: &[T]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let mut body = String::new();
    for item in items {
        let line = serde_json::to_string(item).map_err(|e| format!("序列化失败：{e}"))?;
        body.push_str(&line);
        body.push('\n');
    }
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, &body).map_err(|e| format!("写临时文件失败：{e}"))?;
    if std::fs::rename(&tmp, path).is_err() {
        std::fs::write(path, &body).map_err(|e| format!("写样本文件失败：{e}"))?;
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

/// 训练结果（诊断/日志用）。
#[derive(Debug, Clone, PartialEq)]
pub struct TrainReport {
    /// CDN 模型是否更新。
    pub cdn_trained: bool,
    /// 开播模型是否更新。
    pub schedule_trained: bool,
    /// 未训练时的原因（`None` = 两个都训了）。
    pub cdn_skip: Option<String>,
    /// 开播模型未训练的原因。
    pub schedule_skip: Option<String>,
    /// 训练耗时（毫秒）。
    pub elapsed_ms: u64,
}

impl TrainReport {
    /// 是否有模型被更新。
    pub fn any(&self) -> bool {
        self.cdn_trained || self.schedule_trained
    }
}

/// 预测引擎。
///
/// 两个模型槽各自独立：CDN 数据先够就先用 CDN 模型，不必等开播样本也够。
#[derive(Debug)]
pub struct PredictionEngine {
    store: SampleStore,
    cdn_model: ModelSlot,
    schedule_model: ModelSlot,
    tz_offset_secs: i32,
    cdn_trains: Mutex<u64>,
    schedule_trains: Mutex<u64>,
}

impl PredictionEngine {
    /// 新建并读回历史样本与已存模型。
    pub fn open(dir: impl Into<PathBuf>, tz_offset_secs: i32) -> Self {
        let store = SampleStore::new(dir);
        // 目录先建出来：没有任何样本时下面几个 `load` 都不会落盘，用户去
        // `data/ml/` 看不到目录会以为功能没生效（实际是「还没攒够样本」）。
        let _ = std::fs::create_dir_all(store.dir());
        let _ = store.load();
        let engine = Self {
            store,
            cdn_model: ModelSlot::new(),
            schedule_model: ModelSlot::new(),
            tz_offset_secs,
            cdn_trains: Mutex::new(0),
            schedule_trains: Mutex::new(0),
        };
        engine.load_models();
        engine
    }

    /// 样本存储。
    pub fn store(&self) -> &SampleStore {
        &self.store
    }

    /// CDN 模型是否就绪。
    pub fn cdn_ready(&self) -> bool {
        self.cdn_model.is_ready()
    }

    /// 开播模型是否就绪。
    pub fn schedule_ready(&self) -> bool {
        self.schedule_model.is_ready()
    }

    /// 从磁盘读回两个模型（文件缺失不算错）。
    pub fn load_models(&self) {
        let cdn_path = self.store.dir().join("ml-cdn-model.json");
        let sched_path = self.store.dir().join("ml-schedule-model.json");
        if let Ok(Some(model)) = Model::load(&cdn_path) {
            self.cdn_model.set(model);
        }
        if let Ok(Some(model)) = Model::load(&sched_path) {
            self.schedule_model.set(model);
        }
    }

    /// 记录一次 CDN 成功下载。
    pub fn record_cdn_success(&self, host: &str, duration_ms: i64, now_ms: i64, f: &CdnFeatures) {
        let (hour, dow) = crate::selector::hour_and_dow(now_ms, self.tz_offset_secs);
        self.store.record_cdn(CdnSample {
            ts: now_ms,
            host: host.to_string(),
            duration_ms: duration_ms as f64,
            hour,
            dow,
            is_weekend: u8::from(dow >= 5),
            recent_avg: f.recent_avg,
            recent_std: f.recent_std,
            failures: f.failures,
            probe_ms: f.probe_ms,
            global_ewma: f.global_ewma,
            hour_ewma: f.hour_ewma,
            success_rate: f.success_rate,
        });
    }

    /// 记录一次 CDN 硬失败（转成超大时长样本，见模块文档第 3 条）。
    ///
    /// 样本里的 `failures` 取 `f.failures + 1`：传进来的特征通常是**失败前**
    /// 的统计，这次失败本身还没记进去。
    pub fn record_cdn_failure(&self, host: &str, now_ms: i64, f: &CdnFeatures) {
        let penalty = if f.recent_avg.is_finite() && f.recent_avg > 0.0 {
            f.recent_avg * FAILURE_PENALTY_FACTOR
        } else {
            FAILURE_DEFAULT_MS
        };
        let failed = CdnFeatures {
            failures: f.failures + 1,
            ..*f
        };
        self.record_cdn_success(host, penalty as i64, now_ms, &failed);
    }

    /// 记录一次开播事件。
    ///
    /// **一个开播事件产出 1 正 2 负**（§5.2.2）：正样本是当前小时；弱负样本是
    /// 同一天错开的 `hour+6`、`hour+12`。只记正样本时模型学会"永远预测开播"，
    /// `nextPredictedHour` 会给出任意小时，调度预热全部失效。
    pub fn record_room_went_live(&self, room_id: &str, now_ms: i64, f: &ScheduleFeatures) {
        let (hour, dow) = crate::selector::hour_and_dow(now_ms, self.tz_offset_secs);
        let push = |h: u8, went_live: u8| {
            self.store.record_schedule(ScheduleSample {
                ts: now_ms,
                room_id: room_id.to_string(),
                hour: h,
                dow,
                is_weekend: u8::from(dow >= 5),
                hour_hist: f.hour_hist,
                weekday_hist: f.weekday_hist,
                weekend_hist: f.weekend_hist,
                hours_since_last: f.hours_since_last.clamp(0.0, MAX_HOURS_SINCE_LAST),
                total_count: f.total_count,
                went_live,
            });
        };
        push(hour, 1);
        push((hour + 6) % 24, 0);
        push((hour + 12) % 24, 0);
    }

    /// 训练两个模型（样本不够就跳过，返回原因）。
    pub fn train_all(&self, now_ms: i64) -> TrainReport {
        let started = vigilrec_config::clock::mono();
        self.store.prune_old(now_ms);

        let (cdn_trained, cdn_skip) = self.train_cdn();
        let (schedule_trained, schedule_skip) = self.train_schedule();

        TrainReport {
            cdn_trained,
            schedule_trained,
            cdn_skip,
            schedule_skip,
            elapsed_ms: started.elapsed().as_millis() as u64,
        }
    }

    fn train_cdn(&self) -> (bool, Option<String>) {
        let samples = self.store.cdn_snapshot();
        if samples.len() < MIN_CDN_SAMPLES {
            return (
                false,
                Some(format!("样本不足 {} < {MIN_CDN_SAMPLES}", samples.len())),
            );
        }
        let hosts: std::collections::HashSet<&str> =
            samples.iter().map(|s| s.host.as_str()).collect();
        if hosts.len() < MIN_CDN_HOSTS {
            return (
                false,
                Some(format!("主机不足 {} < {MIN_CDN_HOSTS}", hosts.len())),
            );
        }
        let x: Vec<Vec<f64>> = samples.iter().map(CdnSample::features).collect();
        let y: Vec<f64> = samples.iter().map(CdnSample::label).collect();
        let names: Vec<String> = CDN_FEATURE_NAMES.iter().map(|s| s.to_string()).collect();
        // §5.2.2：CDN 回归用 36 棵、深度 4、lr 0.08、minLeaf 6。
        let trainer = Gbdt::new(Task::Regression)
            .with_shape(36, 4)
            .with_fit(0.08, 6);
        match trainer.train(&x, &y, &names) {
            Ok(model) => {
                let path = self.store.dir().join("ml-cdn-model.json");
                if let Err(e) = model.save(&path) {
                    return (false, Some(format!("模型落盘失败：{e}")));
                }
                self.cdn_model.set(model);
                *self.cdn_trains.lock() += 1;
                (true, None)
            }
            Err(e) => (false, Some(format!("训练失败：{e}"))),
        }
    }

    fn train_schedule(&self) -> (bool, Option<String>) {
        let samples = self.store.schedule_snapshot();
        if samples.len() < MIN_SCHEDULE_SAMPLES {
            return (
                false,
                Some(format!(
                    "样本不足 {} < {MIN_SCHEDULE_SAMPLES}",
                    samples.len()
                )),
            );
        }
        let positives = samples.iter().filter(|s| s.went_live == 1).count();
        if positives < MIN_SCHEDULE_POSITIVES {
            return (
                false,
                Some(format!("正样本不足 {positives} < {MIN_SCHEDULE_POSITIVES}")),
            );
        }
        let x: Vec<Vec<f64>> = samples.iter().map(ScheduleSample::features).collect();
        let y: Vec<f64> = samples.iter().map(ScheduleSample::label).collect();
        let names: Vec<String> = SCHEDULE_FEATURE_NAMES
            .iter()
            .map(|s| s.to_string())
            .collect();
        // §5.2.2：开播二分类用 40 棵、深度 4、lr 0.08、minLeaf 6。
        let trainer = Gbdt::new(Task::Binary).with_shape(40, 4).with_fit(0.08, 6);
        match trainer.train(&x, &y, &names) {
            Ok(model) => {
                let path = self.store.dir().join("ml-schedule-model.json");
                if let Err(e) = model.save(&path) {
                    return (false, Some(format!("模型落盘失败：{e}")));
                }
                self.schedule_model.set(model);
                *self.schedule_trains.lock() += 1;
                (true, None)
            }
            Err(e) => (false, Some(format!("训练失败：{e}"))),
        }
    }

    /// 预测单台主机的下载耗时（带实时统计）。
    pub fn predict_cdn_with(&self, host: &str, now_ms: i64, f: &CdnFeatures) -> Option<f64> {
        let (hour, dow) = crate::selector::hour_and_dow(now_ms, self.tz_offset_secs);
        let sample = CdnSample {
            ts: now_ms,
            host: host.to_string(),
            duration_ms: 0.0,
            hour,
            dow,
            is_weekend: u8::from(dow >= 5),
            recent_avg: f.recent_avg,
            recent_std: f.recent_std,
            failures: f.failures,
            probe_ms: f.probe_ms,
            global_ewma: f.global_ewma,
            hour_ewma: f.hour_ewma,
            success_rate: f.success_rate,
        };
        self.cdn_model
            .predict(&sample.features())
            // `coerce ≥ 1ms`：0 或负值会让 `min_by` 选出一台实际不可用的主机。
            .map(|v| v.max(1.0))
    }

    /// 预测多台主机。
    ///
    /// **all-or-nothing**（§5.2.2）：任一主机预测不出就整体返回 `None`。
    /// 部分主机有分数时"选最小"会退化成"只在有分数的主机里选"——已训过的主机
    /// 数据少、分数偏乐观，会系统性地压过数据充足的未训主机。
    pub fn predict_all_cdn(&self, hosts: &[String], now_ms: i64) -> Option<Vec<(String, f64)>> {
        let with: Vec<(String, CdnFeatures)> = hosts
            .iter()
            .map(|h| (h.clone(), CdnFeatures::default()))
            .collect();
        self.predict_all_cdn_with(&with, now_ms)
    }

    /// 预测多台主机（带各自实时统计）。
    pub fn predict_all_cdn_with(
        &self,
        hosts: &[(String, CdnFeatures)],
        now_ms: i64,
    ) -> Option<Vec<(String, f64)>> {
        // 少于两台不预测（§5.2.2 原实现 `hosts.size < 2`）：一台主机时"选最快"
        // 没有意义，接进选路只会把 EWMA 的正确结果替换成一个同值。
        if hosts.len() < 2 {
            return None;
        }
        let mut out = Vec::with_capacity(hosts.len());
        for (host, f) in hosts {
            let value = self.predict_cdn_with(host, now_ms, f)?;
            out.push((host.clone(), value));
        }
        Some(out)
    }

    /// 选出预测最快的主机。
    pub fn select_best_cdn(&self, hosts: &[String], now_ms: i64) -> Option<String> {
        let scored = self.predict_all_cdn(hosts, now_ms)?;
        scored
            .into_iter()
            .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(host, _)| host)
    }

    /// 预测某房间在指定小时开播的概率（0..1）。
    pub fn predict_live_probability(
        &self,
        room_id: &str,
        hour: u8,
        dow: u8,
        f: &ScheduleFeatures,
    ) -> Option<f64> {
        let sample = ScheduleSample {
            ts: 0,
            room_id: room_id.to_string(),
            hour: hour.min(23),
            dow: dow.min(6),
            is_weekend: u8::from(dow >= 5),
            hour_hist: f.hour_hist,
            weekday_hist: f.weekday_hist,
            weekend_hist: f.weekend_hist,
            hours_since_last: f.hours_since_last.clamp(0.0, MAX_HOURS_SINCE_LAST),
            total_count: f.total_count,
            went_live: 0,
        };
        self.schedule_model
            .predict(&sample.features())
            .map(|p| p.clamp(0.0, 1.0))
    }

    /// 未来 `lookahead_hours` 小时内的开播概率之和（封顶 1）。
    pub fn predict_live_soon(
        &self,
        room_id: &str,
        now_ms: i64,
        lookahead_hours: u8,
        hist: &ScheduleHistograms,
        hours_since_last: f64,
        total_count: u64,
    ) -> Option<f64> {
        let (now_hour, dow) = crate::selector::hour_and_dow(now_ms, self.tz_offset_secs);
        let mut sum = 0.0;
        for offset in 0..lookahead_hours.max(1) {
            let hour = (now_hour as usize + offset as usize) % 24;
            let f = hist.at(hour, hours_since_last, total_count);
            sum += self.predict_live_probability(room_id, hour as u8, dow, &f)?;
        }
        Some(sum.min(1.0))
    }

    /// 预测未来 24 小时中最可能开播的小时。
    ///
    /// 最高概率 `< MIN_USEFUL_PROBABILITY` 时返 `None`——0.02 的概率排第一也
    /// 说明"这个房间没有可预测的规律"，拿它去预热只是白白提前拉起探测。
    pub fn next_predicted_hour(
        &self,
        room_id: &str,
        now_ms: i64,
        hist: &ScheduleHistograms,
        hours_since_last: f64,
        total_count: u64,
    ) -> Option<u8> {
        let (_, dow) = crate::selector::hour_and_dow(now_ms, self.tz_offset_secs);
        let mut best: Option<(u8, f64)> = None;
        for hour in 0..24usize {
            let f = hist.at(hour, hours_since_last, total_count);
            let p = self.predict_live_probability(room_id, hour as u8, dow, &f)?;
            if best.is_none_or(|(_, bp)| p > bp) {
                best = Some((hour as u8, p));
            }
        }
        let (hour, p) = best?;
        if p < MIN_USEFUL_PROBABILITY {
            None
        } else {
            Some(hour)
        }
    }

    /// CDN 模型训练次数。
    pub fn cdn_train_count(&self) -> u64 {
        *self.cdn_trains.lock()
    }

    /// 开播模型训练次数。
    pub fn schedule_train_count(&self) -> u64 {
        *self.schedule_trains.lock()
    }

    /// 清空模型（不清样本）。
    pub fn reset_models(&self) {
        self.cdn_model.clear();
        self.schedule_model.clear();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::float_cmp)]
mod tests {
    use super::*;

    /// 测试用的 CDN 特征：`recent_avg`/`global_ewma`/`hour_ewma` 同值，
    /// `recent_std` 按 25% 代理，`probe_ms=-1`（无 probe 样本）。
    fn feats(avg: f64) -> CdnFeatures {
        CdnFeatures {
            recent_avg: avg,
            recent_std: avg * 0.25,
            failures: 0,
            probe_ms: -1.0,
            global_ewma: avg,
            hour_ewma: avg,
            success_rate: 1.0,
        }
    }

    fn tmp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vigilrec-predict-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 造够门槛的 CDN 样本：两台主机，A 恒 100ms、B 恒 900ms。
    fn fill_cdn(engine: &PredictionEngine, now: i64) {
        for i in 0..30 {
            let ts = now + i * 1000;
            engine.record_cdn_success("a.cdn", 100, ts, &feats(100.0));
            engine.record_cdn_success("b.cdn", 900, ts, &feats(900.0));
        }
    }

    #[test]
    fn cold_start_returns_none_for_every_prediction() {
        let engine = PredictionEngine::open(tmp_dir("cold"), 0);
        assert!(!engine.cdn_ready());
        assert!(!engine.schedule_ready());
        assert_eq!(engine.predict_cdn_with("a.cdn", 0, &feats(0.0)), None);
        assert_eq!(engine.predict_all_cdn(&["a.cdn".to_string()], 0), None);
        assert_eq!(engine.select_best_cdn(&["a.cdn".to_string()], 0), None);
        assert_eq!(
            engine.predict_live_probability("r1", 12, 0, &ScheduleFeatures::default()),
            None
        );
        assert_eq!(
            engine.next_predicted_hour("r1", 0, &ScheduleHistograms::default(), 48.0, 0),
            None
        );
        assert_eq!(
            engine.predict_live_soon("r1", 0, 2, &ScheduleHistograms::default(), 48.0, 0),
            None
        );
    }

    #[test]
    fn cdn_model_needs_two_hosts() {
        let engine = PredictionEngine::open(tmp_dir("onehost"), 0);
        // 只喂一台主机，条数远超门槛。
        for i in 0..100 {
            engine.record_cdn_success("only.cdn", 100, i * 1000, &feats(100.0));
        }
        let report = engine.train_all(0);
        assert!(!report.cdn_trained);
        assert!(report.cdn_skip.unwrap().contains("主机不足"));
        assert!(!engine.cdn_ready());
    }

    #[test]
    fn cdn_model_needs_enough_samples() {
        let engine = PredictionEngine::open(tmp_dir("few"), 0);
        engine.record_cdn_success("a.cdn", 100, 0, &feats(100.0));
        engine.record_cdn_success("b.cdn", 900, 1000, &feats(900.0));
        let report = engine.train_all(0);
        assert!(!report.cdn_trained);
        assert!(report.cdn_skip.unwrap().contains("样本不足"));
    }

    #[test]
    fn cdn_model_trains_and_prefers_the_faster_host() {
        let dir = tmp_dir("train");
        let engine = PredictionEngine::open(&dir, 0);
        fill_cdn(&engine, 0);
        let report = engine.train_all(0);
        assert!(report.cdn_trained, "应训练成功：{:?}", report.cdn_skip);
        assert!(engine.cdn_ready());
        assert_eq!(engine.cdn_train_count(), 1);

        let hosts = vec!["a.cdn".to_string(), "b.cdn".to_string()];
        let best = engine.select_best_cdn(&hosts, 0).unwrap();
        assert_eq!(best, "a.cdn", "应选出更快的 a.cdn");
        // 模型落盘且能读回。
        assert!(dir.join("ml-cdn-model.json").exists());
    }

    #[test]
    fn cdn_prediction_is_coerced_to_at_least_one_ms() {
        let dir = tmp_dir("coerce");
        let engine = PredictionEngine::open(&dir, 0);
        fill_cdn(&engine, 0);
        engine.train_all(0);
        let v = engine.predict_cdn_with("a.cdn", 0, &feats(0.0)).unwrap();
        assert!(v >= 1.0, "预测值必须 >= 1ms：{v}");
    }

    #[test]
    fn all_or_nothing_rejects_partial_scores() {
        let dir = tmp_dir("allornothing");
        let engine = PredictionEngine::open(&dir, 0);
        fill_cdn(&engine, 0);
        engine.train_all(0);
        // 三台主机一起预测：模型对任何 host 都能算（特征里 host 只是哈希值），
        // 所以这里验证的是"要么全有要么全无"的形状。
        let hosts = vec![
            "a.cdn".to_string(),
            "b.cdn".to_string(),
            "c.cdn".to_string(),
        ];
        let scored = engine.predict_all_cdn(&hosts, 0).unwrap();
        assert_eq!(scored.len(), 3);
        // 空列表直接 None（没有"最好的主机"可谈）。
        assert_eq!(engine.predict_all_cdn(&[], 0), None);
    }

    #[test]
    fn schedule_model_needs_positives() {
        let engine = PredictionEngine::open(tmp_dir("nopos"), 0);
        // 40 条全负样本：条数够但正样本 0。
        for i in 0..40 {
            engine.store.record_schedule(ScheduleSample {
                ts: i * 1000,
                room_id: "r1".into(),
                hour: 12,
                dow: 0,
                is_weekend: 0,
                hour_hist: 0.0,
                weekday_hist: 0.0,
                weekend_hist: 0.0,
                hours_since_last: 48.0,
                total_count: 1,
                went_live: 0,
            });
        }
        let report = engine.train_all(0);
        assert!(!report.schedule_trained);
        assert!(report.schedule_skip.unwrap().contains("正样本不足"));
    }

    #[test]
    fn went_live_records_one_positive_and_two_weak_negatives() {
        let dir = tmp_dir("weakneg");
        let engine = PredictionEngine::open(&dir, 0);
        engine.record_room_went_live(
            "r1",
            0,
            &ScheduleFeatures {
                hour_hist: 0.1,
                weekday_hist: 0.2,
                weekend_hist: 0.3,
                hours_since_last: 10.0,
                total_count: 5,
            },
        );
        let samples = engine.store().schedule_snapshot();
        assert_eq!(samples.len(), 3);
        assert_eq!(samples.iter().filter(|s| s.went_live == 1).count(), 1);
        assert_eq!(samples.iter().filter(|s| s.went_live == 0).count(), 2);
        // 弱负样本与正样本错开 6 / 12 小时。
        let hours: Vec<u8> = samples.iter().map(|s| s.hour).collect();
        assert_eq!(hours, vec![0, 6, 12]);
    }

    #[test]
    fn schedule_model_trains_after_enough_events() {
        let dir = tmp_dir("schedule");
        let engine = PredictionEngine::open(&dir, 0);
        // 12 次开播事件 → 12 正 + 24 负 = 36 条，正样本 12 >= 10。
        for i in 0..12 {
            engine.record_room_went_live(
                "r1",
                i * 3_600_000,
                &ScheduleFeatures {
                    hour_hist: 0.5,
                    weekday_hist: 0.5,
                    weekend_hist: 0.2,
                    hours_since_last: 24.0,
                    total_count: 100,
                },
            );
        }
        let report = engine.train_all(0);
        assert!(
            report.schedule_trained,
            "应训练成功：{:?}",
            report.schedule_skip
        );
        assert!(engine.schedule_ready());
        assert!(dir.join("ml-schedule-model.json").exists());
        let feats = ScheduleFeatures {
            hour_hist: 0.5,
            weekday_hist: 0.5,
            weekend_hist: 0.2,
            hours_since_last: 24.0,
            total_count: 100,
        };
        let p = engine.predict_live_probability("r1", 0, 0, &feats).unwrap();
        assert!((0.0..=1.0).contains(&p), "概率越界：{p}");
    }

    #[test]
    fn live_soon_caps_at_one() {
        let dir = tmp_dir("soon");
        let engine = PredictionEngine::open(&dir, 0);
        for i in 0..12 {
            engine.record_room_went_live(
                "r1",
                i * 3_600_000,
                &ScheduleFeatures {
                    hour_hist: 0.5,
                    weekday_hist: 0.5,
                    weekend_hist: 0.2,
                    hours_since_last: 24.0,
                    total_count: 100,
                },
            );
        }
        engine.train_all(0);
        let hist = ScheduleHistograms {
            hour: [0.5; 24],
            weekday: [0.5; 24],
            weekend: [0.2; 24],
        };
        let soon = engine
            .predict_live_soon("r1", 0, 24, &hist, 24.0, 100)
            .unwrap();
        assert!(soon <= 1.0, "概率和必须封顶 1：{soon}");
    }

    #[test]
    fn samples_round_trip_through_disk() {
        let dir = tmp_dir("roundtrip");
        {
            let engine = PredictionEngine::open(&dir, 0);
            fill_cdn(&engine, 0);
            engine.store().flush().unwrap();
        }
        let engine = PredictionEngine::open(&dir, 0);
        assert_eq!(engine.store().cdn_count(), 60);
    }

    #[test]
    fn model_survives_a_restart() {
        let dir = tmp_dir("restart");
        {
            let engine = PredictionEngine::open(&dir, 0);
            fill_cdn(&engine, 0);
            assert!(engine.train_all(0).cdn_trained);
        }
        let engine = PredictionEngine::open(&dir, 0);
        assert!(engine.cdn_ready(), "重启后模型应自动读回");
        let hosts = vec!["a.cdn".to_string(), "b.cdn".to_string()];
        assert_eq!(engine.select_best_cdn(&hosts, 0).unwrap(), "a.cdn");
    }

    #[test]
    fn ring_buffer_drops_the_oldest() {
        let mut ring: Ring<u32> = Ring::new(3, 100);
        ring.push(1);
        ring.push(2);
        ring.push(3);
        ring.push(4);
        assert_eq!(ring.items, vec![2, 3, 4]);
    }

    #[test]
    fn persist_fires_on_the_dirty_threshold() {
        let mut ring: Ring<u32> = Ring::new(10, 2);
        assert!(!ring.push(1));
        assert!(ring.push(2));
        assert!(!ring.push(3));
        assert!(ring.push(4));
    }

    #[test]
    fn old_samples_are_pruned() {
        let engine = PredictionEngine::open(tmp_dir("prune"), 0);
        engine.store().record_cdn(CdnSample {
            ts: 0,
            host: "a".into(),
            duration_ms: 1.0,
            hour: 0,
            dow: 0,
            is_weekend: 0,
            recent_avg: 0.0,
            recent_std: 0.0,
            failures: 0,
            probe_ms: 0.0,
            global_ewma: 0.0,
            hour_ewma: 0.0,
            success_rate: 1.0,
        });
        assert_eq!(engine.store().cdn_count(), 1);
        let removed = engine.store().prune_old(MAX_SAMPLE_AGE_MS + 1);
        assert_eq!(removed, 1);
        assert_eq!(engine.store().cdn_count(), 0);
    }

    #[test]
    fn corrupt_jsonl_lines_are_skipped() {
        let dir = tmp_dir("corrupt");
        std::fs::write(
            dir.join("ml-cdn-samples.jsonl"),
            "{\"broken\":true}\n{\"ts\":1,\"host\":\"a\",\"duration_ms\":1.0,\"hour\":0,\"dow\":0,\"is_weekend\":0,\"recent_avg\":0.0,\"recent_std\":0.0,\"failures\":0,\"probe_ms\":0.0,\"global_ewma\":0.0,\"hour_ewma\":0.0,\"success_rate\":1.0}\n",
        )
        .unwrap();
        let store = SampleStore::new(&dir);
        store.load().unwrap();
        // 坏行被跳过，好行保留。
        assert_eq!(store.cdn_count(), 1);
    }

    #[test]
    fn feature_names_match_vector_length() {
        assert_eq!(CDN_FEATURE_NAMES.len(), 11);
        assert_eq!(SCHEDULE_FEATURE_NAMES.len(), 9);
        let cdn = CdnSample {
            ts: 0,
            host: "a".into(),
            duration_ms: 1.0,
            hour: 0,
            dow: 0,
            is_weekend: 0,
            recent_avg: 0.0,
            recent_std: 0.0,
            failures: 0,
            probe_ms: 0.0,
            global_ewma: 0.0,
            hour_ewma: 0.0,
            success_rate: 1.0,
        };
        assert_eq!(cdn.features().len(), CDN_FEATURE_NAMES.len());
        let sched = ScheduleSample {
            ts: 0,
            room_id: "r".into(),
            hour: 0,
            dow: 0,
            is_weekend: 0,
            hour_hist: 0.0,
            weekday_hist: 0.0,
            weekend_hist: 0.0,
            hours_since_last: 48.0,
            total_count: 0,
            went_live: 0,
        };
        assert_eq!(sched.features().len(), SCHEDULE_FEATURE_NAMES.len());
    }

    #[test]
    fn hashes_are_stable_and_bounded() {
        for name in ["a.cdn", "b.cdn", "https://example.com/x"] {
            let h = host_hash(name);
            assert!((0.0..f64::from(FEATURE_HASH_MOD)).contains(&h));
            assert_eq!(h, host_hash(name), "哈希必须稳定");
        }
        // 同值映射到同一特征（确定性），不同值大概率不同。
        assert_eq!(room_hash("r1"), room_hash("r1"));
        assert_ne!(room_hash("r1"), room_hash("r2"));
    }

    #[test]
    fn failure_samples_use_a_penalty_duration() {
        let engine = PredictionEngine::open(tmp_dir("failure"), 0);
        engine.record_cdn_failure(
            "a.cdn",
            0,
            &CdnFeatures {
                failures: 2,
                ..feats(200.0)
            },
        );
        let samples = engine.store().cdn_snapshot();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].duration_ms, 200.0 * FAILURE_PENALTY_FACTOR);
        // 无历史时用默认惩罚值。
        engine.record_cdn_failure("b.cdn", 0, &feats(0.0));
        let samples = engine.store().cdn_snapshot();
        assert_eq!(samples[1].duration_ms, FAILURE_DEFAULT_MS);
    }

    #[test]
    fn hours_since_last_is_clamped() {
        let engine = PredictionEngine::open(tmp_dir("clamp"), 0);
        engine.record_room_went_live(
            "r1",
            0,
            &ScheduleFeatures {
                hour_hist: 0.1,
                weekday_hist: 0.1,
                weekend_hist: 0.1,
                hours_since_last: 99_999.0,
                total_count: 1,
            },
        );
        let samples = engine.store().schedule_snapshot();
        for s in &samples {
            assert!(s.hours_since_last <= MAX_HOURS_SINCE_LAST);
        }
    }

    #[test]
    fn clear_removes_memory_and_files() {
        let dir = tmp_dir("clear");
        let engine = PredictionEngine::open(&dir, 0);
        fill_cdn(&engine, 0);
        engine.store().flush().unwrap();
        assert!(dir.join("ml-cdn-samples.jsonl").exists());
        engine.store().clear(true);
        assert_eq!(engine.store().cdn_count(), 0);
        assert!(!dir.join("ml-cdn-samples.jsonl").exists());
    }

    #[test]
    fn reset_models_keeps_samples() {
        let dir = tmp_dir("reset");
        let engine = PredictionEngine::open(&dir, 0);
        fill_cdn(&engine, 0);
        engine.train_all(0);
        assert!(engine.cdn_ready());
        engine.reset_models();
        assert!(!engine.cdn_ready());
        assert!(engine.store().cdn_count() > 0, "重置模型不应动样本");
    }
}
