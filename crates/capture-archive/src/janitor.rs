//! 运行期清扫（janitor，`docs/3-专题/18-分片落盘与转移.md` §8）。
//!
//! # 与 finalize/merge 的分工
//!
//! finalize/merge 是**即时清**：会话一收尾就搬走、删源。janitor 是**周期兜底**，
//! 只处理「即时清没覆盖到的漏网」——进程在收尾途中被 kill、合并中途失败、
//! 用户手工放进来的文件、留存到期的旧成品。
//!
//! 两层都做同一件事不矛盾，但 janitor **绝不能删正在用的东西**，所以：
//!
//! # 三条不可越的线
//!
//! 1. **宽限期内的文件一律不动**（按 mtime）。判据错一点就会把正在落盘的
//!    分片当成垃圾删掉——那比不清理严重得多。
//! 2. **staging 里的文件只要被任何 session 引用就保留**，哪怕它看起来很旧
//!    （长时间无新片的会话 mtime 就是旧的，但它还在录）。
//! 3. **`reserve_bytes` 硬预留不得侵占**（设计红线 10）：按容量淘汰时，
//!    淘汰目标不是「删到配额下」，而是「删到配额下且磁盘剩余高于硬预留」。
//!    只按配额删会在配额远大于磁盘时把盘写爆。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use vigilrec_config::profile::RetentionPolicy;

use crate::recover::{is_media, normalize};

/// 默认宽限期：10 分钟。小于它的一律当「可能正在写」。
pub const DEFAULT_GRACE_SEC: i64 = 600;

/// 留存淘汰时每轮最多删多少个文件（防止一次清扫把 IO 打满）。
pub const RETENTION_BATCH: usize = 512;

/// 崩溃残留合并工作目录的宽限期：1 小时。
///
/// 单次 ffmpeg 调用超时 1800s（`CONCAT_TIMEOUT_SECS`），合并一组还会多次调用
/// ffmpeg；但合并期间产物文件一直在写、mtime 不断刷新，所以「整棵子树最新
/// mtime 超过 1 小时没动」足以断定不是活跃合并。
pub const STALE_WORK_GRACE_SEC: i64 = 3600;

/// janitor 配置。
#[derive(Debug, Clone, PartialEq)]
pub struct JanitorConfig {
    /// 宽限期（秒）：mtime 比 `now - grace` 更新的文件不动。
    pub grace_sec: i64,
    /// archive 碎片阈值（字节）：小于它且非 0 字节算失败碎片。
    pub min_archive_bytes: u64,
    /// 留存策略（来自域 Profile）。
    pub retention: RetentionPolicy,
    /// 磁盘硬预留（字节）：淘汰时不得让剩余空间低于它。0 = 不检查。
    pub reserve_bytes: u64,
    /// 每轮淘汰上限。
    pub batch: usize,
}

impl Default for JanitorConfig {
    fn default() -> Self {
        Self {
            grace_sec: DEFAULT_GRACE_SEC,
            min_archive_bytes: vigilrec_config::units::MB,
            retention: RetentionPolicy::default(),
            reserve_bytes: 0,
            batch: RETENTION_BATCH,
        }
    }
}

impl JanitorConfig {
    /// 由配置片段构造（`min_file_size_mb` 是 MB 口径，这里换算成字节）。
    pub fn new(
        grace_sec: i64,
        min_file_size_mb: i64,
        retention: RetentionPolicy,
        reserve_bytes: i64,
    ) -> Self {
        Self {
            grace_sec: if grace_sec > 0 {
                grace_sec
            } else {
                DEFAULT_GRACE_SEC
            },
            min_archive_bytes: vigilrec_config::units::mb_to_bytes_i64(min_file_size_mb),
            retention,
            reserve_bytes: reserve_bytes.max(0) as u64,
            batch: RETENTION_BATCH,
        }
    }
}

/// 清扫报告。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct JanitorReport {
    /// staging 删掉的目录数。
    pub staging_dirs: usize,
    /// staging 删掉的字节数。
    pub staging_bytes: u64,
    /// archive 删掉的失败碎片数。
    pub fragments: usize,
    /// archive 删掉的失败碎片字节数。
    pub fragment_bytes: u64,
    /// 留存淘汰的文件数。
    pub retained_out: usize,
    /// 留存淘汰的字节数。
    pub retained_bytes: u64,
    /// 删掉的空目录数。
    pub empty_dirs: usize,
    /// staging 删掉的残留临时工作目录数（崩溃遗留的 `.tmp-*-work`）。
    pub work_dirs: usize,
    /// staging 删掉的残留临时工作目录字节数。
    pub work_bytes: u64,
    /// staging 文件级清扫删掉的死文件/临时残骸数。
    pub staging_files: usize,
    /// 出错记录（不中断清扫）。
    pub errors: Vec<String>,
}

impl JanitorReport {
    /// 这一轮是否动了东西。
    pub fn touched_anything(&self) -> bool {
        self.staging_dirs > 0
            || self.fragments > 0
            || self.retained_out > 0
            || self.empty_dirs > 0
            || self.work_dirs > 0
            || self.staging_files > 0
    }

    /// 是否出现需要人看的问题。
    pub fn has_problems(&self) -> bool {
        !self.errors.is_empty()
    }

    pub(crate) fn merge(&mut self, other: JanitorReport) {
        self.staging_dirs += other.staging_dirs;
        self.staging_bytes += other.staging_bytes;
        self.fragments += other.fragments;
        self.fragment_bytes += other.fragment_bytes;
        self.retained_out += other.retained_out;
        self.retained_bytes += other.retained_bytes;
        self.empty_dirs += other.empty_dirs;
        self.work_dirs += other.work_dirs;
        self.work_bytes += other.work_bytes;
        self.staging_files += other.staging_files;
        self.errors.extend(other.errors);
    }
}

/// 当前毫秒时间戳（委托 [`vigilrec_config::clock`]）。
pub fn now_ms() -> i64 {
    vigilrec_config::clock::wall_ms()
}

/// 文件的 mtime（毫秒）。拿不到时返回 `None`（**不当 0 处理**：0 会让它看起来
/// 无限旧，宽限期形同不存在）。
pub fn mtime_ms(path: &Path) -> Option<i64> {
    let meta = std::fs::metadata(path).ok()?;
    let t = meta.modified().ok()?;
    let d = t.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(d.as_millis()).ok()
}

/// 是否在宽限期内（=不许动）。
pub fn within_grace(path: &Path, now: i64, grace_sec: i64) -> bool {
    match mtime_ms(path) {
        Some(m) => now - m < grace_sec.max(0) * 1000,
        // 拿不到 mtime：保守当「刚写的」，不动
        None => true,
    }
}

/// 清扫 staging 里的**无主日期目录**（§8.1）。
///
/// `referenced` 是状态库里全部会话的媒体绝对路径（调用方用
/// [`normalize`] 归一过）。判据是「日期目录下没有任何文件被引用」，而不是
/// 「目录名不在某个集合里」——后者在会话跨天、路径写法不一致时会把活跃目录删掉。
pub fn sweep_staging(
    staging: &Path,
    referenced: &HashSet<PathBuf>,
    cfg: &JanitorConfig,
    now: i64,
) -> JanitorReport {
    let mut report = JanitorReport::default();
    let dates = match date_dirs(staging) {
        Ok(v) => v,
        Err(e) => {
            report.errors.push(format!("扫描 staging 失败：{e}"));
            return report;
        }
    };
    for date_dir in dates {
        let files = match list_files(&date_dir) {
            Ok(v) => v,
            Err(e) => {
                report.errors.push(format!("{}: {e}", date_dir.display()));
                continue;
            }
        };
        if files.is_empty() {
            // 空目录由 sweep_empty_dirs 收；这里只管有内容但无主的
            continue;
        }
        let owned = files.iter().any(|f| referenced.contains(&normalize(f)));
        if owned {
            continue;
        }
        // 无主：目录内最新 mtime 还在宽限期内 → 不动（可能刚被写进来还没登记）
        if files.iter().any(|f| within_grace(f, now, cfg.grace_sec)) {
            continue;
        }
        let mut bytes = 0u64;
        for f in &files {
            bytes += std::fs::metadata(f).map(|m| m.len()).unwrap_or(0);
        }
        match std::fs::remove_dir_all(&date_dir) {
            Ok(()) => {
                report.staging_dirs += 1;
                report.staging_bytes += bytes;
            }
            Err(e) => report.errors.push(format!("{}: {e}", date_dir.display())),
        }
    }
    report
}

