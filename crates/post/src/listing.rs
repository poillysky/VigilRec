//! 录制文件列表与删除协调（`docs/2-分层设计/14-L5后处理层.md` §10.4，台账 P-7）。
//!
//! 两件事：
//!
//! 1. **列表**：活跃录制会话 + `meta/` 目录扫描 + 进行中后处理任务，三合一视图。
//! 2. **删除**：与后处理 claim / 维护占位 / 另一个删除请求协调，抢到执行权才动手。
//!
//! ## 为什么列表要三合一
//!
//! 只看 `meta/` 会漏掉「正在录、meta 还是 recording」的房间（前端列表里凭空少一行）；
//! 只看活跃会话会漏掉全部历史产物。而 `pp_tasks` 是内存态，进程重启就没了——它只
//! 用来给「正在跑的节点」提供实时进度，终态一律以 meta 为准。
//!
//! ## 为什么删除要这么多守卫
//!
//! 删文件与后处理是两个可以同时发生的动作。删到一半后处理往同一路径写产物，会留下
//! 「meta 说 finish、文件是半截」的产物。所以顺序是：登记删除意图（拒绝新 claim）→
//! 取消正在跑的后处理 → 等它退出 → 抢执行权 → 删。**任何一步都不能省**。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use vigilrec_state::disk::now_ms;
use vigilrec_state::layout::{parse_timestamp, timestamp};
use vigilrec_state::meta::{
    self as meta_io, extract_verified_module_outputs, username_from_stem, MetaStatus, VideoMeta,
};
use vigilrec_state::suspect as suspect_io;

use crate::queue::{
    needs_delete, recording_key, sidecar_images, BlockReason, DeleteOutcome, PostQueue,
    PpRemovalExecution, DELETE_CANCEL_POLL_MS, DELETE_CANCEL_WAIT_MS,
};

/// 删单个文件的尝试次数（§10.4）。
pub const REMOVE_RETRY_ATTEMPTS: usize = 20;
/// 删单个文件的退避间隔。
pub const REMOVE_RETRY_DELAY_MS: u64 = 200;

/// 列表里的一行。
#[derive(Debug, Clone, PartialEq)]
pub struct RecordingEntry {
    /// 录制键（meta 路径优先）。
    pub key: String,
    /// 载体路径（视频文件或 session_dir）。
    pub path: String,
    /// 主播名（从文件名/meta 推导）。
    pub username: String,
    /// 房间标题（meta 没有就空）。
    pub room_name: String,
    /// meta 状态。
    pub status: MetaStatus,
    /// 开始时间（毫秒）。
    pub started_at: i64,
    /// 结束时间（毫秒，未结束为 `None`）。
    pub ended_at: Option<i64>,
    /// 媒体大小（字节）。
    pub size_bytes: u64,
    /// 时长（秒）。
    pub duration_secs: Option<f64>,
    /// 分辨率 `"WxH"`。
    pub resolution: Option<String>,
    /// 是否正在录制（活跃会话里出现过）。
    pub recording: bool,
    /// 是否正在后处理。
    pub post_processing: bool,
    /// 节点内进度 0.0~1.0（仅 `post_processing` 时有意义）。
    pub progress: Option<f32>,
    /// **已验证**的模块产物：只含 `result == ok` 且磁盘当前确实存在的路径。
    ///
    /// 前端判断「显示预览按钮」只看这个字段，绝不自行推断路径。文件可能已被清理，
    /// 凭 meta 里记录过的字符串假设文件还在，就会点出一个 404。
    pub module_outputs: BTreeMap<String, Vec<String>>,
    /// 是否被判可疑（质量校验）。**文件侧 `.suspect` 才是真相**，DB 字段只是副本。
    pub suspect: bool,
}

impl RecordingEntry {
    /// 是否有可展示的预览产物。
    pub fn has_preview(&self) -> bool {
        self.module_outputs
            .keys()
            .any(|k| k.contains("cover") || k.contains("sprite") || k.contains("preview"))
    }

