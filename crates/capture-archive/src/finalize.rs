//! 收尾与转移（`docs/3-专题/18-分片落盘与转移.md` §4 / §7）。
//!
//! # 一条铁律：文件先落地，DB 后记录
//!
//! [`place`] 返回成功之后才允许写 `ArtifactRecord`。反过来的顺序（先写 DB 再搬）
//! 一旦进程在两步之间死掉，DB 里就有了一条指向不存在文件的产物记录，之后
//! 每次清理都会试图删它、每次列表都会显示一个播不了的东西，而且**无从判断
//! 它到底是「搬完了没记账」还是「记了账没搬」**。宁可出现「文件在、记录没写」，
//! 那种情况 `recover` 能把产物补登记（文件还在就能认）。
//!
//! # 为什么不用 `remove_dir_all`
//!
//! staging 的日期目录里**同时躺着同房间其它 part 的文件**。收尾时删整个日期
//! 目录，会把还在录的 part 一起删掉——这是本项目明确写进文档的红线。所以
//! [`remove_session`] 只删「本会话的媒体 + 本会话的 `.idx`」，目录清空是
//! [`prune_empty_dirs`] 自底向上的事，且只在 `run` 真正结束后调用。

use std::io;
use std::path::{Path, PathBuf};

use vigilrec_media_ffmpeg::probe::{self, MediaProbe};

use vigilrec_capture_core::run::MB;

/// 收尾判定参数（`docs/3-专题/18-分片落盘与转移.md` §4）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeepRule {
    /// 最小归档字节数（`output.min_archive_mb` × 1MB；0=不限制）。
    pub min_archive_bytes: u64,
    /// 最短有效时长（秒；`recorder.min_valid_duration`，0=不判定）。
    pub min_valid_duration_sec: f64,
}

impl Default for KeepRule {
    fn default() -> Self {
        Self {
            min_archive_bytes: 0,
            min_valid_duration_sec: 0.0,
        }
    }
}

impl KeepRule {
    /// 由配置构造。
    pub fn from_config(min_archive_mb: i64, min_valid_duration_sec: f64) -> Self {
        Self {
            min_archive_bytes: if min_archive_mb > 0 {
                (min_archive_mb as u64).saturating_mul(MB)
            } else {
                0
            },
            min_valid_duration_sec: if min_valid_duration_sec.is_finite()
                && min_valid_duration_sec > 0.0
            {
                min_valid_duration_sec
            } else {
                0.0
            },
        }
    }
}

/// 收尾判定结果。
#[derive(Debug, Clone, PartialEq)]
pub enum KeepVerdict {
    /// 保留并归档。
    Keep,
    /// 文件不存在。
    Missing,
    /// 0 字节（连探测都做不了）。
    Empty,
    /// 小于最小归档字节。
    TooSmall {
        /// 实际字节数。
        bytes: u64,
        /// 门槛字节数。
        min: u64,
    },
    /// 短于最短有效时长。
    TooShort {
        /// 实际时长（秒）。
        duration_sec: f64,
        /// 门槛（秒）。
        min: f64,
    },
}

impl KeepVerdict {
    /// 是否保留。
    pub fn keep(&self) -> bool {
        matches!(self, Self::Keep)
    }

    /// 是否应移入 `damaged/`（有内容但不合格）而非直接删。
    ///
    /// `Missing` / `Empty` 没有可保留的证据，直接删；`TooSmall` / `TooShort`
    /// 有字节有内容，移 `damaged/` 留人工排查。
    pub fn goes_to_damaged(&self) -> bool {
        matches!(self, Self::TooSmall { .. } | Self::TooShort { .. })
    }

    /// 中文原因（事件/日志用）。
    pub fn reason(&self) -> String {
        match self {
            Self::Keep => "keep".into(),
            Self::Missing => "文件缺失".into(),
            Self::Empty => "零字节".into(),
            Self::TooSmall { bytes, min } => format!("过小 {bytes} < {min} 字节"),
            Self::TooShort { duration_sec, min } => format!("过短 {duration_sec:.2}s < {min:.2}s"),
        }
    }
}

