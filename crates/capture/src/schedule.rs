//! 自适应探测间隔（`docs/2-分层设计/15-L6编排层.md` §11 冷却曲线 CGF + §11.4 平台谱系，台账 O-5/O-7）。
//!
//! # 为什么需要「主播越久不播，探测越稀」
//!
//! 一个 500 房间的列表里，任意时刻在播的可能只有 30 个。剩下 470 个按固定间隔探测，
//! 99% 的请求拿回「没播」——它们既花预算又抬高风控分。而**什么时候会播是可以学的**：
//! 历史在线规律（7×48 的半小时间隔活跃度矩阵）告诉你「这个主播周日下午常播、
//! 凌晨基本不播」，于是凌晨把探测间隔从 60s 拉到 200s，一次省掉 2/3 的无效请求。
//!
//! # 平方根曲线而不是线性
//!
//! `interval = max - (max - base) × √(a / 0.8)`
//!
//! 平方根让曲线在 `a` 接近 0 时**陡**、接近 0.8 时**平**：活跃度 0.05 就已经把间隔
//! 拉到 165s（低活跃时段几乎没有信息量，不值得多探），而 0.79 只拉到 61s（临界
//! 时段必须贴着 base 探，否则会错过开播）。线性插值在 0.4 就给 130s，把「可能
//! 马上要播」的时段也一起拖慢了。
//!
//! # 无数据时不节流
//!
//! 没有 schedule 时返回 `base_secs`——不知道规律就按用户配置的间隔探，**绝不因为
//! 「没有数据」而拉长间隔**，那等于对新加的房间静默降低服务质量。

use std::collections::BTreeMap;

/// 低活跃时段允许的最大探测间隔（秒，15§11 的 `SCHEDULE_MAX_SECS`）。
pub const SCHEDULE_MAX_SECS: u64 = 200;

/// 活跃度阈值：达到即不节流（直接用 base）。
pub const SCHEDULE_ACTIVE_THRESHOLD: f64 = 0.8;

/// schedule 矩阵每天时段数（30 分钟一个 → 48）。
pub const SCHEDULE_BUCKETS_PER_DAY: usize = 48;

/// schedule 矩阵天数（周日=0 … 周六=6）。
pub const SCHEDULE_DAYS: usize = 7;

/// 在线规律矩阵（7×48 活跃度，值域 [0,1]）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScheduleMatrix {
    rows: Vec<Vec<f32>>,
}

impl ScheduleMatrix {
    /// 从原始二维数组构造：必须恰好 7 行；每行截断/补零到 48 个时段。
    ///
    /// 行数不对就返回 `None` 而不是「尽量修」——7 行是协议约定（周日起），
    /// 少一行说明数据源变了或响应被截断，按猜的位置取活跃度会系统性错位。
    pub fn from_rows(raw: Vec<Vec<f32>>) -> Option<Self> {
        if raw.len() != SCHEDULE_DAYS {
            return None;
        }
        let rows = raw
            .into_iter()
            .map(|mut row| {
                row.resize(SCHEDULE_BUCKETS_PER_DAY, 0.0);
                row.truncate(SCHEDULE_BUCKETS_PER_DAY);
                row
            })
            .collect();
        Some(Self { rows })
    }

    /// 取某个时段活跃度；越界返回 `None`（由调用方决定兜底值）。
    pub fn activity(&self, day: usize, bucket: usize) -> Option<f32> {
        self.rows.get(day)?.get(bucket).copied()
    }

    /// 行数（诊断用）。
    pub fn days(&self) -> usize {
        self.rows.len()
    }

    /// 是否为空矩阵。
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// 本地时间的「星期 + 半小时间隔」坐标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeSlot {
    /// 0 = 周日 … 6 = 周六（CGF 约定，**不是** `chrono` 的 Mon=0）。
    pub day: usize,
    /// 0..47。
    pub bucket: usize,
}