    /// 当前状态的中文说明。
    pub fn status_text(&self) -> &'static str {
        if self.recording {
            return "录制中";
        }
        if self.post_processing {
            return "后处理中";
        }
        match self.status {
            MetaStatus::Recording => "已中断",
            MetaStatus::PpWaiting => "待后处理",
            MetaStatus::PpRunning => "后处理中",
            MetaStatus::Finish => "已完成",
            MetaStatus::PpError => "后处理失败",
        }
    }
}

/// 活跃录制会话的最小信息（由 capture 层提供，post 不反向依赖它）。
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveSession {
    pub path: PathBuf,
    pub username: String,
    pub room_name: String,
    pub started_at: i64,
}

/// 列表来源。
pub struct ListingSources<'a> {
    /// meta 根目录。
    pub meta_root: &'a Path,
    /// 活跃录制会话。
    pub active: &'a [ActiveSession],
    /// 后处理队列（提供内存态任务）。
    pub queue: &'a PostQueue,
    /// 正在录制的路径判定（`is_file_locked` 的实现）。
    pub locked: &'a dyn Fn(&Path) -> bool,
}

/// 三合一列表（按 `started_at` 倒序）。
///
/// **排序用 `started_at` 而不是 mtime**：mtime 会被后处理改写（写字幕、抽封面都碰
/// 同目录），一跑后处理最新那条就跳到最前面，用户看到的顺序每次刷新都不一样。
pub fn list_recordings(src: &ListingSources<'_>) -> Vec<RecordingEntry> {
    let mut by_key: BTreeMap<String, RecordingEntry> = BTreeMap::new();

    // ① meta 目录扫描（权威来源）
    for meta_path in meta_io::list_all_meta_paths(src.meta_root) {
        let Some(meta) = read_meta_file(&meta_path) else {
            continue;
        };
        let path = video_path_of(src.meta_root, &meta_path, &meta);
        let entry = entry_from_meta(&meta, &path, &meta_path);
        by_key.insert(entry.key.clone(), entry);
    }

    // ② 活跃录制会话（可能在 meta 里还没有记录）
    for s in src.active {
        let meta_path = meta_io::meta_path_for(src.meta_root, &s.path);
        let key = recording_key(Some(&meta_path), &s.path);
        let e = by_key.entry(key.clone()).or_insert_with(|| RecordingEntry {
            key,
            path: s.path.to_string_lossy().to_string(),
            username: s.username.clone(),
            room_name: s.room_name.clone(),
            status: MetaStatus::Recording,
            started_at: s.started_at,
            ended_at: None,
            size_bytes: 0,
            duration_secs: None,
            resolution: None,
            recording: false,
            post_processing: false,
            progress: None,
            module_outputs: BTreeMap::new(),
            suspect: false,
        });
        e.recording = true;
        if e.username.is_empty() {
            e.username = s.username.clone();
        }
        if e.room_name.is_empty() {
            e.room_name = s.room_name.clone();
        }
    }

    // ③ 进行中后处理（内存态，补实时进度）
    for task in src.queue.tasks() {
        if let Some(e) = by_key.get_mut(&task.key) {
            e.post_processing = true;
            continue;
        }
        // 内存里有、meta 里没有：可能刚 claim 还没写 meta。补一条最小记录，
        // 否则前端「后处理中」列表里这一条会凭空消失。
        by_key.insert(
            task.key.clone(),
            RecordingEntry {
                key: task.key.clone(),
                path: task.path.clone(),
                username: username_of(Path::new(&task.path)),
                room_name: String::new(),
                status: MetaStatus::PpWaiting,
                started_at: task.enqueued_at,
                ended_at: None,
                size_bytes: 0,
                duration_secs: None,
                resolution: None,
                recording: false,
                post_processing: true,
                progress: None,
                module_outputs: BTreeMap::new(),
                suspect: false,
            },
        );
    }

    // ④ 复核「录制中」标记：meta 还停在 recording 但会话已不在 = 已中断
    for e in by_key.values_mut() {
        if e.status == MetaStatus::Recording && !e.recording {
            e.recording = (src.locked)(Path::new(&e.path));
        }
    }

    let mut out: Vec<RecordingEntry> = by_key.into_values().collect();
    out.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| a.key.cmp(&b.key))
    });
    out
}