/// 判定一个已封口的媒体文件是否该保留。
///
/// `duration_sec` 由调用方给（通常来自 `.idx` 累计或 `ffprobe`），
/// 传 `None` 表示未知——此时不判时长，避免把「探不出来」误判成「太短」。
pub fn judge_keep(
    exists: bool,
    bytes: u64,
    duration_sec: Option<f64>,
    rule: KeepRule,
) -> KeepVerdict {
    if !exists {
        return KeepVerdict::Missing;
    }
    if bytes == 0 {
        return KeepVerdict::Empty;
    }
    if rule.min_archive_bytes > 0 && bytes < rule.min_archive_bytes {
        return KeepVerdict::TooSmall {
            bytes,
            min: rule.min_archive_bytes,
        };
    }
    if rule.min_valid_duration_sec > 0.0 {
        match duration_sec {
            Some(d) if d.is_finite() && d > 0.0 && d < rule.min_valid_duration_sec => {
                KeepVerdict::TooShort {
                    duration_sec: d,
                    min: rule.min_valid_duration_sec,
                }
            }
            _ => KeepVerdict::Keep,
        }
    } else {
        KeepVerdict::Keep
    }
}

/// 探测文件时长（ffprobe 失败或时长不可信时返 `None`）。
pub fn probe_duration(ffprobe: &str, path: &Path) -> Option<f64> {
    probe::probe(ffprobe, path)
        .ok()
        .and_then(|p: MediaProbe| p.playable_duration())
}

/// 转移方式（实际用了哪种，记进事件便于排查跨盘问题）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferKind {
    /// 同设备 `rename`。
    Rename,
    /// 跨设备：复制 + 校验大小 + 删源。
    Copy,
}

/// 转移结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    /// 目标路径。
    pub dest: PathBuf,
    /// 字节数。
    pub bytes: u64,
    /// 实际使用的方式。
    pub kind: TransferKind,
}

/// 转移错误。
#[derive(Debug)]
pub enum PlaceError {
    /// 源不存在。
    Missing(PathBuf),
    /// IO 失败（含跨盘复制的中间错误）。
    Io {
        /// 操作名（`rename` / `copy` / `fsync` …）。
        op: &'static str,
        /// 出错路径。
        path: PathBuf,
        /// 底层错误。
        source: io::Error,
    },
    /// 复制后大小不一致（磁盘满/被截断）。
    SizeMismatch {
        /// 期望字节数。
        expected: u64,
        /// 实际字节数。
        actual: u64,
    },
}

impl std::fmt::Display for PlaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(p) => write!(f, "源文件不存在：{}", p.display()),
            Self::Io { op, path, source } => {
                write!(f, "{op} 失败（{}）：{source}", path.display())
            }
            Self::SizeMismatch { expected, actual } => {
                write!(f, "复制后大小不一致：期望 {expected} 实得 {actual}")
            }
        }
    }
}

impl std::error::Error for PlaceError {}

/// 同名冲突时的去重后缀上限（`_1`…`_99`，再冲突就覆盖带时间戳的兜底名）。
const MAX_DEDUPE_SUFFIX: u32 = 99;

/// 在 `dest` 旁边找一个不冲突的路径。
///
/// `a.mp4` 已存在 → `a_1.mp4` → `a_2.mp4`…；`_99` 也占了就在主名后加纳秒
/// 后缀兜底（保证一定返回一个可用名，不会死循环）。
pub fn unique_dest(dest: &Path) -> PathBuf {
    if !dest.exists() {
        return dest.to_path_buf();
    }
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unnamed".into());
    let ext = dest.extension().map(|e| e.to_string_lossy().into_owned());
    for n in 1..=MAX_DEDUPE_SUFFIX {
        let name = match &ext {
            Some(e) => format!("{stem}_{n}.{e}"),
            None => format!("{stem}_{n}"),
        };
        let cand = parent.join(name);
        if !cand.exists() {
            return cand;
        }
    }
    let nanos = vigilrec_config::clock::wall_nanos();
    let name = match &ext {
        Some(e) => format!("{stem}_{nanos}.{e}"),
        None => format!("{stem}_{nanos}"),
    };
    parent.join(name)
}

fn io_err(op: &'static str, path: &Path, source: io::Error) -> PlaceError {
    PlaceError::Io {
        op,
        path: path.to_path_buf(),
        source,
    }
}

/// fsync 一个文件（数据 + 元数据）。
pub fn fsync_file(path: &Path) -> Result<(), PlaceError> {
    let f = std::fs::File::open(path).map_err(|e| io_err("open", path, e))?;
    f.sync_all().map_err(|e| io_err("fsync", path, e))
}

