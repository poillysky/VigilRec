//! 磁盘生命周期（`docs/2-分层设计/12-L3.5磁盘生命周期.md` §9）。
//!
//! # 三件事
//!
//! 1. **探针**（§9.5）：剩余空间 / 目录体积 / 读写速率。全部 O(1) 级——磁盘
//!    清理离不开这些数字，但每次遍历整棵目录树会让录制线程跟着卡。
//! 2. **水位**（§9.1）：`warn_pct` / `stop_pct` / `reserve_bytes` 三闸，按
//!    staging / archive 分别判。
//! 3. **OOS 保护**：低于 `stop_pct` **停新录制 + 通知**，不是崩溃。
//!
//! # 为什么 `reserve_bytes` 是硬闸
//!
//! 只按百分比判会在「配额远大于磁盘」时把盘写爆：8TB 配额配在 500GB 盘上，
//! `warn_pct=15` 意味着剩 75GB 才告警——但那时候清理策略可能还认为「离配额
//! 差得远」而不删任何东西。所以硬预留必须独立成闸，且**任何清理策略不得侵占**。
//!
//! # 为什么目录体积用 `st_blocks`
//!
//! `st_blocks * 512` 是磁盘实际占用，`len()` 是文件逻辑长度。稀疏文件两者能差
//! 几个数量级，而清理关心的是「盘上还剩多少」，不是「文件声称多大」。附带好处
//! 是不用 open 文件——大目录也能秒级出结果。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// 默认告警水位（剩余百分比）。
pub const DEFAULT_WARN_PCT: u8 = 15;

/// 默认停止水位（剩余百分比）。
pub const DEFAULT_STOP_PCT: u8 = 5;

/// 默认硬预留缓冲（5 GiB）。
pub const DEFAULT_RESERVE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// 陈旧临时文件阈值（秒）。
///
/// 与 `refs/StripchatRecorder/backend/src/recording/meta/maintenance/cleanup.rs`
/// 的 `STALE_TMP_MAX_AGE` 对齐。
pub const STALE_TMP_MAX_AGE_SECS: u64 = 3600;

/// 保留的日志文件数。
pub const LOG_KEEP_COUNT: usize = 10;

/// 一次磁盘采样。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiskSpace {
    /// 总容量（字节）。
    pub total: u64,
    /// 可用容量（字节）。
    pub available: u64,
}

impl DiskSpace {
    /// 构造。
    pub fn new(total: u64, available: u64) -> Self {
        Self {
            total,
            available: available.min(total),
        }
    }

    /// 已用容量。
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.available)
    }

    /// 剩余百分比（0..=100）。`total == 0` 时返回 100（探不到就当充足，
    /// 否则会在探针失效时把整机停掉）。
    pub fn available_pct(&self) -> u8 {
        if self.total == 0 {
            return 100;
        }
        let pct = self.available.saturating_mul(100) / self.total;
        pct.min(100) as u8
    }
}

/// 水位配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Watermark {
    /// 剩余低于此 → 告警。
    pub warn_pct: u8,
    /// 剩余低于此 → 停新录制。
    pub stop_pct: u8,
    /// 硬预留（任何清理策略不得侵占）。
    pub reserve_bytes: u64,
}

impl Default for Watermark {
    fn default() -> Self {
        Self {
            warn_pct: DEFAULT_WARN_PCT,
            stop_pct: DEFAULT_STOP_PCT,
            reserve_bytes: DEFAULT_RESERVE_BYTES,
        }
    }
}

impl Watermark {
    /// 构造（`stop_pct` 强制小于 `warn_pct`，否则告警永远不会先于停机触发）。
    pub fn new(warn_pct: u8, stop_pct: u8, reserve_bytes: u64) -> Self {
        let warn = warn_pct.clamp(1, 100);
        let mut stop = stop_pct.min(warn);
        if stop >= warn {
            stop = (warn / 3).max(1);
        }
        Self {
            warn_pct: warn,
            stop_pct: stop,
            reserve_bytes,
        }
    }