impl TimeSlot {
    /// 从「周日起算的星期序号 + 时 + 分」构造。
    pub fn new(day_from_sunday: usize, hour: u32, minute: u32) -> Self {
        let day = day_from_sunday % SCHEDULE_DAYS;
        let bucket = ((hour * 2 + minute / 30) as usize).min(SCHEDULE_BUCKETS_PER_DAY - 1);
        Self { day, bucket }
    }

    /// 从 Unix 毫秒 + 时区偏移（秒）构造。
    ///
    /// **时区必须显式传**：容器里 `TZ` 常是 UTC，直接取本地时间会让「周日下午的
    /// 活跃时段」落到周一凌晨，节流方向完全反了。
    pub fn from_epoch_ms(ms: i64, tz_offset_secs: i32) -> Self {
        let local_ms = ms + i64::from(tz_offset_secs) * 1000;
        let secs = local_ms.div_euclid(1000);
        let days = secs.div_euclid(86_400);
        let secs_of_day = secs.rem_euclid(86_400);
        let hour = (secs_of_day / 3600) as u32;
        let minute = ((secs_of_day % 3600) / 60) as u32;
        // 1970-01-01 是周四（周日=0 体系里是 4）
        let day = ((days + 4).rem_euclid(7)) as usize;
        Self::new(day, hour, minute)
    }

    /// 距离本半小时时段结束还有多少秒（用于把探测对齐到时段边界）。
    ///
    /// `minute_in_hour` 是当前小时内的分钟数（0..59）。时段边界 = :00 与 :30。
    pub fn secs_until_next_bucket(&self, minute_in_hour: u32) -> u32 {
        let minute = minute_in_hour.min(59);
        let into = minute % 30; // 距本段起点多少分钟
        ((30 - into) * 60).max(1)
    }
}

/// 按活跃度算自适应探测间隔（秒）。
///
/// `activity >= 0.8` → `base_secs`；否则
/// `max - (max - base) × √(a / 0.8)`，结果向上取整并钳在 `[base, max]`。
///
/// **向上取整**而不是四舍五入：宁可少探一次，也不要多探——多探的代价是风控，
/// 少探一次最多晚 1 秒发现开播。
pub fn schedule_poll_interval(activity: Option<f64>, base_secs: u64, max_secs: u64) -> u64 {
    let base = base_secs.max(1);
    let max = max_secs.max(base);
    let Some(a) = activity else {
        return base;
    };
    if !a.is_finite() || a >= SCHEDULE_ACTIVE_THRESHOLD {
        return base;
    }
    let a = a.max(0.0);
    let t = (a / SCHEDULE_ACTIVE_THRESHOLD).sqrt();
    let interval = max as f64 - (max as f64 - base as f64) * t;
    let rounded = interval.ceil();
    (rounded as u64).clamp(base, max)
}

/// 带矩阵的便捷入口：取时段活跃度再算间隔。
pub fn poll_interval_for(
    schedule: Option<&ScheduleMatrix>,
    slot: TimeSlot,
    base_secs: u64,
    max_secs: u64,
) -> u64 {
    let activity = schedule
        .and_then(|m| m.activity(slot.day, slot.bucket))
        .map(f64::from);
    schedule_poll_interval(activity, base_secs, max_secs)
}

/// 冷却状态（O-7）：连续失败 → 拉长间隔；成功 → 复位。
///
/// 与 [`crate::actor::BackoffLadder`] 的分工：阶梯管**同一房间连续失败**的指数退避
/// （1s→30s），本结构管**探测节奏**（该房间下一轮什么时候再探）。两者叠加，
/// 实际等待取较大者——失败退避不该比正常轮询还快。
#[derive(Debug, Clone, Default)]
pub struct CoolDown {
    consecutive_failures: u32,
    last_failure_ms: Option<i64>,
    /// 假阴性计数：探测说「没播」但随后从别处得知在播。
    false_negatives: u32,
    /// 探测成功次数（假阴性率的分母之一）。
    successes: u32,
    /// 最近若干次探测的成败窗口（1=失败，0=成功），用于「高错误率降载」。
    ///
    /// 对齐 girlscam `ErrWindow`：某房间近期探测频繁出错（网络抖动、平台风控、
    /// 代理不稳）时，一直用常规间隔去打等于持续撞墙，会把整条探测链路拖慢。
    /// 判定「近期错误率高」就把间隔临时抬到 ERROR_WINDOW_INTERVAL_SECS（300s 级），
    /// 经过一段平静期、成功率回落后自然解除。
    recent: std::collections::VecDeque<u8>,
    /// 上一次进入高错误率降载时的探测序号，用于避免每轮都抖动重算。
    degraded: bool,
}

