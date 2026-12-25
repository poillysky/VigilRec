//! 顶层 meta 结构与后处理幂等（`docs/2-分层设计/13-L4存储层与恢复.md` §8.1）。
//!
//! # 为什么 meta 是纯 JSON 单文件而不是 redb 表
//!
//! meta 要跟着产物文件走：用户把 `archive/douyin/主播/` 整个目录拷到 NAS、或手工
//! 删掉某个成品，meta 必须跟着一起动或一起消失。放进 redb 就得额外维护「记录在但
//! 文件不在」的清理，而那正是本项目最想避免的不一致（见 `crate::repo` 头注释）。
//!
//! # 原子写的两层
//!
//! ① 先写同目录唯一临时文件 `{stem}.json.{pid}.{seq}.tmp` 再 `rename` —— 并发读者
//! （扫描/列表）永远看到完整 JSON，不会读到半截被判损坏而重建。
//! ② 临时文件写失败 → **回退直接写**（写前再 `create_dir_all` 一次）—— 极端情况
//! （目录被并发清理删掉、权限受限）宁可冒截断风险也不能让 meta 完全写不进去。
//!
//! # 后处理幂等的三个字段
//!
//! - `pp_execution`：每节点一条执行记录，`result == None` 的就是当前正在跑的节点。
//! - `config_fingerprint`：节点 params+wiring 的哈希。重跑前对比「配置变没变」——
//!   没变且上次 `ok`/`done` 就跳过，变了才重跑。**不存原始 params/wiring**，那些在
//!   pipeline.json 里是权威，重复存只会两处不一致。
//! - `pp_progress`：节点内进度。前端读这个字段而不是依赖 SSE 进度事件，断线重连
//!   也能立刻拿到当前进度。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::layout::sanitize_component;

/// 当前 meta 结构版本。加字段时递增，老 meta 靠 `skip_serializing_if` 兼容。
pub const META_VERSION: u32 = 4;

/// `write_meta` 临时文件的最短存活时间：从写到 rename 是毫秒级，超过这个年龄还在
/// 必然是崩溃残留（`docs/2-分层设计/13-L4存储层与恢复.md` §8.3）。
pub const META_TMP_MIN_AGE_SECS: u64 = 3600;

/// 空子目录年龄保护（复用 §7.7 `EMPTY_DIR_MIN_AGE`）。
pub const EMPTY_DIR_MIN_AGE_SECS: u64 = 60;

/// 临时文件序号（同进程内避免同毫秒撞名）。
static META_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// meta 状态五态机（§8.1）。
///
/// 状态字符串是 reconcile 的唯一事实来源，序列化名固定为 snake_case。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetaStatus {
    /// 正在录制。
    Recording,
    /// 已收尾，等后处理。
    PpWaiting,
    /// 后处理执行中。
    PpRunning,
    /// 全部完成。
    Finish,
    /// 后处理失败。
    PpError,
}

impl MetaStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::PpWaiting => "pp_waiting",
            Self::PpRunning => "pp_running",
            Self::Finish => "finish",
            Self::PpError => "pp_error",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "recording" => Some(Self::Recording),
            "pp_waiting" => Some(Self::PpWaiting),
            "pp_running" => Some(Self::PpRunning),
            "finish" => Some(Self::Finish),
            "pp_error" => Some(Self::PpError),
            _ => None,
        }
    }

    /// 是否还在「录制」阶段（需要靠文件锁/pending handoff 才能判活）。
    pub const fn is_recording(self) -> bool {
        matches!(self, Self::Recording)
    }

    /// 是否在后处理队列语义里（需要靠 pp_queue 的 tracked 才能判活）。
    pub const fn is_post_process(self) -> bool {
        matches!(self, Self::PpWaiting | Self::PpRunning)
    }

    /// 是否终态。
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Finish)
    }
}

/// 后处理节点执行结果五码（§8.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PpExecCode {
    /// 成功且有输出。
    Ok,
    /// 成功但无输出（流终止）。
    Done,
    /// 禁用或主动跳过。
    Skipped,
    /// 失败。
    Error,
    /// 用户取消。
    Cancelled,
}

impl PpExecCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Done => "done",
            Self::Skipped => "skipped",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }

    /// 是否「成功」（可被配置未变时跳过）。
    ///
    /// **只有 `ok` 与 `done` 算成功**：`skipped` 是没跑过，`error`/`cancelled` 是要重跑。
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Ok | Self::Done)
    }
}

/// 节点内进度（前端读它而不是等 SSE）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PpNodeProgress {
    pub module_id: String,
    pub node_id: String,
    /// 已完成的比例，0.0..=1.0。
    pub mod_done: f64,
}

/// 一条后处理节点执行记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PpExecutionEntry {
    pub module_id: String,
    pub node_id: String,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// `None` = 正在跑（还没出结果）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<PpExecCode>,
    /// 端口化输入：外层下标 = 端口索引，内层是该端口的路径列表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<Vec<String>>,
    /// 端口化输出，语义同 `inputs`。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<Vec<String>>,
    /// 节点 params+wiring 的哈希（判「配置变没变」）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_fingerprint: Option<String>,
}

impl PpExecutionEntry {
    pub fn new(module_id: impl Into<String>, node_id: impl Into<String>, started_at: i64) -> Self {
        Self {
            module_id: module_id.into(),
            node_id: node_id.into(),
            started_at,
            finished_at: None,
            result: None,
            inputs: Vec::new(),
            outputs: Vec::new(),
            config_fingerprint: None,
        }
    }

    pub fn with_fingerprint(mut self, fp: impl Into<String>) -> Self {
        self.config_fingerprint = Some(fp.into());
        self
    }

    /// 是否正在跑（还没结果）。
    pub fn is_running(&self) -> bool {
        self.result.is_none()
    }