/// fsync 一个目录（让刚 rename 出来的目录项落盘）。
///
/// 目录 fsync 在部分平台/文件系统上会返回 `EINVAL`/`EPERM`（如某些网络盘），
/// 这类错误视为「该文件系统不支持」而非失败——否则在那种盘上永远归档不了。
pub fn fsync_dir(dir: &Path) -> Result<(), PlaceError> {
    match std::fs::File::open(dir) {
        Ok(f) => match f.sync_all() {
            Ok(()) => Ok(()),
            Err(e) if is_unsupported_fsync(&e) => Ok(()),
            Err(e) => Err(io_err("fsync-dir", dir, e)),
        },
        Err(e) if is_unsupported_fsync(&e) => Ok(()),
        Err(e) => Err(io_err("open-dir", dir, e)),
    }
}

fn is_unsupported_fsync(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
    ) || matches!(e.raw_os_error(), Some(22) | Some(1) | Some(45))
}

/// staging → archive 的原子转移（`docs/3-专题/18-分片落盘与转移.md` §4）。
///
/// 步骤：
/// 1. 目标目录按需创建；
/// 2. `unique_dest` 解决同名；
/// 3. 同设备 `rename`；跨设备（`EXDEV`）降级为「复制到 `.tmp-<pid>-<seq>` →
///    fsync → rename → 删源」，**中途失败不删源**（源还在就还能重试）；
/// 4. fsync 目标文件与目标目录。
///
/// 返回的 [`Placed`] 只代表「文件已在新位置」，**DB 记录必须由调用方在
/// 拿到这个结果之后写**。
pub fn place(src: &Path, dest: &Path) -> Result<Placed, PlaceError> {
    let meta = match std::fs::metadata(src) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(PlaceError::Missing(src.to_path_buf()))
        }
        Err(e) => return Err(io_err("stat", src, e)),
    };
    let bytes = meta.len();
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_err("mkdir", parent, e))?;
    }
    let dest = unique_dest(dest);

    match std::fs::rename(src, &dest) {
        Ok(()) => {
            fsync_file(&dest)?;
            if let Some(parent) = dest.parent() {
                fsync_dir(parent)?;
            }
            Ok(Placed {
                dest,
                bytes,
                kind: TransferKind::Rename,
            })
        }
        Err(e) if is_cross_device(&e) => {
            copy_across_devices(src, &dest, bytes)?;
            // 复制成功才删源：中途失败时源必须还在
            let _ = std::fs::remove_file(src);
            Ok(Placed {
                dest,
                bytes,
                kind: TransferKind::Copy,
            })
        }
        Err(e) => Err(io_err("rename", src, e)),
    }
}

/// 复制到 `dest`（**保留源**），用于 `archive_merge_delete_parts=false`。
///
/// 与 [`place`] 的差别只有一条：成功之后不删源。走同一条
/// 「复制到 tmp → fsync → 校验大小 → rename → fsync 目录」链路，
/// 保证目标文件是完整的（半截文件被 rename 出去比没有更糟）。
pub fn copy_to(src: &Path, dest: &Path) -> Result<Placed, PlaceError> {
    let meta = match std::fs::metadata(src) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(PlaceError::Missing(src.to_path_buf()))
        }
        Err(e) => return Err(io_err("stat", src, e)),
    };
    let bytes = meta.len();
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_err("mkdir", parent, e))?;
    }
    let dest = unique_dest(dest);
    copy_across_devices(src, &dest, bytes)?;
    Ok(Placed {
        dest,
        bytes,
        kind: TransferKind::Copy,
    })
}

fn is_cross_device(e: &io::Error) -> bool {
    // EXDEV = 18 (Linux/macOS)。Windows 的跨卷 rename 是 ERROR_NOT_SAME_DEVICE=17。
    e.raw_os_error() == Some(18) || e.raw_os_error() == Some(17)
}