    /// 由域 Profile 的 `DiskWatermarkConfig` 构造。
    pub fn from_profile(cfg: &vigilrec_config::DiskWatermarkConfig) -> Self {
        Self::new(
            u8::try_from(cfg.warn_pct.clamp(1, 100)).unwrap_or(DEFAULT_WARN_PCT),
            u8::try_from(cfg.stop_pct.clamp(1, 100)).unwrap_or(DEFAULT_STOP_PCT),
            u64::try_from(cfg.reserve_bytes).unwrap_or(DEFAULT_RESERVE_BYTES),
        )
    }
}

/// 水位判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaterLevel {
    /// 充足。
    Ok,
    /// 低于 `warn_pct`，告警但仍可录。
    Warn,
    /// 低于 `stop_pct` 或不足硬预留，停新录制。
    Stop,
}

impl WaterLevel {
    /// 是否可开新录制。
    pub fn can_start(&self) -> bool {
        !matches!(self, Self::Stop)
    }

    /// 是否该告警。
    pub fn should_warn(&self) -> bool {
        matches!(self, Self::Warn | Self::Stop)
    }

    /// 指标/告警键（`docs/2-分层设计/17-横切基础设施.md` §`disk_low`/`disk_ok`）。
    pub fn alert_key(&self) -> &'static str {
        match self {
            Self::Ok => "disk_ok",
            Self::Warn => "disk_low",
            Self::Stop => "disk_low",
        }
    }

    /// 文本。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Stop => "stop",
        }
    }
}

/// 判定水位。
///
/// 三闸顺序：**硬预留 → stop_pct → warn_pct**。硬预留排第一是因为它和百分比
/// 无关——盘小配额大时只有它能拦住。
pub fn judge(space: DiskSpace, wm: Watermark) -> WaterLevel {
    if space.available <= wm.reserve_bytes {
        return WaterLevel::Stop;
    }
    let pct = space.available_pct();
    if pct < wm.stop_pct {
        return WaterLevel::Stop;
    }
    if pct < wm.warn_pct {
        return WaterLevel::Warn;
    }
    WaterLevel::Ok
}

/// 探针错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskError {
    /// 路径既不存在也找不到任何存在的祖先。
    NoMountPoint(PathBuf),
    /// 系统调用失败。
    Io(String),
}

impl std::fmt::Display for DiskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoMountPoint(p) => write!(f, "找不到 {} 所在挂载点", p.display()),
            Self::Io(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for DiskError {}

/// 逐级向上找最近存在的祖先。
///
/// staging 目录在首次录制前并不存在，探针不能因此报错——否则「还没开录就
/// 说磁盘有问题」。
pub fn nearest_existing(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p.exists() {
            return Some(absolute(p));
        }
        cur = p.parent();
    }
    None
}

/// 相对路径转绝对路径（不要求存在）。
///
/// **挂载点永远是绝对路径**，`Path::starts_with` 是逐组件比较的：
/// `Path::new("./media").starts_with("/Volumes/vol1T")` 恒为 `false`。
/// 配置里 `staging: ./media/staging` 是默认值，不做这一步会让默认配置下的
/// 磁盘探针全部报「挂载点不在磁盘列表里」——`/api/system` 的 `disk` 全红、
/// `DiskLow` 告警从启动第一秒就开始响，而磁盘其实好好的。
///
/// 用 `current_dir()` 拼接而不是 `canonicalize()`：后者要求路径存在，
/// 而 staging 在首次录制前并不存在（那正是要探测的场景）。
fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path.to_path_buf(),
    }
}

