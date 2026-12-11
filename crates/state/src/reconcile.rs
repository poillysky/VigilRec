//! 启动恢复与 meta 对账（`docs/2-分层设计/13-L4存储层与恢复.md` §8.2、§8.3）。
//!
//! # 难点全在「什么算真实活跃、什么算陈旧」
//!
//! 误判陈旧 → 重复跑后处理（一个视频被压两遍、缩略图互相覆盖）；误判活跃 →
//! 永远不处理（崩溃重启后 meta 还停在 `recording`，队列里根本没这个任务）。
//!
//! 所以判活**分层**，每层用各自领域里唯一权威的事实：
//!
//! | meta.status | 权威判据 |
//! |---|---|
//! | `recording` | 录制层：`is_file_locked`（真被活跃会话锁）或 `is_pending_handoff`（录制→后处理交接） |
//! | `pp_waiting` / `pp_running` | 后处理队列：`is_tracked`（本进程真在排队/执行） |
//!
//! **`recording` 绝不能只信 status 字符串**：进程崩溃重启后 meta 还是 `recording`，
//! 但那个会话早就不存在了。反过来 `pp_waiting` 也不能只信队列——`segment_merge`
//! 完成后磁盘上生成了同名视频，扫描扫到新文件时用新路径查不到队列里旧 key 的登记，
//! 所以队列判完之后还要用 `meta.video_path` 再查一次。
//!
//! # `try_reserve` 关闭「检查→写」竞态
//!
//! 在读写每个条目 meta **之前**先按录制身份占位；占位失败（已被 claim）直接跳过。
//! 不占位的话「查完 claim 发现没人管 → 正要写 meta」这个窗口里后处理线程可能刚好
//! claim 上，两边同时写同一个 meta。
//!
//! # 孤立 meta 只认 `video_path` 存在性
//!
//! **不叠加任何 status 前置过滤**。按 status 跳过 `recording`/`pp_waiting` 会掩盖
//! 「进程重启卡在中间态」的陈旧记录，孤立 meta 永远清不掉，磁盘越用越少。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::meta::{
    self, is_meta_write_tmp_name, list_all_meta_paths, meta_path_for, username_from_path,
    username_from_stem, write_meta, MetaStatus, VideoMeta, META_VERSION,
};

/// 视频扩展名（独立视频文件的扫描判据）。
///
/// 从 `vigilrec_config::media_ext::RECONCILE_VIDEO` 派生：本项目产物全集
/// （mp4/ts/flv/h264）并上历史兼容容器（mkv/avi/mov）。历史上这里手写
/// `mp4,mkv,ts,avi,mov`，漏了真实产出的 `flv/h264`。
pub const VIDEO_EXTENSIONS: &[&str] = vigilrec_config::media_ext::RECONCILE_VIDEO;

/// 分片目录判据扩展名（session_dir 分支）。
///
/// 复用 `vigilrec_config::media_ext::SEGMENT`（m4s/ts 的唯一真相源）。
pub const SEGMENT_EXTENSIONS: &[&str] = vigilrec_config::media_ext::SEGMENT;

/// 对账需要向外部（录制层 / 后处理队列）问的四个问题。
///
/// 抽成 trait 而不是直接耦合：`vigilrec-state` 不依赖 `vigilrec-capture` 与
/// `vigilrec-post`（`docs/1-架构/03-目录结构.md` §2 依赖方向是 capture → state），
/// 由上层实现后注入。
pub trait ReconcileHost {
    /// 该路径是否正被活跃录制会话锁定。
    fn is_file_locked(&self, path: &Path) -> bool;

    /// 是否处于「录制结束 → 后处理交接」态（已经收尾但还没进队列）。
    fn is_pending_handoff(&self, path: &Path) -> bool;

    /// 后处理队列是否真的在跟踪这个路径（排队中或执行中）。
    fn is_tracked(&self, path: &Path) -> bool;

    /// 按录制身份占位。返回 `false` = 已被 claim（排队/执行/正在删除），调用方跳过。
    fn try_reserve(&self, path: &Path) -> bool;
}

/// 什么都不管的宿主：判活全部为否、占位永远成功。
///
/// 用于单测与「后处理未启用」的部署——此时 `recording` 一律判陈旧，正是我们要的
/// （没人在录，留着 `recording` 只会永远不处理）。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHost;

impl ReconcileHost for NoHost {
    fn is_file_locked(&self, _path: &Path) -> bool {
        false
    }
    fn is_pending_handoff(&self, _path: &Path) -> bool {
        false
    }
    fn is_tracked(&self, _path: &Path) -> bool {
        false
    }
    fn try_reserve(&self, _path: &Path) -> bool {
        true
    }
}

/// 一次扫描里被跳过的原因（用于报告与日志，不参与决策）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// 真活跃（录制锁 / 交接 / 队列跟踪）。
    Active,
    /// 占位失败（已被 claim）。
    Reserved,
    /// 该路径的 meta 归别的 meta 管（`owned_elsewhere`）。
    OwnedElsewhere,
    /// 已终态且无需重试。
    Terminal,
    /// `pp_error` 且本轮不是启动扫描（周期扫描不自动重试，避免刷屏）。
    ErrorRetrySuppressed,
}

impl SkipReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Reserved => "reserved",
            Self::OwnedElsewhere => "owned_elsewhere",
            Self::Terminal => "terminal",
            Self::ErrorRetrySuppressed => "error_retry_suppressed",
        }
    }
}

/// 一个待后处理条目。
#[derive(Debug, Clone, PartialEq)]
pub struct PendingItem {
    /// 触发它的路径（独立视频文件或 session_dir）。
    pub path: PathBuf,
    /// meta 文件路径。
    pub meta_path: PathBuf,
    /// 归属身份（用于去重与占位）。
    pub key: PathBuf,
    pub status: MetaStatus,
    pub started_at: i64,
}

/// 扫描报告。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReconcileReport {
    /// 扫到的 meta 数。
    pub metas: usize,
    /// 新建的 meta 数（原本缺失）。
    pub created: usize,
    /// 修复过可推断字段的 meta 数。
    pub repaired: usize,
    /// 判定损坏并删除重建的 meta 数。
    pub rebuilt: usize,
    /// 跳过计数（按原因）。
    pub skipped: HashMap<&'static str, usize>,
    /// 待后处理条目（已按 `started_at` 最旧优先排序、已按身份去重）。
    pub pending: Vec<PendingItem>,
    /// 非致命错误（读目录失败等）。
    pub errors: Vec<String>,
}