fn copy_across_devices(src: &Path, dest: &Path, expected: u64) -> Result<(), PlaceError> {
    let tmp = tmp_beside(dest);
    let result = (|| -> Result<(), PlaceError> {
        std::fs::copy(src, &tmp).map_err(|e| io_err("copy", src, e))?;
        let got = std::fs::metadata(&tmp)
            .map_err(|e| io_err("stat-tmp", &tmp, e))?
            .len();
        if got != expected {
            return Err(PlaceError::SizeMismatch {
                expected,
                actual: got,
            });
        }
        fsync_file(&tmp)?;
        std::fs::rename(&tmp, dest).map_err(|e| io_err("rename-tmp", &tmp, e))?;
        if let Some(parent) = dest.parent() {
            fsync_dir(parent)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn tmp_beside(path: &Path) -> PathBuf {
    let pid = std::process::id();
    let seq = vigilrec_config::clock::wall_nanos() % 1_000_000_000;
    let name = format!(
        "{}.tmp-{pid}-{seq}",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "artifact".into())
    );
    path.with_file_name(name)
}

/// 移入 `damaged/`（`docs/3-专题/18-分片落盘与转移.md` §7）。
///
/// 命名 `<room>-<name>`；同名冲突由 [`unique_dest`] 处理。跨盘自动降级复制+删源
/// （复用 [`place`]）。`damaged/` 里的东西**一律不自动删**。
pub fn move_to_damaged(damaged_root: &Path, room: &str, src: &Path) -> Result<PathBuf, PlaceError> {
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".into());
    let room = vigilrec_state::layout::sanitize_component(room);
    let dest = damaged_root.join(format!("{room}-{name}"));
    let placed = place(src, &dest)?;
    Ok(placed.dest)
}

/// 删掉一个会话的媒体 + 索引（`remove_session_dir` 的正确实现）。
///
/// **只删这两个文件，不碰目录**。索引缺失不算错误（有的会话可能没写索引）。
pub fn remove_session(media: &Path, index: &Path) -> Result<(), PlaceError> {
    match std::fs::remove_file(media) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err("remove-media", media, e)),
    }
    match std::fs::remove_file(index) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err("remove-index", index, e)),
    }
    Ok(())
}

/// 清理被中断的合并遗留的 `.tmp-*-merge-*-work` 工作目录。
///
/// 合并开始时会在成品目录旁建一个 `.tmp-<pid>-merge-<name>-work/`，里面是分片
/// 拷贝（单场可达数 GB）。进程被强杀（关窗口、kill -9、断电）时收尾路径跑不到，
/// 目录就带着内容留在 staging：它非空，`prune_empty_dirs` 永远删不掉它，用户
/// 在界面上只看到一个「清不掉的空间文件夹」。这里按年龄清（默认 30 分钟），
/// 正在合并的目录 mtime 是新的，不会被误删。
pub fn sweep_stale_merge_dirs(root: &Path, min_age: std::time::Duration) -> usize {
    fn walk(
        dir: &Path,
        root: &Path,
        depth: usize,
        min_age: std::time::Duration,
        removed: &mut usize,
    ) {
        if depth == 0 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(".tmp-") && name.contains("-merge-") {
                let stale = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= min_age);
                if stale && std::fs::remove_dir_all(&path).is_ok() {
                    *removed += 1;
                    tracing::warn!(path = %path.display(), "清理被中断的合并临时目录");
                    // 临时目录一删，日期/host/平台 这条链可能整串变空，顺手清掉，
                    // 否则界面上还是留着一层「空文件夹」。
                    if let Some(parent) = path.parent() {
                        let _ = prune_empty_dirs(parent, root);
                    }
                }
                continue;
            }
            walk(&path, root, depth - 1, min_age, removed);
        }
    }
    let mut removed = 0usize;
    walk(root, root, 5, min_age, &mut removed);
    removed
}

/// 自底向上删空目录（`prune_empty_dirs`），到 `stop_at` 为止（不含）。
///
/// 顺手删 `.DS_Store` 之类的垃圾文件，否则 macOS 上目录永远「非空」删不掉。
/// 返回删除的目录数。
pub fn prune_empty_dirs(start: &Path, stop_at: &Path) -> io::Result<usize> {
    let mut removed = 0usize;
    let stop = canonicalize_lossy(stop_at);
    let mut cur = canonicalize_lossy(start);
    loop {
        if cur == stop || !cur.starts_with(&stop) {
            break;
        }
        // 先递归清掉空的子目录（例如被中断的合并遗留的 `.tmp-*-merge-*`），
        // 再清垃圾文件，最后尝试删目录。否则一个空子目录就会让整条
        // 日期 → host → 平台 的清理链停住，用户会看到 host 级目录残留。
        prune_empty_children(&cur, 8)?;
        remove_junk_files(&cur)?;
        match std::fs::remove_dir(&cur) {
            Ok(()) => {
                removed += 1;
                match cur.parent() {
                    Some(p) => cur = p.to_path_buf(),
                    None => break,
                }
            }
            // 起始目录可能已被前一步清理掉（例如合并工作目录先删了日期目录），
            // 但父目录里还留着 `.DS_Store`。NotFound 不能 break，要继续向上收。
            Err(e) if e.kind() == io::ErrorKind::NotFound => match cur.parent() {
                Some(p) => cur = p.to_path_buf(),
                None => break,
            },
            // 非空 / 无权限：停在这里，别再往上尝试（父目录必然也非空）
            Err(_) => break,
        }
    }
    Ok(removed)
}