/// 高错误率降载的观察窗口长度（最近多少次探测）。
pub const ERR_WINDOW_LEN: usize = 10;
/// 窗口内失败达到这个数即视为「高错误率」，需要降载。
pub const ERR_WINDOW_THRESHOLD: usize = 5;
/// 降载后的探测间隔基数（秒），对齐 girlscam ERR_BACKOFF 300s 量级。
pub const ERR_WINDOW_INTERVAL_SECS: u64 = 300;
/// 降载间隔的抖动幅度（秒，0~该值），避免多房间同一秒齐探。
pub const ERR_WINDOW_JITTER_SECS: u64 = 60;

impl CoolDown {
    /// 新实例。
    pub fn new() -> Self {
        Self::default()
    }

    /// 连续失败次数。
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// 假阴性次数。
    pub fn false_negatives(&self) -> u32 {
        self.false_negatives
    }

    /// 上次失败时刻（墙钟毫秒）。
    pub fn last_failure_ms(&self) -> Option<i64> {
        self.last_failure_ms
    }

    /// 记录一次成功（探测到了确定状态）。
    pub fn on_success(&mut self) {
        self.consecutive_failures = 0;
        self.last_failure_ms = None;
        self.successes = self.successes.saturating_add(1);
        self.push_window(0);
    }

    /// 记录一次失败（网络/解析错误，不是「没播」）。
    pub fn on_failure(&mut self, now_ms: i64) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_failure_ms = Some(now_ms);
        self.push_window(1);
    }

    /// 把一个成败样本压入最近窗口并刷新 `degraded` 标志。
    fn push_window(&mut self, fail: u8) {
        self.recent.push_back(fail);
        while self.recent.len() > ERR_WINDOW_LEN {
            self.recent.pop_front();
        }
        let fails = self.recent.iter().filter(|&&v| v == 1).count();
        self.degraded = fails >= ERR_WINDOW_THRESHOLD;
    }

    /// 近期是否处于「高错误率」降载态（最近 ERR_WINDOW_LEN 次探测失败数
    /// ≥ ERR_WINDOW_THRESHOLD）。对齐 girlscam `ErrWindow::high()`。
    pub fn high_error_rate(&self) -> bool {
        self.degraded
    }

    /// 若处于高错误率降载态，返回建议的探测间隔（秒，含稳定抖动）；否则 `None`。
    ///
    /// 抖动用房间自身种子（失败次数 + 上次失败时刻），同一房间同一轮稳定，
    /// 不引入 run-to-run 随机，方便复现与测试。
    pub fn degraded_interval_secs(&self) -> Option<u64> {
        if !self.degraded {
            return None;
        }
        let jitter = self.seed() % (ERR_WINDOW_JITTER_SECS + 1);
        Some(ERR_WINDOW_INTERVAL_SECS.saturating_add(jitter))
    }

    /// 记录一次假阴性（在线却没探到）。
    ///
    /// **只统计不惩罚**：假阴性的成因多在平台侧（风控返回空数据、状态接口滞后），
    /// 对房间本身加重退避只会让「本来就难探的房间」更难探到。它用于**监控告警**：
    /// 某平台假阴性率突然升高 = 适配器可能失效了。
    pub fn on_false_negative(&mut self) {
        self.false_negatives = self.false_negatives.saturating_add(1);
    }

    /// 假阴性率 = 假阴性 / (假阴性 + 成功)，无样本时 `None`。
    ///
    /// 分母带上成功次数：只算「假阴性 / 假阴性」恒为 1，看不出改善。这个指标
    /// 的用途是**平台级健康度告警**——某平台该值突然从 2% 跳到 40%，说明适配器
    /// 或平台接口变了，而不是这些房间都在同一时刻下播。
    pub fn false_negative_rate(&self) -> Option<f64> {
        let total = u64::from(self.false_negatives) + u64::from(self.successes);
        if total == 0 {
            return None;
        }
        Some(f64::from(self.false_negatives) / total as f64)
    }

    /// 成功次数。
    pub fn successes(&self) -> u32 {
        self.successes
    }

    /// 复位（配置变更/房间重新武装）。
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// 本房间下一轮探测的实际间隔（秒）：自适应间隔与失败退避取较大者。
    pub fn next_interval_secs(
        &self,
        adaptive_secs: u64,
        ladder: &crate::actor::BackoffLadder,
    ) -> u64 {
        if self.consecutive_failures == 0 {
            return adaptive_secs.max(1);
        }
        let backoff_ms = ladder.delay_ms(self.consecutive_failures, self.seed());
        let backoff_secs = backoff_ms.div_ceil(1000);
        adaptive_secs.max(backoff_secs).max(1)
    }

    /// 抖动种子（用失败次数与上次失败时刻，同一房间同一轮稳定）。
    fn seed(&self) -> u64 {
        self.last_failure_ms.unwrap_or(0) as u64 ^ u64::from(self.consecutive_failures) << 32
    }
}