impl ReconcileReport {
    fn skip(&mut self, reason: SkipReason) {
        *self.skipped.entry(reason.as_str()).or_insert(0) += 1;
    }

    /// 某原因被跳过的次数。
    pub fn skipped_count(&self, reason: SkipReason) -> usize {
        self.skipped.get(reason.as_str()).copied().unwrap_or(0)
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}

/// 扫描选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileOptions {
    /// 是否启动扫描（只有启动扫描才自动重试 `pp_error`）。
    pub is_startup: bool,
    /// 是否自动重试 `pp_error`。
    pub retry_pp_error: bool,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        Self {
            is_startup: true,
            retry_pp_error: true,
        }
    }
}

impl ReconcileOptions {
    /// 启动扫描。
    pub fn startup() -> Self {
        Self::default()
    }

    /// 周期扫描：不自动重试 `pp_error`。
    pub fn periodic() -> Self {
        Self {
            is_startup: false,
            retry_pp_error: false,
        }
    }
}

// ---------------------------------------------------------------- 判活

/// 分层判活（§8.2 核心）。
///
/// 顺序与理由见模块头注释。`path` 是触发路径（视频文件或 session_dir），
/// `meta.video_path` 会被额外再查一次队列。
pub fn is_genuinely_active<H: ReconcileHost>(host: &H, path: &Path, meta: &VideoMeta) -> bool {
    match meta.status {
        MetaStatus::Recording => host.is_file_locked(path) || host.is_pending_handoff(path),
        MetaStatus::PpWaiting | MetaStatus::PpRunning => {
            if host.is_tracked(path) {
                return true;
            }
            // 兜底：segment_merge 之后磁盘上是新文件，用 meta 里记的路径再查一次
            match meta.video_path.as_deref() {
                Some(v) if Path::new(v) != path => host.is_tracked(Path::new(v)),
                _ => false,
            }
        }
        // 终态不需要判活
        MetaStatus::Finish | MetaStatus::PpError => false,
    }
}

// ---------------------------------------------------------------- 修复

/// 修复结果。
///
/// **没有 `Rebuild` 变体**：`status` 是强类型枚举，非法状态字符串在反序列化
/// 阶段就失败了，走不到这里（那条路径由扫描的「损坏 meta」分支处理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairOutcome {
    /// 无需改动。
    Clean,
    /// 修复了可推断字段（已写盘）。
    Repaired,
}

/// 修复可推断字段（§8.2 `repair_meta`）。
///
/// - `started_at` 空 → 从文件名 stem 推断，再不行用 mtime
/// - `size_bytes == 0` → 重读文件系统大小
/// - `video_path` 空 → 补当前路径
/// - `meta_version` 落后 → 抬到当前版本
///
/// 判据是「一个字段都没变」才 `Clean`——否则每轮扫描都会写一次盘，把
/// `write_meta` 的 tmp+rename 变成持续 IO。
pub fn repair_meta(meta: &mut VideoMeta, path: &Path) -> RepairOutcome {
    let mut changed = false;

    if meta.meta_version != META_VERSION {
        meta.meta_version = META_VERSION;
        changed = true;
    }
    if meta.started_at <= 0 {
        if let Some(ts) = started_at_from_name(path) {
            meta.started_at = ts;
            changed = true;
        } else if let Some(ts) = mtime_ms(path) {
            meta.started_at = ts;
            changed = true;
        }
    }
    if meta.size_bytes == 0 {
        if let Ok(md) = fs::metadata(path) {
            if md.is_file() && md.len() > 0 {
                meta.size_bytes = md.len();
                changed = true;
            }
        }
    }
    if meta.video_path.is_none() {
        meta.video_path = Some(path.to_string_lossy().to_string());
        changed = true;
    }

    if changed {
        RepairOutcome::Repaired
    } else {
        RepairOutcome::Clean
    }
}

/// 从 `{user}_{YYYYMMDD}_{HHMMSS}[_{n}]` 形态的文件名解析开播时间戳。
///
/// 只接受 `YYYYMMDD_HHMMSS` 这一段能被 `chrono` 解释为合法本地时间的；解析不出
/// 就返回 `None` 让调用方退回 mtime（猜错时间戳会把「最旧优先」的排序搞乱）。
pub fn started_at_from_name(path: &Path) -> Option<i64> {
    let name = path.file_name()?.to_string_lossy().to_string();
    let stem = meta::recording_stem(&name);
    let parts: Vec<&str> = stem.split('_').collect();
    if parts.len() < 3 {
        return None;
    }
    // 末尾轮转后缀
    let mut end = parts.len();
    if let Some(last) = parts.last() {
        let digits = !last.is_empty() && last.chars().all(|c| c.is_ascii_digit());
        if digits && last.len() != 6 {
            end -= 1;
        }
    }
    if end < 3 {
        return None;
    }
    let time = parts[end - 1];
    let date = parts[end - 2];
    if date.len() != 8 || time.len() != 6 {
        return None;
    }
    let raw = format!("{date}{time}");
    let naive = chrono::NaiveDateTime::parse_from_str(&raw, "%Y%m%d%H%M%S").ok()?;
    // 本地时区：文件名里的时间就是本机墙钟
    let local = naive.and_local_timezone(chrono::Local).single()?;
    Some(local.timestamp_millis())
}

fn mtime_ms(path: &Path) -> Option<i64> {
    let md = fs::metadata(path).ok()?;
    let mtime = md.modified().ok()?;
    let dur = mtime.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(i64::try_from(dur.as_millis()).unwrap_or(i64::MAX))
}

// ---------------------------------------------------------------- 归属