    /// 是否算「成功完成」。
    pub fn is_success(&self) -> bool {
        self.result.is_some_and(PpExecCode::is_success)
    }
}

/// 顶层 meta（`meta/{stem}.json`）。
///
/// 所有可选字段都 `skip_serializing_if`，升级加字段不破老 meta。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoMeta {
    pub meta_version: u32,
    pub status: MetaStatus,
    #[serde(default)]
    pub started_at: i64,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_duration_secs: Option<f64>,
    /// `"1920x1080"` 形态的字符串（前端直接显示）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_resolution: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pp_execution: Vec<PpExecutionEntry>,
    #[serde(default)]
    pub segments_downloaded: u64,
    #[serde(default)]
    pub segments_failed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pp_progress: Option<PpNodeProgress>,
    /// NSFW 域标记：仅 NSFW 域写 `Some(true)`，FSW / 未判定为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nsfw: Option<bool>,
    /// 这份 meta 归属的载体路径（`write_meta` 写入时的 `video` 参数）。
    ///
    /// 历史 meta 没有该字段。用于同名 stem 跨目录撞车时判定旧的扁平
    /// `{root}/{stem}.json` 或其他分流路径属于谁；无该字段时退回看 `video_path`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
}

impl VideoMeta {
    /// 新建一条 `recording` 状态的 meta。
    ///
    /// `video_path` 传空字符串等价于「未设」——很多调用点只想先建一条记录、
    /// 由 `write_meta` 补上真实路径；若留成 `Some("")`，孤立 meta 清理会把
    /// 「空路径」当成「无法判定」而永远保留，磁盘上就会堆积删不掉的 meta。
    pub fn new(started_at: i64, video_path: impl Into<String>) -> Self {
        let raw: String = video_path.into();
        let video_path = if raw.is_empty() { None } else { Some(raw) };
        Self {
            meta_version: META_VERSION,
            status: MetaStatus::Recording,
            started_at,
            size_bytes: 0,
            video_duration_secs: None,
            video_resolution: None,
            pp_execution: Vec::new(),
            segments_downloaded: 0,
            segments_failed: 0,
            video_path,
            pp_progress: None,
            nsfw: None,
            holder: None,
        }
    }

    /// 当前正在跑的节点（`result == None` 的最后一条）。
    pub fn running_node(&self) -> Option<&PpExecutionEntry> {
        self.pp_execution.iter().rev().find(|e| e.is_running())
    }

    /// 某节点上次成功的那条记录（供「配置没变就跳过」判断）。
    pub fn last_success(&self, module_id: &str, node_id: &str) -> Option<&PpExecutionEntry> {
        self.pp_execution
            .iter()
            .rev()
            .find(|e| e.module_id == module_id && e.node_id == node_id && e.is_success())
    }

    /// 该节点是否需要重跑：从未成功，或成功后配置指纹变了。
    pub fn needs_run(&self, module_id: &str, node_id: &str, fingerprint: Option<&str>) -> bool {
        match self.last_success(module_id, node_id) {
            None => true,
            Some(prev) => match (prev.config_fingerprint.as_deref(), fingerprint) {
                // 两边都有指纹：变了才重跑
                (Some(a), Some(b)) => a != b,
                // 有一边缺指纹：无法证明配置没变，保守重跑
                _ => true,
            },
        }
    }
}

// ---------------------------------------------------------------- 命名与路径

/// 从文件名（含扩展名）取「录制 stem」。
///
/// **不用 `Path::file_stem()`**：只有最后 `.` 后是「像扩展名」（1..=5 位 ASCII 字母
/// 数字）且 `.` 前非空才去掉，否则返回完整名。含 `.` 的主播名（如
/// `a.b_20240101_120000.mp4`）用 `file_stem()` 会被截成 `a`，meta 路径直接撞车。
pub fn recording_stem(file_name: &str) -> String {
    match file_name.rfind('.') {
        Some(idx) if idx > 0 => {
            let ext = &file_name[idx + 1..];
            if looks_like_file_extension(ext) {
                file_name[..idx].to_string()
            } else {
                file_name.to_string()
            }
        }
        _ => file_name.to_string(),
    }
}