/// 崩溃残留的临时工作目录名：`Layout::temp_dir_beside` 生成
/// `.tmp-<pid>-<tag>-<stem>-work`（合并用 tag=merge）。
fn is_tmp_work_dir(name: &str) -> bool {
    name.starts_with(".tmp-") && name.ends_with("-work")
}

/// 目录树（含目录自身与全部子项）的最新 mtime（毫秒）；一个都读不到返回 `None`。
fn newest_mtime_ms(root: &Path) -> Option<i64> {
    let mut newest = mtime_ms(root);
    let Ok(rd) = std::fs::read_dir(root) else {
        return newest;
    };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else {
            continue;
        };
        let m = if ft.is_dir() {
            newest_mtime_ms(&p)
        } else {
            mtime_ms(&p)
        };
        if let Some(m) = m {
            newest = Some(newest.map_or(m, |n| n.max(m)));
        }
    }
    newest
}

/// 目录树内文件总字节数（读不到算 0）。
fn tree_bytes(root: &Path) -> u64 {
    let mut files = Vec::new();
    if walk_files_skip_damaged(root, &mut files).is_err() {
        return 0;
    }
    files
        .iter()
        .filter_map(|f| std::fs::metadata(f).ok())
        .map(|m| m.len())
        .sum()
}

/// 清扫 staging 里崩溃残留的**非空**合并工作目录（§5.1）。
///
/// `Layout::temp_dir_beside` 生成 `.tmp-<pid>-merge-<stem>-work`，合并成功路径
/// 只删内部 `group_xxx` 子目录、不删 work 根；进程若在合并中途被 kill，整棵
/// 含归零片/中间产物的目录树会留在日期目录里。它非空，`sweep_empty_dirs`
/// 删不掉；日期目录又因「无主日期目录」判据只看顶层文件而被跳过（顶层没有
/// 普通文件），于是永久残留。
///
/// 判据：目录名形如 `.tmp-*-work`，且整棵子树最新 mtime 早于
/// [`STALE_WORK_GRACE_SEC`]（正在合并的目录一直在写文件，mtime 不断刷新，
/// 不会被误删）。命中后递归删除，并自日期目录向上把随之变空的
/// `日期/host/平台` 链一并删掉（到 staging 根为止，不含根）——否则 staging 里
/// 会永远留着一层「界面上删不掉的空文件夹」。
pub fn sweep_stale_work_dirs(staging: &Path, now: i64) -> JanitorReport {
    let mut report = JanitorReport::default();
    let mut dirs = Vec::new();
    if let Err(e) = collect_dirs_skip_damaged(staging, &mut dirs) {
        report.errors.push(format!("扫描 staging 失败：{e}"));
        return report;
    }
    for d in dirs {
        let name = d.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if !is_tmp_work_dir(name) {
            continue;
        }
        // 拿不到 mtime 或还在宽限期内：保守不动（可能正在合并）
        let Some(newest) = newest_mtime_ms(&d) else {
            continue;
        };
        if now - newest < STALE_WORK_GRACE_SEC * 1000 {
            continue;
        }
        let bytes = tree_bytes(&d);
        match std::fs::remove_dir_all(&d) {
            Ok(()) => {
                report.work_dirs += 1;
                report.work_bytes += bytes;
                // work 目录一删，日期/host/平台 这条链可能整串变空。janitor 的
                // 空目录清扫只覆盖 archive，staging 不顺手清就会永远挂着一层
                // 「删不掉的空文件夹」（实测 `pandatv/<host>/<date>` 残留）。
                let mut cur = d.parent().filter(|p| p.starts_with(staging));
                while let Some(p) = cur {
                    if p == staging || std::fs::remove_dir(p).is_err() {
                        break;
                    }
                    report.empty_dirs += 1;
                    cur = p.parent().filter(|up| up.starts_with(staging));
                }
            }
            Err(e) => report.errors.push(format!("{}: {e}", d.display())),
        }
    }
    report
}

/// 手动一键清理认作的临时文件后缀（小写比较）。
const JUNK_SUFFIXES: &[&str] = &[
    ".tmp",
    ".part",
    ".partial",
    ".download",
    ".crdownload",
    ".inflight",
    ".lock",
    ".swp",
    ".swx",
    ".aria2",
];

/// 手动一键清理认作的垃圾文件名（小写比较）。
const JUNK_NAMES: &[&str] = &[".ds_store", "thumbs.db", "desktop.ini"];

/// 文件名是否像临时/垃圾文件。
fn is_junk_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    JUNK_NAMES.contains(&low.as_str())
        || JUNK_SUFFIXES.iter().any(|s| low.ends_with(s))
        || low.contains(".muxtmp-")
        || low.starts_with(".agora-part-")
        || low == ".agora-concat.txt"
}

/// 周期清扫认作死残骸的 Agora 裸流/封装中间文件（音频 `.ogg` 不可能是最终归档片）。
fn is_agora_raw_residue(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.ends_with(".h264") || low.ends_with(".ogg")
}

/// `.idx` 是否存在同名媒体兄弟（`X.idx` ←→ `X.<任意媒体扩展>`）。
///
/// 读不了目录时保守返回 `true`（当它有媒体），宁可少删不可误删。
fn index_has_media(idx: &Path) -> bool {
    let (Some(stem), Some(parent)) = (idx.file_stem(), idx.parent()) else {
        return true;
    };
    match std::fs::read_dir(parent) {
        Ok(rd) => rd.flatten().any(|e| {
            let p = e.path();
            p != idx && p.file_stem() == Some(stem) && is_media(&p)
        }),
        Err(_) => true,
    }
}

/// 递归收集文件，跳过 `damaged/` 子树（坏产物由收尾流程管理，手动清理不碰）。
fn walk_files_skip_damaged(root: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let rd = match std::fs::read_dir(root) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else {
            continue;
        };
        let p = e.path();
        if ft.is_dir() {
            let skip = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("damaged"));
            if !skip {
                walk_files_skip_damaged(&p, out)?;
            }
        } else if ft.is_file() {
            out.push(p);
        }
    }
    out.sort();
    Ok(())
}

/// 递归收集目录，跳过 `damaged/` 子树。
fn collect_dirs_skip_damaged(root: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let rd = match std::fs::read_dir(root) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for e in rd.flatten() {
        if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let p = e.path();
        let skip = p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("damaged"));
        if skip {
            continue;
        }
        out.push(p.clone());
        collect_dirs_skip_damaged(&p, out)?;
    }
    Ok(())
}

/// 手动一键清理 staging 里的无引用垃圾残骸，并自底向上删空目录。
///
/// 与 [`sweep_staging`] 的区别是粒度：周期 janitor 以「日期目录」为单位整体
/// 删，这里逐**文件**判定——同一目录里有效的分片会留下、旁边的残骸会清掉。
/// 判据见 [`is_junk_name`] / 0 字节 / 孤儿 `.idx` / 小于 `min_archive_bytes`
/// 的媒体，并沿用两条安全线：`referenced` 引用的文件不动、宽限期内不动。
/// 周期 janitor 文件级死文件清扫（`docs/03` §5.1）：只清不在 `referenced` 且已过
/// 宽限期的无争议残骸（垃圾/临时名、0 字节、无媒体兄弟的孤儿 `.idx`、Agora 裸流残骸），
/// 保留正常未引用的 `.mp4/.ts/.flv` 及有效 `.idx`（供合并目录兜底或人工找回）。
pub fn sweep_staging_dead_files(
    staging: &Path,
    referenced: &HashSet<PathBuf>,
    cfg: &JanitorConfig,
    now: i64,
) -> JanitorReport {
    let mut report = JanitorReport::default();
    let mut files = Vec::new();
    if let Err(e) = walk_files_skip_damaged(staging, &mut files) {
        report.errors.push(format!("扫描 staging 死文件失败：{e}"));
        return report;
    }
    for f in files {
        if referenced.contains(&normalize(&f)) || within_grace(&f, now, cfg.grace_sec) {
            continue;
        }
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let low = name.to_ascii_lowercase();
        let len = match std::fs::metadata(&f) {
            Ok(m) if m.is_file() => m.len(),
            _ => continue,
        };
        let dead = is_junk_name(name)
            || is_agora_raw_residue(name)
            || len == 0
            || (low.ends_with(".idx") && !index_has_media(&f));
        if !dead {
            continue;
        }
        match std::fs::remove_file(&f) {
            Ok(()) => {
                report.staging_files += 1;
                report.staging_bytes += len;
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                report.errors.push(format!("{}: {e}", f.display()));
            }
            Err(_) => {}
        }
    }
    report
}

