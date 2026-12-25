//! 域磁盘生命周期（`docs/2-分层设计/12-L3.5磁盘生命周期.md` §9.1–§9.3、§9.5）。
//!
//! # 为什么按域而不是按整机
//!
//! 每个域（`profiles.*`）有独立的 `storage_root` 与 `retention`：NSFW 域可能挂
//! 在一块小盘上，FSW 域挂在大盘上。整机口径会把「小盘满了」误报成「大盘也满」，
//! 结果两个域一起停录。所以 [`DomainLifecycle`] 一域一实例，各自探各自的盘。
//!
//! # 一次 tick 做三件事
//!
//! 1. **探盘**：staging 与 archive 可能不同盘（双盘部署），各探一次。
//! 2. **判水位**：低于 `stop_pct` 或不足 `reserve_bytes` → 该域停新录制；
//!    只低于 `warn_pct` → 告警但继续。
//! 3. **清扫**：只在需要时跑——水位正常且没到周期就不扫。清扫是重 IO，
//!    每秒跑一遍会把录制线程的 IO 抢光。
//!
//! # 清扫顺序不能反
//!
//! ```text
//! staging 无主目录 → archive 失败碎片 → 留存淘汰 → 空目录
//!                                    ↑
//!                     这一步要用前面腾出来的空间判断够不够
//! ```
//!
//! 反过来先淘汰再清碎片，会按「还没腾空的剩余」多删一堆本来不用删的成品。
//! 本模块的 [`DomainLifecycle::tick`] 固定这个顺序。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use vigilrec_config::ResolvedProfile;
use vigilrec_state::disk::{self, DiskSpace, WaterLevel, Watermark};

use crate::janitor::{self, JanitorConfig, JanitorReport};

/// 单个 staging 根的水位。
#[derive(Debug, Clone, PartialEq)]
pub struct RootLevel {
    /// 根目录。
    pub root: PathBuf,
    /// 盘空间（探不到为 `None`）。
    pub space: Option<DiskSpace>,
    /// 该根的水位。
    pub level: WaterLevel,
}

/// 一次 tick 的结论。
#[derive(Debug, Clone, PartialEq)]
pub struct TickReport {
    /// 域 id。
    pub domain: String,
    /// staging 盘空间（多根时取最差根；探不到为 `None`）。
    pub staging_space: Option<DiskSpace>,
    /// 每个 staging 根的水位（多根部署逐根判定）。
    pub staging_roots: Vec<RootLevel>,
    /// archive 盘空间。
    pub archive_space: Option<DiskSpace>,
    /// archive 根水位（全机共享，Stop 时所有新会话都要停）。
    pub archive_level: WaterLevel,
    /// 合并后的水位（取两者更差的那个）。
    pub level: WaterLevel,
    /// 这一轮是否真的跑了清扫。
    pub swept: bool,
    /// 清扫报告（没跑则为 `None`）。
    pub janitor: Option<JanitorReport>,
    /// 探盘/清扫错误。
    pub errors: Vec<String>,
}

impl TickReport {
    /// 该域能否开新录制。
    pub fn can_start(&self) -> bool {
        self.level.can_start()
    }

    /// 是否需要发告警。
    pub fn should_warn(&self) -> bool {
        self.level.should_warn() || !self.errors.is_empty()
    }

    /// 探不到盘时是否要告警（探不到不等于健康）。
    pub fn is_blind(&self) -> bool {
        self.staging_space.is_none() && self.archive_space.is_none()
    }
}

/// 单域磁盘生命周期。
#[derive(Debug)]
pub struct DomainLifecycle {
    domain: String,
    /// 该域的全部 staging 根（非空）。
    stagings: Vec<PathBuf>,
    archive: PathBuf,
    watermark: Watermark,
    janitor: JanitorConfig,
    /// 清扫周期（毫秒）。`<=0` 表示每次都扫。
    sweep_interval_ms: i64,
    last_sweep_ms: i64,
    last_report: Option<TickReport>,
}

/// 默认清扫周期：10 分钟。
///
/// 比留存宽限期（600s）一致：清扫周期短于宽限期没意义——上一轮刚写进来的
/// 文件这轮还在宽限期内，扫了也不会动。
pub const DEFAULT_SWEEP_INTERVAL_MS: i64 = 600_000;