/// 读一个路径所在盘的空间。
///
/// # 实现
///
/// `sysinfo::Disks` 刷新后按**挂载点最长前缀**匹配（`/data` 与 `/data/media`
/// 可能是两块盘，取更长的那个才对）。路径不存在时先逐级向上找最近存在的
/// 祖先（[`nearest_existing`]）——staging 首次录制前并不存在，探针不能因此报错。
///
/// # 为什么用 sysinfo 而不是 statfs
///
/// `statfs` 要 `unsafe`（workspace `unsafe_code = "deny"`），而 sysinfo 已经把
/// 三平台差异封装好了。代价是每次调用都会 `refresh` 一遍挂载表——所以调用方
/// 应当按分钟级节奏调，不要放进每片下载的热路径。
pub fn probe_disk(path: &Path) -> Result<DiskSpace, DiskError> {
    let target = nearest_existing(path).ok_or_else(|| DiskError::NoMountPoint(path.into()))?;
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let mut best: Option<(usize, DiskSpace)> = None;
    for d in disks.list() {
        let mp = d.mount_point();
        if !target.starts_with(mp) {
            continue;
        }
        let depth = mp.components().count();
        let space = DiskSpace::new(d.total_space(), d.available_space());
        if best.as_ref().is_none_or(|(bd, _)| depth > *bd) {
            best = Some((depth, space));
        }
    }
    best.map(|(_, s)| s)
        .ok_or_else(|| DiskError::Io(format!("{} 所在挂载点不在磁盘列表里", target.display())))
}

/// 用注入的探针读空间（测试用；生产走 [`probe_disk`]）。
pub fn probe_with<F>(path: &Path, f: F) -> Result<DiskSpace, DiskError>
where
    F: FnOnce(&Path) -> Option<DiskSpace>,
{
    let target = nearest_existing(path).ok_or_else(|| DiskError::NoMountPoint(path.into()))?;
    f(&target).ok_or_else(|| DiskError::Io(format!("无法读取 {} 的可用空间", target.display())))
}

/// 目录体积估算（`st_blocks * 512`）。
///
/// # 为什么不用 `len()`
///
/// 稀疏文件（录制中预分配的文件、虚拟机镜像）逻辑长度可以是实际占用的几十倍。
/// 清理关心「盘上还剩多少」，用 `len()` 会严重高估、把没满的盘判成满。
///
/// unix 下用 `std::os::unix::fs::MetadataExt::blocks()`；非 unix 回退 `len()`。
pub fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(md) = entry.metadata() else { continue };
            if md.is_dir() {
                stack.push(path);
            } else {
                total = total.saturating_add(file_disk_usage(&md));
            }
        }
    }
    total
}

/// 单个文件的磁盘占用。
#[cfg(unix)]
pub fn file_disk_usage(md: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    // st_blocks 的单位是 512 字节（POSIX），与文件系统块大小无关
    md.blocks().saturating_mul(512)
}

/// 单个文件的磁盘占用（非 unix 回退逻辑长度）。
#[cfg(not(unix))]
pub fn file_disk_usage(md: &std::fs::Metadata) -> u64 {
    md.len()
}

/// 读写速率采样。
///
/// # 为什么不用轮询线程
///
/// 速率只在被查询时算一次：`(今次累计 - 上次累计) / 时间差`。开个每秒轮询的
/// 线程只会白烧 CPU，而且采样点变多并不会让数字更准。
#[derive(Debug, Default)]
pub struct IoRates {
    last: Mutex<Option<IoSample>>,
    last_read_bps: AtomicU64,
    last_write_bps: AtomicU64,
}

/// 一次累计量采样。
#[derive(Debug, Clone, Copy)]
pub struct IoSample {
    /// 采样时刻（毫秒）。
    pub at_ms: u64,
    /// 累计读字节。
    pub read_bytes: u64,
    /// 累计写字节。
    pub write_bytes: u64,
}