/// 从 meta 记录构造列表行。
fn entry_from_meta(meta: &VideoMeta, path: &Path, meta_path: &Path) -> RecordingEntry {
    RecordingEntry {
        key: meta_path.to_string_lossy().to_string(),
        path: path.to_string_lossy().to_string(),
        username: username_of(path),
        room_name: String::new(),
        status: meta.status,
        started_at: meta.started_at,
        ended_at: None,
        size_bytes: meta.size_bytes,
        duration_secs: meta.video_duration_secs,
        resolution: meta.video_resolution.clone(),
        recording: false,
        post_processing: matches!(meta.status, MetaStatus::PpRunning),
        progress: meta.pp_progress.as_ref().map(|p| p.mod_done as f32),
        module_outputs: verified_outputs(meta),
        suspect: path.is_file() && suspect_io::is_marked(path),
    }
}

/// 按模块分组、只保留磁盘上确实存在的产物。
fn verified_outputs(meta: &VideoMeta) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seen: Vec<&str> = Vec::new();
    for e in &meta.pp_execution {
        if seen.contains(&e.module_id.as_str()) {
            continue;
        }
        seen.push(e.module_id.as_str());
        let v = extract_verified_module_outputs(&meta.pp_execution, &e.module_id);
        if !v.is_empty() {
            out.insert(e.module_id.clone(), v);
        }
    }
    out
}

/// 读一个 meta 文件。
fn read_meta_file(meta_path: &Path) -> Option<VideoMeta> {
    let raw = std::fs::read_to_string(meta_path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// 载体路径：meta 里记的优先，否则由 meta 文件名反推。
fn video_path_of(_root: &Path, meta_path: &Path, meta: &VideoMeta) -> PathBuf {
    match meta.video_path.as_deref() {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        // meta 文件名是 `recording_stem(载体名) + ".json"`，去掉后缀即载体名
        _ => match meta_path.file_stem() {
            Some(stem) => meta_path.with_file_name(stem),
            None => meta_path.to_path_buf(),
        },
    }
}

/// 从路径推主播名（`{user}_{YYYYMMDD}_{HHMMSS}[-Pnn].ext`）。
fn username_of(path: &Path) -> String {
    let Some(stem) = path.file_stem() else {
        return String::new();
    };
    // 轮转分片名带 `-Pnn` 后缀，不剥掉会被 `username_from_stem` 当成坏时间戳整段丢弃
    let stem = strip_part_suffix(&stem.to_string_lossy());
    username_from_stem(&stem).unwrap_or_default()
}

/// 删除协调的配置。
#[derive(Debug, Clone, Copy)]
pub struct DeleteConfig {
    /// 等待后处理退出的总超时（毫秒）。
    pub wait_ms: u64,
    /// 轮询间隔（毫秒）。
    pub poll_ms: u64,
    /// 单文件删除重试次数。
    pub remove_attempts: usize,
    /// 单文件删除退避（毫秒）。
    pub remove_delay_ms: u64,
}

impl Default for DeleteConfig {
    fn default() -> Self {
        Self {
            wait_ms: DELETE_CANCEL_WAIT_MS,
            poll_ms: DELETE_CANCEL_POLL_MS,
            remove_attempts: REMOVE_RETRY_ATTEMPTS,
            remove_delay_ms: REMOVE_RETRY_DELAY_MS,
        }
    }
}

/// 删除失败的类别。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteError {
    /// 录制中拒删。
    FileLocked,
    /// 等不到删除许可（带最后的阻塞原因）。
    Busy(&'static str),
    /// 文件系统错误。
    Io { path: String, detail: String },
}

impl DeleteError {
    pub fn as_str(&self) -> &str {
        match self {
            Self::FileLocked => "recording",
            Self::Busy(r) => r,
            Self::Io { .. } => "io",
        }
    }
}

impl std::fmt::Display for DeleteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FileLocked => write!(f, "录制进行中，拒绝删除"),
            Self::Busy(r) => write!(f, "等待删除许可超时：{r}"),
            Self::Io { path, detail } => write!(f, "删除 {path} 失败：{detail}"),
        }
    }
}