/// 是否是「像扩展名」的后缀：长度 1..=5，全 ASCII 字母数字。
pub fn looks_like_file_extension(ext: &str) -> bool {
    !ext.is_empty() && ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

/// 从视频路径取主播名（直接父目录名）。
pub fn username_from_path(path: &Path) -> Option<String> {
    path.parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
}

/// 从 stem 解析主播名：`{user}_{YYYYMMDD}_{HHMMSS}[_{n}]`。
///
/// 末尾的 `_{n}` 轮转后缀（全数字且长度 ≠ 6）先剥离——长度 6 的是 `HHMMSS`，
/// 剥错了主播名就少了半截时间。
pub fn username_from_stem(stem: &str) -> Option<String> {
    let mut parts: Vec<&str> = stem.split('_').collect();
    if parts.len() < 3 {
        return None;
    }
    // 末尾 {n} 轮转后缀
    if parts.len() >= 4 {
        if let Some(last) = parts.last() {
            let digits_only = !last.is_empty() && last.chars().all(|c| c.is_ascii_digit());
            if digits_only && last.len() != 6 {
                parts.pop();
            }
        }
    }
    if parts.len() < 3 {
        return None;
    }
    let time = parts.pop()?;
    let date = parts.pop()?;
    if time.len() != 6 || date.len() != 8 {
        return None;
    }
    if !time.chars().all(|c| c.is_ascii_digit()) || !date.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let user = parts.join("_");
    if user.is_empty() {
        None
    } else {
        Some(user)
    }
}

/// 旧扁平布局的 meta 路径（`{root}/{stem}.json`），不做任何 IO。
fn flat_meta_path(root: &Path, video: &Path) -> PathBuf {
    let name = video
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let stem = recording_stem(&name);
    root.join(format!("{stem}.json"))
}

/// 同名 stem 撞车时的分流路径：`{root}/{stem}__{parent_hash8}.json`。
///
/// 散列用父目录（而非完整文件名）：同目录下 session_dir `x_20240101_120000`
/// 与同名视频 `x_20240101_120000.mp4` 仍共用一个 meta；只有不同目录的同名
/// 主播/同秒文件才分开。
fn alt_meta_path(root: &Path, video: &Path) -> PathBuf {
    let name = video
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let stem = recording_stem(&name);
    let parent = video
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let hash = blake3::hash(parent.as_bytes()).to_hex();
    root.join(format!("{stem}__{}.json", &hash.as_str()[..8]))
}

/// 两个载体路径是否算同一个 meta 持有者（同一路径、或同目录同 stem 的
/// session_dir / 视频文件）。
fn same_meta_holder(owner: &str, video: &Path) -> bool {
    let owner_path = Path::new(owner);
    if owner_path == video {
        return true;
    }
    let same_parent = match (owner_path.parent(), video.parent()) {
        (Some(a), Some(b)) => a == b,
        (None, None) => true,
        _ => false,
    };
    if !same_parent {
        return false;
    }
    let owner_name = owner_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let video_name = video
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    recording_stem(&owner_name) == recording_stem(&video_name)
}

/// 读已有扁平 meta 的归属载体：`holder` 优先，历史 meta 退回 `video_path`。
/// 文件不存在/损坏/无归属信息时返回 `None`。
fn existing_meta_holder(flat: &Path) -> Option<String> {
    let text = fs::read_to_string(flat).ok()?;
    let meta: VideoMeta = serde_json::from_str(&text).ok()?;
    meta.holder.or(meta.video_path)
}

/// 由视频路径派生 meta 路径，默认 `{root}/{stem}.json`。
///
/// 仅当旧扁平文件已存在且归属另一个载体（同名 stem 跨目录撞车）时，分流到
/// [`alt_meta_path`]；扁平 meta 不存在时仍返回扁平路径（兼容历史数据）。
pub fn meta_path_for(root: &Path, video: &Path) -> PathBuf {
    let flat = flat_meta_path(root, video);
    let alt = alt_meta_path(root, video);
    match existing_meta_holder(&flat) {
        Some(owner) if same_meta_holder(&owner, video) => flat,
        Some(_) => alt,
        None => {
            // 扁平 meta 缺失/损坏：若该载体已有分流 meta 就继续用它，否则用扁平。
            if alt.exists() {
                alt
            } else {
                flat
            }
        }
    }
}

/// 是否是 `write_meta` 的临时文件名（`{stem}.json.{pid}.{seq}.tmp`）。
pub fn is_meta_write_tmp_name(name: &str) -> bool {
    if !name.ends_with(".tmp") {
        return false;
    }
    // 必须是 xxx.json.{pid}.{seq}.tmp 形态
    let core = &name[..name.len() - 4];
    let Some(dot) = core.rfind('.') else {
        return false;
    };
    let seq = &core[dot + 1..];
    if seq.is_empty() || !seq.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let head = &core[..dot];
    let Some(dot2) = head.rfind('.') else {
        return false;
    };
    let pid = &head[dot2 + 1..];
    if pid.is_empty() || !pid.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    head[..dot2].ends_with(".json")
}

/// 节点配置指纹：params + wiring 的稳定哈希。
///
/// 用 blake3 前 16 字节（32 hex）。**不存原始值**，只存指纹——原始 params/wiring
/// 在 pipeline.json 里是权威，两处存同一份数据必然不一致。
pub fn config_fingerprint(params: &serde_json::Value, wiring: &serde_json::Value) -> String {
    let mut hasher = blake3::Hasher::new();
    // 序列化后按键排序（serde_json::Value 的 Map 是 BTreeMap 风格有序的）
    hasher.update(params.to_string().as_bytes());
    hasher.update(b"\x1f");
    hasher.update(wiring.to_string().as_bytes());
    hasher.finalize().to_hex().as_str()[..32].to_string()
}

// ---------------------------------------------------------------- 读 / 写

/// 原子写 meta。
///
/// 返回最终写入的 meta 路径。`video_path` 只在未设时填 `video`，已设保留（允许
/// segment_merge 后显式改成合并后的成品路径）。
pub fn write_meta(root: &Path, meta: &mut VideoMeta, video: &Path) -> io::Result<PathBuf> {
    let path = meta_path_for(root, video);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    meta.meta_version = META_VERSION;
    if meta.video_path.is_none() {
        meta.video_path = Some(video.to_string_lossy().to_string());
    }
    meta.holder = Some(video.to_string_lossy().to_string());
    let body = serde_json::to_string_pretty(meta)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let seq = META_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        "{}.{}.{}.tmp",
        path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "meta.json".into()),
        std::process::id(),
        seq
    ));

    let wrote_tmp = fs::write(&tmp, &body).is_ok() && fs::rename(&tmp, &path).is_ok();
    if !wrote_tmp {
        // 兜底：目录可能被并发清理删掉了，再建一次直接写
        let _ = fs::remove_file(&tmp);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, &body)?;
    }
    Ok(path)
}

/// 读 meta（按派生路径）。损坏/缺失都返回 `None`。
pub fn read_meta(root: &Path, video: &Path) -> Option<VideoMeta> {
    let path = meta_path_for(root, video);
    let text = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&text).ok()
}