pub fn sweep_staging_junk(
    staging: &Path,
    referenced: &HashSet<PathBuf>,
    cfg: &JanitorConfig,
    now: i64,
) -> JanitorReport {
    let mut report = JanitorReport::default();
    let mut files = Vec::new();
    if let Err(e) = walk_files_skip_damaged(staging, &mut files) {
        report.errors.push(format!("扫描 staging 失败：{e}"));
        return report;
    }
    for f in files {
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let len = match std::fs::metadata(&f) {
            Ok(m) => m.len(),
            Err(e) => {
                report.errors.push(format!("{}: {e}", f.display()));
                continue;
            }
        };
        let junk = is_junk_name(name)
            || len == 0
            || (name.to_ascii_lowercase().ends_with(".idx") && !index_has_media(&f))
            || (is_media(&f) && cfg.min_archive_bytes > 0 && len < cfg.min_archive_bytes);
        if !junk || referenced.contains(&normalize(&f)) || within_grace(&f, now, cfg.grace_sec) {
            continue;
        }
        match std::fs::remove_file(&f) {
            Ok(()) => {
                report.fragments += 1;
                report.fragment_bytes += len;
            }
            Err(e) => report.errors.push(format!("{}: {e}", f.display())),
        }
    }

    let mut dirs = Vec::new();
    if let Err(e) = collect_dirs_skip_damaged(staging, &mut dirs) {
        report.errors.push(format!("扫描目录失败：{e}"));
        return report;
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        if d == staging {
            continue;
        }
        if std::fs::remove_dir(&d).is_ok() {
            report.empty_dirs += 1;
        }
    }
    report
}

/// 清扫 archive 里的失败碎片（§8.2）：小于阈值且**非 0 字节**。
///
/// 0 字节单独放过：那是「刚 create 还没写」的现场，删了会让正在收尾的会话
/// 找不到目标文件。真正的 0 字节残骸由收尾流程判 `Empty` 送 `damaged/`。
pub fn sweep_archive_fragments(archive: &Path, cfg: &JanitorConfig, now: i64) -> JanitorReport {
    let mut report = JanitorReport::default();
    let mut files = Vec::new();
    if let Err(e) = collect_media_files(archive, &mut files) {
        report.errors.push(format!("扫描 archive 失败：{e}"));
        return report;
    }
    for f in files {
        let len = match std::fs::metadata(&f) {
            Ok(m) => m.len(),
            Err(e) => {
                report.errors.push(format!("{}: {e}", f.display()));
                continue;
            }
        };
        if len == 0 || len >= cfg.min_archive_bytes {
            continue;
        }
        if within_grace(&f, now, cfg.grace_sec) {
            continue;
        }
        match std::fs::remove_file(&f) {
            Ok(()) => {
                report.fragments += 1;
                report.fragment_bytes += len;
            }
            Err(e) => report.errors.push(format!("{}: {e}", f.display())),
        }
    }
    report
}

/// 一个待淘汰候选。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionCandidate {
    /// 路径。
    pub path: PathBuf,
    /// 字节数。
    pub bytes: u64,
    /// mtime（毫秒）。
    pub mtime_ms: i64,
    /// 是否已被质量校验标记为可疑成品（§9.2 `delete_suspect_first`）。
    pub suspect: bool,
}

impl RetentionCandidate {
    /// 普通候选。
    pub fn new(path: PathBuf, bytes: u64, mtime_ms: i64) -> Self {
        Self {
            path,
            bytes,
            mtime_ms,
            suspect: false,
        }
    }

    /// 标为可疑成品。
    pub fn with_suspect(mut self, suspect: bool) -> Self {
        self.suspect = suspect;
        self
    }
}

/// 按策略从候选里算出该淘汰谁（**纯函数**，方便单测；不碰文件系统）。
///
/// 顺序：按天 → 按容量 → 按条数。三条同时满足才停手。`available_bytes` 是
/// 归档根所在磁盘的剩余空间（用于 `reserve_bytes` 硬预留检查），`None` 表示
/// 不检查。
///
/// 返回要删的下标（升序无关，调用方按自己顺序处理）。**同一轮里删过的文件
/// 不会重复计入**。
///
/// # 两套排序
///
/// - **按天**用纯时间序：到期就是到期，不该因为「这片可疑」而提前或推后。
/// - **按容量/硬预留**用「可疑优先 + 时间序」：`delete_suspect_first` 的语义是
///   「配额压力下先牺牲已标记可疑的旧片」，所以可疑品在同等紧迫度里排前面。
///   若不分两套，可疑品会在按天阶段抢占名额，把没到期的正常片挤出去。
pub fn plan_retention(
    candidates: &[RetentionCandidate],
    policy: &RetentionPolicy,
    now: i64,
    reserve_bytes: u64,
    available_bytes: Option<u64>,
    batch: usize,
) -> Vec<usize> {
    let mut doomed: Vec<usize> = Vec::new();
    let mut chosen: HashSet<usize> = HashSet::new();

    // 按 mtime 旧→新（最旧优先）
    let mut by_age: Vec<usize> = (0..candidates.len()).collect();
    by_age.sort_by_key(|&i| (candidates[i].mtime_ms, candidates[i].path.clone()));

    // 配额压力下的优先级序：可疑品优先，其次最旧优先
    let mut by_priority = by_age.clone();
    if policy.delete_suspect_first {
        by_priority.sort_by_key(|&i| {
            (
                !candidates[i].suspect,
                candidates[i].mtime_ms,
                candidates[i].path.clone(),
            )
        });
    }

    // 1) 按天：超龄全删
    if policy.max_retain_days > 0 {
        let cutoff = now - policy.max_retain_days.saturating_mul(86_400_000);
        for &i in &by_age {
            if candidates[i].mtime_ms < cutoff && chosen.insert(i) {
                doomed.push(i);
            }
        }
    }

    // 2) 按容量：剩余总量超配额 → 从最旧（可疑优先）继续删
    if policy.max_total_gb > 0 {
        let quota = vigilrec_config::units::gb_to_bytes_i64(policy.max_total_gb);
        let mut total: u64 = candidates.iter().map(|c| c.bytes).sum();
        for &i in &by_priority {
            if total <= quota {
                break;
            }
            if chosen.contains(&i) {
                continue;
            }
            if chosen.insert(i) {
                total = total.saturating_sub(candidates[i].bytes);
                doomed.push(i);
            }
        }
    }

    // 3) 硬预留：删到「剩余空间 ≥ reserve_bytes」为止（红线 10）
    if reserve_bytes > 0 {
        if let Some(avail) = available_bytes {
            let mut free = avail;
            for &i in &by_priority {
                if free >= reserve_bytes {
                    break;
                }
                if chosen.contains(&i) {
                    continue;
                }
                if chosen.insert(i) {
                    free = free.saturating_add(candidates[i].bytes);
                    doomed.push(i);
                }
            }
        }
    }

    // 4) 每轮上限：只保留最旧的 batch 个
    if batch > 0 && doomed.len() > batch {
        doomed.sort_by_key(|&i| (candidates[i].mtime_ms, candidates[i].path.clone()));
        doomed.truncate(batch);
    }
    doomed
}

/// 按条数淘汰：每个 `<platform>/<host>` 只保留最近 N 场（§8.3 的 `max_items`）。
///
/// 与 [`plan_retention`] 分开是因为它**必须分组**：全局取最旧 N 个会让长期
/// 不播的房间被整组清空，而活跃房间一个不删。
pub fn plan_max_items(
    candidates: &[RetentionCandidate],
    root: &Path,
    max_items: i64,
) -> Vec<usize> {
    if max_items <= 0 {
        return Vec::new();
    }
    let limit = max_items as usize;
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, c) in candidates.iter().enumerate() {
        groups.entry(room_key(&c.path, root)).or_default().push(i);
    }
    let mut doomed = Vec::new();
    for (_, mut idxs) in groups {
        if idxs.len() <= limit {
            continue;
        }
        // 新的留、旧的删
        idxs.sort_by_key(|&i| {
            std::cmp::Reverse((candidates[i].mtime_ms, candidates[i].path.clone()))
        });
        for &i in idxs.iter().skip(limit) {
            doomed.push(i);
        }
    }
    doomed.sort_unstable();
    doomed
}