impl std::error::Error for DeleteError {}

/// 删除一条录制（§10.4 的 `delete_recording_inner`）。
///
/// 流程：
///
/// ```text
/// ① 录制中 → 直接拒（删正在写的文件会留下半截产物）
/// ② 登记删除意图（拒绝新 claim）
/// ③ 抢删除执行权；被别人占则等
///    等的时候每轮先 cancel 后处理——不取消就永远等不到
/// ④ 文件与 meta 都已不存在 → AlreadyDeleted（不广播事件）
/// ⑤ 删载体 + 侧车图 + meta
/// ```
///
/// **`②` 必须在 `③` 之前**：先抢执行权再登记意图，中间那段时间新 claim 仍能进来，
/// 后处理会在你删的同时往同目录写产物。
pub fn delete_recording(
    queue: &std::sync::Arc<PostQueue>,
    meta_root: &Path,
    path: &Path,
    cfg: DeleteConfig,
    locked: &dyn Fn(&Path) -> bool,
) -> Result<DeleteOutcome, DeleteError> {
    if locked(path) {
        return Err(DeleteError::FileLocked);
    }
    let meta_path = meta_io::meta_path_for(meta_root, path);
    let key = recording_key(Some(&meta_path), path);

    // ② 登记删除意图（按计数，多请求并存全部 drop 才撤销）
    let _intent = queue.request_removal(key.clone());

    // ③ 抢执行权
    let _exec = wait_for_removal_turn(queue, &key, cfg)?;

    // ④ 已删干净：别重复广播
    if !needs_delete(path, &meta_path) {
        return Ok(DeleteOutcome::AlreadyDeleted);
    }

    // ⑤ 删载体
    if path.exists() {
        remove_path(path, cfg)?;
    }
    // 侧车预览图（不删会留孤儿小文件，磁盘清理扫不到它们）
    for img in sidecar_images(path) {
        remove_path(&img, cfg)?;
    }
    // 最后删 meta：**meta 在，就还有线索可以重试**；先删 meta 再删文件失败，
    // 文件就成了「谁也查不到的垃圾」。
    if meta_path.exists() {
        remove_path(&meta_path, cfg)?;
    }
    Ok(DeleteOutcome::Deleted)
}

/// 等删除执行权。
fn wait_for_removal_turn(
    queue: &std::sync::Arc<PostQueue>,
    key: &str,
    cfg: DeleteConfig,
) -> Result<PpRemovalExecution, DeleteError> {
    let deadline = Instant::now() + Duration::from_millis(cfg.wait_ms.max(1));
    let mut last_reason = BlockReason::PostProcessing;
    loop {
        if let Some(exec) = queue.try_begin_removal(key) {
            return Ok(exec);
        }
        // 被别人占着：先取消后处理，否则它跑完前永远轮不到。
        // 取消用的是队列自己的双键解析——传合并后的视频路径也能取消以
        // session_dir 为键跑着的同一任务（两者共用同一个 meta）。
        let _ = queue.cancel(key, &|_| None);
        if let Some(r) = queue.busy_reason(key) {
            last_reason = match r {
                "OtherDeletion" => BlockReason::OtherDeletion,
                "Maintenance" => BlockReason::Maintenance,
                _ => BlockReason::PostProcessing,
            };
        }
        if Instant::now() >= deadline {
            return Err(DeleteError::Busy(last_reason.as_str()));
        }
        std::thread::sleep(Duration::from_millis(cfg.poll_ms.max(1)));
    }
}

/// 删一个路径（文件或目录树），带重试。
///
/// `NotFound` 直接算成功：另一个删除请求刚删掉，重试只会白等 4 秒。
fn remove_path(path: &Path, cfg: DeleteConfig) -> Result<(), DeleteError> {
    let attempts = cfg.remove_attempts.max(1);
    for attempt in 0..attempts {
        let res = if path.is_dir() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        match res {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                if attempt + 1 == attempts {
                    return Err(DeleteError::Io {
                        path: path.to_string_lossy().to_string(),
                        detail: e.to_string(),
                    });
                }
                // Windows 上文件可能被短暂占用（杀软/索引器），退避重试比立刻报错有用
                std::thread::sleep(Duration::from_millis(cfg.remove_delay_ms.max(1)));
            }
        }
    }
    Ok(())
}