/// 找 meta：先按派生路径（无额外 IO），缺失时再按 `video_path` 归属回退。
///
/// 回退是必需的：`split_by_streamer=false` 时合并文件在扁平目录，而 meta 仍在
/// `meta/{user}/`，光靠文件名派生找不到。
pub fn find_meta_for(root: &Path, video: &Path) -> Option<(PathBuf, VideoMeta)> {
    let derived = meta_path_for(root, video);
    if let Ok(text) = fs::read_to_string(&derived) {
        if let Ok(meta) = serde_json::from_str::<VideoMeta>(&text) {
            return Some((derived, meta));
        }
    }
    let want = video.to_string_lossy().to_string();
    for path in list_all_meta_paths(root) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<VideoMeta>(&text) else {
            continue;
        };
        if meta.video_path.as_deref() == Some(want.as_str()) {
            return Some((path, meta));
        }
    }
    None
}

/// 列出全部 meta 路径：`{root}/*.json` + `{root}/*/*.json`（一层子目录，兼容旧扁平）。
pub fn list_all_meta_paths(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Ok(inner) = fs::read_dir(&path) {
                for e2 in inner.flatten() {
                    let p2 = e2.path();
                    if p2.is_file() && is_meta_file(&p2) {
                        out.push(p2);
                    }
                }
            }
        } else if is_meta_file(&path) {
            out.push(path);
        }
    }
    out.sort();
    out
}

fn is_meta_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    name.ends_with(".json") && !is_meta_write_tmp_name(&name)
}

/// 删 meta。
pub fn delete_meta(root: &Path, video: &Path) -> bool {
    fs::remove_file(meta_path_for(root, video)).is_ok()
}

/// 改状态（meta 缺失时返回 `None`，由调用方决定是否重建）。
pub fn set_status(root: &Path, video: &Path, status: MetaStatus) -> io::Result<Option<VideoMeta>> {
    let Some(mut meta) = read_meta(root, video) else {
        return Ok(None);
    };
    if meta.status == status {
        return Ok(Some(meta));
    }
    meta.status = status;
    write_meta(root, &mut meta, video)?;
    Ok(Some(meta))
}

/// 写分片统计。
pub fn set_segment_stats(
    root: &Path,
    video: &Path,
    downloaded: u64,
    failed: u64,
) -> io::Result<Option<VideoMeta>> {
    let Some(mut meta) = read_meta(root, video) else {
        return Ok(None);
    };
    meta.segments_downloaded = downloaded;
    meta.segments_failed = failed;
    write_meta(root, &mut meta, video)?;
    Ok(Some(meta))
}

/// 写后处理结果（`entries` 非空才落 `pp_execution`）。
pub fn set_pp_done(
    root: &Path,
    video: &Path,
    entries: Vec<PpExecutionEntry>,
) -> io::Result<Option<VideoMeta>> {
    let Some(mut meta) = read_meta(root, video) else {
        return Ok(None);
    };
    if !entries.is_empty() {
        meta.pp_execution = entries;
    }
    write_meta(root, &mut meta, video)?;
    Ok(Some(meta))
}

/// 写节点内进度。
///
/// **新进度 `mod_done == 0` 时保留旧值**：节点切换瞬间会先报一次 0，写下去前端
/// 进度条会从 80% 掉回 0 再爬上来（「等待进度」闪烁）。
pub fn set_pp_progress(
    root: &Path,
    video: &Path,
    progress: PpNodeProgress,
) -> io::Result<Option<VideoMeta>> {
    let Some(mut meta) = read_meta(root, video) else {
        return Ok(None);
    };
    // 新进度为 0 且已有旧进度 → 保留旧值（节点切换瞬间会先报一次 0）
    if progress.mod_done <= 0.0 && meta.pp_progress.is_some() {
        return Ok(Some(meta));
    }
    meta.pp_progress = Some(progress);
    write_meta(root, &mut meta, video)?;
    Ok(Some(meta))
}

/// 清节点内进度（已经是 `None` 就跳过写盘）。
pub fn clear_pp_progress(root: &Path, video: &Path) -> io::Result<Option<VideoMeta>> {
    let Some(mut meta) = read_meta(root, video) else {
        return Ok(None);
    };
    if meta.pp_progress.is_none() {
        return Ok(Some(meta));
    }
    meta.pp_progress = None;
    write_meta(root, &mut meta, video)?;
    Ok(Some(meta))
}

/// 开始一个节点：push 一条 `result == None` 的记录，状态转 `pp_running`。
pub fn pp_execution_start(
    root: &Path,
    video: &Path,
    entry: PpExecutionEntry,
) -> io::Result<Option<VideoMeta>> {
    let Some(mut meta) = read_meta(root, video) else {
        return Ok(None);
    };
    meta.status = MetaStatus::PpRunning;
    meta.pp_execution.push(entry);
    write_meta(root, &mut meta, video)?;
    Ok(Some(meta))
}

/// 结束一个节点：更新最后一条匹配 `(module_id, node_id)` 的记录。
///
/// **从后往前找**：同一节点可能重跑过多次，要改的是最新那条，改历史记录等于
/// 篡改执行历史。
pub fn pp_execution_finish(
    root: &Path,
    video: &Path,
    module_id: &str,
    node_id: &str,
    result: PpExecCode,
    outputs: Vec<Vec<String>>,
    finished_at: i64,
) -> io::Result<Option<VideoMeta>> {
    let Some(mut meta) = read_meta(root, video) else {
        return Ok(None);
    };
    if let Some(entry) = meta
        .pp_execution
        .iter_mut()
        .rev()
        .find(|e| e.module_id == module_id && e.node_id == node_id)
    {
        entry.result = Some(result);
        entry.finished_at = Some(finished_at);
        if !outputs.is_empty() {
            entry.outputs = outputs;
        }
    }
    meta.pp_progress = None;
    write_meta(root, &mut meta, video)?;
    Ok(Some(meta))
}