/// 从归档路径取 `<platform>/<host>` 分组键；取不到时退回父目录名。
fn room_key(path: &Path, root: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    match parts.len() {
        0 => String::new(),
        1 => String::new(),
        2 => parts[0].clone(),
        _ => format!("{}/{}", parts[0], parts[1]),
    }
}

/// 执行留存淘汰（按天/容量/条数 + 宽限期）。
///
/// 不传磁盘剩余空间，`reserve_bytes` 硬预留闸不生效。生产路径请用
/// [`sweep_retention_with_space`]——只按配额删会在「配额远大于磁盘」时把盘写爆
/// （设计红线 10）。
pub fn sweep_retention(archive: &Path, cfg: &JanitorConfig, now: i64) -> JanitorReport {
    sweep_retention_with_space(archive, cfg, now, None)
}

/// 执行留存淘汰，并把归档根所在盘的剩余空间喂给硬预留闸。
pub fn sweep_retention_with_space(
    archive: &Path,
    cfg: &JanitorConfig,
    now: i64,
    available_bytes: Option<u64>,
) -> JanitorReport {
    let mut report = JanitorReport::default();
    let mut files = Vec::new();
    if let Err(e) = collect_media_files(archive, &mut files) {
        report.errors.push(format!("扫描 archive 失败：{e}"));
        return report;
    }
    let mut candidates: Vec<RetentionCandidate> = Vec::new();
    for f in files {
        if within_grace(&f, now, cfg.grace_sec) {
            continue;
        }
        let (Some(len), Some(m)) = (std::fs::metadata(&f).map(|x| x.len()).ok(), mtime_ms(&f))
        else {
            continue;
        };
        let suspect = vigilrec_state::suspect::is_marked(&f);
        candidates.push(RetentionCandidate {
            path: f,
            bytes: len,
            mtime_ms: m,
            suspect,
        });
    }

    let mut doomed = plan_retention(
        &candidates,
        &cfg.retention,
        now,
        cfg.reserve_bytes,
        available_bytes,
        cfg.batch,
    );
    let by_items = plan_max_items(&candidates, archive, cfg.retention.max_items);
    let mut set: HashSet<usize> = doomed.iter().copied().collect();
    for i in by_items {
        if set.insert(i) {
            doomed.push(i);
        }
    }
    doomed.sort_unstable();

    for i in doomed {
        let c = &candidates[i];
        match std::fs::remove_file(&c.path) {
            Ok(()) => {
                report.retained_out += 1;
                report.retained_bytes += c.bytes;
            }
            Err(e) => report.errors.push(format!("{}: {e}", c.path.display())),
        }
    }
    report
}

/// 自底向上删空目录（archive 与 staging 周期清理共用）。
///
/// 「只剩 OS 元数据」也算空目录：用户在 Finder 里浏览一次 staging/archive，
/// 就会在每个目录写下 `.DS_Store`，`remove_dir` 永远失败，留下删不掉的空壳。
/// 这里先删这类垃圾再删目录；含真实文件的目录一律不动。
pub fn sweep_empty_dirs(root: &Path) -> JanitorReport {
    let mut report = JanitorReport::default();
    let mut dirs = Vec::new();
    if let Err(e) = collect_dirs(root, &mut dirs) {
        report.errors.push(format!("扫描目录失败：{e}"));
        return report;
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        if d == root {
            continue;
        }
        if std::fs::remove_dir(&d).is_ok() {
            report.empty_dirs += 1;
            continue;
        }
        // 目录非空：只有全是 OS 元数据垃圾时才清掉再重试，避免误删真实文件。
        if prune_os_junk_only(&d) && std::fs::remove_dir(&d).is_ok() {
            report.empty_dirs += 1;
        }
    }
    report
}

/// 目录内**只**含 OS 元数据垃圾时删掉它们并返回 `true`；含任何真实内容返回
/// `false`，调用方此时不得再删目录。目录本来就空（`remove_dir` 因其它原因失败）
/// 也返回 `false`。
fn prune_os_junk_only(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut junk = Vec::new();
    for e in rd.flatten() {
        let is_file = e.file_type().map(|t| t.is_file()).unwrap_or(false);
        let name = e.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        if !is_file || !is_os_junk(name) {
            return false;
        }
        junk.push(e.path());
    }
    if junk.is_empty() {
        return false;
    }
    for p in &junk {
        if std::fs::remove_file(p).is_err() {
            return false;
        }
    }
    true
}

/// 「删除文件夹」的目录清理结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PurgeDirReport {
    /// 删掉的 OS 元数据垃圾文件数（`.DS_Store` 等）。
    pub junk_files: usize,
    /// 删掉的目录数（含目标目录本身）。
    pub removed_dirs: usize,
    /// 因有非索引/未知文件而保留下来的文件数。
    pub kept_files: usize,
    /// 出错记录（不中断清理）。
    pub errors: Vec<String>,
}

/// OS 生成的元数据文件名：删掉不影响任何录制产物。
fn is_os_junk(name: &str) -> bool {
    name == ".DS_Store" || name == "Thumbs.db" || name == "desktop.ini" || name.starts_with("._")
}

impl PurgeDirReport {
    fn merge(&mut self, other: PurgeDirReport) {
        self.junk_files += other.junk_files;
        self.removed_dirs += other.removed_dirs;
        self.kept_files += other.kept_files;
        self.errors.extend(other.errors);
    }
}

/// 删掉一组目录**直接包含**的 OS 元数据垃圾（不递归、不删目录）。
fn purge_junk_files(dirs: &[PathBuf], report: &mut PurgeDirReport) {
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if !ft.is_file() || !e.file_name().to_str().is_some_and(is_os_junk) {
                continue;
            }
            let p = e.path();
            match std::fs::remove_file(&p) {
                Ok(()) => report.junk_files += 1,
                Err(err) => report.errors.push(format!("{}: {err}", p.display())),
            }
        }
    }
}

/// 清理一个目录：先删 OS 元数据垃圾，再自底向上删空目录（含目标目录自身）。
///
/// 前端「删除文件夹」在删完索引内成品后调用它：`.DS_Store` 这类不在索引里的
/// 文件会让目录永远非空，导致成品删光后还留一个空壳。这里**只删垃圾和空目录**，
/// 非索引的媒体/未知文件一律保留，并把数量回传给 UI 提示用户。
pub fn purge_dir(root: &Path) -> PurgeDirReport {
    let mut report = PurgeDirReport::default();
    let mut dirs = vec![root.to_path_buf()];
    if let Err(e) = collect_dirs(root, &mut dirs) {
        report.errors.push(format!("扫描目录失败：{e}"));
        return report;
    }

    purge_junk_files(&dirs, &mut report);

    // 深的先删，父目录才可能变空；目标目录本身也删。
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        let empty = std::fs::read_dir(&d)
            .map(|mut rd| rd.next().is_none())
            .unwrap_or(false);
        if !empty {
            if let Ok(rd) = std::fs::read_dir(&d) {
                report.kept_files += rd
                    .flatten()
                    .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                    .count();
            }
            continue;
        }
        if std::fs::remove_dir(&d).is_ok() {
            report.removed_dirs += 1;
        }
    }
    report
}

/// 删除单个成品后的定向收尾：清掉起始目录里的 OS 元数据垃圾，目录空了就删，
/// 再对父目录重复，直到 `stop_at`（不含）或遇到非空目录。
///
/// 与 [`purge_dir`] 的区别：不递归下探其他子目录，只沿删除点向上收；
/// 给 `DELETE /api/artifacts/{id}` 用，删一个文件不必扫整棵归档树。
pub fn prune_empty_ancestors(start: &Path, stop_at: &Path) -> PurgeDirReport {
    let mut report = PurgeDirReport::default();
    let Ok(stop_at) = std::fs::canonicalize(stop_at) else {
        return report;
    };
    let Ok(start) = std::fs::canonicalize(start) else {
        return report;
    };
    if !start.starts_with(&stop_at) || start == stop_at {
        return report;
    }
    let mut cur = start;
    while cur != stop_at {
        purge_junk_files(std::slice::from_ref(&cur), &mut report);
        let empty = std::fs::read_dir(&cur)
            .map(|mut rd| rd.next().is_none())
            .unwrap_or(false);
        if !empty {
            if let Ok(rd) = std::fs::read_dir(&cur) {
                report.kept_files += rd
                    .flatten()
                    .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                    .count();
            }
            break;
        }
        if std::fs::remove_dir(&cur).is_err() {
            break;
        }
        report.removed_dirs += 1;
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == stop_at || !parent.starts_with(&stop_at) {
            break;
        }
        cur = parent.to_path_buf();
    }
    report
}