/// 从文件名解析开始时间（`{name}_{YYYYMMDD}_{HHMMSS}[-Pnn]`）。
///
/// 用 `rsplitn(3, '_')`：主播名里可以含 `_`，从左切会把名字切碎。
pub fn parse_timestamp_from_stem(path: &Path) -> Option<i64> {
    let stem = path.file_stem()?.to_string_lossy().to_string();
    let stem = strip_part_suffix(&stem);
    let mut it = stem.rsplitn(3, '_');
    let time = it.next()?;
    let date = it.next()?;
    parse_timestamp(&format!("{date}_{time}"))
}

/// 剥掉 `-Pnn` 轮转后缀。
fn strip_part_suffix(stem: &str) -> String {
    match stem.rsplit_once('-') {
        Some((head, tail))
            if tail.len() > 1
                && tail.starts_with('P')
                && tail[1..].chars().all(|c| c.is_ascii_digit()) =>
        {
            head.to_string()
        }
        _ => stem.to_string(),
    }
}

/// 目录里所有录制的开始时间戳（给前端做时间轴用）。
pub fn timestamps_of(dir: &Path) -> Vec<i64> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<i64> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter_map(|p| parse_timestamp_from_stem(&p))
        .collect();
    out.sort_unstable();
    out
}

/// 列表快照时间（用于 SSE 首帧的 `now`）。
pub fn snapshot_now() -> i64 {
    now_ms() as i64
}