/// 归一化路径：目录不存在时，以最近存在的祖先为基准补齐剩余组件。
///
/// macOS 的 `/var` 是指向 `/private/var` 的符号链接；起始目录已被删除时
/// `canonicalize` 会失败，退回原路径就和已归一化的 `stop_at` 前缀对不上，
/// 自底向上清理会直接不执行。
fn canonicalize_lossy(path: &Path) -> std::path::PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    let mut missing = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for name in missing.iter().rev() {
                base.push(name);
            }
            return base;
        }
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        }
        cur = parent;
    }
    path.to_path_buf()
}

/// 递归删除空子目录（深度上限防异常层级），并清掉各级垃圾文件。
///
/// 只删**空**目录：正在使用的合并工作目录里有文件，删不动；被中断的合并
/// 留下的空 `.tmp-*` 目录会被收掉，清理链才能继续向上。
fn prune_empty_children(dir: &Path, depth: usize) -> io::Result<()> {
    if depth == 0 {
        return Ok(());
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        prune_empty_children(&path, depth - 1)?;
        remove_junk_files(&path)?;
        // 非空 / 无权限：保留，交给上层判断
        let _ = std::fs::remove_dir(&path);
    }
    Ok(())
}

/// 删目录里的垃圾文件（`.DS_Store` / `Thumbs.db` / `desktop.ini`）。
fn remove_junk_files(dir: &Path) -> io::Result<()> {
    const JUNK: [&str; 3] = [".DS_Store", "Thumbs.db", "desktop.ini"];
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if JUNK.iter().any(|j| j.eq_ignore_ascii_case(&name)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn rule(min_bytes: u64, min_dur: f64) -> KeepRule {
        KeepRule {
            min_archive_bytes: min_bytes,
            min_valid_duration_sec: min_dur,
        }
    }

    #[test]
    fn missing_and_empty_are_dropped() {
        assert_eq!(
            judge_keep(false, 100, Some(10.0), rule(0, 0.0)),
            KeepVerdict::Missing
        );
        assert_eq!(
            judge_keep(true, 0, Some(10.0), rule(0, 0.0)),
            KeepVerdict::Empty
        );
        assert!(!KeepVerdict::Missing.goes_to_damaged(), "缺失没证据可留");
        assert!(!KeepVerdict::Empty.goes_to_damaged());
    }

    #[test]
    fn small_file_goes_to_damaged() {
        let v = judge_keep(true, 100, Some(10.0), rule(1024, 0.0));
        assert_eq!(
            v,
            KeepVerdict::TooSmall {
                bytes: 100,
                min: 1024
            }
        );
        assert!(v.goes_to_damaged());
        assert!(v.reason().contains("过小"));
    }

    #[test]
    fn short_duration_goes_to_damaged() {
        let v = judge_keep(true, 10_000, Some(1.5), rule(0, 5.0));
        assert_eq!(
            v,
            KeepVerdict::TooShort {
                duration_sec: 1.5,
                min: 5.0
            }
        );
        assert!(v.goes_to_damaged());
    }

    #[test]
    fn unknown_duration_is_not_judged_too_short() {
        // 探不出时长不能当成 0 秒，否则所有探测失败的成品都被丢掉
        let v = judge_keep(true, 10_000, None, rule(0, 5.0));
        assert_eq!(v, KeepVerdict::Keep);
    }

    #[test]
    fn nan_duration_is_not_judged() {
        let v = judge_keep(true, 10_000, Some(f64::NAN), rule(0, 5.0));
        assert_eq!(v, KeepVerdict::Keep);
    }

    #[test]
    fn zero_thresholds_keep_everything() {
        assert_eq!(
            judge_keep(true, 1, Some(0.001), rule(0, 0.0)),
            KeepVerdict::Keep
        );
    }

    #[test]
    fn keep_rule_from_config_scales_mb() {
        let r = KeepRule::from_config(2, 3.5);
        assert_eq!(r.min_archive_bytes, 2 * MB);
        assert!((r.min_valid_duration_sec - 3.5).abs() < 1e-9);
        let z = KeepRule::from_config(-1, -2.0);
        assert_eq!(z.min_archive_bytes, 0);
        assert_eq!(z.min_valid_duration_sec, 0.0);
    }

    #[test]
    fn unique_dest_appends_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.mp4");
        assert_eq!(unique_dest(&p), p, "不存在时原样返回");
        std::fs::write(&p, b"x").unwrap();
        assert_eq!(unique_dest(&p), dir.path().join("a_1.mp4"));
        std::fs::write(dir.path().join("a_1.mp4"), b"x").unwrap();
        assert_eq!(unique_dest(&p), dir.path().join("a_2.mp4"));
    }

    #[test]
    fn unique_dest_handles_extensionless() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("noext");
        std::fs::write(&p, b"x").unwrap();
        assert_eq!(unique_dest(&p), dir.path().join("noext_1"));
    }

    #[test]
    fn place_renames_and_creates_parents() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.mp4");
        std::fs::write(&src, b"hello").unwrap();
        let dest = dir.path().join("a/b/c/out.mp4");
        let placed = place(&src, &dest).unwrap();
        assert_eq!(placed.kind, TransferKind::Rename);
        assert_eq!(placed.bytes, 5);
        assert_eq!(placed.dest, dest);
        assert!(!src.exists(), "rename 后源应消失");
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
    }

    #[test]
    fn place_dedupes_existing_target() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.mp4");
        std::fs::write(&src, b"new").unwrap();
        let dest = dir.path().join("out.mp4");
        std::fs::write(&dest, b"old").unwrap();
        let placed = place(&src, &dest).unwrap();
        assert_eq!(placed.dest, dir.path().join("out_1.mp4"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"old", "旧文件不能被覆盖");
    }

    #[test]
    fn place_missing_source_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let err = place(&dir.path().join("nope.mp4"), &dir.path().join("out.mp4")).unwrap_err();
        assert!(matches!(err, PlaceError::Missing(_)));
        assert!(err.to_string().contains("不存在"));
    }

    #[test]
    fn move_to_damaged_prefixes_room() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("bad.mp4");
        std::fs::write(&src, b"junk").unwrap();
        let damaged = dir.path().join("damaged");
        let dest = move_to_damaged(&damaged, "alice", &src).unwrap();
        assert_eq!(dest, damaged.join("alice-bad.mp4"));
        assert!(dest.exists());
        assert!(!src.exists());
    }

    #[test]
    fn move_to_damaged_sanitizes_room() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("x.mp4");
        std::fs::write(&src, b"j").unwrap();
        let damaged = dir.path().join("damaged");
        let dest = move_to_damaged(&damaged, "../evil", &src).unwrap();
        assert!(!dest.to_string_lossy().contains(".."), "{dest:?}");
        assert_eq!(dest.parent(), Some(damaged.as_path()));
    }

    #[test]
    fn remove_session_only_touches_two_files() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("a.mp4");
        let index = dir.path().join("a.idx");
        let other = dir.path().join("b.mp4");
        std::fs::write(&media, b"m").unwrap();
        std::fs::write(&index, b"i").unwrap();
        std::fs::write(&other, b"o").unwrap();
        remove_session(&media, &index).unwrap();
        assert!(!media.exists());
        assert!(!index.exists());
        assert!(other.exists(), "同目录其它会话的文件必须留着");
        assert!(dir.path().exists(), "目录本身不能删");
    }

    #[test]
    fn remove_session_tolerates_missing() {
        let dir = tempfile::tempdir().unwrap();
        remove_session(&dir.path().join("a.mp4"), &dir.path().join("a.idx")).unwrap();
    }

    #[test]
    fn prune_removes_empty_dirs_bottom_up() {
        let root = tempfile::tempdir().unwrap();
        let deep = root.path().join("p/h/20260101");
        std::fs::create_dir_all(&deep).unwrap();
        let removed = prune_empty_dirs(&deep, root.path()).unwrap();
        assert_eq!(removed, 3);
        assert!(root.path().exists(), "停点本身不能删");
    }

    #[test]
    fn prune_stops_at_non_empty() {
        let root = tempfile::tempdir().unwrap();
        let date = root.path().join("p/h/20260101");
        std::fs::create_dir_all(&date).unwrap();
        std::fs::write(date.join("keep.mp4"), b"x").unwrap();
        let removed = prune_empty_dirs(&date, root.path()).unwrap();
        assert_eq!(removed, 0);
        assert!(date.exists());
    }

    #[test]
    fn prune_clears_junk_files_first() {
        let root = tempfile::tempdir().unwrap();
        let date = root.path().join("p/h/20260101");
        std::fs::create_dir_all(&date).unwrap();
        std::fs::write(date.join(".DS_Store"), b"junk").unwrap();
        let removed = prune_empty_dirs(&date, root.path()).unwrap();
        assert_eq!(removed, 3, "垃圾文件清掉后目录就空了");
        assert!(!root.path().join("p").exists());
    }

    #[test]
    fn prune_continues_up_when_start_already_gone() {
        let root = tempfile::tempdir().unwrap();
        let room = root.path().join("douyin/小小");
        std::fs::create_dir_all(&room).unwrap();
        std::fs::write(room.join(".DS_Store"), b"junk").unwrap();
        std::fs::write(root.path().join("douyin/.DS_Store"), b"junk").unwrap();
        // 日期目录已被前一步删掉；父目录仍有 `.DS_Store`，必须继续向上收。
        let gone = room.join("20260101");
        let removed = prune_empty_dirs(&gone, root.path()).unwrap();
        assert_eq!(removed, 2, "应继续收掉 小小 和 douyin");
        assert!(!root.path().join("douyin").exists());
    }

    #[test]
    fn prune_removes_empty_leftover_subdir_and_host_level() {
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("douyin/Anya");
        let date = host.join("20261206");
        // 被中断的合并遗留的空工作目录：它会挡住日期目录删除。
        std::fs::create_dir_all(date.join(".tmp-23368-merge-x-P01.flv")).unwrap();
        std::fs::write(date.join(".DS_Store"), b"junk").unwrap();
        std::fs::write(host.join(".DS_Store"), b"junk").unwrap();
        std::fs::write(root.path().join("douyin/.DS_Store"), b"junk").unwrap();

        let _ = prune_empty_dirs(&date, root.path()).unwrap();
        assert!(
            !root.path().join("douyin/Anya").exists(),
            "host 级目录应清掉"
        );
        assert!(!root.path().join("douyin").exists(), "平台级目录应清掉");
        assert!(root.path().exists(), "staging 根不能删");
    }

    #[test]
    fn prune_never_escapes_stop_point() {
        let root = tempfile::tempdir().unwrap();
        let inside = root.path().join("a/b");
        std::fs::create_dir_all(&inside).unwrap();
        // stop_at 传子目录，start 传更上层 → 不该删任何东西
        let removed = prune_empty_dirs(root.path(), &inside).unwrap();
        assert_eq!(removed, 0);
        assert!(root.path().exists());
    }

    /// R3 守卫：空目录清理幂等——第二次执行必须删 0 个，不 panic。
    #[test]
    fn prune_is_idempotent() {
        let root = tempfile::tempdir().unwrap();
        let deep = root.path().join("p/h/20260101");
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(prune_empty_dirs(&deep, root.path()).unwrap(), 3);
        assert_eq!(
            prune_empty_dirs(&deep, root.path()).unwrap(),
            0,
            "已清空的路径再跑一次不能删任何东西"
        );
        assert!(root.path().exists(), "停点本身不能删");
    }

    #[test]
    fn fsync_on_existing_file_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a");
        std::fs::write(&f, b"x").unwrap();
        fsync_file(&f).unwrap();
        fsync_dir(dir.path()).unwrap();
    }

    #[test]
    fn copy_to_keeps_source() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.mp4");
        std::fs::write(&src, b"hello").unwrap();
        let dest = dir.path().join("a/b/out.mp4");
        let placed = copy_to(&src, &dest).unwrap();
        assert_eq!(placed.kind, TransferKind::Copy);
        assert_eq!(placed.bytes, 5);
        assert!(src.exists(), "copy_to 必须保留源");
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
    }

    #[test]
    fn copy_to_missing_source_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            copy_to(&dir.path().join("nope"), &dir.path().join("o")).unwrap_err(),
            PlaceError::Missing(_)
        ));
    }

    #[test]
    fn probe_duration_of_garbage_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("junk.mp4");
        std::fs::write(&f, b"not a video").unwrap();
        assert_eq!(probe_duration("ffprobe", &f), None);
    }
}