/// 平台谱系（15§11.4）：域 → 平台清单。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lineage {
    /// FSW 域（正规直播）。
    Fsw,
    /// NSFW 域（成人直播）。
    Nsfw,
    /// 私有协议（bigo TCP/UDP 直取）。
    PrivateProtocol,
}

impl Lineage {
    /// 字符串形式。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fsw => "fsw",
            Self::Nsfw => "nsfw",
            Self::PrivateProtocol => "private",
        }
    }

    /// 全部变体。
    pub fn all() -> [Self; 3] {
        [Self::Fsw, Self::Nsfw, Self::PrivateProtocol]
    }
}

/// FSW 域平台清单（15§11.4）。
pub const FSW_PLATFORMS: [&str; 9] = [
    "twitch", "youtube", "huya", "douyu", "bilibili", "chzzk", "soop", "tiktok", "kuaishou",
];

/// NSFW 域平台清单（15§11.4）。
pub const NSFW_PLATFORMS: [&str; 9] = [
    "stripchat",
    "bongacams",
    "chaturbate",
    "camsoda",
    "cam4",
    "streamate",
    "manyvids",
    "flirt4free",
    "xlovecam",
];

/// 私有协议平台清单（15§11.4，bigo TCP/UDP 直取）。
pub const PRIVATE_PLATFORMS: [&str; 1] = ["bigo"];

/// 查平台所属谱系；未知平台返回 `None`（**不猜**）。
pub fn lineage_of(platform: &str) -> Option<Lineage> {
    let p = platform.trim().to_ascii_lowercase();
    if FSW_PLATFORMS.contains(&p.as_str()) {
        return Some(Lineage::Fsw);
    }
    if NSFW_PLATFORMS.contains(&p.as_str()) {
        return Some(Lineage::Nsfw);
    }
    if PRIVATE_PLATFORMS.contains(&p.as_str()) {
        return Some(Lineage::PrivateProtocol);
    }
    None
}

/// 某谱系的全部平台。
pub fn platforms_of(lineage: Lineage) -> &'static [&'static str] {
    match lineage {
        Lineage::Fsw => &FSW_PLATFORMS,
        Lineage::Nsfw => &NSFW_PLATFORMS,
        Lineage::PrivateProtocol => &PRIVATE_PLATFORMS,
    }
}