/// 确保 meta 存在（已存在不覆盖）。
///
/// 不存在时建一条 `pp_waiting` 的「保险」记录：扫描到产物但 meta 丢了（崩溃在
/// 收尾与写 meta 之间），下一步必须进后处理而不是当它是录制中。
pub fn ensure_meta(root: &Path, video: &Path, started_at: i64) -> io::Result<VideoMeta> {
    if let Some(meta) = read_meta(root, video) {
        return Ok(meta);
    }
    let mut meta = VideoMeta::new(started_at, video.to_string_lossy().to_string());
    meta.status = MetaStatus::PpWaiting;
    if let Ok(md) = fs::metadata(video) {
        meta.size_bytes = md.len();
    }
    write_meta(root, &mut meta, video)?;
    Ok(meta)
}

// ------------------------------------------------------------ 输出提取 / 清理

/// 提取「已验证」的模块输出：只取 `result == Ok`（`done` 是流终止无输出、
/// `error`/`cancelled`/`skipped` 都不算）**且文件当前存在**的非视频产物。
///
/// 返回按 `module_id` 分组的预览图等路径。
pub fn extract_verified_module_outputs(
    entries: &[PpExecutionEntry],
    module_id: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    for e in entries.iter().rev() {
        if e.module_id != module_id || e.result != Some(PpExecCode::Ok) {
            continue;
        }
        for port in &e.outputs {
            for p in port {
                if is_video_path(p) {
                    continue;
                }
                if Path::new(p).is_file() && !out.contains(p) {
                    out.push(p.clone());
                }
            }
        }
    }
    out
}