impl DomainLifecycle {
    /// 由域 profile 构造。
    ///
    /// `min_archive_bytes` 取 `recorder.min_file_size_mb` 换算（与 janitor 口径一致）。
    pub fn from_profile(profile: &ResolvedProfile, min_file_size_mb: i64) -> Self {
        let wm = Watermark::from_profile(&profile.disk_watermark);
        let jan = JanitorConfig::new(
            janitor::DEFAULT_GRACE_SEC,
            min_file_size_mb,
            profile.retention.clone(),
            i64::try_from(wm.reserve_bytes).unwrap_or(i64::MAX),
        );
        let mut stagings: Vec<PathBuf> = profile
            .staging_roots
            .iter()
            .filter(|r| !r.trim().is_empty())
            .map(PathBuf::from)
            .collect();
        if stagings.is_empty() {
            stagings.push(PathBuf::from(&profile.staging_root));
        }
        Self {
            domain: profile.id.clone(),
            stagings,
            archive: PathBuf::from(&profile.archive_root),
            watermark: wm,
            janitor: jan,
            sweep_interval_ms: DEFAULT_SWEEP_INTERVAL_MS,
            last_sweep_ms: 0,
            last_report: None,
        }
    }

    /// 直接构造（测试/嵌入用）。
    pub fn new(
        domain: impl Into<String>,
        staging: impl Into<PathBuf>,
        archive: impl Into<PathBuf>,
        watermark: Watermark,
        janitor: JanitorConfig,
    ) -> Self {
        Self {
            domain: domain.into(),
            stagings: vec![staging.into()],
            archive: archive.into(),
            watermark,
            janitor,
            sweep_interval_ms: DEFAULT_SWEEP_INTERVAL_MS,
            last_sweep_ms: 0,
            last_report: None,
        }
    }

    /// 域 id。
    pub fn domain(&self) -> &str {
        &self.domain
    }

    /// 第一 staging 根（兼容单根调用方）。
    pub fn staging(&self) -> &Path {
        &self.stagings[0]
    }

    /// 全部 staging 根（非空）。
    pub fn staging_roots(&self) -> &[PathBuf] {
        &self.stagings
    }

    /// archive 根。
    pub fn archive(&self) -> &Path {
        &self.archive
    }

    /// 水位配置。
    pub fn watermark(&self) -> Watermark {
        self.watermark
    }

    /// janitor 配置。
    pub fn janitor(&self) -> &JanitorConfig {
        &self.janitor
    }

    /// 设清扫周期（毫秒）。
    pub fn set_sweep_interval_ms(&mut self, ms: i64) {
        self.sweep_interval_ms = ms;
    }

    /// 上一轮结论。
    pub fn last_report(&self) -> Option<&TickReport> {
        self.last_report.as_ref()
    }

    /// 合并两处水位：取**更差**的那个。
    ///
    /// 取平均会让「staging 盘剩 3%、archive 盘剩 80%」判成健康——而 staging 满了
    /// 就直接录不了。
    fn merge_level(a: WaterLevel, b: WaterLevel) -> WaterLevel {
        match (a, b) {
            (WaterLevel::Stop, _) | (_, WaterLevel::Stop) => WaterLevel::Stop,
            (WaterLevel::Warn, _) | (_, WaterLevel::Warn) => WaterLevel::Warn,
            _ => WaterLevel::Ok,
        }
    }

    /// 只判水位不扫（轻量，可高频调）。
    ///
    /// 多根时逐根探盘并取更差者；返回的 `staging_space` 是**最差根**的空间，
    /// 供 `min_available_pct`/面板展示「真正卡住的那块盘」。
    pub fn level(
        &self,
    ) -> (
        WaterLevel,
        Option<DiskSpace>,
        Option<DiskSpace>,
        Vec<RootLevel>,
        Vec<String>,
    ) {
        let mut errors = Vec::new();
        let mut root_levels = Vec::with_capacity(self.stagings.len());
        let mut staging_level = WaterLevel::Ok;
        let mut worst_space: Option<DiskSpace> = None;
        let mut worst_level = WaterLevel::Ok;
        for root in &self.stagings {
            let (space, level) = match disk::probe_disk(root) {
                Ok(s) => (Some(s), disk::judge(s, self.watermark)),
                Err(e) => {
                    errors.push(format!("staging 探盘失败（{}）：{e}", root.display()));
                    (None, WaterLevel::Ok)
                }
            };
            if Self::severity(level) > Self::severity(worst_level) {
                worst_level = level;
                worst_space = space;
            } else if worst_space.is_none() && level == worst_level {
                worst_space = space;
            }
            staging_level = Self::merge_level(staging_level, level);
            root_levels.push(RootLevel {
                root: root.clone(),
                space,
                level,
            });
        }
        let archive_space = match disk::probe_disk(&self.archive) {
            Ok(s) => Some(s),
            Err(e) => {
                errors.push(format!("archive 探盘失败：{e}"));
                None
            }
        };
        let archive_level =
            archive_space.map_or(WaterLevel::Ok, |s| disk::judge(s, self.watermark));
        (
            Self::merge_level(staging_level, archive_level),
            worst_space,
            archive_space,
            root_levels,
            errors,
        )
    }