/// 按谱系分组统计（诊断/`/api/platforms` 用）。
pub fn group_by_lineage<'a, I>(platforms: I) -> BTreeMap<Lineage, Vec<String>>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut out: BTreeMap<Lineage, Vec<String>> = BTreeMap::new();
    let mut unknown = Vec::new();
    for p in platforms {
        match lineage_of(p) {
            Some(l) => out.entry(l).or_default().push(p.to_string()),
            None => unknown.push(p.to_string()),
        }
    }
    if !unknown.is_empty() {
        // 未知平台单列一组：静默丢弃会让「新平台没登记谱系」这件事永远看不到
        out.entry(Lineage::Fsw).or_default().extend(unknown);
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::actor::BackoffLadder;

    #[test]
    fn matrix_requires_exactly_seven_rows() {
        assert!(ScheduleMatrix::from_rows(vec![vec![0.0; 48]; 6]).is_none());
        assert!(ScheduleMatrix::from_rows(vec![vec![0.0; 48]; 8]).is_none());
        assert!(ScheduleMatrix::from_rows(vec![vec![0.0; 48]; 7]).is_some());
    }

    #[test]
    fn matrix_rows_are_resized_to_48() {
        let m = ScheduleMatrix::from_rows(vec![vec![0.5; 10]; 7]).unwrap();
        assert_eq!(m.activity(0, 9), Some(0.5));
        assert_eq!(m.activity(0, 47), Some(0.0));
        assert_eq!(m.days(), 7);
    }

    #[test]
    fn matrix_out_of_range_is_none() {
        let m = ScheduleMatrix::from_rows(vec![vec![0.5; 48]; 7]).unwrap();
        assert!(m.activity(7, 0).is_none());
        assert!(m.activity(0, 48).is_none());
    }

    #[test]
    fn active_slot_uses_base_interval() {
        assert_eq!(schedule_poll_interval(Some(0.8), 60, 200), 60);
        assert_eq!(schedule_poll_interval(Some(0.95), 60, 200), 60);
        assert_eq!(schedule_poll_interval(Some(1.0), 60, 200), 60);
    }

    #[test]
    fn no_data_never_throttles() {
        assert_eq!(schedule_poll_interval(None, 60, 200), 60);
    }

    #[test]
    fn zero_activity_reaches_max() {
        assert_eq!(schedule_poll_interval(Some(0.0), 60, 200), 200);
    }

    #[test]
    fn curve_matches_documented_table() {
        // 文档表：base=60, max=200
        // a=0.05 → 165；0.20 → 130；0.40 → 101；0.60 → 79；0.79 → 61
        let cases = [
            (0.05, 165u64),
            (0.20, 130),
            (0.40, 101),
            (0.60, 79),
            (0.79, 61),
        ];
        for (a, expected) in cases {
            let got = schedule_poll_interval(Some(a), 60, 200);
            assert!(
                got.abs_diff(expected) <= 1,
                "活跃度 {a} 期望约 {expected}s，实得 {got}s"
            );
        }
    }

    #[test]
    fn curve_is_monotonic_decreasing() {
        let mut prev = u64::MAX;
        for i in 0..=80 {
            let a = f64::from(i) / 100.0;
            let v = schedule_poll_interval(Some(a), 60, 200);
            assert!(v <= prev, "曲线在 a={a} 处回升（{prev} → {v}）");
            prev = v;
        }
    }

    #[test]
    fn interval_never_exceeds_max_or_drops_below_base() {
        for i in 0..=100 {
            let a = f64::from(i) / 100.0;
            let v = schedule_poll_interval(Some(a), 30, 120);
            assert!((30..=120).contains(&v), "a={a} 得到 {v}，越界");
        }
    }

    #[test]
    fn max_below_base_is_clamped() {
        // 用户把 max 配得比 base 还小：按 base 走，不能让节流把间隔压到 base 以下
        assert_eq!(schedule_poll_interval(Some(0.0), 100, 50), 100);
    }

    #[test]
    fn nan_activity_falls_back_to_base() {
        assert_eq!(schedule_poll_interval(Some(f64::NAN), 60, 200), 60);
        assert_eq!(schedule_poll_interval(Some(f64::INFINITY), 60, 200), 60);
    }

    #[test]
    fn negative_activity_is_treated_as_zero() {
        assert_eq!(schedule_poll_interval(Some(-1.0), 60, 200), 200);
    }

    #[test]
    fn time_slot_bucket_arithmetic() {
        assert_eq!(TimeSlot::new(0, 0, 0).bucket, 0);
        assert_eq!(TimeSlot::new(0, 0, 29).bucket, 0);
        assert_eq!(TimeSlot::new(0, 0, 30).bucket, 1);
        assert_eq!(TimeSlot::new(0, 23, 59).bucket, 47);
    }

    #[test]
    fn time_slot_from_epoch_matches_known_date() {
        // 2024-01-01 00:00:00 UTC 是周一 → 周日起算 = 1
        let slot = TimeSlot::from_epoch_ms(1_704_067_200_000, 0);
        assert_eq!(slot.day, 1);
        assert_eq!(slot.bucket, 0);
    }

    #[test]
    fn time_slot_respects_timezone_offset() {
        // 同一时刻：UTC 周一 00:00 vs UTC+8 周一 08:00
        let utc = TimeSlot::from_epoch_ms(1_704_067_200_000, 0);
        let cst = TimeSlot::from_epoch_ms(1_704_067_200_000, 8 * 3600);
        assert_eq!(utc.day, cst.day);
        assert_eq!(utc.bucket, 0);
        assert_eq!(cst.bucket, 16); // 8:00 → 16 个半小时
    }

    #[test]
    fn timezone_offset_can_shift_the_day() {
        // UTC 周日 20:00 → UTC+8 是周一 04:00
        let sunday_2000_utc = 1_704_067_200_000 + 6 * 86_400_000 + 20 * 3_600_000;
        let utc = TimeSlot::from_epoch_ms(sunday_2000_utc, 0);
        let cst = TimeSlot::from_epoch_ms(sunday_2000_utc, 8 * 3600);
        assert_eq!(utc.day, 0);
        assert_eq!(cst.day, 1);
    }

    #[test]
    fn poll_interval_for_uses_matrix() {
        let mut rows = vec![vec![0.0f32; 48]; 7];
        rows[0][0] = 0.9; // 周日 00:00 极活跃
        let m = ScheduleMatrix::from_rows(rows).unwrap();
        assert_eq!(
            poll_interval_for(Some(&m), TimeSlot::new(0, 0, 0), 60, 200),
            60
        );
        assert_eq!(
            poll_interval_for(Some(&m), TimeSlot::new(0, 12, 0), 60, 200),
            200
        );
    }

    #[test]
    fn cooldown_backoff_wins_over_adaptive() {
        let ladder = BackoffLadder::default();
        let mut c = CoolDown::new();
        assert_eq!(c.next_interval_secs(60, &ladder), 60);
        for _ in 0..4 {
            c.on_failure(1_000);
        }
        // 4 次失败 → 阶梯第 4 档 8000ms = 8s，仍小于 60s 的自适应间隔
        assert_eq!(c.next_interval_secs(60, &ladder), 60);
        for _ in 0..4 {
            c.on_failure(2_000);
        }
        // 8 次失败 → 钳到末档 30s，仍小于 60
        assert_eq!(c.next_interval_secs(60, &ladder), 60);
        // 自适应间隔很小（活跃时段 base=5s）时，退避必须赢
        assert!(c.next_interval_secs(5, &ladder) >= 30);
    }

    #[test]
    fn high_error_rate_degrades_then_recovers() {
        let mut c = CoolDown::new();
        assert!(!c.high_error_rate());
        assert!(c.degraded_interval_secs().is_none());
        // 窗口内 5 次失败 → 触发高错误率降载。
        for i in 0..5 {
            c.on_failure(1_000 + i);
        }
        assert!(c.high_error_rate(), "5/10 失败应触发降载");
        let d = c.degraded_interval_secs().expect("降载态应给出间隔");
        assert!(
            (ERR_WINDOW_INTERVAL_SECS..=ERR_WINDOW_INTERVAL_SECS + ERR_WINDOW_JITTER_SECS)
                .contains(&d),
            "降载间隔应在 300~360s，实际 {d}"
        );
        // 成功样本把窗口里的失败顶出去，错误率回落 → 解除降载。
        for _ in 0..ERR_WINDOW_LEN {
            c.on_success();
        }
        assert!(!c.high_error_rate(), "成功恢复后应解除降载");
        assert!(c.degraded_interval_secs().is_none());
    }

    #[test]
    fn success_resets_cooldown() {
        let ladder = BackoffLadder::default();
        let mut c = CoolDown::new();
        c.on_failure(1_000);
        c.on_failure(2_000);
        assert_eq!(c.consecutive_failures(), 2);
        c.on_success();
        assert_eq!(c.consecutive_failures(), 0);
        assert!(c.last_failure_ms().is_none());
        assert_eq!(c.next_interval_secs(60, &ladder), 60);
    }

    #[test]
    fn false_negatives_do_not_penalise_interval() {
        let ladder = BackoffLadder::default();
        let mut c = CoolDown::new();
        for _ in 0..10 {
            c.on_false_negative();
        }
        assert_eq!(c.false_negatives(), 10);
        // 假阴性不产生退避
        assert_eq!(c.consecutive_failures(), 0);
        assert_eq!(c.next_interval_secs(60, &ladder), 60);
    }

    #[test]
    fn false_negative_rate_uses_successes_as_denominator() {
        let mut c = CoolDown::new();
        assert!(c.false_negative_rate().is_none());
        for _ in 0..8 {
            c.on_success();
        }
        c.on_false_negative();
        c.on_false_negative();
        // 2 / (2 + 8) = 0.2
        let r = c.false_negative_rate().unwrap();
        assert!((r - 0.2).abs() < 1e-9, "实得 {r}");
    }

    #[test]
    fn reset_clears_everything() {
        let mut c = CoolDown::new();
        c.on_failure(1_000);
        c.on_false_negative();
        c.reset();
        assert_eq!(c.consecutive_failures(), 0);
        assert_eq!(c.false_negatives(), 0);
        assert_eq!(c.successes(), 0);
    }

    #[test]
    fn lineage_lists_match_doc() {
        assert_eq!(FSW_PLATFORMS.len(), 9);
        assert_eq!(NSFW_PLATFORMS.len(), 9);
        assert_eq!(PRIVATE_PLATFORMS.len(), 1);
        assert!(FSW_PLATFORMS.contains(&"twitch"));
        assert!(FSW_PLATFORMS.contains(&"bilibili"));
        assert!(NSFW_PLATFORMS.contains(&"stripchat"));
        assert!(NSFW_PLATFORMS.contains(&"chaturbate"));
        assert_eq!(PRIVATE_PLATFORMS[0], "bigo");
    }

    #[test]
    fn lineage_lookup_is_case_insensitive() {
        assert_eq!(lineage_of("Twitch"), Some(Lineage::Fsw));
        assert_eq!(lineage_of("STRIPCHAT"), Some(Lineage::Nsfw));
        assert_eq!(lineage_of(" bigo "), Some(Lineage::PrivateProtocol));
    }

    #[test]
    fn unknown_platform_has_no_lineage() {
        assert_eq!(lineage_of("douyin"), None);
        assert_eq!(lineage_of(""), None);
    }

    #[test]
    fn group_by_lineage_separates_domains() {
        let g = group_by_lineage(["twitch", "stripchat", "bigo", "twitch"]);
        assert_eq!(g[&Lineage::Fsw], vec!["twitch", "twitch"]);
        assert_eq!(g[&Lineage::Nsfw], vec!["stripchat"]);
        assert_eq!(g[&Lineage::PrivateProtocol], vec!["bigo"]);
    }

    #[test]
    fn platforms_of_returns_full_list() {
        assert_eq!(platforms_of(Lineage::Fsw).len(), 9);
        assert_eq!(platforms_of(Lineage::Nsfw).len(), 9);
    }

    #[test]
    fn secs_until_next_bucket_is_positive() {
        let slot = TimeSlot::new(0, 10, 15);
        // 10:15 → 距 10:30 还有 15 分钟 = 900 秒
        assert_eq!(slot.secs_until_next_bucket(15), 900);
        // 10:00 → 距 10:30 还有 1800 秒
        assert_eq!(slot.secs_until_next_bucket(0), 1800);
        // 10:29 → 60 秒
        assert_eq!(slot.secs_until_next_bucket(29), 60);
    }
}