/// 清理整个归档根：根下垃圾文件 + 每个子目录递归清理（垃圾与空目录）。
///
/// 给「清理空壳」用：前端 `/api/fs/list` 默认过滤隐藏项，`.DS_Store` 这类
/// 只剩垃圾的目录在 UI 里根本看不到，只能由后端整树扫一遍。归档根本身不删。
pub fn purge_archive(root: &Path) -> PurgeDirReport {
    let mut report = PurgeDirReport::default();
    purge_junk_files(&[root.to_path_buf()], &mut report);
    let children = match std::fs::read_dir(root) {
        Ok(rd) => rd
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| e.path())
            .collect::<Vec<_>>(),
        Err(e) => {
            report.errors.push(format!("扫描归档根失败：{e}"));
            return report;
        }
    };
    for child in children {
        report.merge(purge_dir(&child));
    }
    report
}

/// 跑一轮完整清扫（staging + archive 碎片 + 留存 + 空目录）。
///
/// `available_bytes` 是 archive 根所在盘的剩余空间，喂给硬预留闸（红线 10）。
/// `None` 表示探不到——此时硬预留闸不生效，但仍会按配额删。
pub fn sweep(
    staging: &Path,
    archive: &Path,
    referenced: &HashSet<PathBuf>,
    cfg: &JanitorConfig,
    now: i64,
    available_bytes: Option<u64>,
) -> JanitorReport {
    let mut report = sweep_staging(staging, referenced, cfg, now);
    report.merge(sweep_staging_dead_files(staging, referenced, cfg, now));
    report.merge(sweep_stale_work_dirs(staging, now));
    report.merge(sweep_archive_fragments(archive, cfg, now));
    report.merge(sweep_retention_with_space(
        archive,
        cfg,
        now,
        available_bytes,
    ));
    report.merge(sweep_empty_dirs(archive));
    // staging 的空目录一并清（活跃会话的目录非空，不会被动）
    let mut st = sweep_empty_dirs(staging);
    report.empty_dirs += st.empty_dirs;
    report.errors.append(&mut st.errors);
    report
}