fn is_video_path(p: &str) -> bool {
    let lower = p.to_ascii_lowercase();
    [".mp4", ".mkv", ".ts", ".avi", ".mov"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// 清 meta 写临时文件残留：超过 `min_age_secs` 的 `*.json.{pid}.{seq}.tmp`。
///
/// 返回删掉的个数。**必须在空子目录清理之前做**——否则只剩残留 tmp 的子目录
/// 永远不空。
pub fn cleanup_meta_tmp(root: &Path, now_ms: i64, min_age_secs: u64) -> usize {
    let mut removed = cleanup_meta_tmp_in(root, now_ms, min_age_secs);
    // 子目录（`meta/{user}/`）里的残留同样要清——只看根目录会把它们留成
    // 永不空的子目录，空目录清理永远删不掉那一层
    let Ok(entries) = fs::read_dir(root) else {
        return removed;
    };
    let subdirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    for dir in subdirs {
        removed += cleanup_meta_tmp_in(&dir, now_ms, min_age_secs);
    }
    removed
}

fn cleanup_meta_tmp_in(dir: &Path, now_ms: i64, min_age_secs: u64) -> usize {
    let mut removed = 0;
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let max_age_ms = i64::try_from(min_age_secs)
        .unwrap_or(i64::MAX)
        .saturating_mul(1000);
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if !is_meta_write_tmp_name(&name) {
            continue;
        }
        let Some(age) = file_age_ms(&path, now_ms) else {
            continue;
        };
        if age < max_age_ms {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn file_age_ms(path: &Path, now_ms: i64) -> Option<i64> {
    let md = fs::metadata(path).ok()?;
    let mtime = md.modified().ok()?;
    let dur = mtime.duration_since(std::time::UNIX_EPOCH).ok()?;
    let mtime_ms = i64::try_from(dur.as_millis()).unwrap_or(i64::MAX);
    Some(now_ms.saturating_sub(mtime_ms))
}

/// 清理空子目录（自底向上，跳过 root 本身，遵守 `EMPTY_DIR_MIN_AGE_SECS` 保护）。
pub fn remove_empty_dirs(root: &Path, now_ms: i64) -> usize {
    let mut removed = 0;
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    // 深的后处理（本函数只下探一层子目录，但排序仍按组件数倒序，便于将来加深）
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    let guard_ms = i64::try_from(EMPTY_DIR_MIN_AGE_SECS)
        .unwrap_or(60)
        .saturating_mul(1000);
    for dir in dirs {
        if !is_dir_empty(&dir) {
            continue;
        }
        if let Some(age) = file_age_ms(&dir, now_ms) {
            if age < guard_ms {
                continue;
            }
        }
        if fs::remove_dir(&dir).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn is_dir_empty(dir: &Path) -> bool {
    match fs::read_dir(dir) {
        Ok(mut it) => it.next().is_none(),
        Err(_) => false,
    }
}

/// meta 根目录的安全化主播子目录（`meta/{username}/`）。
///
/// 保留这个辅助是因为一次性迁移（§8.4）要把旧扁平 meta 搬进子目录，路径必须
/// 过同一套 sanitize，否则含 `/` 的主播名会把文件写到别处。
pub fn meta_subdir(root: &Path, username: &str) -> PathBuf {
    root.join(sanitize_component(username))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn tmp_root() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn recording_stem_keeps_dotted_usernames() {
        // 主播名含点：file_stem() 会截成 "a"，这里必须保留完整名
        assert_eq!(
            recording_stem("a.b_20240101_120000.mp4"),
            "a.b_20240101_120000"
        );
        assert_eq!(
            recording_stem("主播_20240101_120000.flv"),
            "主播_20240101_120000"
        );
        // 没有扩展名
        assert_eq!(recording_stem("plain"), "plain");
        // 点开头（隐藏文件）
        assert_eq!(recording_stem(".hidden"), ".hidden");
        // 后缀太长不像扩展名
        assert_eq!(recording_stem("a.b_verylongext"), "a.b_verylongext");
        // 后缀含非字母数字
        assert_eq!(recording_stem("a_20240101_120000"), "a_20240101_120000");
    }

    #[test]
    fn extension_detection_rules() {
        assert!(looks_like_file_extension("mp4"));
        assert!(looks_like_file_extension("a1"));
        assert!(!looks_like_file_extension(""));
        assert!(!looks_like_file_extension("toolong"));
        assert!(!looks_like_file_extension("a-b"));
    }

    #[test]
    fn username_parsing_from_stem() {
        assert_eq!(
            username_from_stem("alice_20240101_120000").as_deref(),
            Some("alice")
        );
        // 轮转后缀
        assert_eq!(
            username_from_stem("alice_20240101_120000_2").as_deref(),
            Some("alice")
        );
        // 主播名里含下划线
        assert_eq!(
            username_from_stem("a_b_20240101_120000").as_deref(),
            Some("a_b")
        );
        // 末段长度 6 的是 HHMMSS，不能被当轮转后缀剥掉
        assert_eq!(
            username_from_stem("alice_x_20240101_120000").as_deref(),
            Some("alice_x")
        );
        // 段数不够
        assert!(username_from_stem("alice_20240101").is_none());
        // 时间不是 6 位数字
        assert!(username_from_stem("alice_20240101_12000").is_none());
    }

    #[test]
    fn username_from_path_takes_parent() {
        let p = Path::new("/archive/douyin/主播/20240101/x_20240101_120000.mp4");
        assert_eq!(username_from_path(p).as_deref(), Some("20240101"));
    }

    #[test]
    fn meta_path_is_derived_without_io() {
        let root = Path::new("/data/meta");
        let p = meta_path_for(root, Path::new("/archive/a/b/x_20240101_120000.mp4"));
        assert_eq!(p, Path::new("/data/meta/x_20240101_120000.json"));
    }

    #[test]
    fn tmp_name_detection() {
        assert!(is_meta_write_tmp_name("x.json.1234.7.tmp"));
        assert!(!is_meta_write_tmp_name("x.json.tmp"));
        assert!(!is_meta_write_tmp_name("x.json.1234.tmp"));
        assert!(!is_meta_write_tmp_name("x.json.1234.7.bak"));
        assert!(!is_meta_write_tmp_name("x.1234.7.tmp"));
    }

    #[test]
    fn write_and_read_roundtrip_forces_version() {
        let dir = tmp_root();
        let root = dir.path();
        let video = root.join("x_20240101_120000.mp4");
        let mut meta = VideoMeta {
            video_path: None, // 故意留空，验证 write_meta 会补上
            ..VideoMeta::new(1000, "")
        };
        meta.meta_version = 1; // 故意写错
        meta.segments_downloaded = 42;
        let path = write_meta(root, &mut meta, &video).unwrap();
        assert!(path.exists());
        let got = read_meta(root, &video).unwrap();
        assert_eq!(got.meta_version, META_VERSION);
        assert_eq!(got.segments_downloaded, 42);
        // video_path 未设 → 填当前路径
        assert_eq!(
            got.video_path.as_deref(),
            Some(video.to_string_lossy().as_ref())
        );
        // 不残留 tmp
        let leftovers: Vec<_> = fs::read_dir(root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "rename 后不该留临时文件");
    }

    #[test]
    fn write_meta_preserves_existing_video_path() {
        let dir = tmp_root();
        let root = dir.path();
        let video = root.join("a_20240101_120000.mp4");
        let mut meta = VideoMeta::new(1, "/merged/out.mp4");
        write_meta(root, &mut meta, &video).unwrap();
        assert_eq!(
            read_meta(root, &video).unwrap().video_path.as_deref(),
            Some("/merged/out.mp4"),
            "已设的 video_path 不能被覆盖"
        );
    }

    #[test]
    fn same_stem_in_different_dirs_gets_distinct_meta() {
        let dir = tmp_root();
        let root = dir.path().join("meta");
        fs::create_dir_all(&root).unwrap();
        let a = dir.path().join("site_a").join("alice_20240101_120000.mp4");
        let b = dir.path().join("site_b").join("alice_20240101_120000.mp4");

        let mut ma = VideoMeta::new(1, "");
        ma.status = MetaStatus::Recording;
        let pa = write_meta(&root, &mut ma, &a).unwrap();
        let mut mb = VideoMeta::new(2, "");
        mb.status = MetaStatus::Finish;
        let pb = write_meta(&root, &mut mb, &b).unwrap();
        assert_ne!(pa, pb, "同名 stem 跨目录必须分流到不同 meta");
        assert_eq!(read_meta(&root, &a).unwrap().status, MetaStatus::Recording);
        assert_eq!(read_meta(&root, &b).unwrap().status, MetaStatus::Finish);

        // 后续更新各自仍落在原文件，不互相覆盖
        ma.status = MetaStatus::PpWaiting;
        let pa2 = write_meta(&root, &mut ma, &a).unwrap();
        assert_eq!(pa2, pa);
        assert_eq!(read_meta(&root, &a).unwrap().status, MetaStatus::PpWaiting);
        assert_eq!(read_meta(&root, &b).unwrap().status, MetaStatus::Finish);
        assert!(delete_meta(&root, &b));
        assert!(read_meta(&root, &a).is_some(), "删 b 不能删掉 a 的 meta");
    }

    #[test]
    fn session_dir_and_same_stem_video_share_meta() {
        let dir = tmp_root();
        let root = dir.path().join("meta");
        fs::create_dir_all(&root).unwrap();
        let archive = dir.path().join("archive");
        let session_dir = archive.join("alice_20240101_120000");
        let video = archive.join("alice_20240101_120000.mp4");

        let mut meta = VideoMeta::new(1, "");
        let from_dir = write_meta(&root, &mut meta, &session_dir).unwrap();
        assert_eq!(meta_path_for(&root, &video), from_dir);
        let got = read_meta(&root, &video).unwrap();
        assert_eq!(got.started_at, 1);
    }

    #[test]
    fn find_meta_falls_back_to_video_path_ownership() {
        let dir = tmp_root();
        let root = dir.path();
        // 扁平输出目录里的合并文件，meta 按归属记在别处
        let merged = Path::new("/flat/out/merged_20240101_120000.mp4");
        let mut meta = VideoMeta::new(1, merged.to_string_lossy().to_string());
        meta.status = MetaStatus::Finish;
        // 故意用另一个文件名写 meta，模拟 split_by_streamer=false
        let holder = root.join("alice_20240101_120000.mp4");
        write_meta(root, &mut meta, &holder).unwrap();

        let (path, got) = find_meta_for(root, merged).unwrap();
        assert!(path.ends_with("alice_20240101_120000.json"));
        assert_eq!(got.status, MetaStatus::Finish);
    }

    #[test]
    fn find_meta_prefers_derived_path() {
        let dir = tmp_root();
        let root = dir.path();
        let video = root.join("a_20240101_120000.mp4");
        let mut meta = VideoMeta::new(1, "");
        meta.status = MetaStatus::PpWaiting;
        write_meta(root, &mut meta, &video).unwrap();
        let (_, got) = find_meta_for(root, &video).unwrap();
        assert_eq!(got.status, MetaStatus::PpWaiting);
    }

    #[test]
    fn list_meta_paths_covers_root_and_one_level() {
        let dir = tmp_root();
        let root = dir.path();
        fs::create_dir_all(root.join("alice")).unwrap();
        fs::write(root.join("flat.json"), "{}").unwrap();
        fs::write(root.join("alice").join("nested.json"), "{}").unwrap();
        fs::write(root.join("alice").join("x.json.1.2.tmp"), "{}").unwrap();
        fs::write(root.join("notes.txt"), "x").unwrap();
        let paths = list_all_meta_paths(root);
        assert_eq!(paths.len(), 2, "临时文件与 txt 都不算");
    }

    #[test]
    fn status_and_stats_updates() {
        let dir = tmp_root();
        let root = dir.path();
        let video = root.join("a_20240101_120000.mp4");
        let mut meta = VideoMeta::new(1, "");
        write_meta(root, &mut meta, &video).unwrap();

        let got = set_status(root, &video, MetaStatus::PpWaiting)
            .unwrap()
            .unwrap();
        assert_eq!(got.status, MetaStatus::PpWaiting);

        let got = set_segment_stats(root, &video, 10, 2).unwrap().unwrap();
        assert_eq!(got.segments_downloaded, 10);
        assert_eq!(got.segments_failed, 2);

        // meta 不存在时返回 None 而不是报错
        assert!(set_status(root, Path::new("/nope.mp4"), MetaStatus::Finish)
            .unwrap()
            .is_none());
    }

    #[test]
    fn pp_execution_lifecycle_and_progress() {
        let dir = tmp_root();
        let root = dir.path();
        let video = root.join("a_20240101_120000.mp4");
        let mut meta = VideoMeta::new(1, "");
        write_meta(root, &mut meta, &video).unwrap();

        pp_execution_start(
            root,
            &video,
            PpExecutionEntry::new("thumb", "n1", 100).with_fingerprint("fp1"),
        )
        .unwrap();
        let got = read_meta(root, &video).unwrap();
        assert_eq!(got.status, MetaStatus::PpRunning);
        assert!(got.running_node().is_some());

        // 进度 0 不覆盖已有值（避免前端进度条回跳）
        set_pp_progress(
            root,
            &video,
            PpNodeProgress {
                module_id: "thumb".into(),
                node_id: "n1".into(),
                mod_done: 0.5,
            },
        )
        .unwrap();
        set_pp_progress(
            root,
            &video,
            PpNodeProgress {
                module_id: "thumb".into(),
                node_id: "n1".into(),
                mod_done: 0.0,
            },
        )
        .unwrap();
        let got = read_meta(root, &video).unwrap();
        assert_eq!(got.pp_progress.as_ref().unwrap().mod_done, 0.5);

        pp_execution_finish(
            root,
            &video,
            "thumb",
            "n1",
            PpExecCode::Ok,
            vec![vec!["/out/thumb.jpg".into()]],
            200,
        )
        .unwrap();
        let got = read_meta(root, &video).unwrap();
        assert!(got.pp_progress.is_none(), "节点结束要清进度");
        assert!(got.last_success("thumb", "n1").is_some());
        assert!(!got.needs_run("thumb", "n1", Some("fp1")), "配置没变可跳过");
        assert!(got.needs_run("thumb", "n1", Some("fp2")), "配置变了要重跑");
        assert!(got.needs_run("thumb", "n1", None), "缺指纹保守重跑");
    }

    #[test]
    fn needs_run_when_previous_failed() {
        let mut meta = VideoMeta::new(1, "");
        let mut e = PpExecutionEntry::new("m", "n", 1);
        e.result = Some(PpExecCode::Error);
        e.config_fingerprint = Some("fp".into());
        meta.pp_execution.push(e);
        assert!(
            meta.needs_run("m", "n", Some("fp")),
            "上次失败即使配置没变也要重跑"
        );
    }

    #[test]
    fn ensure_meta_does_not_overwrite() {
        let dir = tmp_root();
        let root = dir.path();
        let video = root.join("a_20240101_120000.mp4");
        fs::write(&video, b"12345").unwrap();

        let first = ensure_meta(root, &video, 1000).unwrap();
        assert_eq!(first.status, MetaStatus::PpWaiting, "新建即待后处理");
        assert_eq!(first.size_bytes, 5, "顺手补文件大小");

        set_status(root, &video, MetaStatus::Finish).unwrap();
        let second = ensure_meta(root, &video, 1000).unwrap();
        assert_eq!(second.status, MetaStatus::Finish, "已存在不覆盖");
    }

    #[test]
    fn verified_outputs_skip_video_and_missing_files() {
        let dir = tmp_root();
        let thumb = dir.path().join("thumb.jpg");
        fs::write(&thumb, b"x").unwrap();

        let mut ok = PpExecutionEntry::new("thumb", "n1", 1);
        ok.result = Some(PpExecCode::Ok);
        ok.outputs = vec![vec![
            thumb.to_string_lossy().to_string(),
            "/out/video.mp4".into(),
            "/out/missing.jpg".into(),
        ]];
        let mut failed = PpExecutionEntry::new("thumb", "n2", 2);
        failed.result = Some(PpExecCode::Error);
        failed.outputs = vec![vec!["/out/from_error.jpg".into()]];

        let got = extract_verified_module_outputs(&[ok, failed], "thumb");
        assert_eq!(got.len(), 1, "只留存在的非视频产物");
        assert!(got[0].ends_with("thumb.jpg"));
    }

    #[test]
    fn tmp_cleanup_respects_age() {
        let dir = tmp_root();
        let root = dir.path();
        let fresh = root.join("a.json.1.1.tmp");
        let stale = root.join("b.json.1.2.tmp");
        fs::write(&fresh, b"{}").unwrap();
        fs::write(&stale, b"{}").unwrap();

        let now = crate::disk::now_ms() as i64;
        // 全部都很新 → 一个都不删
        assert_eq!(cleanup_meta_tmp(root, now, META_TMP_MIN_AGE_SECS), 0);
        // 年龄阈值 0 → 两个都过期
        assert_eq!(cleanup_meta_tmp(root, now + 1000, 0), 2);
        assert!(!fresh.exists() && !stale.exists());
    }

    #[test]
    fn empty_dir_cleanup_skips_young_dirs() {
        let dir = tmp_root();
        let root = dir.path();
        let sub = root.join("alice");
        fs::create_dir_all(&sub).unwrap();
        let now = crate::disk::now_ms() as i64;
        assert_eq!(remove_empty_dirs(root, now), 0, "刚建的空目录受 60s 保护");
        assert_eq!(remove_empty_dirs(root, now + 120_000), 1);
        assert!(!sub.exists());
        assert!(root.exists(), "root 本身不能删");
    }

    #[test]
    fn config_fingerprint_is_stable_and_sensitive() {
        let p = serde_json::json!({"a": 1, "b": [1, 2]});
        let w = serde_json::json!({"in": ["x"]});
        let a = config_fingerprint(&p, &w);
        let b = config_fingerprint(&p, &w);
        assert_eq!(a, b, "同输入必须同指纹");
        assert_eq!(a.len(), 32);
        assert_ne!(a, config_fingerprint(&serde_json::json!({"a": 2}), &w));
        assert_ne!(a, config_fingerprint(&p, &serde_json::json!({"in": ["y"]})));
    }

    #[test]
    fn status_strings_match_doc() {
        assert_eq!(MetaStatus::Recording.as_str(), "recording");
        assert_eq!(MetaStatus::PpWaiting.as_str(), "pp_waiting");
        assert_eq!(MetaStatus::PpRunning.as_str(), "pp_running");
        assert_eq!(MetaStatus::Finish.as_str(), "finish");
        assert_eq!(MetaStatus::PpError.as_str(), "pp_error");
        for s in [
            MetaStatus::Recording,
            MetaStatus::PpWaiting,
            MetaStatus::PpRunning,
            MetaStatus::Finish,
            MetaStatus::PpError,
        ] {
            assert_eq!(MetaStatus::parse(s.as_str()), Some(s));
        }
        assert!(MetaStatus::parse("bogus").is_none());
    }

    #[test]
    fn exec_code_success_semantics() {
        assert!(PpExecCode::Ok.is_success());
        assert!(PpExecCode::Done.is_success());
        assert!(!PpExecCode::Skipped.is_success());
        assert!(!PpExecCode::Error.is_success());
        assert!(!PpExecCode::Cancelled.is_success());
    }

    #[test]
    fn meta_json_omits_empty_optional_fields() {
        let meta = VideoMeta::new(1, "/x.mp4");
        let json = serde_json::to_string(&meta).unwrap();
        assert!(!json.contains("pp_execution"), "空数组不写");
        assert!(!json.contains("video_duration_secs"), "None 不写");
        assert!(!json.contains("pp_progress"));
        // 必填字段在
        assert!(json.contains("\"meta_version\":4"));
        assert!(json.contains("\"status\":\"recording\""));
    }

    #[test]
    fn old_meta_without_new_fields_still_parses() {
        let text = r#"{"meta_version":3,"status":"finish","started_at":1,"size_bytes":2,
                       "segments_downloaded":0,"segments_failed":0}"#;
        let meta: VideoMeta = serde_json::from_str(text).unwrap();
        assert_eq!(meta.status, MetaStatus::Finish);
        assert!(meta.pp_execution.is_empty());
        assert!(meta.video_path.is_none());
        assert_eq!(meta.nsfw, None);
    }

    #[test]
    fn nsfw_field_roundtrips_in_meta() {
        let mut meta = VideoMeta::new(1, "/x.mp4");
        assert_eq!(meta.nsfw, None);
        let json = serde_json::to_string(&meta).unwrap();
        assert!(!json.contains("\"nsfw\""), "None 不写");

        meta.nsfw = Some(true);
        let json = serde_json::to_string(&meta).unwrap();
        assert!(json.contains("\"nsfw\":true"));
        let back: VideoMeta = serde_json::from_str(&json).unwrap();
        assert_eq!(back.nsfw, Some(true));
    }
}