    /// 水位严重度（仅用于比较，不参与对外表达）。
    fn severity(level: WaterLevel) -> u8 {
        match level {
            WaterLevel::Ok => 0,
            WaterLevel::Warn => 1,
            WaterLevel::Stop => 2,
        }
    }

    /// 跑一轮：探盘 → 判水位 → 按需清扫。
    ///
    /// `referenced` 是状态库里**全部**会话的媒体路径（已归一），用于判 staging
    /// 目录是否有主。传空集合会让所有 staging 目录在宽限期后都被当无主清掉，
    /// 所以调用方必须传真实集合——没拿到就传一个哨兵路径也行，但别传空。
    pub fn tick(
        &mut self,
        now_ms: i64,
        referenced: &HashSet<PathBuf>,
        force_sweep: bool,
    ) -> TickReport {
        let (level, staging_space, archive_space, staging_roots, errors) = self.level();
        let archive_level =
            archive_space.map_or(WaterLevel::Ok, |s| disk::judge(s, self.watermark));

        // 是否该扫：水位告警/停机时必须扫（腾空间）；否则按周期。
        let due = force_sweep
            || self.sweep_interval_ms <= 0
            || now_ms.saturating_sub(self.last_sweep_ms) >= self.sweep_interval_ms;
        let urgent = level != WaterLevel::Ok;
        let swept = due || urgent;

        let mut report = TickReport {
            domain: self.domain.clone(),
            staging_space,
            staging_roots,
            archive_space,
            archive_level,
            level,
            swept,
            janitor: None,
            errors,
        };

        if swept {
            let avail = report.archive_space.map(|s| s.available);
            let mut jan = JanitorReport::default();
            for root in &self.stagings {
                jan.merge(janitor::sweep(
                    root,
                    &self.archive,
                    referenced,
                    &self.janitor,
                    now_ms,
                    avail,
                ));
            }
            if jan.has_problems() {
                report.errors.extend(jan.errors.iter().cloned());
            }
            report.janitor = Some(jan);
            self.last_sweep_ms = now_ms;
        }

        self.last_report = Some(report.clone());
        report
    }

    /// 只探盘判水位，不扫（读不到会话表时的保守路径）。
    ///
    /// 为什么需要它：`tick` 的 `referenced` 决定「哪些 staging 目录有主」，
    /// 而调用方读不到状态库时**没有安全的替代值**——传空集合会把所有目录当无主
    /// 清光，传哨兵路径又同样匹配不上真实文件。所以那种情况只能退化成
    /// 「照常判水位（该停录就停录），但这一轮不删任何东西」。
    pub fn probe_only(&mut self) -> TickReport {
        let (level, staging_space, archive_space, staging_roots, errors) = self.level();
        let archive_level =
            archive_space.map_or(WaterLevel::Ok, |s| disk::judge(s, self.watermark));
        let report = TickReport {
            domain: self.domain.clone(),
            staging_space,
            staging_roots,
            archive_space,
            archive_level,
            level,
            swept: false,
            janitor: None,
            errors,
        };
        self.last_report = Some(report.clone());
        report
    }

    /// 只跑清扫不探盘（测试/手工触发）。
    pub fn sweep_only(&mut self, now_ms: i64, referenced: &HashSet<PathBuf>) -> JanitorReport {
        let mut jan = JanitorReport::default();
        for root in &self.stagings {
            jan.merge(janitor::sweep(
                root,
                &self.archive,
                referenced,
                &self.janitor,
                now_ms,
                None,
            ));
        }
        self.last_sweep_ms = now_ms;
        jan
    }
}

/// 多域总控：一次 tick 全部域，给出「全局能否开新录制」。
#[derive(Debug, Default)]
pub struct LifecycleSet {
    domains: Vec<DomainLifecycle>,
}

impl LifecycleSet {
    /// 空集合。
    pub fn new() -> Self {
        Self::default()
    }

    /// 由全部 profile 构造。
    pub fn from_config(cfg: &vigilrec_config::Config) -> Self {
        let min_mb = cfg.recorder.min_file_size_mb;
        let mut domains: Vec<DomainLifecycle> = cfg
            .profiles
            .keys()
            .map(|id| DomainLifecycle::from_profile(&cfg.resolve_profile(Some(id)), min_mb))
            .collect();
        // 没有 profiles 段时也要有一个 default 域，否则整机永不探盘
        if domains.is_empty() {
            domains.push(DomainLifecycle::from_profile(
                &cfg.resolve_profile(None),
                min_mb,
            ));
        }
        domains.sort_by(|a, b| a.domain.cmp(&b.domain));
        Self { domains }
    }