/// 列出 `staging/<platform>/<host>/<date>` 形态的全部日期目录。
pub fn date_dirs(staging: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let l1 = match std::fs::read_dir(staging) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    for platform in l1.flatten() {
        if !platform.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        for host in std::fs::read_dir(platform.path())?.flatten() {
            if !host.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            for date in std::fs::read_dir(host.path())?.flatten() {
                if date.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    out.push(date.path());
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

fn list_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir)?.flatten() {
        if e.file_type().map(|t| t.is_file()).unwrap_or(false) {
            out.push(e.path());
        }
    }
    out.sort();
    Ok(out)
}

fn collect_media_files(root: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let rd = match std::fs::read_dir(root) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for e in rd.flatten() {
        let ft = match e.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let p = e.path();
        if ft.is_dir() {
            collect_media_files(&p, out)?;
        } else if ft.is_file() && is_media(&p) {
            out.push(p);
        }
    }
    out.sort();
    Ok(())
}

fn collect_dirs(root: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let rd = match std::fs::read_dir(root) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for e in rd.flatten() {
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            let p = e.path();
            out.push(p.clone());
            collect_dirs(&p, out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: usize) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, vec![0u8; bytes]).unwrap();
    }

    fn cand(name: &str, bytes: u64, mtime_ms: i64) -> RetentionCandidate {
        RetentionCandidate::new(PathBuf::from(name), bytes, mtime_ms)
    }

    #[test]
    fn grace_protects_fresh_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.mp4");
        write(&p, 10);
        let now = now_ms();
        assert!(within_grace(&p, now, 600));
        // 负数宽限期等于没有宽限，但也不能 panic
        assert!(!within_grace(&p, now + 10_000_000, -1));
    }

    #[test]
    fn missing_file_is_treated_as_fresh() {
        let dir = tempfile::tempdir().unwrap();
        assert!(within_grace(&dir.path().join("nope"), now_ms(), 0));
    }

    fn junk_cfg() -> JanitorConfig {
        JanitorConfig {
            grace_sec: 0,
            min_archive_bytes: 1024,
            ..JanitorConfig::default()
        }
    }

    /// 手动清理只动「无引用 + 像垃圾」的文件：有效片与配对的 `.idx` 必须留下。
    #[test]
    fn manual_cleanup_removes_only_unreferenced_junk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let day = root.join("stripchat/host/20261208");
        let live = day.join("live.mp4");
        let tmp = day.join("part.tmp");
        let zero = day.join("zero.mp4");
        let orphan_idx = day.join("b.idx");
        let paired_idx = day.join("c.idx");
        let small = day.join("small.flv");
        write(&live, 4 * 1024);
        write(&tmp, 16);
        write(&zero, 0);
        write(&orphan_idx, 8);
        write(&paired_idx, 8);
        write(&day.join("c.mp4"), 4 * 1024);
        write(&small, 16);

        let mut referenced = HashSet::new();
        referenced.insert(normalize(&live));
        let r = sweep_staging_junk(root, &referenced, &junk_cfg(), now_ms());

        assert!(live.exists(), "被引用文件必须保留");
        assert!(!tmp.exists(), "临时后缀要清");
        assert!(!zero.exists(), "0 字节残骸要清");
        assert!(!orphan_idx.exists(), "孤儿 idx 要清");
        assert!(paired_idx.exists(), "有同名媒体的 idx 要保留");
        assert!(!small.exists(), "小于阈值的无引用媒体要清");
        assert_eq!(r.fragments, 4);
        assert_eq!(r.fragment_bytes, 16 + 8 + 16);
        assert!(r.errors.is_empty(), "{:?}", r.errors);
    }

    /// 两条安全线：宽限期内的文件不动，`damaged/` 整棵子树不碰。
    #[test]
    fn manual_cleanup_keeps_fresh_files_and_damaged_subtree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let fresh = root.join("p/h/20261208/fresh.tmp");
        let damaged = root.join("p/h/damaged/x.tmp");
        write(&fresh, 4);
        write(&damaged, 4);
        let cfg = JanitorConfig {
            grace_sec: DEFAULT_GRACE_SEC,
            min_archive_bytes: 1024,
            ..JanitorConfig::default()
        };
        let r = sweep_staging_junk(root, &HashSet::new(), &cfg, now_ms());
        assert!(fresh.exists(), "宽限期内不动");
        assert!(damaged.exists(), "damaged/ 不碰");
        assert_eq!(r.fragments, 0);
    }

    /// 空目录自底向上删干净，但 staging 根本身不能删。
    #[test]
    fn manual_cleanup_removes_empty_dirs_bottom_up() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let empty = root.join("p/h/20261208");
        std::fs::create_dir_all(&empty).unwrap();
        let r = sweep_staging_junk(root, &HashSet::new(), &junk_cfg(), now_ms());
        assert!(!empty.exists());
        assert!(root.exists(), "根不能删");
        assert_eq!(r.empty_dirs, 3, "日期/主播/平台三级都空");
    }

    #[test]
    fn retention_by_days_deletes_expired() {
        let now = 100 * 86_400_000i64;
        let policy = RetentionPolicy {
            max_retain_days: 10,
            ..Default::default()
        };
        let cands = vec![
            cand("old.mp4", 100, now - 20 * 86_400_000),
            cand("fresh.mp4", 100, now - 86_400_000),
        ];
        let doomed = plan_retention(&cands, &policy, now, 0, None, 0);
        assert_eq!(doomed, vec![0]);
    }

    #[test]
    fn suspect_is_evicted_before_fresher_normal_media() {
        // §9.2 `delete_suspect_first`：配额压力下先牺牲可疑旧片，
        // 而不是机械按时间删（可疑品可能是最近的，但内容已经坏了）
        let gb = 1024 * 1024 * 1024u64;
        let policy = RetentionPolicy {
            max_total_gb: 1,
            delete_suspect_first: true,
            ..Default::default()
        };
        let cands = vec![
            // 最新但可疑
            cand("new_suspect.mp4", gb / 2, 900).with_suspect(true),
            cand("old_ok.mp4", gb / 2, 100),
            cand("mid_ok.mp4", gb / 2, 500),
        ];
        let doomed = plan_retention(&cands, &policy, 0, 0, None, 0);
        assert_eq!(doomed, vec![0], "应删可疑片而不是最旧的正常片");
    }

    #[test]
    fn suspect_priority_can_be_disabled() {
        let gb = 1024 * 1024 * 1024u64;
        let policy = RetentionPolicy {
            max_total_gb: 1,
            delete_suspect_first: false,
            ..Default::default()
        };
        let cands = vec![
            cand("new_suspect.mp4", gb / 2, 900).with_suspect(true),
            cand("old_ok.mp4", gb / 2, 100),
            cand("mid_ok.mp4", gb / 2, 500),
        ];
        let doomed = plan_retention(&cands, &policy, 0, 0, None, 0);
        assert_eq!(doomed, vec![1], "关掉后回到纯时间序：删最旧");
    }

    #[test]
    fn age_based_eviction_ignores_suspect_flag() {
        // 按天阶段必须用纯时间序：到期就是到期，可疑标记不改变谁到期
        let day = 86_400_000i64;
        let policy = RetentionPolicy {
            max_retain_days: 1,
            delete_suspect_first: true,
            ..Default::default()
        };
        let cands = vec![
            cand("expired_ok.mp4", 10, 0),
            cand("expired_suspect.mp4", 10, 1_000),
            cand("fresh_suspect.mp4", 10, 2 * day).with_suspect(true),
        ];
        let doomed = plan_retention(&cands, &policy, 3 * day, 0, None, 0);
        assert_eq!(doomed, vec![0, 1], "只删到期的两个，与可疑标记无关");
    }

    #[test]
    fn sweep_marks_candidates_from_sidecar() {
        // 端到端：旁路标记文件要被 sweep_retention 认出来
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("archive");
        let bad = archive.join("p/h/20261204/bad.mp4");
        let good = archive.join("p/h/20261204/good.mp4");
        write(&bad, 2048);
        write(&good, 2048);
        vigilrec_state::suspect::mark(&bad, &["掉帧率 33%".into()]).unwrap();

        let cfg = JanitorConfig {
            grace_sec: 0,
            min_archive_bytes: 0,
            retention: RetentionPolicy {
                max_total_gb: 1,
                delete_suspect_first: true,
                ..Default::default()
            },
            reserve_bytes: 0,
            batch: RETENTION_BATCH,
        };
        // 配额 1GB 远大于 4KB，不会触发淘汰；用硬预留逼死**一个**文件：
        // 剩余 4096 + 一片 2048 = 6144 ≥ 5000，删一个就够
        let cfg = JanitorConfig {
            reserve_bytes: 5000,
            ..cfg
        };
        let report = sweep_retention_with_space(&archive, &cfg, now_ms(), Some(4096));
        assert_eq!(report.retained_out, 1, "只该删一个");
        assert!(!bad.exists(), "可疑片应先被淘汰");
        assert!(good.exists(), "正常片该留着");
    }

    #[test]
    fn retention_by_total_gb_evicts_oldest_first() {
        let now = 0i64;
        let gb = 1024 * 1024 * 1024u64;
        let policy = RetentionPolicy {
            max_total_gb: 1,
            ..Default::default()
        };
        let cands = vec![
            cand("a.mp4", gb / 2, 300),
            cand("b.mp4", gb / 2, 100),
            cand("c.mp4", gb / 2, 200),
        ];
        let doomed = plan_retention(&cands, &policy, now, 0, None, 0);
        // 总量 1.5GB，配额 1GB → 删最旧的 b(100)，剩 1GB 正好
        assert_eq!(doomed, vec![1]);
    }

    #[test]
    fn reserve_bytes_extends_eviction() {
        let now = 0i64;
        let policy = RetentionPolicy::default(); // 不按天不按容量
        let cands = vec![cand("a.mp4", 1000, 100), cand("b.mp4", 1000, 200)];
        // 剩余 500，硬预留 2000 → 必须再删两个
        let doomed = plan_retention(&cands, &policy, now, 2000, Some(500), 0);
        assert_eq!(doomed.len(), 2);
    }

    #[test]
    fn reserve_is_skipped_without_available_bytes() {
        let policy = RetentionPolicy::default();
        let cands = vec![cand("a.mp4", 1000, 100)];
        assert!(plan_retention(&cands, &policy, 0, 5000, None, 0).is_empty());
    }

    #[test]
    fn batch_caps_single_round() {
        let policy = RetentionPolicy {
            max_retain_days: 1,
            ..Default::default()
        };
        let now = 1000 * 86_400_000i64;
        let cands: Vec<_> = (0..10)
            .map(|i| cand(&format!("{i}.mp4"), 10, now - 5 * 86_400_000 - i))
            .collect();
        let doomed = plan_retention(&cands, &policy, now, 0, None, 3);
        assert_eq!(doomed.len(), 3);
        // 最旧的三个：mtime 最小的是 i 最大者
        assert!(doomed.contains(&9) && doomed.contains(&8) && doomed.contains(&7));
    }

    #[test]
    fn max_items_is_per_room_not_global() {
        let root = Path::new("/arch");
        let cands = vec![
            cand("/arch/douyin/a/20260101/1.mp4", 10, 100),
            cand("/arch/douyin/a/20260101/2.mp4", 10, 200),
            cand("/arch/douyin/a/20260101/3.mp4", 10, 300),
            cand("/arch/douyin/b/20260101/1.mp4", 10, 100),
        ];
        let doomed = plan_max_items(&cands, root, 2);
        // a 房间 3 个 → 删最旧的 1 个；b 房间 1 个 → 不删
        assert_eq!(doomed, vec![0]);
    }

    #[test]
    fn max_items_zero_disables() {
        let cands = vec![cand("/a/b/c/1.mp4", 1, 0)];
        assert!(plan_max_items(&cands, Path::new("/a"), 0).is_empty());
    }

    #[test]
    fn room_key_extracts_two_levels() {
        let root = Path::new("/arch");
        assert_eq!(
            room_key(Path::new("/arch/douyin/room/20260101/x.mp4"), root),
            "douyin/room"
        );
        assert_eq!(room_key(Path::new("/arch/x.mp4"), root), "");
        assert_eq!(room_key(Path::new("/arch/douyin/x.mp4"), root), "douyin");
    }

    #[test]
    fn staging_sweep_keeps_referenced_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let kept = staging.join("douyin/room/20261204/keep.flv");
        let orphan = staging.join("douyin/room/20261203/ghost.flv");
        write(&kept, 16);
        write(&orphan, 16);

        let cfg = JanitorConfig {
            grace_sec: 0,
            ..Default::default()
        };
        let mut referenced = HashSet::new();
        referenced.insert(normalize(&kept));
        let report = sweep_staging(&staging, &referenced, &cfg, now_ms());
        assert_eq!(report.staging_dirs, 1);
        assert!(kept.exists());
        assert!(!orphan.exists());
    }

    #[test]
    fn staging_sweep_skips_empty_date_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        std::fs::create_dir_all(staging.join("p/h/20261204")).unwrap();
        let cfg = JanitorConfig {
            grace_sec: 0,
            ..Default::default()
        };
        let report = sweep_staging(&staging, &HashSet::new(), &cfg, now_ms());
        assert_eq!(report.staging_dirs, 0, "空目录交给 sweep_empty_dirs");
    }

    #[test]
    fn fragment_sweep_ignores_zero_byte_and_large() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("archive");
        write(&archive.join("a/x.mp4"), 0);
        write(&archive.join("a/big.mp4"), 4096);
        let cfg = JanitorConfig {
            grace_sec: 0,
            min_archive_bytes: 2048,
            ..Default::default()
        };
        let report = sweep_archive_fragments(&archive, &cfg, now_ms());
        assert_eq!(report.fragments, 0, "0 字节与超阈值都不算碎片");
        assert!(archive.join("a/x.mp4").exists());
        assert!(archive.join("a/big.mp4").exists());
    }

    #[test]
    fn fragment_sweep_removes_small_nonzero() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("archive");
        let small = archive.join("a/small.mp4");
        write(&small, 100);
        let cfg = JanitorConfig {
            grace_sec: 0,
            min_archive_bytes: 2048,
            ..Default::default()
        };
        let report = sweep_archive_fragments(&archive, &cfg, now_ms());
        assert_eq!(report.fragments, 1);
        assert!(!small.exists());
    }

    #[test]
    fn empty_dir_sweep_is_bottom_up() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("archive");
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        let report = sweep_empty_dirs(&root);
        assert_eq!(report.empty_dirs, 3);
        assert!(root.exists(), "根本身要留着");
    }

    #[test]
    fn empty_dir_sweep_keeps_nonempty() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("archive");
        write(&root.join("a/b/x.mp4"), 10);
        let report = sweep_empty_dirs(&root);
        assert_eq!(report.empty_dirs, 0);
        assert!(root.join("a/b").exists());
    }

    #[test]
    fn empty_dir_sweep_removes_finder_junk_shell() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("staging");
        let shell = root.join("baoyu/host");
        write(&shell.join(".DS_Store"), 10);
        let report = sweep_empty_dirs(&root);
        assert_eq!(report.empty_dirs, 2, "host 与 baoyu 都应删掉");
        assert!(root.exists(), "根本身要留着");
        assert!(!shell.exists());
    }

    #[test]
    fn empty_dir_sweep_keeps_junk_beside_recording() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("staging");
        let room = root.join("baoyu/host");
        write(&room.join("a.mp4"), 10);
        write(&room.join(".DS_Store"), 10);
        let report = sweep_empty_dirs(&root);
        assert_eq!(report.empty_dirs, 0);
        assert!(room.join("a.mp4").exists(), "真实文件不能被误删");
        assert!(room.join(".DS_Store").exists(), "有真实文件时不碰目录");
    }

    #[test]
    fn stale_work_dir_is_removed_but_fresh_kept() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let day = staging.join("baoyu/host/20261217");
        // 崩溃残留：非空合并工作目录（含 group 子目录与中间产物）
        let stale = day.join(".tmp-1-merge-host_20261217_161430-P01-work");
        write(&stale.join("group_000/merged.mp4"), 4096);
        write(&stale.join("group_000/norm_000.mp4"), 4096);
        // 仍在合并：刚写过的文件，宽限期内必须保留
        let fresh = day.join(".tmp-2-merge-host_20261217_161500-P01-work");
        write(&fresh.join("group_000/merged.mp4"), 4096);
        // 无关隐藏目录不能被误删
        let other = day.join(".keep-me");
        write(&other.join("x"), 16);

        // 把 stale 子树的时间回拨到宽限期之外（模拟崩溃遗留）
        let old = std::time::SystemTime::now()
            - std::time::Duration::from_secs((STALE_WORK_GRACE_SEC * 2) as u64);
        for p in [
            stale.clone(),
            stale.join("group_000"),
            stale.join("group_000/merged.mp4"),
            stale.join("group_000/norm_000.mp4"),
        ] {
            std::fs::File::open(&p).unwrap().set_modified(old).unwrap();
        }
        let now = now_ms();
        let report = sweep_stale_work_dirs(&staging, now);
        assert_eq!(
            report.work_dirs, 1,
            "只清过宽限期的合并工作目录：{report:?}"
        );
        assert_eq!(report.work_bytes, 8192);
        assert!(!stale.exists(), "崩溃残留的非空工作目录必须自愈清掉");
        assert!(fresh.exists(), "宽限期内的工作目录不能动");
        assert!(other.exists(), "非合并工作目录不能动");
        assert!(report.errors.is_empty(), "{report:?}");

        let second = sweep_stale_work_dirs(&staging, now);
        assert!(!second.touched_anything(), "第二轮必须幂等：{second:?}");
    }

    #[test]
    fn stale_work_dir_removal_prunes_empty_chain() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let day = staging.join("pandatv/host/20261220");
        let stale = day.join(".tmp-1-merge-host_20261220_100703-P01-work");
        write(&stale.join("group_000/frag_000.mp4"), 1024);
        let old = std::time::SystemTime::now()
            - std::time::Duration::from_secs((STALE_WORK_GRACE_SEC * 2) as u64);
        for p in [
            stale.clone(),
            stale.join("group_000"),
            stale.join("group_000/frag_000.mp4"),
        ] {
            std::fs::File::open(&p).unwrap().set_modified(old).unwrap();
        }
        let report = sweep_stale_work_dirs(&staging, now_ms());
        assert_eq!(report.work_dirs, 1, "{report:?}");
        assert!(!stale.exists());
        assert!(
            !day.exists(),
            "工作目录删掉后变空的日期/host/平台 链必须一并清掉，否则界面永远挂着空文件夹"
        );
        assert!(staging.exists(), "staging 根本身不能删");
    }

    #[test]
    fn full_sweep_removes_stale_merge_work_dir() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let archive = dir.path().join("archive");
        let work = staging.join("douyin/room/20261217/.tmp-1-merge-room_20261217_120000-work");
        write(&work.join("group_000/merged.mp4"), 1024);
        let cfg = JanitorConfig {
            grace_sec: 0,
            min_archive_bytes: 1024,
            ..Default::default()
        };
        let now = now_ms() + STALE_WORK_GRACE_SEC * 2 * 1000;
        let report = sweep(
            &staging,
            &archive,
            &HashSet::new(),
            &cfg,
            now,
            Some(1 << 40),
        );
        assert_eq!(report.work_dirs, 1, "{report:?}");
        assert!(!work.exists());
        assert!(
            !staging.join("douyin/room/20261217").exists(),
            "空日期目录随后应被收掉"
        );
    }

    #[test]
    fn config_from_values() {
        let c = JanitorConfig::new(0, 2, RetentionPolicy::default(), -5);
        assert_eq!(c.grace_sec, DEFAULT_GRACE_SEC);
        assert_eq!(c.min_archive_bytes, 2 * 1024 * 1024);
        assert_eq!(c.reserve_bytes, 0);
    }

    #[test]
    fn report_merge_sums() {
        let mut a = JanitorReport {
            fragments: 1,
            errors: vec!["x".into()],
            ..Default::default()
        };
        let b = JanitorReport {
            fragments: 2,
            empty_dirs: 3,
            ..Default::default()
        };
        a.merge(b);
        assert_eq!(a.fragments, 3);
        assert_eq!(a.empty_dirs, 3);
        assert!(a.has_problems());
        assert!(a.touched_anything());
    }

    #[test]
    fn full_sweep_runs_all_phases() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let archive = dir.path().join("archive");
        write(&staging.join("p/h/20261204/orphan.flv"), 16);
        write(&archive.join("p/h/20261204/small.mp4"), 10);
        let cfg = JanitorConfig {
            grace_sec: 0,
            min_archive_bytes: 1024,
            ..Default::default()
        };
        let report = sweep(
            &staging,
            &archive,
            &HashSet::new(),
            &cfg,
            now_ms(),
            Some(1 << 40),
        );
        assert_eq!(report.staging_dirs, 1);
        assert_eq!(report.fragments, 1);
        assert!(!report.has_problems());
    }

    #[test]
    fn retention_honours_reserve_when_space_is_known() {
        // 配额 10GB 远大于盘：只有硬预留闸能拦住写爆（红线 10）
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("archive");
        write(&archive.join("p/h/20261204/a.mp4"), 2048);
        write(&archive.join("p/h/20261204/b.mp4"), 2048);
        let cfg = JanitorConfig {
            grace_sec: 0,
            min_archive_bytes: 0,
            retention: RetentionPolicy {
                max_total_gb: 10,
                ..Default::default()
            },
            reserve_bytes: 100_000,
            batch: RETENTION_BATCH,
        };
        // 剩余 1000 < 预留 100000：两片都得删
        let report = sweep_retention_with_space(&archive, &cfg, now_ms(), Some(1000));
        assert_eq!(report.retained_out, 2, "硬预留必须压过配额判断");
        // 剩余已经高于预留：配额没超，一个都不删
        let report = sweep_retention_with_space(&archive, &cfg, now_ms(), Some(10_000_000));
        assert_eq!(report.retained_out, 0);
    }

    #[test]
    fn date_dirs_on_missing_root_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(date_dirs(&dir.path().join("nope")).unwrap().is_empty());
    }

    /// R3 守卫：janitor 与 finalize 的清理互斥且幂等。
    ///
    /// - 被活跃会话引用的 staging 文件**永远不删**（哪怕它很旧）；
    /// - 无主且过宽限期的日期目录才删；
    /// - 同一状态连续跑第二轮不得再动任何东西。
    #[test]
    fn repeated_sweep_is_idempotent_and_spares_referenced() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let archive = dir.path().join("archive");
        let live = staging.join("p/h/20261204/live.flv");
        let ghost = staging.join("p/h/20261203/ghost.flv");
        write(&live, 16);
        write(&ghost, 16);
        write(&archive.join("p/h/20261204/small.mp4"), 10);

        let cfg = JanitorConfig {
            grace_sec: 0,
            min_archive_bytes: 1024,
            ..Default::default()
        };
        let mut referenced = HashSet::new();
        referenced.insert(normalize(&live));

        let first = sweep(
            &staging,
            &archive,
            &referenced,
            &cfg,
            now_ms(),
            Some(1 << 40),
        );
        assert_eq!(first.staging_dirs, 1, "无主日期目录应被清");
        assert_eq!(first.fragments, 1, "小碎片应被清");
        assert!(live.exists(), "被引用的活跃文件不能删");
        assert!(!ghost.exists());

        let second = sweep(
            &staging,
            &archive,
            &referenced,
            &cfg,
            now_ms(),
            Some(1 << 40),
        );
        assert!(!second.touched_anything(), "第二轮必须幂等：{second:?}");
        assert!(live.exists());
    }

    #[test]
    fn periodic_sweep_removes_dead_files_and_keeps_normal_unmerged() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let archive = dir.path().join("archive");
        let date = staging.join("p/h/20261204");
        let raw = date.join("host_1.h264");
        let ogg = date.join("host_1.ogg");
        let muxtmp = date.join(".host_1.muxtmp-2.mp4");
        let inter = date.join(".agora-part-2.mp4");
        let orphan_idx = date.join("gone.idx");
        let zero = date.join("empty.mp4");
        for p in [&raw, &ogg, &muxtmp, &inter, &orphan_idx] {
            write(p, 64);
        }
        write(&zero, 0);

        let pending = date.join("keep.mp4");
        let pending_idx = date.join("keep.idx");
        let unref_mp4 = date.join("unref.mp4");
        for p in [&pending, &pending_idx, &unref_mp4] {
            write(p, 128);
        }
        let mut referenced = HashSet::new();
        referenced.insert(normalize(&pending));

        let mut cfg = JanitorConfig {
            grace_sec: 600,
            min_archive_bytes: 0,
            ..Default::default()
        };
        let now = now_ms();
        // 1. 宽限期内：所有新写的死文件都不能动。
        let r1 = sweep(&staging, &archive, &referenced, &cfg, now, Some(1 << 40));
        assert_eq!(r1.staging_files, 0, "宽限期内不清文件：{r1:?}");
        assert!(raw.exists());

        // 2. 过宽限期：无引用的 .h264/.ogg/muxtmp/.agora-part-/孤儿.idx/0字节 全清。
        cfg.grace_sec = 0;
        let r2 = sweep(&staging, &archive, &referenced, &cfg, now, Some(1 << 40));
        assert_eq!(r2.staging_files, 6, "{r2:?}");
        for p in [&raw, &ogg, &muxtmp, &inter, &orphan_idx, &zero] {
            assert!(!p.exists(), "死文件应被删：{}", p.display());
        }
        // 3. 正常未合并分片（含未引用但有有效媒体的 .idx 兄弟与普通未引用 mp4）保留。
        assert!(pending.exists() && pending_idx.exists());
        assert!(unref_mp4.exists(), "正常未引用 mp4 留给合并目录兜底");
        // 空目录链（只剩死文件的目录）若仅留正常 mp4 则保留，幂等第二轮不动。
        let r3 = sweep(&staging, &archive, &referenced, &cfg, now, Some(1 << 40));
        assert!(!r3.touched_anything(), "第二轮必须幂等：{r3:?}");
    }

    /// 「删除文件夹」：`.DS_Store` 不算内容，删完垃圾后空目录（含目标目录）都要消失。
    #[test]
    fn purge_dir_removes_os_junk_and_empty_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let room = tmp.path().join("baoyu/roomA");
        let date = room.join("20261207");
        std::fs::create_dir_all(&date).unwrap();
        write(&room.join(".DS_Store"), 8);
        write(&date.join("._x.mp4"), 8);
        let report = purge_dir(&room);
        assert_eq!(report.junk_files, 2);
        assert!(!room.exists(), "只剩垃圾的目录必须删掉");
        assert_eq!(report.kept_files, 0);
        assert!(report.errors.is_empty(), "{report:?}");
    }

    /// 「清理空壳」：UI 看不到隐藏文件，后端要能整树把只含垃圾的目录删掉。
    #[test]
    fn purge_archive_removes_hidden_only_room_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path();
        let shell = archive.join("baoyu/roomHidden");
        std::fs::create_dir_all(shell.join("20261207")).unwrap();
        write(&shell.join(".DS_Store"), 8);
        write(&shell.join("20261207/.DS_Store"), 8);
        write(&archive.join(".DS_Store"), 8);
        let keep = archive.join("baoyu/roomKeep");
        write(&keep.join("ok.mp4"), 32);

        let report = purge_archive(archive);
        assert!(!shell.exists(), "只含隐藏垃圾的房间目录应被清掉");
        assert!(archive.exists(), "归档根本身必须保留");
        assert!(keep.join("ok.mp4").exists(), "真实成品不能被碰");
        assert_eq!(report.junk_files, 3);
        assert_eq!(report.kept_files, 1);
        assert!(report.errors.is_empty(), "{report:?}");
    }

    /// 非索引文件必须保留，目录不能删，并把「还剩几个」回传给 UI。
    #[test]
    fn purge_dir_keeps_unknown_files() {
        let tmp = tempfile::tempdir().unwrap();
        let room = tmp.path().join("baoyu/roomB");
        std::fs::create_dir_all(&room).unwrap();
        write(&room.join(".DS_Store"), 8);
        write(&room.join("keep.mp4"), 32);
        let report = purge_dir(&room);
        assert_eq!(report.junk_files, 1);
        assert_eq!(report.removed_dirs, 0);
        assert_eq!(report.kept_files, 1);
        assert!(room.join("keep.mp4").exists());
        assert!(!room.join(".DS_Store").exists());
    }

    /// 单文件删除后：清掉同级 `.DS_Store`，空目录沿删除点向上收，归档根不动。
    #[test]
    fn prune_ancestors_removes_empty_chain_and_junk() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("archive");
        let date = archive.join("baoyu/roomA/20261207");
        write(&date.join("x.mp4"), 32);
        write(&date.join(".DS_Store"), 8);
        write(&archive.join("baoyu/roomA/.DS_Store"), 8);
        std::fs::remove_file(date.join("x.mp4")).unwrap();

        let report = prune_empty_ancestors(&date, &archive);
        assert_eq!(report.junk_files, 2);
        assert!(!date.exists(), "日期目录应被删");
        assert!(!archive.join("baoyu/roomA").exists(), "房间目录应被删");
        assert!(!archive.join("baoyu").exists(), "平台目录应被删");
        assert!(archive.exists(), "归档根必须保留");
        assert_eq!(report.kept_files, 0);
        assert!(report.errors.is_empty(), "{report:?}");
    }

    /// 上收遇到非索引文件就停：目录保留，并把保留下来的文件数报给调用方。
    #[test]
    fn prune_ancestors_stops_at_unknown_file() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("archive");
        let room = archive.join("baoyu/roomB");
        let date = room.join("20261207");
        write(&date.join("x.mp4"), 32);
        write(&room.join("keep.mp4"), 16);
        std::fs::remove_file(date.join("x.mp4")).unwrap();

        let report = prune_empty_ancestors(&date, &archive);
        assert!(!date.exists(), "空日期目录仍应删掉");
        assert!(room.exists(), "有文件不能删");
        assert_eq!(report.kept_files, 1);
        assert!(room.join("keep.mp4").exists());
    }
}