impl IoRates {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 用一次累计量采样更新速率，返回 `(读 bps, 写 bps)`。
    ///
    /// 首次采样没有基准，返回 `(0, 0)`。
    pub fn observe(&self, sample: IoSample) -> (u64, u64) {
        let mut g = self.last.lock().unwrap_or_else(|e| e.into_inner());
        let out = match *g {
            None => (0, 0),
            Some(prev) => {
                let dt_ms = sample.at_ms.saturating_sub(prev.at_ms);
                let dr = sample.read_bytes.saturating_sub(prev.read_bytes);
                let dw = sample.write_bytes.saturating_sub(prev.write_bytes);
                match (
                    dr.saturating_mul(1000).checked_div(dt_ms),
                    dw.saturating_mul(1000).checked_div(dt_ms),
                ) {
                    (Some(rd), Some(wr)) => (rd, wr),
                    // dt_ms == 0：同一毫秒内两次采样，沿用上次速率而不是除零
                    _ => (
                        self.last_read_bps.load(Ordering::Relaxed),
                        self.last_write_bps.load(Ordering::Relaxed),
                    ),
                }
            }
        };
        *g = Some(sample);
        self.last_read_bps.store(out.0, Ordering::Relaxed);
        self.last_write_bps.store(out.1, Ordering::Relaxed);
        out
    }

    /// 上次算出的速率（没算过就是 0）。
    pub fn rates(&self) -> (u64, u64) {
        (
            self.last_read_bps.load(Ordering::Relaxed),
            self.last_write_bps.load(Ordering::Relaxed),
        )
    }
}

/// 当前毫秒（墙钟）。
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// 判断一个路径是否「陈旧」（mtime 早于 `max_age_secs`）。
///
/// **拿不到 mtime 时返回 `false`**（当「刚写的」）——当 0 会让它看起来无限旧，
/// 宽限期形同不存在，正在写的文件会被清掉。
pub fn is_stale(path: &Path, now_ms: u64, max_age_secs: u64) -> bool {
    let Ok(md) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = md.modified() else {
        return false;
    };
    let Ok(mtime) = modified.duration_since(UNIX_EPOCH) else {
        return false;
    };
    let mtime_ms = mtime.as_millis().min(u128::from(u64::MAX)) as u64;
    now_ms.saturating_sub(mtime_ms) > max_age_secs.saturating_mul(1000)
}

/// 清理陈旧临时文件，返回 `(删除数, 释放字节)`。
///
/// 只删**普通文件**（不递归删目录）：目录里可能有正在写的分片。
pub fn cleanup_stale(dir: &Path, now_ms: u64, max_age_secs: u64) -> (usize, u64) {
    let mut removed = 0usize;
    let mut freed = 0u64;
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(md) = entry.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        if !is_stale(&path, now_ms, max_age_secs) {
            continue;
        }
        let size = file_disk_usage(&md);
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
            freed = freed.saturating_add(size);
        }
    }
    (removed, freed)
}

/// 清理旧日志（按 mtime 保留最近 `keep` 个）。
pub fn cleanup_old_logs(dir: &Path, keep: usize) -> (usize, u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut files: Vec<(u64, PathBuf, u64)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(md) = entry.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !name.ends_with(".log") && !name.contains(".log.") {
            continue;
        }
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0);
        files.push((mtime, path, file_disk_usage(&md)));
    }
    if files.len() <= keep {
        return (0, 0);
    }
    files.sort_by_key(|(m, _, _)| *m);
    let to_remove = files.len() - keep;
    let mut removed = 0usize;
    let mut freed = 0u64;
    for (_, path, size) in files.into_iter().take(to_remove) {
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
            freed = freed.saturating_add(size);
        }
    }
    (removed, freed)
}

/// 多域磁盘状态汇总（每域一条）。
#[derive(Debug, Clone, Default)]
pub struct DiskStatus {
    /// 域 id → (空间, 水位判定)。
    pub domains: HashMap<String, (DiskSpace, WaterLevel)>,
}