    /// 按当前配置增量同步域集合（配置热更新用）。
    ///
    /// 域 id 与两个根都没变时**保留 `last_sweep_ms` 与 `last_report`**：否则每次
    /// 配置热更新都从零开始，清扫周期被打回「立刻到点」，会在改一个无关开关时
    /// 触发一轮全量清扫。水位与 janitor 参数则无条件换成新值——那两个改了就
    /// 该按新阈值判，留着旧的等于配置没生效。
    pub fn sync_from_config(&mut self, cfg: &vigilrec_config::Config) {
        let min_mb = cfg.recorder.min_file_size_mb;
        let desired: Vec<DomainLifecycle> = {
            let mut v: Vec<DomainLifecycle> = cfg
                .profiles
                .keys()
                .map(|id| DomainLifecycle::from_profile(&cfg.resolve_profile(Some(id)), min_mb))
                .collect();
            if v.is_empty() {
                v.push(DomainLifecycle::from_profile(
                    &cfg.resolve_profile(None),
                    min_mb,
                ));
            }
            v.sort_by(|a, b| a.domain.cmp(&b.domain));
            v
        };

        let mut out = Vec::with_capacity(desired.len());
        for mut fresh in desired {
            if let Some(old) = self.domains.iter().find(|d| d.domain == fresh.domain) {
                // 根没动才复用清扫进度：换了盘，旧进度与旧结论都不再有意义。
                if old.stagings == fresh.stagings && old.archive == fresh.archive {
                    fresh.last_sweep_ms = old.last_sweep_ms;
                    fresh.last_report = old.last_report.clone();
                }
            }
            out.push(fresh);
        }
        self.domains = out;
    }

    /// 加一个域（测试与手工装配用；生产走 [`Self::from_config`]）。
    pub fn add(&mut self, domain: DomainLifecycle) {
        self.domains.push(domain);
        self.domains.sort_by(|a, b| a.domain.cmp(&b.domain));
    }

    /// 域列表。
    pub fn domains(&self) -> &[DomainLifecycle] {
        &self.domains
    }

    /// 域数。
    pub fn len(&self) -> usize {
        self.domains.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.domains.is_empty()
    }

    /// 取某域。
    pub fn get(&self, domain: &str) -> Option<&DomainLifecycle> {
        self.domains.iter().find(|d| d.domain == domain)
    }

    /// 取某域（可变）。
    pub fn get_mut(&mut self, domain: &str) -> Option<&mut DomainLifecycle> {
        self.domains.iter_mut().find(|d| d.domain == domain)
    }

    /// 全部域跑一轮。
    ///
    /// `referenced_for` 返回该域清扫要保护的路径集合。**多个域共享同一个
    /// staging 根时（`storage_root` 为空即如此），调用方必须给每个域传全量会话
    /// 的引用集合**；按 profile 域过滤会误把其它域的分片当无主目录清掉。
    pub fn tick_all<F>(
        &mut self,
        now_ms: i64,
        force_sweep: bool,
        mut referenced_for: F,
    ) -> Vec<TickReport>
    where
        F: FnMut(&str) -> HashSet<PathBuf>,
    {
        let mut out = Vec::with_capacity(self.domains.len());
        for d in &mut self.domains {
            let referenced = referenced_for(d.domain());
            out.push(d.tick(now_ms, &referenced, force_sweep));
        }
        out
    }

    /// 全部域只探水位、不清扫（读不到会话表时用）。
    pub fn probe_all(&mut self) -> Vec<TickReport> {
        self.domains
            .iter_mut()
            .map(DomainLifecycle::probe_only)
            .collect()
    }

    /// archive 根是否到 Stop。archive 是单根、全机共享：它满了所有新会话都得停。
    ///
    /// staging 不再走这个粗判——每个房间按 [`Layout::root_for`] 落根，
    /// 调度/开录侧用 `disk_low_at(root)` 只停落在满根上的会话。
    pub fn archive_stopped(&self) -> bool {
        self.domains
            .iter()
            .filter_map(|d| d.last_report.as_ref())
            .any(|r| r.archive_level == WaterLevel::Stop)
    }