/// 预扫所有 meta，找出「归别的 meta 管」的视频路径（§8.2 `owned_elsewhere`）。
///
/// `split_by_streamer=false` 时合并文件躺在扁平输出目录，它的 meta 却按主播名
/// 存在 `meta/{user}/`。扫描扫到那个扁平文件时若还给它建 meta，同一个录制身份
/// 就有了两份 meta，后处理会跑两遍。
pub fn owned_elsewhere(root: &Path) -> HashSet<PathBuf> {
    let mut owned = HashSet::new();
    for path in list_all_meta_paths(root) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<VideoMeta>(&text) else {
            continue;
        };
        let Some(video) = meta.video_path.as_deref() else {
            continue;
        };
        let video = PathBuf::from(video);
        // 该视频的派生 meta 路径不是它自己 → 归别人管
        if meta_path_for(root, &video) != path {
            owned.insert(video);
        }
    }
    owned
}

/// 一个待对账目标。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    /// 触发路径。
    path: PathBuf,
    /// 是否 session_dir（目录）而非独立视频文件。
    is_dir: bool,
}

/// 扫目录，收集独立视频文件与 session_dir（§8.2 两条并列分支）。
///
/// session_dir 分支**不递归其内部**——里面是几百个分片，递归会把分片当视频。
fn collect_targets(root: &Path, errors: &mut Vec<String>) -> Vec<Target> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return out;
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            dirs.push(path);
        } else if is_video_file(&path) {
            out.push(Target {
                path,
                is_dir: false,
            });
        }
    }
    // 目录：可能是 session_dir（内含分片），也可能只是普通分组目录 → 再下探一层
    for dir in dirs {
        if has_segment_file(&dir) {
            out.push(Target {
                path: dir,
                is_dir: true,
            });
            continue;
        }
        let Ok(inner) = fs::read_dir(&dir) else {
            errors.push(format!("读取目录失败：{}", dir.display()));
            continue;
        };
        for e2 in inner.flatten() {
            let p2 = e2.path();
            let n2 = e2.file_name().to_string_lossy().to_string();
            if n2.starts_with('.') {
                continue;
            }
            if p2.is_dir() && has_segment_file(&p2) {
                out.push(Target {
                    path: p2,
                    is_dir: true,
                });
            } else if is_video_file(&p2) {
                out.push(Target {
                    path: p2,
                    is_dir: false,
                });
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn is_video_file(path: &Path) -> bool {
    let Some(ext) = path.extension() else {
        return false;
    };
    let ext = ext.to_string_lossy().to_ascii_lowercase();
    VIDEO_EXTENSIONS.contains(&ext.as_str()) && path.is_file()
}

fn has_segment_file(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_file() {
            continue;
        }
        if let Some(ext) = p.extension() {
            let ext = ext.to_string_lossy().to_ascii_lowercase();
            if SEGMENT_EXTENSIONS.contains(&ext.as_str()) {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------- 主流程

/// 扫描并对账（§8.2 `scan_and_ensure_meta`）。
///
/// 返回报告，其中 `pending` 已按 `started_at` 最旧优先排序、按录制身份去重。
/// **本函数不做后处理**，只决定「谁该跑」。
pub fn scan_and_ensure_meta<H: ReconcileHost>(
    root: &Path,
    opts: ReconcileOptions,
    host: &H,
) -> ReconcileReport {
    let mut report = ReconcileReport::default();
    if !root.exists() {
        return report;
    }
    let owned = owned_elsewhere(root);
    let targets = collect_targets(root, &mut report.errors);

    // 按录制身份去重：session_dir 与合并文件共用一个 meta，只留一条
    let mut by_key: HashMap<PathBuf, PendingItem> = HashMap::new();

    for target in targets {
        let path = &target.path;

        // session_dir 与录制循环共用 meta，先整支跳过避免写竞争
        if target.is_dir && (host.is_file_locked(path) || host.is_pending_handoff(path)) {
            report.skip(SkipReason::Active);
            continue;
        }
        if owned.contains(path) {
            report.skip(SkipReason::OwnedElsewhere);
            continue;
        }

        let derived = meta_path_for(root, path);
        report.metas += 1;

        // 读写 meta 之前先占位，关闭「检查 claim → 写 meta」窗口
        let raw_text = fs::read_to_string(&derived).ok();
        let existing = raw_text
            .as_deref()
            .and_then(|t| serde_json::from_str::<VideoMeta>(t).ok());
        // 文件在但解析不了 = 损坏，必须重建而不是当成「缺失」去 ensure（ensure 会
        // 保留原文件内容导致下一轮继续失败）
        let corrupt = raw_text.is_some() && existing.is_none();
        let key = recording_key(&derived, existing.as_ref(), path);

        if !host.try_reserve(&key) {
            report.skip(SkipReason::Reserved);
            continue;
        }

        let (meta_path, mut meta) = if corrupt {
            // 损坏：直接重建，不当「缺失」处理——ensure 只会读到同一个坏文件
            let fresh = rebuild_meta(path);
            let mut to_write = fresh.clone();
            if write_meta(root, &mut to_write, path).is_err() {
                report
                    .errors
                    .push(format!("重建 meta 失败：{}", path.display()));
                continue;
            }
            report.rebuilt += 1;
            (derived, fresh)
        } else if let Some(m) = existing {
            (derived, m)
        } else {
            // meta 缺失：建一条保险记录
            match meta::ensure_meta(root, path, mtime_ms(path).unwrap_or(0)) {
                Ok(m) => {
                    report.created += 1;
                    (derived, m)
                }
                Err(e) => {
                    report
                        .errors
                        .push(format!("写 meta 失败：{}：{e}", path.display()));
                    continue;
                }
            }
        };

        // 可推断字段修复
        match repair_meta(&mut meta, path) {
            RepairOutcome::Repaired => {
                if write_meta(root, &mut meta, path).is_err() {
                    report
                        .errors
                        .push(format!("修复 meta 写盘失败：{}", path.display()));
                    continue;
                }
                report.repaired += 1;
            }
            RepairOutcome::Clean => {}
        }

        // 判活
        if is_genuinely_active(host, path, &meta) {
            report.skip(SkipReason::Active);
            continue;
        }

        match meta.status {
            MetaStatus::Finish => {
                report.skip(SkipReason::Terminal);
                continue;
            }
            MetaStatus::PpError if !(opts.is_startup && opts.retry_pp_error) => {
                report.skip(SkipReason::ErrorRetrySuppressed);
                continue;
            }
            _ => {}
        }

        let item = PendingItem {
            path: path.clone(),
            meta_path,
            key,
            status: meta.status,
            started_at: meta.started_at,
        };
        // 同一身份优先保留 `video_path == 自身` 的那条（合并文件的路径更权威）
        match by_key.get(&item.key) {
            Some(prev) => {
                let prev_self = prev.path == path_of_video(&meta);
                let cur_self = item.path == path_of_video(&meta);
                if cur_self && !prev_self {
                    by_key.insert(item.key.clone(), item);
                }
            }
            None => {
                by_key.insert(item.key.clone(), item);
            }
        }
    }

    let mut pending: Vec<PendingItem> = by_key.into_values().collect();
    // 最旧优先：崩溃遗留的积压必须先处理，否则新录制不断插队，老的永远排不上
    pending.sort_by_key(|p| (p.started_at, p.path.clone()));
    report.pending = pending;
    report
}

fn path_of_video(meta: &VideoMeta) -> PathBuf {
    meta.video_path
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// 录制身份：meta 的派生路径就是身份（同一录制只有一个 meta）。
///
/// 派生路径算不出来（文件名异常）时退回 `video_path`，再不行用触发路径本身。
fn recording_key(derived: &Path, existing: Option<&VideoMeta>, path: &Path) -> PathBuf {
    if derived.file_name().is_some() {
        return derived.to_path_buf();
    }
    if let Some(v) = existing.and_then(|m| m.video_path.as_deref()) {
        return PathBuf::from(v);
    }
    path.to_path_buf()
}

/// 重建一条 `pp_waiting` 的 meta（损坏/status 非法时用）。
///
/// 直接给 `pp_waiting` 而不是 `recording`：损坏的 meta 无法证明它还在录，
/// 停在 `recording` 会让它永远不被处理。
pub fn rebuild_meta(path: &Path) -> VideoMeta {
    let mut fresh = VideoMeta::new(mtime_ms(path).unwrap_or(0), String::new());
    fresh.status = MetaStatus::PpWaiting;
    if let Ok(md) = fs::metadata(path) {
        if md.is_file() {
            fresh.size_bytes = md.len();
        }
    }
    fresh
}

/// 启动期定向 meta 修复的统计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RebuildReport {
    /// 检查过的视频数。
    pub checked: usize,
    /// meta 缺失或损坏、已用 [`rebuild_meta`] 重建并写盘的数。
    pub rebuilt: usize,
    /// 重建写盘失败的数。
    pub failed: usize,
}

/// 启动期定向修复：只检查 `videos` 里的路径，缺失/损坏的 meta 用 [`rebuild_meta`] 重建。
///
/// 与 [`scan_and_ensure_meta`] 的分工：后者扫目录、判活、挑待后处理条目；这里只做
/// 一件事——把调用方明确给出的路径的坏 meta 修好。启动收尾先用 `running_ids` 剔除
/// 正在录的房间，再把剩下的遗留会话媒体路径传进来，于是绝不会和活跃写线程抢同一个
/// meta（那些由录制层写，我们一个字节都不碰）。
///
/// 判据与 `scan_and_ensure_meta` 一致：文件在但解析不了 = 损坏；文件都没有 = 缺失；
/// 两者都走重建。已有有效 meta 一律不动，保住后处理进度。
pub fn rebuild_meta_for_videos(meta_root: &Path, videos: &[PathBuf]) -> RebuildReport {
    let mut report = RebuildReport::default();
    for video in videos {
        report.checked += 1;
        let meta_path = meta_path_for(meta_root, video);
        let valid = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|text| serde_json::from_str::<VideoMeta>(&text).ok());
        if valid.is_some() {
            continue;
        }
        let mut fresh = rebuild_meta(video);
        if write_meta(meta_root, &mut fresh, video).is_ok() {
            report.rebuilt += 1;
        } else {
            report.failed += 1;
        }
    }
    report
}

// ---------------------------------------------------------------- 孤立清理

/// 孤立 meta 清理结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrphanReport {
    /// 扫到的 meta 数。
    pub scanned: usize,
    /// 因 `video_path` 不存在而删除的 meta 数。
    pub deleted: usize,
    /// 清掉的写临时文件数。
    pub tmp_removed: usize,
    /// 清掉的空子目录数。
    pub empty_dirs: usize,
    /// 保留了（video_path 存在或无法判定）。
    pub kept: usize,
    pub errors: Vec<String>,
}

/// 清孤立 meta（§8.3）。
///
/// **唯一判据是 `video_path` 指向的路径存在与否，不叠加任何 status 过滤**：
/// 按 status 跳过 `recording`/`pp_waiting` 会掩盖「进程重启卡在中间态」的陈旧
/// 记录，孤立 meta 永远清不掉。
///
/// 顺序固定为「tmp 残留 → 孤立 meta → 空子目录」：先删空目录的话，只剩残留 tmp
/// 的子目录永远不空。
pub fn cleanup_orphan_meta(root: &Path, now_ms: i64) -> OrphanReport {
    cleanup_orphan_meta_impl(root, now_ms, &[])
}

/// 启动扫描用的孤立 meta 清理：额外保护 `running_ids` 对应的媒体路径。
///
/// 正在录的房间媒体可能还没落盘（分片写入中），此时 `video_path` 指向的文件
/// 暂时不存在；按 §8.3 的纯存在性判据会被误删，而录制层正持有这个 meta。
/// 启动装配层先用 `running_ids` 从待收尾会话里挑出在录房间，把它们的媒体路径
/// 传进来——这些路径的 meta 一律保守保留，一个字节都不碰。
///
/// **除保护路径外，判据与 [`cleanup_orphan_meta`] 完全一致**：只认
/// `video_path` 存在性，解析失败与缺 `video_path` 均保守保留。
pub fn cleanup_orphan_meta_protecting(
    root: &Path,
    now_ms: i64,
    protected: &[PathBuf],
) -> OrphanReport {
    cleanup_orphan_meta_impl(root, now_ms, protected)
}

fn cleanup_orphan_meta_impl(root: &Path, now_ms: i64, protected: &[PathBuf]) -> OrphanReport {
    let mut report = OrphanReport::default();
    if !root.exists() {
        return report;
    }

    report.tmp_removed = meta::cleanup_meta_tmp(root, now_ms, meta::META_TMP_MIN_AGE_SECS);

    for path in list_all_meta_paths(root) {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if is_meta_write_tmp_name(&name) {
            continue;
        }
        report.scanned += 1;
        let Ok(text) = fs::read_to_string(&path) else {
            report
                .errors
                .push(format!("读 meta 失败：{}", path.display()));
            continue;
        };
        let Ok(meta) = serde_json::from_str::<VideoMeta>(&text) else {
            // 解析不了的 meta 无法判定归属，留着给人看，不擅自删
            report.kept += 1;
            continue;
        };
        let exists = match meta.video_path.as_deref() {
            Some(v) if !v.is_empty() => {
                let video = Path::new(v);
                if protected.iter().any(|p| p.as_path() == video) {
                    // 在录房间：媒体暂时不存在也保留，录制层正在写这条 meta
                    report.kept += 1;
                    continue;
                }
                video.exists()
            }
            // 没记 video_path 的老 meta：无法判定，保守保留
            _ => true,
        };
        if exists {
            report.kept += 1;
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => report.deleted += 1,
            Err(e) => report
                .errors
                .push(format!("删孤立 meta 失败：{}：{e}", path.display())),
        }
    }

    report.empty_dirs = meta::remove_empty_dirs(root, now_ms);
    report
}

/// 一次性迁移：把根下旧扁平 `.json` 按自身 `video_path` 的主播名移进 `meta/{user}/`（§8.4）。
///
/// **幂等**：目标已存在则保留原文件并记一条告警，不覆盖也不删——两处内容可能不同，
/// 覆盖等于丢数据。
pub fn migrate_flat_meta_files(root: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return warnings;
    };
    let mut flat = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".json") || is_meta_write_tmp_name(&name) {
            continue;
        }
        flat.push(path);
    }
    for path in flat {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<VideoMeta>(&text) else {
            continue;
        };
        let Some(video) = meta.video_path.as_deref() else {
            continue;
        };
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let Some(user) = username_from_path(Path::new(video))
            .or_else(|| username_from_stem(&meta::recording_stem(&file_name)))
        else {
            continue;
        };
        let dir = meta::meta_subdir(root, &user);
        let target = dir.join(&file_name);
        if target == path {
            continue;
        }
        if target.exists() {
            warnings.push(format!(
                "迁移跳过（目标已存在）：{} → {}",
                path.display(),
                target.display()
            ));
            continue;
        }
        if fs::create_dir_all(&dir).is_err() {
            warnings.push(format!("迁移建目录失败：{}", dir.display()));
            continue;
        }
        if let Err(e) = fs::rename(&path, &target) {
            warnings.push(format!(
                "迁移失败：{} → {}：{e}",
                path.display(),
                target.display()
            ));
        }
    }
    warnings
}

/// 一次性迁移：旧 `file_stem()` 截断名（`a.b_...` → `a.json`）改回完整 stem（§8.4）。
///
/// 判据：文件名等于某个视频「按 `file_stem()` 截断」的结果，而按 `recording_stem()`
/// 算出的完整名不同。**同目录 rename，不删任何文件**；目标已存在则保留 + 告警。
pub fn migrate_truncated_stem_meta_files(root: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    for meta_path in list_all_meta_paths(root) {
        let Some(stem) = meta_path.file_stem() else {
            continue;
        };
        let truncated = stem.to_string_lossy().to_string();
        let Ok(text) = fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<VideoMeta>(&text) else {
            continue;
        };
        let Some(video) = meta.video_path.as_deref() else {
            continue;
        };
        let full = meta::recording_stem(
            &Path::new(video)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
        );
        if full == truncated || full.is_empty() {
            continue;
        }
        let target = meta_path.with_file_name(format!("{full}.json"));
        if target == meta_path {
            continue;
        }
        if target.exists() {
            warnings.push(format!(
                "截断名迁移跳过（目标已存在）：{} → {}",
                meta_path.display(),
                target.display()
            ));
            continue;
        }
        if let Err(e) = fs::rename(&meta_path, &target) {
            warnings.push(format!(
                "截断名迁移失败：{} → {}：{e}",
                meta_path.display(),
                target.display()
            ));
        }
    }
    warnings
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::meta::{pp_execution_start, PpExecutionEntry};
    use std::sync::Mutex;

    /// 可编程宿主：用集合模拟「谁被锁 / 谁在交接 / 队列跟踪谁 / 谁占位失败」。
    #[derive(Default)]
    struct FakeHost {
        locked: Mutex<HashSet<PathBuf>>,
        handoff: Mutex<HashSet<PathBuf>>,
        tracked: Mutex<HashSet<PathBuf>>,
        reserved_denied: Mutex<HashSet<PathBuf>>,
        reserved: Mutex<Vec<PathBuf>>,
    }

    impl FakeHost {
        fn lock(&self, p: impl Into<PathBuf>) {
            self.locked.lock().unwrap().insert(p.into());
        }
        fn handoff(&self, p: impl Into<PathBuf>) {
            self.handoff.lock().unwrap().insert(p.into());
        }
        fn track(&self, p: impl Into<PathBuf>) {
            self.tracked.lock().unwrap().insert(p.into());
        }
        fn deny_reserve(&self, p: impl Into<PathBuf>) {
            self.reserved_denied.lock().unwrap().insert(p.into());
        }
        fn reserved_count(&self) -> usize {
            self.reserved.lock().unwrap().len()
        }
    }

    impl ReconcileHost for FakeHost {
        fn is_file_locked(&self, path: &Path) -> bool {
            self.locked.lock().unwrap().contains(path)
        }
        fn is_pending_handoff(&self, path: &Path) -> bool {
            self.handoff.lock().unwrap().contains(path)
        }
        fn is_tracked(&self, path: &Path) -> bool {
            self.tracked.lock().unwrap().contains(path)
        }
        fn try_reserve(&self, path: &Path) -> bool {
            if self.reserved_denied.lock().unwrap().contains(path) {
                return false;
            }
            self.reserved.lock().unwrap().push(path.to_path_buf());
            true
        }
    }

    fn touch(path: &Path) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, b"data").unwrap();
    }

    #[test]
    fn recording_is_only_active_with_lock_or_handoff() {
        let host = FakeHost::default();
        let p = Path::new("/m/x.mp4");
        let meta = VideoMeta::new(1, "/m/x.mp4");
        assert_eq!(meta.status, MetaStatus::Recording);
        assert!(!is_genuinely_active(&host, p, &meta), "无锁无交接 = 陈旧");

        host.lock("/m/x.mp4");
        assert!(is_genuinely_active(&host, p, &meta));

        let host2 = FakeHost::default();
        host2.handoff("/m/x.mp4");
        assert!(is_genuinely_active(&host2, p, &meta));
    }

    #[test]
    fn post_process_active_needs_queue_tracking() {
        let host = FakeHost::default();
        let p = Path::new("/m/x.mp4");
        let mut meta = VideoMeta::new(1, "/m/x.mp4");
        meta.status = MetaStatus::PpWaiting;
        assert!(!is_genuinely_active(&host, p, &meta), "队列没跟踪 = 陈旧");

        host.track("/m/x.mp4");
        assert!(is_genuinely_active(&host, p, &meta));
    }

    #[test]
    fn post_process_falls_back_to_meta_video_path() {
        // segment_merge 后磁盘是新文件，用触发路径查不到队列旧 key
        let host = FakeHost::default();
        let scanned = Path::new("/flat/merged_20240101_120000.mp4");
        let mut meta = VideoMeta::new(1, "/streamer/orig_20240101_120000.mp4");
        meta.status = MetaStatus::PpRunning;
        host.track("/streamer/orig_20240101_120000.mp4");
        assert!(
            is_genuinely_active(&host, scanned, &meta),
            "必须用 meta.video_path 兜底再查一次"
        );
    }

    #[test]
    fn terminal_status_is_never_active() {
        let host = FakeHost::default();
        host.lock("/m/x.mp4");
        host.track("/m/x.mp4");
        let mut meta = VideoMeta::new(1, "/m/x.mp4");
        meta.status = MetaStatus::Finish;
        assert!(!is_genuinely_active(&host, Path::new("/m/x.mp4"), &meta));
    }

    #[test]
    fn repair_fills_inferable_fields() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("alice_20240101_120000.mp4");
        touch(&video);

        let mut meta = VideoMeta {
            meta_version: 1,
            started_at: 0,
            size_bytes: 0,
            video_path: None,
            ..VideoMeta::new(0, "")
        };
        assert_eq!(repair_meta(&mut meta, &video), RepairOutcome::Repaired);
        assert_eq!(meta.meta_version, META_VERSION);
        assert!(meta.started_at > 0, "从文件名推断出开播时间");
        assert_eq!(meta.size_bytes, 4);
        assert_eq!(
            meta.video_path.as_deref(),
            Some(video.to_string_lossy().as_ref())
        );

        // 再跑一次必须 Clean（否则每轮扫描都写盘）
        assert_eq!(repair_meta(&mut meta, &video), RepairOutcome::Clean);
    }

    #[test]
    fn repair_falls_back_to_mtime_when_name_unparsable() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("nonsense.mp4");
        touch(&video);
        let mut meta = VideoMeta::new(0, "");
        assert_eq!(repair_meta(&mut meta, &video), RepairOutcome::Repaired);
        assert!(meta.started_at > 0);
    }

    #[test]
    fn started_at_parses_rotation_suffix() {
        let ts = started_at_from_name(Path::new("/m/alice_20240101_120000_3.mp4")).unwrap();
        let expected = chrono::NaiveDate::from_ymd_opt(2024, 1, 1)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_local_timezone(chrono::Local)
            .single()
            .unwrap()
            .timestamp_millis();
        assert_eq!(ts, expected);
        assert!(started_at_from_name(Path::new("/m/nonsense.mp4")).is_none());
        // 非法日期
        assert!(started_at_from_name(Path::new("/m/a_20241301_120000.mp4")).is_none());
    }

    #[test]
    fn scan_finds_video_and_session_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let video = root.join("alice_20240101_120000.mp4");
        touch(&video);
        // session_dir：目录内含分片
        let sd = root.join("bob_20240101_130000");
        fs::create_dir_all(&sd).unwrap();
        fs::write(sd.join("0.m4s"), b"x").unwrap();
        // 无关文件
        fs::write(root.join("notes.txt"), b"x").unwrap();

        let report = scan_and_ensure_meta(root, ReconcileOptions::startup(), &NoHost);
        assert_eq!(report.pending.len(), 2, "视频文件 + session_dir 各一条");
        assert_eq!(report.created, 2, "两个都要新建 meta");
        let names: Vec<String> = report
            .pending
            .iter()
            .map(|p| p.path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(names.iter().any(|n| n.starts_with("alice")));
        assert!(names.iter().any(|n| n.starts_with("bob")));
    }

    #[test]
    fn scan_skips_locked_session_dir_entirely() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sd = root.join("bob_20240101_130000");
        fs::create_dir_all(&sd).unwrap();
        fs::write(sd.join("0.m4s"), b"x").unwrap();

        let host = FakeHost::default();
        host.lock(&sd);
        let report = scan_and_ensure_meta(root, ReconcileOptions::startup(), &host);
        assert!(report.pending.is_empty());
        assert_eq!(report.skipped_count(SkipReason::Active), 1);
        assert_eq!(host.reserved_count(), 0, "整支跳过时不该占位");
    }

    #[test]
    fn scan_respects_reservation_denial() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let video = root.join("alice_20240101_120000.mp4");
        touch(&video);

        let host = FakeHost::default();
        host.deny_reserve(meta_path_for(root, &video));
        let report = scan_and_ensure_meta(root, ReconcileOptions::startup(), &host);
        assert!(report.pending.is_empty());
        assert_eq!(report.skipped_count(SkipReason::Reserved), 1);
    }

    #[test]
    fn scan_skips_owned_elsewhere_videos() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // 扁平目录里的合并文件，meta 记在 alice_*.json 下
        let merged = root.join("flat_20240101_140000.mp4");
        touch(&merged);
        let holder = root.join("alice_20240101_120000.mp4");
        touch(&holder);
        let mut meta = VideoMeta::new(1, merged.to_string_lossy().to_string());
        meta.status = MetaStatus::PpWaiting;
        write_meta(root, &mut meta, &holder).unwrap();

        let report = scan_and_ensure_meta(root, ReconcileOptions::startup(), &NoHost);
        assert_eq!(report.skipped_count(SkipReason::OwnedElsewhere), 1);
        // 只有 holder 自己那条待处理
        assert_eq!(report.pending.len(), 1);
        assert!(report.pending[0]
            .path
            .ends_with("alice_20240101_120000.mp4"));
    }

    #[test]
    fn scan_skips_terminal_and_suppresses_error_retry_on_periodic() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let done = root.join("a_20240101_120000.mp4");
        touch(&done);
        let mut m1 = VideoMeta::new(1, "");
        m1.status = MetaStatus::Finish;
        write_meta(root, &mut m1, &done).unwrap();

        let failed = root.join("b_20240101_120000.mp4");
        touch(&failed);
        let mut m2 = VideoMeta::new(2, "");
        m2.status = MetaStatus::PpError;
        write_meta(root, &mut m2, &failed).unwrap();

        // 周期扫描：error 不重试
        let report = scan_and_ensure_meta(root, ReconcileOptions::periodic(), &NoHost);
        assert!(report.pending.is_empty());
        assert_eq!(report.skipped_count(SkipReason::Terminal), 1);
        assert_eq!(report.skipped_count(SkipReason::ErrorRetrySuppressed), 1);

        // 启动扫描：error 重试
        let report = scan_and_ensure_meta(root, ReconcileOptions::startup(), &NoHost);
        assert_eq!(report.pending.len(), 1);
        assert_eq!(report.pending[0].status, MetaStatus::PpError);
    }

    #[test]
    fn scan_retry_pp_error_can_be_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let failed = root.join("b_20240101_120000.mp4");
        touch(&failed);
        let mut m = VideoMeta::new(2, "");
        m.status = MetaStatus::PpError;
        write_meta(root, &mut m, &failed).unwrap();

        let opts = ReconcileOptions {
            is_startup: true,
            retry_pp_error: false,
        };
        let report = scan_and_ensure_meta(root, opts, &NoHost);
        assert!(report.pending.is_empty());
    }

    #[test]
    fn scan_rebuilds_invalid_status() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let video = root.join("a_20240101_120000.mp4");
        touch(&video);
        // 手写一条 status 非法的 meta
        fs::write(
            meta_path_for(root, &video),
            r#"{"meta_version":4,"status":"bogus","started_at":1,"size_bytes":0,
                "segments_downloaded":0,"segments_failed":0}"#,
        )
        .unwrap();

        let report = scan_and_ensure_meta(root, ReconcileOptions::startup(), &NoHost);
        assert_eq!(report.rebuilt, 1, "损坏的 meta 必须重建而不是当缺失");
        assert_eq!(report.pending.len(), 1);
        assert_eq!(report.pending[0].status, MetaStatus::PpWaiting);
    }

    #[test]
    fn pending_is_sorted_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, ts) in [
            ("new_20240101_120000.mp4", 3000),
            ("old_20240101_120000.mp4", 1000),
            ("mid_20240101_120000.mp4", 2000),
        ] {
            let p = root.join(name);
            touch(&p);
            let mut m = VideoMeta::new(ts, "");
            m.status = MetaStatus::PpWaiting;
            write_meta(root, &mut m, &p).unwrap();
        }
        let report = scan_and_ensure_meta(root, ReconcileOptions::startup(), &NoHost);
        let order: Vec<i64> = report.pending.iter().map(|p| p.started_at).collect();
        assert_eq!(order, vec![1000, 2000, 3000]);
    }

    #[test]
    fn scan_reports_missing_root_as_empty() {
        let report = scan_and_ensure_meta(
            Path::new("/definitely/not/here"),
            ReconcileOptions::startup(),
            &NoHost,
        );
        assert!(report.pending.is_empty());
        assert!(report.errors.is_empty());
    }

    #[test]
    fn scan_ignores_running_node_meta_as_pending() {
        // pp_running 但队列没跟踪 → 判陈旧重新触发（这是崩溃恢复的核心行为）
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let video = root.join("a_20240101_120000.mp4");
        touch(&video);
        let mut meta = VideoMeta::new(1, "");
        meta.status = MetaStatus::PpRunning;
        write_meta(root, &mut meta, &video).unwrap();
        pp_execution_start(root, &video, PpExecutionEntry::new("thumb", "n1", 1)).unwrap();

        let report = scan_and_ensure_meta(root, ReconcileOptions::startup(), &NoHost);
        assert_eq!(report.pending.len(), 1, "崩溃遗留必须重新触发");
    }

    #[test]
    fn orphan_meta_is_deleted_regardless_of_status() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let now = crate::disk::now_ms() as i64;

        // 视频不存在 + status=recording → 依然要删
        let ghost = root.join("ghost_20240101_120000.mp4");
        let mut m = VideoMeta::new(1, "");
        m.status = MetaStatus::Recording;
        write_meta(root, &mut m, &ghost).unwrap();

        // 视频存在 → 保留
        let alive = root.join("alive_20240101_120000.mp4");
        touch(&alive);
        let mut m2 = VideoMeta::new(2, "");
        m2.status = MetaStatus::Finish;
        write_meta(root, &mut m2, &alive).unwrap();

        let report = cleanup_orphan_meta(root, now);
        assert_eq!(report.deleted, 1, "不叠 status 过滤");
        assert_eq!(report.kept, 1);
        assert!(!meta_path_for(root, &ghost).exists());
        assert!(meta_path_for(root, &alive).exists());
    }

    #[test]
    fn orphan_cleanup_keeps_unparsable_meta() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("broken.json"), b"{not json").unwrap();
        let report = cleanup_orphan_meta(root, crate::disk::now_ms() as i64);
        assert_eq!(report.kept, 1, "解析不了就无法判定归属，留着给人看");
        assert_eq!(report.deleted, 0);
        assert!(root.join("broken.json").exists());
    }

    #[test]
    fn orphan_cleanup_keeps_meta_without_video_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("old.json"),
            r#"{"meta_version":2,"status":"finish","started_at":1,"size_bytes":0,
                "segments_downloaded":0,"segments_failed":0}"#,
        )
        .unwrap();
        let report = cleanup_orphan_meta(root, crate::disk::now_ms() as i64);
        assert_eq!(report.kept, 1);
        assert_eq!(report.deleted, 0);
    }

    #[test]
    fn orphan_cleanup_removes_tmp_before_empty_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sub = root.join("alice");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("a.json.1.1.tmp"), b"{}").unwrap();
        let now = crate::disk::now_ms() as i64 + 2 * 3600 * 1000;

        let report = cleanup_orphan_meta(root, now);
        assert_eq!(report.tmp_removed, 1);
        assert_eq!(report.empty_dirs, 1, "tmp 删掉后子目录才空");
        assert!(!sub.exists());
    }

    #[test]
    fn migrate_flat_meta_moves_into_user_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let video = Path::new("/archive/douyin/alice/x_20240101_120000.mp4");
        let mut meta = VideoMeta::new(1, video.to_string_lossy().to_string());
        meta.status = MetaStatus::Finish;
        // 直接写扁平文件
        let flat = root.join("x_20240101_120000.json");
        fs::write(&flat, serde_json::to_string(&meta).unwrap()).unwrap();

        let warnings = migrate_flat_meta_files(root);
        assert!(warnings.is_empty());
        assert!(!flat.exists());
        assert!(root.join("alice").join("x_20240101_120000.json").exists());

        // 幂等：再跑一次什么都不动
        let warnings = migrate_flat_meta_files(root);
        assert!(warnings.is_empty());
    }

    #[test]
    fn migrate_flat_meta_keeps_both_on_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let video = Path::new("/archive/alice/x_20240101_120000.mp4");
        let mut meta = VideoMeta::new(1, video.to_string_lossy().to_string());
        meta.status = MetaStatus::Finish;
        let body = serde_json::to_string(&meta).unwrap();
        fs::create_dir_all(root.join("alice")).unwrap();
        fs::write(root.join("alice").join("x_20240101_120000.json"), &body).unwrap();
        fs::write(root.join("x_20240101_120000.json"), &body).unwrap();

        let warnings = migrate_flat_meta_files(root);
        assert_eq!(warnings.len(), 1, "冲突要告警");
        assert!(root.join("x_20240101_120000.json").exists(), "不删原文件");
        assert!(root.join("alice").join("x_20240101_120000.json").exists());
    }

    #[test]
    fn migrate_truncated_stem_renames_within_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let video = Path::new("/archive/alice/a.b_20240101_120000.mp4");
        let mut meta = VideoMeta::new(1, video.to_string_lossy().to_string());
        meta.status = MetaStatus::Finish;
        // 旧实现用 file_stem() 会把 "a.b_20240101_120000" 截成 "a"
        let truncated = root.join("a.json");
        fs::write(&truncated, serde_json::to_string(&meta).unwrap()).unwrap();

        let warnings = migrate_truncated_stem_meta_files(root);
        assert!(warnings.is_empty());
        assert!(!truncated.exists());
        assert!(root.join("a.b_20240101_120000.json").exists());
    }

    #[test]
    fn rebuild_meta_for_videos_fixes_missing_and_corrupt_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let missing = root.join("missing_20240101_120000.mp4");
        let corrupt = root.join("corrupt_20240101_120000.mp4");
        let healthy = root.join("healthy_20240101_120000.mp4");
        for p in [&missing, &corrupt, &healthy] {
            touch(p);
        }
        fs::write(meta_path_for(root, &corrupt), b"{not json").unwrap();
        let mut good = VideoMeta::new(9, healthy.to_string_lossy().to_string());
        good.status = MetaStatus::PpWaiting;
        write_meta(root, &mut good, &healthy).unwrap();
        let good_json = fs::read_to_string(meta_path_for(root, &healthy)).unwrap();

        let report =
            rebuild_meta_for_videos(root, &[missing.clone(), corrupt.clone(), healthy.clone()]);
        assert_eq!(report.checked, 3);
        assert_eq!(report.rebuilt, 2, "缺失 + 损坏各重建一条");
        assert_eq!(report.failed, 0);

        for p in [&missing, &corrupt] {
            let meta = crate::meta::read_meta(root, p).expect("重建后必须能读回");
            assert_eq!(meta.status, MetaStatus::PpWaiting);
            assert_eq!(
                meta.video_path.as_deref(),
                Some(p.to_string_lossy().as_ref())
            );
        }
        assert_eq!(
            fs::read_to_string(meta_path_for(root, &healthy)).unwrap(),
            good_json,
            "有效 meta 一个字节都不能改"
        );
    }

    #[test]
    fn rebuild_meta_for_videos_leaves_unlisted_session_untouched() {
        // 模拟启动收尾：running_ids 过滤后只把「非 running」的 stopped 传进来，
        // 另一条正在录的会话即便 meta 坏了也绝不能被碰。
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let stopped = root.join("stopped_20240101_120000.mp4");
        let running = root.join("running_20240101_130000.mp4");
        touch(&stopped);
        touch(&running);
        for p in [&stopped, &running] {
            fs::write(meta_path_for(root, p), b"{not json").unwrap();
        }

        let report = rebuild_meta_for_videos(root, std::slice::from_ref(&stopped));
        assert_eq!(report.checked, 1);
        assert_eq!(report.rebuilt, 1);
        assert!(
            crate::meta::read_meta(root, &stopped).is_some(),
            "stopped 的坏 meta 必须被修好"
        );
        assert_eq!(
            fs::read_to_string(meta_path_for(root, &running)).unwrap(),
            "{not json",
            "没传进来的会话一个字节都不能碰"
        );
    }

    #[test]
    fn skip_reason_strings() {
        assert_eq!(SkipReason::Active.as_str(), "active");
        assert_eq!(SkipReason::Reserved.as_str(), "reserved");
        assert_eq!(SkipReason::OwnedElsewhere.as_str(), "owned_elsewhere");
        assert_eq!(SkipReason::Terminal.as_str(), "terminal");
        assert_eq!(
            SkipReason::ErrorRetrySuppressed.as_str(),
            "error_retry_suppressed"
        );
    }
}