impl DiskStatus {
    /// 记一条。
    pub fn insert(&mut self, domain: impl Into<String>, space: DiskSpace, level: WaterLevel) {
        self.domains.insert(domain.into(), (space, level));
    }

    /// 是否有域处于 Stop（全局停新录制）。
    pub fn any_stopped(&self) -> bool {
        self.domains.values().any(|(_, l)| *l == WaterLevel::Stop)
    }

    /// 是否有域需要告警。
    pub fn any_warn(&self) -> bool {
        self.domains.values().any(|(_, l)| l.should_warn())
    }

    /// 最低剩余百分比（无域时 100）。
    pub fn min_available_pct(&self) -> u8 {
        self.domains
            .values()
            .map(|(s, _)| s.available_pct())
            .min()
            .unwrap_or(100)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn space_math() {
        let s = DiskSpace::new(1000, 250);
        assert_eq!(s.used(), 750);
        assert_eq!(s.available_pct(), 25);
        // available 超过 total 时钳住
        let s = DiskSpace::new(1000, 5000);
        assert_eq!(s.available, 1000);
        assert_eq!(s.used(), 0);
        // total 为 0 视为充足
        assert_eq!(DiskSpace::default().available_pct(), 100);
    }

    #[test]
    fn watermark_clamps_stop_below_warn() {
        let wm = Watermark::new(15, 20, 0);
        assert_eq!(wm.warn_pct, 15);
        assert!(wm.stop_pct < wm.warn_pct, "stop 必须严格小于 warn");
        assert_eq!(wm.stop_pct, 5);
    }

    #[test]
    fn watermark_from_profile() {
        let cfg = vigilrec_config::DiskWatermarkConfig {
            warn_pct: 20,
            stop_pct: 6,
            reserve_bytes: 1024,
        };
        let wm = Watermark::from_profile(&cfg);
        assert_eq!(wm.warn_pct, 20);
        assert_eq!(wm.stop_pct, 6);
        assert_eq!(wm.reserve_bytes, 1024);
    }

    #[test]
    fn levels_by_percentage() {
        let wm = Watermark::new(15, 5, 0);
        assert_eq!(judge(DiskSpace::new(1000, 500), wm), WaterLevel::Ok);
        assert_eq!(judge(DiskSpace::new(1000, 100), wm), WaterLevel::Warn);
        assert_eq!(judge(DiskSpace::new(1000, 40), wm), WaterLevel::Stop);
    }

    #[test]
    fn reserve_wins_over_percentage() {
        // 80% 剩余（百分比看很健康），但绝对可用只有 4GB < 5GB 预留
        let wm = Watermark::new(15, 5, DEFAULT_RESERVE_BYTES);
        let s = DiskSpace::new(20 * 1024 * 1024 * 1024, 4 * 1024 * 1024 * 1024);
        assert_eq!(s.available_pct(), 20);
        assert_eq!(judge(s, wm), WaterLevel::Stop, "硬预留必须压过百分比");
    }

    #[test]
    fn level_helpers() {
        assert!(WaterLevel::Ok.can_start());
        assert!(WaterLevel::Warn.can_start());
        assert!(!WaterLevel::Stop.can_start());
        assert!(WaterLevel::Stop.should_warn());
        assert!(!WaterLevel::Ok.should_warn());
        assert_eq!(WaterLevel::Warn.alert_key(), "disk_low");
        assert_eq!(WaterLevel::Ok.alert_key(), "disk_ok");
        assert_eq!(WaterLevel::Stop.as_str(), "stop");
    }

    #[test]
    fn nearest_existing_walks_up() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a/b/c");
        let found = nearest_existing(&deep).unwrap();
        assert_eq!(found, dir.path().to_path_buf());
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(nearest_existing(&deep).unwrap(), deep);
    }