    /// 全局能否开新录制：任一域 Stop 即全局停。
    ///
    /// 任一域满盘都停，是因为录制任务不按域排队——放行新任务时无法保证它落在
    /// 还有空间的域上。要精细化到「只停某域」得让任务带域标签，那是后续的事。
    pub fn any_stopped(&self) -> bool {
        self.domains
            .iter()
            .filter_map(|d| d.last_report.as_ref())
            .any(|r| r.level == WaterLevel::Stop)
    }

    /// 是否有域需要告警。
    pub fn any_warn(&self) -> bool {
        self.domains
            .iter()
            .filter_map(|d| d.last_report.as_ref())
            .any(TickReport::should_warn)
    }

    /// 最低剩余百分比（还没 tick 过的域按 100 计）。
    pub fn min_available_pct(&self) -> u8 {
        self.domains
            .iter()
            .filter_map(|d| d.last_report.as_ref())
            .flat_map(|r| [r.staging_space, r.archive_space])
            .flatten()
            .map(|s| s.available_pct())
            .min()
            .unwrap_or(100)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use vigilrec_config::profile::RetentionPolicy;

    fn write(path: &Path, bytes: usize) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, vec![0u8; bytes]).unwrap();
    }

    fn cfg(grace: i64, reserve: u64) -> JanitorConfig {
        JanitorConfig {
            grace_sec: grace,
            min_archive_bytes: 0,
            retention: RetentionPolicy::default(),
            reserve_bytes: reserve,
            batch: janitor::RETENTION_BATCH,
        }
    }

    #[test]
    fn merge_level_takes_worse() {
        assert_eq!(
            DomainLifecycle::merge_level(WaterLevel::Ok, WaterLevel::Warn),
            WaterLevel::Warn
        );
        assert_eq!(
            DomainLifecycle::merge_level(WaterLevel::Stop, WaterLevel::Ok),
            WaterLevel::Stop
        );
        assert_eq!(
            DomainLifecycle::merge_level(WaterLevel::Ok, WaterLevel::Ok),
            WaterLevel::Ok
        );
    }

    #[test]
    fn level_uses_real_disks() {
        let dir = tempfile::tempdir().unwrap();
        let lc = DomainLifecycle::new(
            "fsw",
            dir.path().join("staging"),
            dir.path().join("archive"),
            // 本测试只验「真实探盘能拿到两处空间 + 根列表」，水位阈值归零避免
            // 受宿主真实剩余空间影响（测试机磁盘 <5% 时判 Stop 才是正确行为）。
            Watermark {
                warn_pct: 0,
                stop_pct: 0,
                reserve_bytes: 0,
            },
            cfg(600, 0),
        );
        let (level, s, a, roots, errors) = lc.level();
        assert!(errors.is_empty(), "同盘两处都该探得到：{errors:?}");
        assert!(s.is_some() && a.is_some());
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].root, dir.path().join("staging"));
        assert_eq!(level, WaterLevel::Ok);
        let _ = lc;
    }

    #[test]
    fn tick_sweeps_when_due() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let archive = dir.path().join("archive");
        write(&staging.join("p/h/20261204/orphan.flv"), 64);
        write(&archive.join("p/h/20261204/small.mp4"), 8);

        let mut lc = DomainLifecycle::new(
            "fsw",
            &staging,
            &archive,
            Watermark::new(15, 5, 0),
            cfg(0, 0),
        );
        let r = lc.tick(janitor::now_ms(), &HashSet::new(), false);
        assert!(r.swept);
        let jan = r.janitor.unwrap();
        assert_eq!(jan.staging_dirs, 1, "无主目录该被清");
        assert!(!staging.join("p/h/20261204/orphan.flv").exists());
    }

    #[test]
    fn tick_skips_sweep_before_interval() {
        let dir = tempfile::tempdir().unwrap();
        let mut lc = DomainLifecycle::new(
            "fsw",
            dir.path().join("staging"),
            dir.path().join("archive"),
            // 本测试验周期与 force_sweep，不能受宿主真实磁盘水位影响（如宿主机
            // 剩余空间 <15% 时 urgent 每轮都触发，与 sweep_interval 无关）。
            Watermark {
                warn_pct: 0,
                stop_pct: 0,
                reserve_bytes: 0,
            },
            cfg(0, 0),
        );
        let now = janitor::now_ms();
        let first = lc.tick(now, &HashSet::new(), false);
        assert!(first.swept, "第一轮该扫");
        // 立刻再来一次：水位正常 + 未到周期 → 不扫
        let second = lc.tick(now + 1000, &HashSet::new(), false);
        assert!(!second.swept, "周期未到不该重复扫");
        assert!(second.janitor.is_none());
        // 强制扫
        let third = lc.tick(now + 2000, &HashSet::new(), true);
        assert!(third.swept);
    }

    #[test]
    fn urgent_level_forces_sweep() {
        let dir = tempfile::tempdir().unwrap();
        // 预留设成天文数字 → 必定 Stop → 必须扫（腾空间）
        let mut lc = DomainLifecycle::new(
            "nsfw",
            dir.path().join("staging"),
            dir.path().join("archive"),
            Watermark::new(15, 5, u64::MAX / 2),
            cfg(0, 0),
        );
        let now = janitor::now_ms();
        let first = lc.tick(now, &HashSet::new(), false);
        assert_eq!(first.level, WaterLevel::Stop);
        assert!(first.swept);
        let second = lc.tick(now + 1000, &HashSet::new(), false);
        assert!(second.swept, "停机水位下每轮都要尝试腾空间");
        assert!(!second.can_start());
    }

    #[test]
    fn multi_staging_roots_are_all_probed_and_swept() {
        let dir = tempfile::tempdir().unwrap();
        let d1 = dir.path().join("d1/staging");
        let d2 = dir.path().join("d2/staging");
        let stale = "p/h/20200101/old.flv";
        write(&d1.join(stale), 64);
        write(&d2.join(stale), 64);

        let cfg = vigilrec_config::from_str(&format!(
            "output:\n  staging_roots:\n    - {}\n    - {}\n",
            d1.display(),
            d2.display()
        ))
        .unwrap();
        let profile = cfg.resolve_profile(None);
        assert_eq!(profile.staging_roots.len(), 2);

        let mut lc = DomainLifecycle::from_profile(&profile, 1);
        assert_eq!(lc.staging_roots().len(), 2);
        let now = vigilrec_config::clock::wall_ms() + 86_400_000;
        lc.sweep_only(now, &HashSet::new());
        assert!(!d1.join(stale).exists(), "第一根必须被清扫");
        assert!(!d2.join(stale).exists(), "第二根也必须被清扫");
    }

    #[test]
    fn report_blind_when_no_space_readable() {
        let r = TickReport {
            domain: "x".into(),
            staging_space: None,
            staging_roots: Vec::new(),
            archive_space: None,
            archive_level: WaterLevel::Ok,
            level: WaterLevel::Ok,
            swept: false,
            janitor: None,
            errors: vec!["探盘失败".into()],
        };
        assert!(r.is_blind());
        assert!(r.should_warn(), "探不到盘必须告警");
        assert!(r.can_start(), "探不到不该停录（否则探针失效就全停）");
    }

    #[test]
    fn set_tick_all_reports_every_domain() {
        let dir = tempfile::tempdir().unwrap();
        let mut set = LifecycleSet::new();
        for d in ["fsw", "nsfw"] {
            set.domains.push(DomainLifecycle::new(
                d,
                dir.path().join(d).join("staging"),
                dir.path().join(d).join("archive"),
                // 阈值归零：只验多域汇总，不受宿主真实磁盘水位影响。
                Watermark {
                    warn_pct: 0,
                    stop_pct: 0,
                    reserve_bytes: 0,
                },
                cfg(0, 0),
            ));
        }
        let reports = set.tick_all(janitor::now_ms(), false, |_| HashSet::new());
        assert_eq!(reports.len(), 2);
        assert_eq!(set.len(), 2);
        assert!(!set.any_stopped());
        assert!(set.get("fsw").is_some());
        assert!(set.get("nope").is_none());
    }

    #[test]
    fn referenced_set_is_per_domain() {
        // A 域的目录不能因为 B 域的引用集合里没有它就被清
        let dir = tempfile::tempdir().unwrap();
        let mut set = LifecycleSet::new();
        let a_staging = dir.path().join("a/staging");
        let b_staging = dir.path().join("b/staging");
        write(&a_staging.join("p/h/20261204/keep.flv"), 64);
        write(&b_staging.join("p/h/20261204/keep.flv"), 64);
        set.domains.push(DomainLifecycle::new(
            "a",
            &a_staging,
            dir.path().join("a/archive"),
            Watermark::new(15, 5, 0),
            cfg(0, 0),
        ));
        set.domains.push(DomainLifecycle::new(
            "b",
            &b_staging,
            dir.path().join("b/archive"),
            Watermark::new(15, 5, 0),
            cfg(0, 0),
        ));

        set.tick_all(janitor::now_ms(), false, |domain| {
            // 各域只把自己那棵树的文件报为有主
            let root = if domain == "a" {
                &a_staging
            } else {
                &b_staging
            };
            let mut s = HashSet::new();
            s.insert(crate::recover::normalize(
                &root.join("p/h/20261204/keep.flv"),
            ));
            s
        });

        assert!(a_staging.join("p/h/20261204/keep.flv").exists());
        assert!(b_staging.join("p/h/20261204/keep.flv").exists());
    }

    #[test]
    fn from_config_builds_default_domain() {
        let cfgfile = vigilrec_config::Config::default();
        let set = LifecycleSet::from_config(&cfgfile);
        assert_eq!(set.len(), 1, "没有 profiles 段也该有 default 域");
        assert_eq!(set.domains()[0].domain(), "default");
    }

    #[test]
    fn from_config_maps_every_profile() {
        let mut cfgfile = vigilrec_config::Config::default();
        for id in ["default", "nsfw-adult"] {
            cfgfile.profiles.insert(
                id.to_string(),
                vigilrec_config::ProfileConfig {
                    kind: if id == "default" {
                        vigilrec_config::DomainKind::Fsw
                    } else {
                        vigilrec_config::DomainKind::Nsfw
                    },
                    storage_root: format!("/tmp/{id}"),
                    ..Default::default()
                },
            );
        }
        let set = LifecycleSet::from_config(&cfgfile);
        assert_eq!(set.len(), 2);
        let nsfw = set.get("nsfw-adult").unwrap();
        assert!(nsfw.staging().ends_with("nsfw-adult/staging"));
        assert!(nsfw.archive().ends_with("nsfw-adult/archive"));
    }

    #[test]
    fn from_profile_carries_retention_and_reserve() {
        let mut cfgfile = vigilrec_config::Config::default();
        cfgfile.profiles.insert(
            "default".into(),
            vigilrec_config::ProfileConfig {
                retention: RetentionPolicy {
                    max_retain_days: 7,
                    max_total_gb: 100,
                    max_items: 5,
                    delete_suspect_first: true,
                },
                disk_watermark: vigilrec_config::DiskWatermarkConfig {
                    warn_pct: 20,
                    stop_pct: 8,
                    reserve_bytes: 1_000_000,
                },
                ..Default::default()
            },
        );
        let p = cfgfile.resolve_profile(None);
        let lc = DomainLifecycle::from_profile(&p, 2);
        assert_eq!(lc.watermark().warn_pct, 20);
        assert_eq!(lc.watermark().stop_pct, 8);
        assert_eq!(lc.watermark().reserve_bytes, 1_000_000);
        assert_eq!(lc.janitor().retention.max_retain_days, 7);
        assert_eq!(lc.janitor().retention.max_items, 5);
        assert_eq!(lc.janitor().min_archive_bytes, 2 * 1024 * 1024);
        assert_eq!(
            lc.janitor().reserve_bytes,
            1_000_000,
            "硬预留要透传到 janitor"
        );
    }

    #[test]
    fn last_report_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let mut lc = DomainLifecycle::new(
            "fsw",
            dir.path().join("staging"),
            dir.path().join("archive"),
            Watermark::new(15, 5, 0),
            cfg(0, 0),
        );
        assert!(lc.last_report().is_none());
        let r = lc.tick(janitor::now_ms(), &HashSet::new(), true);
        assert_eq!(lc.last_report().unwrap().domain, r.domain);
    }

    #[test]
    fn probe_only_judges_water_level_without_deleting() {
        // 读不到会话表时的保守路径：水位照判，但一个字节都不删
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        write(&staging.join("p/h/20261204/orphan.flv"), 64);
        let mut lc = DomainLifecycle::new(
            "fsw",
            &staging,
            dir.path().join("archive"),
            // 预留天文数字 → 必定 Stop，但 probe_only 不许动文件
            Watermark::new(15, 5, u64::MAX / 2),
            cfg(0, 0),
        );
        let r = lc.probe_only();
        assert_eq!(r.level, WaterLevel::Stop, "探盘照判水位");
        assert!(!r.swept, "只探不扫");
        assert!(r.janitor.is_none());
        assert!(!r.can_start(), "水位到 Stop 仍要挡住新录制");
        assert!(
            staging.join("p/h/20261204/orphan.flv").exists(),
            "probe_only 不许删任何文件"
        );
        assert_eq!(lc.last_report().map(|x| x.domain.as_str()), Some("fsw"));
    }

    #[test]
    fn probe_all_covers_every_domain_without_sweeping() {
        let dir = tempfile::tempdir().unwrap();
        let mut set = LifecycleSet::new();
        for d in ["fsw", "nsfw"] {
            let staging = dir.path().join(d).join("staging");
            write(&staging.join("p/h/20261204/orphan.flv"), 64);
            set.domains.push(DomainLifecycle::new(
                d,
                &staging,
                dir.path().join(d).join("archive"),
                Watermark::new(15, 5, 0),
                cfg(0, 0),
            ));
        }
        let reports = set.probe_all();
        assert_eq!(reports.len(), 2);
        assert!(reports.iter().all(|r| !r.swept));
        for d in ["fsw", "nsfw"] {
            assert!(
                dir.path()
                    .join(d)
                    .join("staging/p/h/20261204/orphan.flv")
                    .exists(),
                "{d} 域的文件不该被清"
            );
        }
    }

    #[test]
    fn sync_from_config_keeps_sweep_progress_when_roots_unchanged() {
        // 改无关开关不能把清扫周期打回「立刻到点」
        let dir = tempfile::tempdir().unwrap();
        let mut cfgfile = vigilrec_config::Config::default();
        cfgfile.profiles.insert(
            "default".into(),
            vigilrec_config::ProfileConfig {
                storage_root: dir.path().display().to_string(),
                ..Default::default()
            },
        );
        let mut set = LifecycleSet::from_config(&cfgfile);
        let now = janitor::now_ms();
        set.tick_all(now, false, |_| HashSet::new());
        let swept_at = set.get("default").unwrap().last_sweep_ms;
        assert_eq!(swept_at, now);

        // 只改水位阈值（根没变）
        cfgfile.profiles.insert(
            "default".into(),
            vigilrec_config::ProfileConfig {
                storage_root: dir.path().display().to_string(),
                disk_watermark: vigilrec_config::DiskWatermarkConfig {
                    warn_pct: 30,
                    stop_pct: 9,
                    reserve_bytes: 123,
                },
                ..Default::default()
            },
        );
        set.sync_from_config(&cfgfile);
        let d = set.get("default").unwrap();
        assert_eq!(d.last_sweep_ms, now, "根没变要保留清扫进度");
        assert_eq!(d.watermark().warn_pct, 30, "水位必须换成新值");
        assert_eq!(d.watermark().stop_pct, 9);
        assert_eq!(d.watermark().reserve_bytes, 123);
    }

    #[test]
    fn sync_from_config_resets_progress_when_root_moves() {
        let mut cfgfile = vigilrec_config::Config::default();
        cfgfile.profiles.insert(
            "default".into(),
            vigilrec_config::ProfileConfig {
                storage_root: "/tmp/old-root".into(),
                ..Default::default()
            },
        );
        let mut set = LifecycleSet::from_config(&cfgfile);
        let now = janitor::now_ms();
        set.get_mut("default").unwrap().last_sweep_ms = now;

        cfgfile.profiles.insert(
            "default".into(),
            vigilrec_config::ProfileConfig {
                storage_root: "/tmp/new-root".into(),
                ..Default::default()
            },
        );
        set.sync_from_config(&cfgfile);
        let d = set.get("default").unwrap();
        assert_eq!(d.last_sweep_ms, 0, "换了盘，旧清扫进度不再有意义");
        assert!(d.staging().starts_with("/tmp/new-root"));
    }

    #[test]
    fn sync_from_config_adds_and_drops_domains() {
        let mut cfgfile = vigilrec_config::Config::default();
        cfgfile
            .profiles
            .insert("default".into(), vigilrec_config::ProfileConfig::default());
        let mut set = LifecycleSet::from_config(&cfgfile);
        assert_eq!(set.len(), 1);

        cfgfile.profiles.insert(
            "nsfw-adult".into(),
            vigilrec_config::ProfileConfig {
                kind: vigilrec_config::DomainKind::Nsfw,
                storage_root: "/tmp/nsfw".into(),
                ..Default::default()
            },
        );
        set.sync_from_config(&cfgfile);
        assert_eq!(set.len(), 2);
        assert!(set.get("nsfw-adult").is_some());

        cfgfile.profiles.remove("nsfw-adult");
        set.sync_from_config(&cfgfile);
        assert_eq!(set.len(), 1);
        assert!(set.get("nsfw-adult").is_none());
    }

    #[test]
    fn min_available_pct_reads_reports() {
        let dir = tempfile::tempdir().unwrap();
        let mut set = LifecycleSet::new();
        set.domains.push(DomainLifecycle::new(
            "fsw",
            dir.path().join("staging"),
            dir.path().join("archive"),
            Watermark::new(15, 5, 0),
            cfg(0, 0),
        ));
        assert_eq!(set.min_available_pct(), 100, "没 tick 过按 100 计");
        set.tick_all(janitor::now_ms(), false, |_| HashSet::new());
        assert!(set.min_available_pct() <= 100);
    }
}