/// 时间戳格式化为 `YYYYMMDD_HHMMSS`（与目录名口径一致）。
pub fn format_stamp(ms: i64) -> String {
    timestamp(ms)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::queue::PostQueue;
    use std::sync::Arc;

    fn sources<'a>(
        root: &'a Path,
        active: &'a [ActiveSession],
        queue: &'a PostQueue,
        locked: &'a dyn Fn(&Path) -> bool,
    ) -> ListingSources<'a> {
        ListingSources {
            meta_root: root,
            active,
            queue,
            locked,
        }
    }

    fn no_lock(_: &Path) -> bool {
        false
    }

    fn write_meta(root: &Path, video: &Path, f: impl FnOnce(&mut VideoMeta)) {
        let mut m = meta_io::ensure_meta(root, video, 1_700_000_000_000).unwrap();
        f(&mut m);
        meta_io::write_meta(root, &mut m, video).unwrap();
    }

    #[test]
    fn empty_meta_dir_yields_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let q = PostQueue::new();
        let locked = no_lock;
        let out = list_recordings(&sources(&root, &[], &q, &locked));
        assert!(out.is_empty());
    }

    #[test]
    fn meta_scan_produces_entries_sorted_desc() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let a = dir.path().join("alice_20240101_120000.mp4");
        let b = dir.path().join("bob_20240102_120000.mp4");
        std::fs::write(&a, b"aa").unwrap();
        std::fs::write(&b, b"bb").unwrap();
        write_meta(&root, &a, |m| {
            m.started_at = 1000;
            m.status = MetaStatus::Finish;
        });
        write_meta(&root, &b, |m| {
            m.started_at = 2000;
            m.status = MetaStatus::Finish;
        });
        let q = PostQueue::new();
        let locked = no_lock;
        let out = list_recordings(&sources(&root, &[], &q, &locked));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].started_at, 2000, "按 started_at 倒序");
        assert_eq!(out[0].username, "bob");
    }

    #[test]
    fn active_session_without_meta_still_listed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let p = dir.path().join("carol_20240103_120000.mp4");
        let active = vec![ActiveSession {
            path: p.clone(),
            username: "carol".into(),
            room_name: "live".into(),
            started_at: 500,
        }];
        let q = PostQueue::new();
        let locked = no_lock;
        let out = list_recordings(&sources(&root, &active, &q, &locked));
        assert_eq!(out.len(), 1, "正在录但还没有 meta 也要出现在列表里");
        assert!(out[0].recording);
        assert_eq!(out[0].status_text(), "录制中");
        assert_eq!(out[0].room_name, "live");
    }

    #[test]
    fn recording_flag_requires_live_lock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let p = dir.path().join("dave_20240104_120000.mp4");
        std::fs::write(&p, b"x").unwrap();
        write_meta(&root, &p, |m| m.status = MetaStatus::Recording);
        let q = PostQueue::new();
        let unlocked = no_lock;
        let out = list_recordings(&sources(&root, &[], &q, &unlocked));
        assert!(!out[0].recording, "没有活跃会话且文件没锁 → 已中断");
        assert_eq!(out[0].status_text(), "已中断");

        let locked = |_: &Path| true;
        let out2 = list_recordings(&sources(&root, &[], &q, &locked));
        assert!(out2[0].recording);
    }

    #[test]
    fn module_outputs_only_include_present_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let video = dir.path().join("eve_20240105_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        let cover = dir.path().join("eve_20240105_120000.jpg");
        std::fs::write(&cover, b"img").unwrap();
        write_meta(&root, &video, |m| {
            let mut e = vigilrec_state::PpExecutionEntry::new("extract_cover", "n1", 1);
            e.result = Some(vigilrec_state::PpExecCode::Ok);
            e.outputs = vec![vec![cover.to_string_lossy().to_string()]];
            m.pp_execution.push(e);
            m.status = MetaStatus::Finish;
        });
        let q = PostQueue::new();
        let locked = no_lock;
        let out = list_recordings(&sources(&root, &[], &q, &locked));
        assert_eq!(out[0].module_outputs.get("extract_cover").unwrap().len(), 1);
        assert!(out[0].has_preview());

        // 删掉文件 → 列表不再声称有产物（UI 不撒谎）
        std::fs::remove_file(&cover).unwrap();
        let out2 = list_recordings(&sources(&root, &[], &q, &locked));
        assert!(out2[0].module_outputs.is_empty());
        assert!(!out2[0].has_preview());
    }

    #[test]
    fn failed_node_outputs_are_not_listed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let video = dir.path().join("fay_20240106_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        let cover = dir.path().join("fay.jpg");
        std::fs::write(&cover, b"img").unwrap();
        write_meta(&root, &video, |m| {
            let mut e = vigilrec_state::PpExecutionEntry::new("extract_cover", "n1", 1);
            e.result = Some(vigrec_state_code_error());
            e.outputs = vec![vec![cover.to_string_lossy().to_string()]];
            m.pp_execution.push(e);
        });
        let q = PostQueue::new();
        let locked = no_lock;
        let out = list_recordings(&sources(&root, &[], &q, &locked));
        assert!(out[0].module_outputs.is_empty(), "失败节点的产物不算数");
    }

    fn vigrec_state_code_error() -> vigilrec_state::PpExecCode {
        vigilrec_state::PpExecCode::Error
    }

    #[test]
    fn queued_task_without_meta_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let q = Arc::new(PostQueue::new());
        let key = root.join("x.json").to_string_lossy().to_string();
        let _held = q
            .try_claim(&key, "/tmp/gina_20240107_120000.mp4", 42)
            .unwrap();
        let locked = no_lock;
        let out = list_recordings(&sources(&root, &[], &q, &locked));
        assert_eq!(out.len(), 1);
        assert!(out[0].post_processing);
        assert_eq!(out[0].started_at, 42);
        assert_eq!(out[0].username, "gina");
    }

    #[test]
    fn delete_removes_video_sidecar_and_meta() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let video = dir.path().join("hal_20240108_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        let cover = dir.path().join("hal_20240108_120000.jpg");
        std::fs::write(&cover, b"img").unwrap();
        write_meta(&root, &video, |m| m.status = MetaStatus::Finish);
        let q = Arc::new(PostQueue::new());
        let locked = no_lock;
        let out = delete_recording(&q, &root, &video, DeleteConfig::default(), &locked).unwrap();
        assert_eq!(out, DeleteOutcome::Deleted);
        assert!(!video.exists());
        assert!(!cover.exists(), "侧车预览图要一起删");
        assert!(!meta_io::meta_path_for(&root, &video).exists());
    }

    #[test]
    fn delete_refuses_while_locked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let video = dir.path().join("ivy_20240109_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        let q = Arc::new(PostQueue::new());
        let locked = |_: &Path| true;
        let err =
            delete_recording(&q, &root, &video, DeleteConfig::default(), &locked).unwrap_err();
        assert_eq!(err, DeleteError::FileLocked);
        assert_eq!(err.as_str(), "recording");
        assert!(video.exists());
    }

    #[test]
    fn delete_reports_already_deleted_without_touching_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let video = dir.path().join("ghost.mp4");
        let q = Arc::new(PostQueue::new());
        let locked = no_lock;
        let out = delete_recording(&q, &root, &video, DeleteConfig::default(), &locked).unwrap();
        assert_eq!(out, DeleteOutcome::AlreadyDeleted);
    }

    #[test]
    fn delete_cancels_running_postprocess_then_proceeds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let video = dir.path().join("jay_20240110_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        write_meta(&root, &video, |m| m.status = MetaStatus::PpRunning);
        let q = Arc::new(PostQueue::new());
        let key = recording_key(Some(&meta_io::meta_path_for(&root, &video)), &video);
        let held = q
            .try_claim(&key, video.to_string_lossy().to_string(), 1)
            .unwrap();
        let flag = held.cancel_flag().unwrap();

        // 另一个线程在 claim 被释放前删掉文件，模拟「后处理被取消后退出」
        let v2 = video.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            std::fs::remove_file(&v2).unwrap();
            drop(held);
        });

        let locked = no_lock;
        let cfg = DeleteConfig {
            wait_ms: 3000,
            poll_ms: 10,
            ..DeleteConfig::default()
        };
        let out = delete_recording(&q, &root, &video, cfg, &locked).unwrap();
        handle.join().unwrap();
        assert!(
            flag.load(std::sync::atomic::Ordering::SeqCst),
            "等待期间必须请求取消后处理"
        );
        assert!(matches!(
            out,
            DeleteOutcome::Deleted | DeleteOutcome::AlreadyDeleted
        ));
        assert!(!meta_io::meta_path_for(&root, &video).exists());
    }

    #[test]
    fn delete_times_out_with_block_reason() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let video = dir.path().join("kim_20240111_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        let q = Arc::new(PostQueue::new());
        let key = recording_key(Some(&meta_io::meta_path_for(&root, &video)), &video);
        let _held = q
            .try_claim(&key, video.to_string_lossy().to_string(), 1)
            .unwrap();
        let locked = no_lock;
        let cfg = DeleteConfig {
            wait_ms: 40,
            poll_ms: 5,
            ..DeleteConfig::default()
        };
        let err = delete_recording(&q, &root, &video, cfg, &locked).unwrap_err();
        assert_eq!(err, DeleteError::Busy("PostProcessing"));
        assert!(err.to_string().contains("PostProcessing"));
    }

    #[test]
    fn remove_path_treats_not_found_as_success() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.bin");
        assert!(remove_path(&missing, DeleteConfig::default()).is_ok());
    }

    #[test]
    fn remove_path_removes_directory_tree() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("session");
        std::fs::create_dir_all(sub.join("inner")).unwrap();
        std::fs::write(sub.join("inner/a.m4s"), b"x").unwrap();
        assert!(remove_path(&sub, DeleteConfig::default()).is_ok());
        assert!(!sub.exists());
    }

    #[test]
    fn timestamp_parsing_uses_rsplit() {
        let p = Path::new("/a/alice_bob_20240101_120000.mp4");
        let ms = parse_timestamp_from_stem(p).unwrap();
        assert_eq!(format_stamp(ms), "20240101_120000");
    }

    #[test]
    fn timestamp_parsing_handles_part_suffix() {
        let p = Path::new("/a/alice_20240101_120000-P02.mp4");
        let ms = parse_timestamp_from_stem(p).unwrap();
        assert_eq!(format_stamp(ms), "20240101_120000");
    }

    #[test]
    fn timestamp_parsing_rejects_garbage() {
        assert!(parse_timestamp_from_stem(Path::new("/a/x.mp4")).is_none());
        assert!(parse_timestamp_from_stem(Path::new("/a/a_2024_120000.mp4")).is_none());
        assert!(parse_timestamp_from_stem(Path::new("/a/a_20241301_120000.mp4")).is_none());
    }

    #[test]
    fn timestamps_of_dir_sorts_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a_20240102_120000.mp4"), b"x").unwrap();
        std::fs::write(dir.path().join("a_20240101_120000.mp4"), b"x").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        let ts = timestamps_of(dir.path());
        assert_eq!(ts.len(), 2);
        assert!(ts[0] < ts[1]);
    }

    #[test]
    fn username_extraction_handles_plain_and_part_names() {
        assert_eq!(
            username_of(Path::new("/a/alice_20240101_120000.mp4")),
            "alice"
        );
        assert_eq!(
            username_of(Path::new("/a/alice_20240101_120000-P01.mp4")),
            "alice"
        );
    }

    #[test]
    fn suspect_flag_follows_sidecar_marker() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let video = dir.path().join("lu_20240112_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        write_meta(&root, &video, |m| m.status = MetaStatus::Finish);
        let q = PostQueue::new();
        let locked = no_lock;
        let before = list_recordings(&sources(&root, &[], &q, &locked));
        assert!(!before[0].suspect);
        suspect_io::mark(&video, &["帧率漂移".to_string()]).unwrap();
        let after = list_recordings(&sources(&root, &[], &q, &locked));
        assert!(after[0].suspect, "文件侧标记才是真相");
    }

    #[test]
    fn progress_only_reported_when_post_processing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("meta");
        let video = dir.path().join("mo_20240113_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        write_meta(&root, &video, |m| {
            m.status = MetaStatus::PpRunning;
            m.pp_progress = Some(vigilrec_state::PpNodeProgress {
                module_id: "m".into(),
                node_id: "n".into(),
                mod_done: 0.42,
            });
        });
        let q = PostQueue::new();
        let locked = no_lock;
        let out = list_recordings(&sources(&root, &[], &q, &locked));
        assert!(out[0].post_processing);
        assert!((out[0].progress.unwrap() - 0.42).abs() < 1e-6);
    }

    #[test]
    fn status_text_covers_every_phase() {
        let mk = |status: MetaStatus, recording: bool, pp: bool| RecordingEntry {
            key: String::new(),
            path: String::new(),
            username: String::new(),
            room_name: String::new(),
            status,
            started_at: 0,
            ended_at: None,
            size_bytes: 0,
            duration_secs: None,
            resolution: None,
            recording,
            post_processing: pp,
            progress: None,
            module_outputs: BTreeMap::new(),
            suspect: false,
        };
        assert_eq!(
            mk(MetaStatus::Recording, true, false).status_text(),
            "录制中"
        );
        assert_eq!(
            mk(MetaStatus::Recording, false, false).status_text(),
            "已中断"
        );
        assert_eq!(
            mk(MetaStatus::Finish, false, true).status_text(),
            "后处理中"
        );
        assert_eq!(
            mk(MetaStatus::PpWaiting, false, false).status_text(),
            "待后处理"
        );
        assert_eq!(
            mk(MetaStatus::PpError, false, false).status_text(),
            "后处理失败"
        );
        assert_eq!(mk(MetaStatus::Finish, false, false).status_text(), "已完成");
    }

    #[test]
    fn delete_error_display_is_readable() {
        assert!(DeleteError::FileLocked.to_string().contains("录制"));
        assert!(DeleteError::Busy("OtherDeletion")
            .to_string()
            .contains("OtherDeletion"));
        assert!(DeleteError::Io {
            path: "/a".into(),
            detail: "boom".into()
        }
        .to_string()
        .contains("boom"));
    }

    #[test]
    fn snapshot_now_is_positive() {
        assert!(snapshot_now() > 0);
    }
}