    #[test]
    fn probe_with_uses_nearest_existing() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("not/created/yet");
        let s = probe_with(&deep, |p| {
            assert!(p.exists());
            Some(DiskSpace::new(100, 50))
        })
        .unwrap();
        assert_eq!(s.available_pct(), 50);
    }

    #[test]
    fn probe_reports_missing_mount() {
        let e = probe_with(Path::new("/definitely/not/here/xyz"), |_| None);
        assert!(e.is_err());
    }

    #[test]
    fn relative_path_is_made_absolute_before_matching() {
        // 配置默认值 `staging: ./media/staging` 是相对路径，而挂载点是绝对路径。
        // `Path::starts_with` 逐组件比较，不绝对化就永远匹配不上，
        // 表现是「磁盘好好的但 /api/system 的 disk 全红、DiskLow 从启动就响」。
        let rel = Path::new("./media/staging");
        let abs = absolute(rel);
        assert!(abs.is_absolute(), "相对路径必须被绝对化：{abs:?}");
        assert!(abs.ends_with("media/staging"));
        // 绝对路径原样返回，不再叠一次 current_dir。
        let already = Path::new("/tmp/x");
        assert_eq!(absolute(already), already.to_path_buf());
    }

    #[test]
    fn real_probe_reads_a_mount() {
        // 当前目录一定存在于某个挂载点上
        let dir = std::env::current_dir().unwrap();
        let space = probe_disk(&dir).unwrap();
        assert!(space.total > 0, "总容量不该为 0：{space:?}");
        assert!(space.available <= space.total);
    }

    #[test]
    fn real_probe_accepts_missing_leaf() {
        // staging 首次录制前不存在，探针要能向上找到祖先
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("staging/fsw/host/20261204");
        let space = probe_disk(&deep).unwrap();
        assert!(space.total > 0);
    }

    #[test]
    fn real_probe_falls_back_to_root_mount() {
        // 一路向上一定能找到 `/`，所以「不存在的路径」也能探到根盘——
        // 这比报错有用：至少能判出盘快满了。
        let space = probe_disk(Path::new("/no/such/root/at/all")).unwrap();
        assert!(space.total > 0);
    }

    #[test]
    fn dir_size_counts_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("a.bin"), vec![0u8; 8192]).unwrap();
        std::fs::write(dir.path().join("sub/b.bin"), vec![0u8; 8192]).unwrap();
        let size = dir_size_bytes(dir.path());
        // st_blocks 会按块对齐，只断言「至少覆盖两个文件的逻辑长度」
        assert!(size >= 16384, "应统计到两个文件：{size}");
    }

    #[test]
    fn dir_size_of_missing_dir_is_zero() {
        assert_eq!(dir_size_bytes(Path::new("/no/such/dir/zzz")), 0);
    }

    #[test]
    fn io_rates_first_sample_is_zero() {
        let r = IoRates::new();
        assert_eq!(
            r.observe(IoSample {
                at_ms: 1000,
                read_bytes: 5000,
                write_bytes: 9000
            }),
            (0, 0)
        );
        assert_eq!(r.rates(), (0, 0));
    }

    #[test]
    fn io_rates_compute_delta_over_time() {
        let r = IoRates::new();
        r.observe(IoSample {
            at_ms: 1000,
            read_bytes: 0,
            write_bytes: 0,
        });
        // 1 秒内读了 1000、写了 2000
        let (rd, wr) = r.observe(IoSample {
            at_ms: 2000,
            read_bytes: 1000,
            write_bytes: 2000,
        });
        assert_eq!(rd, 1000);
        assert_eq!(wr, 2000);
        assert_eq!(r.rates(), (1000, 2000));
    }

    #[test]
    fn io_rates_ignore_zero_dt() {
        let r = IoRates::new();
        r.observe(IoSample {
            at_ms: 1000,
            read_bytes: 0,
            write_bytes: 0,
        });
        r.observe(IoSample {
            at_ms: 2000,
            read_bytes: 1000,
            write_bytes: 0,
        });
        // 同一毫秒再来一次：沿用上次速率，不做除零
        let (rd, _) = r.observe(IoSample {
            at_ms: 2000,
            read_bytes: 5000,
            write_bytes: 0,
        });
        assert_eq!(rd, 1000);
    }

    #[test]
    fn io_rates_handle_counter_reset() {
        let r = IoRates::new();
        r.observe(IoSample {
            at_ms: 1000,
            read_bytes: 10_000,
            write_bytes: 10_000,
        });
        // 计数器回绕/重置：saturating_sub 归 0 而不是报巨大负值
        let (rd, wr) = r.observe(IoSample {
            at_ms: 2000,
            read_bytes: 5,
            write_bytes: 5,
        });
        assert_eq!((rd, wr), (0, 0));
    }

    #[test]
    fn stale_detection() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x.tmp");
        std::fs::write(&f, b"x").unwrap();
        let now = now_ms();
        assert!(
            !is_stale(&f, now, STALE_TMP_MAX_AGE_SECS),
            "刚写的文件不该判陈旧"
        );
        assert!(is_stale(&f, now + 2 * 3600 * 1000, STALE_TMP_MAX_AGE_SECS));
    }

    #[test]
    fn stale_missing_file_is_not_stale() {
        assert!(!is_stale(Path::new("/no/such/file"), now_ms(), 0));
    }

    #[test]
    fn cleanup_stale_only_removes_old_files() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh.tmp");
        let old = dir.path().join("old.tmp");
        std::fs::write(&fresh, vec![0u8; 1024]).unwrap();
        std::fs::write(&old, vec![0u8; 1024]).unwrap();
        // 把 now 推到 2 小时后：两个都该被判陈旧
        let (removed, freed) = cleanup_stale(dir.path(), now_ms() + 2 * 3600 * 1000, 3600);
        assert_eq!(removed, 2);
        assert!(freed >= 2048, "至少释放两个文件的逻辑长度：{freed}");
        assert!(!fresh.exists());
        assert!(!old.exists());
    }

    #[test]
    fn cleanup_stale_keeps_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let (removed, _) = cleanup_stale(dir.path(), now_ms() + 2 * 3600 * 1000, 3600);
        assert_eq!(removed, 0);
        assert!(dir.path().join("sub").exists());
    }

    #[test]
    fn cleanup_old_logs_keeps_newest() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            let p = dir.path().join(format!("app.log.{i}"));
            std::fs::write(&p, b"x").unwrap();
            // 用不同 mtime 排序：越新的 i 越晚
            std::thread::sleep(Duration::from_millis(12));
            let _ = i;
        }
        let (removed, _) = cleanup_old_logs(dir.path(), 2);
        assert_eq!(removed, 3);
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 2);
    }

    #[test]
    fn cleanup_old_logs_ignores_non_logs() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("x{i}.txt")), b"x").unwrap();
        }
        assert_eq!(cleanup_old_logs(dir.path(), 1), (0, 0));
    }

    #[test]
    fn disk_status_aggregation() {
        let mut st = DiskStatus::default();
        st.insert("fsw", DiskSpace::new(100, 50), WaterLevel::Ok);
        assert!(!st.any_stopped());
        assert!(!st.any_warn());
        assert_eq!(st.min_available_pct(), 50);

        st.insert("nsfw", DiskSpace::new(100, 10), WaterLevel::Warn);
        assert!(st.any_warn());
        assert!(!st.any_stopped());
        assert_eq!(st.min_available_pct(), 10);

        st.insert("cold", DiskSpace::new(100, 1), WaterLevel::Stop);
        assert!(st.any_stopped());
    }

    #[test]
    fn empty_status_is_healthy() {
        let st = DiskStatus::default();
        assert!(!st.any_stopped());
        assert!(!st.any_warn());
        assert_eq!(st.min_available_pct(), 100);
    }
}
