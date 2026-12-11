//! 文件监听与自更新（16§12.6）。
//!
//! # 三路防抖
//!
//! 目录变更 400ms / 大文件 800ms / 预览图 500ms。**三档不同是有原因的**：
//! - 目录变更（新增录像、删文件）要快，用户点完删除就盯着列表看；
//! - 大文件写入期间 mtime 每秒变好几次（下载中的 `.part`、正在封装的 mp4），
//!   400ms 防抖会让前端每秒收两次「列表变了」，而列表内容其实一样；
//! - 预览图是后处理产物，生成时机不可控且不影响任何决策。
//!
//! # 自更新为什么必须另起进程
//!
//! 正在运行的二进制在 Linux 上可以被 rename 覆盖（inode 不变），但 Windows 上
//! 会直接 `ERROR_SHARING_VIOLATION`。所以替换动作交给一个独立子进程：父进程
//! 退出 → 子进程等父进程的 PID 消失 → 改名 → 启动新的 → 失败回滚 `.old`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 目录变更防抖（毫秒）。
pub const DEBOUNCE_DIR_MS: u64 = 400;
/// 大文件变更防抖（毫秒）。
pub const DEBOUNCE_LARGE_FILE_MS: u64 = 800;
/// 预览图变更防抖（毫秒）。
pub const DEBOUNCE_PREVIEW_MS: u64 = 500;
/// 判定「大文件」的阈值（字节）。超过这个大小的文件写入期间 mtime 抖动明显。
pub const LARGE_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// 单次扫描最多收集的变更路径数（防止一次全盘同步把队列撑爆）。
pub const MAX_PENDING_PATHS: usize = 2048;
/// 下载进度推送的最小间隔（毫秒）。
pub const PROGRESS_THROTTLE_MS: u64 = 200;

/// 变更类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    /// 新建。
    Created,
    /// 修改。
    Modified,
    /// 删除。
    Removed,
}

impl ChangeKind {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Modified => "modified",
            Self::Removed => "removed",
        }
    }
}

/// 一类变更的防抖档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebounceClass {
    /// 目录（快）。
    Dir,
    /// 大文件（慢）。
    LargeFile,
    /// 预览图（中）。
    Preview,
}

impl DebounceClass {
    /// 该档位的防抖时长。
    pub fn delay(self) -> Duration {
        Duration::from_millis(match self {
            Self::Dir => DEBOUNCE_DIR_MS,
            Self::LargeFile => DEBOUNCE_LARGE_FILE_MS,
            Self::Preview => DEBOUNCE_PREVIEW_MS,
        })
    }

    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dir => "dir",
            Self::LargeFile => "large",
            Self::Preview => "preview",
        }
    }
}

/// 判定路径属于哪一档防抖。
///
/// 判据顺序：**先看扩展名再看大小**。预览图即使很小也是后处理产物，用大文件
/// 档位会让它等 800ms；而一个 20MB 的 `.mp4` 一定在持续写入。
pub fn classify(path: &Path, size: Option<u64>) -> DebounceClass {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if vigilrec_config::media_ext::ext_in(vigilrec_config::media_ext::PREVIEW, &ext) {
        return DebounceClass::Preview;
    }
    if ext.is_empty() {
        return DebounceClass::Dir;
    }
    match size {
        Some(n) if n >= LARGE_FILE_BYTES => DebounceClass::LargeFile,
        // 拿不到大小按大文件处理：正在写的文件在 `metadata()` 时可能报错，
        // 按目录档位会在每次 flush 时都推一次。
        None => DebounceClass::LargeFile,
        Some(_) => DebounceClass::Dir,
    }
}

/// 噪音路径判定（16§12.6 的 `is_noisy_path`）。
///
/// 这些路径的变更对用户没有意义，但要参与防抖计时——否则一次 `cargo build`
/// 就能把变更队列刷满，真正的录像文件变更被挤掉。
pub fn is_noisy_path(path: &Path) -> bool {
    const NOISY_DIRS: [&str; 6] = [
        ".git",
        "node_modules",
        "target",
        ".cache",
        "__pycache__",
        ".direct",
    ];
    const NOISY_EXTS: [&str; 6] = ["tmp", "part", "lock", "log", "swp", "pid"];
    const NOISY_NAMES: [&str; 4] = [".DS_Store", "Thumbs.db", "desktop.ini", ".gitignore"];

    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if NOISY_NAMES.contains(&name) {
            return true;
        }
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let low = ext.to_ascii_lowercase();
        if NOISY_EXTS.contains(&low.as_str()) {
            return true;
        }
    }
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .map(|s| NOISY_DIRS.contains(&s))
            .unwrap_or(false)
    })
}

/// 待推送的一次变更。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsChange {
    /// 变更路径。
    pub path: PathBuf,
    /// 变更类型。
    pub kind: ChangeKind,
    /// 该路径所属防抖档位。
    pub class: String,
    /// 首次观察到变更的时刻。
    pub first_seen_ms: i64,
    /// 最后一次观察到变更的时刻。
    pub last_seen_ms: i64,
    /// 合并了多少次原始通知。
    pub repeats: u32,
}

/// 防抖聚合器。
///
/// **按路径聚合而不是按事件排队**：同一个文件在一次保存里会触发 3~5 条原始
/// 通知（创建/写/改属性/改 mtime），逐条推给前端就是「列表闪 5 次」。
#[derive(Debug, Default)]
pub struct Debouncer {
    pending: Mutex<HashMap<PathBuf, FsChange>>,
    overflowed: Mutex<u64>,
}

impl Debouncer {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一次原始通知。
    ///
    /// 返回 `true` 表示该路径属于噪音、**未进入队列**（调用方不必再管）。
    pub fn observe(&self, path: &Path, kind: ChangeKind, size: Option<u64>, now_ms: i64) -> bool {
        if is_noisy_path(path) {
            return true;
        }
        let class = classify(path, size);
        let mut pending = self.pending.lock();
        if let Some(item) = pending.get_mut(path) {
            item.last_seen_ms = now_ms;
            item.repeats = item.repeats.saturating_add(1);
            // 类型升级：先创建后修改应报「新建」——前端拿到「新建」会插一条，
            // 拿到「修改」则会去改一条还不存在的记录。
            if item.kind == ChangeKind::Removed && kind != ChangeKind::Removed {
                item.kind = ChangeKind::Created;
            } else if kind == ChangeKind::Removed {
                item.kind = ChangeKind::Removed;
            }
            return false;
        }
        if pending.len() >= MAX_PENDING_PATHS {
            // 满了就丢新的：已经在队列里的路径等会儿就要推出去，新的这条
            // 下一轮扫描还会再报一次。
            *self.overflowed.lock() += 1;
            return false;
        }
        pending.insert(
            path.to_path_buf(),
            FsChange {
                path: path.to_path_buf(),
                kind,
                class: class.as_str().to_string(),
                first_seen_ms: now_ms,
                last_seen_ms: now_ms,
                repeats: 1,
            },
        );
        false
    }

    /// 取出已经过了防抖窗口的变更（按 `first_seen_ms` 升序）。
    pub fn drain_ready(&self, now_ms: i64) -> Vec<FsChange> {
        let mut pending = self.pending.lock();
        let mut ready: Vec<FsChange> = Vec::new();
        let mut keep: HashMap<PathBuf, FsChange> = HashMap::with_capacity(pending.len());
        for (path, item) in pending.drain() {
            let delay = match item.class.as_str() {
                "preview" => DEBOUNCE_PREVIEW_MS,
                "large" => DEBOUNCE_LARGE_FILE_MS,
                _ => DEBOUNCE_DIR_MS,
            };
            if now_ms.saturating_sub(item.last_seen_ms) >= i64::try_from(delay).unwrap_or(0) {
                ready.push(item);
            } else {
                keep.insert(path, item);
            }
        }
        *pending = keep;
        ready.sort_by(|a, b| {
            a.first_seen_ms
                .cmp(&b.first_seen_ms)
                .then_with(|| a.path.cmp(&b.path))
        });
        ready
    }

    /// 当前待推送条数。
    pub fn pending_count(&self) -> usize {
        self.pending.lock().len()
    }

    /// 因队列满被丢弃的次数。
    pub fn overflowed(&self) -> u64 {
        *self.overflowed.lock()
    }

    /// 清空（切换监听根时用）。
    pub fn clear(&self) {
        self.pending.lock().clear();
    }
}

/// 监听根配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchRoot {
    /// 根路径。
    pub path: PathBuf,
    /// 是否递归。
    pub recursive: bool,
}

impl WatchRoot {
    /// 新建。
    pub fn new(path: impl Into<PathBuf>, recursive: bool) -> Self {
        Self {
            path: path.into(),
            recursive,
        }
    }
}

/// 监听计划：把一组根展开成 `notify` 需要的形状。
///
/// **去重且长根优先**：`/media` 与 `/media/staging` 同时监听会让
/// `/media/staging/a.mp4` 收到两次通知，防抖只能压成一条，但 CPU 白烧一倍。
pub fn plan_roots(roots: &[WatchRoot]) -> Vec<WatchRoot> {
    // **浅根优先**：先收 `/media`（递归）之后，`/media/staging` 就被覆盖了，
    // 不必再单独监听。反过来先收深根就永远判不出覆盖关系。
    let mut sorted: Vec<WatchRoot> = roots.to_vec();
    sorted.sort_by(|a, b| {
        a.path
            .components()
            .count()
            .cmp(&b.path.components().count())
            .then_with(|| a.path.cmp(&b.path))
    });
    let mut out: Vec<WatchRoot> = Vec::new();
    for r in sorted {
        let covered = out
            .iter()
            .any(|kept| kept.recursive && r.path.starts_with(&kept.path) && r.path != kept.path);
        if !covered && !out.iter().any(|k| k.path == r.path) {
            out.push(r);
        }
    }
    out
}

// ------------------------------------------------------------- self update

/// 自更新错误。
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    /// 下载失败。
    #[error("下载更新包失败：{0}")]
    Download(String),
    /// 校验失败。
    #[error("更新包校验失败：{0}")]
    Verify(String),
    /// 文件操作失败。
    #[error("{path} 操作失败：{detail}")]
    Io {
        /// 路径。
        path: String,
        /// 详情。
        detail: String,
    },
    /// 替换脚本启动失败。
    #[error("启动替换进程失败：{0}")]
    Spawn(String),
}

impl UpdateError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Download(_) => "update.download_failed",
            Self::Verify(_) => "update.verify_failed",
            Self::Io { .. } => "update.io_failed",
            Self::Spawn(_) => "update.spawn_failed",
        }
    }
}

/// 下载进度（`update-progress` SSE 事件的载荷）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProgress {
    /// 已下载字节。
    pub downloaded: u64,
    /// 总字节（未知为 `None`）。
    pub total: Option<u64>,
    /// 阶段：`downloading` / `verifying` / `replacing` / `done`。
    pub phase: String,
    /// 失败原因（成功时 `None`）。
    pub error: Option<String>,
}

impl UpdateProgress {
    /// 下载中。
    pub fn downloading(downloaded: u64, total: Option<u64>) -> Self {
        Self {
            downloaded,
            total,
            phase: "downloading".into(),
            error: None,
        }
    }

    /// 百分比（总大小未知返 `None`）。
    pub fn percent(&self) -> Option<f64> {
        let total = self.total?;
        if total == 0 {
            return None;
        }
        Some((self.downloaded as f64 / total as f64 * 100.0).clamp(0.0, 100.0))
    }

    /// 是否终态。
    pub fn is_terminal(&self) -> bool {
        self.phase == "done" || self.error.is_some()
    }
}

/// 进度节流器：**只在跨过 `PROGRESS_THROTTLE_MS` 或到达终态时放行**。
///
/// 每收一个 chunk 就推一次 SSE，一个 200MB 包会推上万条事件，前端事件循环
/// 直接被自己的进度条拖死。
#[derive(Debug)]
pub struct ProgressThrottle {
    last_ms: Mutex<i64>,
}

impl ProgressThrottle {
    /// 新建。
    pub fn new() -> Self {
        Self {
            last_ms: Mutex::new(0),
        }
    }

    /// 是否应当推送。
    pub fn should_emit(&self, now_ms: i64, progress: &UpdateProgress) -> bool {
        if progress.is_terminal() {
            return true;
        }
        let mut last = self.last_ms.lock();
        if now_ms.saturating_sub(*last) < i64::try_from(PROGRESS_THROTTLE_MS).unwrap_or(200) {
            return false;
        }
        *last = now_ms;
        true
    }
}

impl Default for ProgressThrottle {
    fn default() -> Self {
        Self::new()
    }
}

/// 计算文件的 sha256（十六进制小写）。
pub fn sha256_file(path: &Path) -> Result<String, UpdateError> {
    let data = std::fs::read(path).map_err(|e| UpdateError::Io {
        path: path.display().to_string(),
        detail: e.to_string(),
    })?;
    Ok(sha256_hex(&data))
}

/// 计算字节的 sha256（十六进制小写）。
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex_encode(&hasher.finalize())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// 校验下载到的更新包。
///
/// `expected` 为 `None` 时**拒绝安装**：没有摘要就无法确认「下载完整」，
/// 而自更新装坏一次等于整机离线，必须人工重装。
pub fn verify_package(path: &Path, expected: Option<&str>) -> Result<(), UpdateError> {
    let Some(expected) = expected.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(UpdateError::Verify("清单未提供 sha256，拒绝安装".into()));
    };
    let actual = sha256_file(path)?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(UpdateError::Verify(format!(
            "摘要不符（期望 {expected}，实际 {actual}）"
        )));
    }
    Ok(())
}

/// 替换计划：把「装哪里、旧文件留哪」算清楚，实际动手交给外部进程。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplacePlan {
    /// 新二进制（已下载校验的临时文件）。
    pub staged: PathBuf,
    /// 目标位置（当前可执行文件）。
    pub target: PathBuf,
    /// 回滚备份。
    pub backup: PathBuf,
}

impl ReplacePlan {
    /// 由 staged 与 target 推导备份路径。
    pub fn new(staged: impl Into<PathBuf>, target: impl Into<PathBuf>) -> Self {
        let staged = staged.into();
        let target = target.into();
        let backup = target.with_extension("old");
        Self {
            staged,
            target,
            backup,
        }
    }

    /// 生成替换脚本（POSIX shell）。
    ///
    /// 脚本要点：
    /// 1. **等父进程退出**（否则 Windows 上目标文件被占用，POSIX 上也会
    ///    出现「新旧进程同时写同一个日志」）；
    /// 2. 先 `mv target backup` 再 `mv staged target`，**任何一步失败都回滚**；
    /// 3. 最后启动新二进制，启动失败同样回滚。
    pub fn shell_script(&self, parent_pid: u32, args: &[String]) -> String {
        let q = |p: &Path| shell_quote(&p.to_string_lossy());
        let mut out = String::new();
        out.push_str("#!/bin/sh\nset -u\n");
        out.push_str(&format!("PARENT={parent_pid}\n"));
        out.push_str("i=0\nwhile kill -0 \"$PARENT\" 2>/dev/null; do\n");
        out.push_str("  i=$((i+1)); [ \"$i\" -gt 600 ] && break; sleep 0.1\ndone\n");
        out.push_str(&format!("STAGED={}\n", q(&self.staged)));
        out.push_str(&format!("TARGET={}\n", q(&self.target)));
        out.push_str(&format!("BACKUP={}\n", q(&self.backup)));
        out.push_str("chmod +x \"$STAGED\" 2>/dev/null || true\n");
        out.push_str("mv -f \"$TARGET\" \"$BACKUP\" || exit 1\n");
        out.push_str("if ! mv -f \"$STAGED\" \"$TARGET\"; then\n");
        out.push_str("  mv -f \"$BACKUP\" \"$TARGET\"; exit 1\nfi\n");
        out.push_str("if ! \"$TARGET\"");
        for a in args {
            out.push(' ');
            out.push_str(&shell_quote(a));
        }
        out.push_str(" ; then\n");
        out.push_str("  mv -f \"$BACKUP\" \"$TARGET\"; exit 1\nfi\n");
        out.push_str("rm -f \"$BACKUP\"\n");
        out
    }

    /// 生成 Windows 批处理脚本。
    ///
    /// 用 `tasklist` 轮询而不是 `timeout`：`timeout` 在无控制台的服务里会
    /// 直接失败（`ERROR: Input redirection is not supported`）。
    pub fn batch_script(&self, parent_pid: u32, args: &[String]) -> String {
        let q = |p: &Path| format!("\"{}\"", p.display());
        let mut out = String::new();
        out.push_str("@echo off\r\nsetlocal\r\n");
        out.push_str(&format!("set PARENT={parent_pid}\r\n"));
        out.push_str(":wait\r\n");
        out.push_str("tasklist /FI \"PID eq %PARENT%\" 2>nul | find \"%PARENT%\" >nul\r\n");
        out.push_str("if not errorlevel 1 ( ping -n 2 127.0.0.1 >nul & goto wait )\r\n");
        out.push_str(&format!("set STAGED={}\r\n", q(&self.staged)));
        out.push_str(&format!("set TARGET={}\r\n", q(&self.target)));
        out.push_str(&format!("set BACKUP={}\r\n", q(&self.backup)));
        out.push_str("move /y \"%TARGET%\" \"%BACKUP%\" >nul || exit /b 1\r\n");
        out.push_str("move /y \"%STAGED%\" \"%TARGET%\" >nul || ( move /y \"%BACKUP%\" \"%TARGET%\" >nul & exit /b 1 )\r\n");
        out.push_str("start \"\" \"%TARGET%\"");
        for a in args {
            out.push(' ');
            out.push_str(&format!("\"{a}\""));
        }
        out.push_str("\r\n");
        out.push_str("del /q \"%BACKUP%\" 2>nul\r\n");
        out
    }
}

fn shell_quote(raw: &str) -> String {
    if !raw.is_empty()
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c))
    {
        return raw.to_string();
    }
    format!("'{}'", raw.replace('\'', "'\\''"))
}

/// 自更新编排器（只算计划与进度，不真的下载/启动——那部分需要 `HttpClient`
/// 与进程管理，由 `app` 层注入）。
#[derive(Debug)]
pub struct SelfUpdater {
    /// 当前可执行文件。
    pub current_exe: PathBuf,
    /// 暂存目录。
    pub staging_dir: PathBuf,
    throttle: Arc<ProgressThrottle>,
}

impl SelfUpdater {
    /// 新建。
    pub fn new(current_exe: impl Into<PathBuf>, staging_dir: impl Into<PathBuf>) -> Self {
        Self {
            current_exe: current_exe.into(),
            staging_dir: staging_dir.into(),
            throttle: Arc::new(ProgressThrottle::new()),
        }
    }

    /// 暂存文件路径（`{staging}/{name}.new`）。
    pub fn staged_path(&self, file_name: &str) -> PathBuf {
        self.staging_dir.join(format!("{file_name}.new"))
    }

    /// 生成替换计划。
    pub fn plan(&self, file_name: &str) -> ReplacePlan {
        ReplacePlan::new(self.staged_path(file_name), self.current_exe.clone())
    }

    /// 进度节流器。
    pub fn throttle(&self) -> &Arc<ProgressThrottle> {
        &self.throttle
    }

    /// 把脚本写到暂存目录并返回路径。
    pub fn write_script(
        &self,
        plan: &ReplacePlan,
        parent_pid: u32,
        args: &[String],
    ) -> Result<PathBuf, UpdateError> {
        std::fs::create_dir_all(&self.staging_dir).map_err(|e| UpdateError::Io {
            path: self.staging_dir.display().to_string(),
            detail: e.to_string(),
        })?;
        let (name, body) = if cfg!(windows) {
            ("vigilrec-update.bat", plan.batch_script(parent_pid, args))
        } else {
            ("vigilrec-update.sh", plan.shell_script(parent_pid, args))
        };
        let path = self.staging_dir.join(name);
        std::fs::write(&path, body).map_err(|e| UpdateError::Io {
            path: path.display().to_string(),
            detail: e.to_string(),
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
        }
        Ok(path)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn noisy_paths_are_filtered() {
        assert!(is_noisy_path(Path::new("/m/a/.git/HEAD")));
        assert!(is_noisy_path(Path::new("/m/a/node_modules/x.js")));
        assert!(is_noisy_path(Path::new("/m/a/x.mp4.part")));
        assert!(is_noisy_path(Path::new("/m/a/.DS_Store")));
        assert!(!is_noisy_path(Path::new("/m/a/alice_20240101_120000.mp4")));
    }

    #[test]
    fn preview_extension_wins_over_size() {
        // 小图也是预览档，不该等大文件的 800ms。
        assert_eq!(
            classify(Path::new("/m/a.jpg"), Some(1024)),
            DebounceClass::Preview
        );
        assert_eq!(
            classify(Path::new("/m/a.webp"), None),
            DebounceClass::Preview
        );
    }

    #[test]
    fn large_media_uses_slow_debounce() {
        assert_eq!(
            classify(Path::new("/m/a.mp4"), Some(LARGE_FILE_BYTES)),
            DebounceClass::LargeFile
        );
        assert_eq!(
            classify(Path::new("/m/a.mp4"), Some(LARGE_FILE_BYTES - 1)),
            DebounceClass::Dir
        );
    }

    #[test]
    fn unknown_size_is_treated_as_large() {
        // 正在写的文件 `metadata()` 可能报错；按目录档位会每次 flush 都推。
        assert_eq!(
            classify(Path::new("/m/a.mp4"), None),
            DebounceClass::LargeFile
        );
    }

    #[test]
    fn extensionless_path_is_dir_class() {
        assert_eq!(classify(Path::new("/m/sub"), Some(10)), DebounceClass::Dir);
    }

    #[test]
    fn debounce_coalesces_repeats() {
        let d = Debouncer::new();
        let p = Path::new("/m/a.mp4");
        assert!(!d.observe(p, ChangeKind::Created, Some(LARGE_FILE_BYTES), 1000));
        assert!(!d.observe(p, ChangeKind::Modified, Some(LARGE_FILE_BYTES), 1100));
        assert!(!d.observe(p, ChangeKind::Modified, Some(LARGE_FILE_BYTES), 1200));
        assert_eq!(d.pending_count(), 1);
        // 最后一次是 1200，大文件档 800ms，1900 还不够。
        assert!(d.drain_ready(1900).is_empty());
        let ready = d.drain_ready(2000);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].repeats, 3);
        assert_eq!(ready[0].kind, ChangeKind::Created);
        assert_eq!(ready[0].class, "large");
    }

    #[test]
    fn removed_then_created_becomes_created() {
        let d = Debouncer::new();
        let p = Path::new("/m/a.txt");
        d.observe(p, ChangeKind::Removed, Some(1), 0);
        d.observe(p, ChangeKind::Created, Some(1), 10);
        let ready = d.drain_ready(500);
        assert_eq!(ready[0].kind, ChangeKind::Created);
    }

    #[test]
    fn created_then_removed_becomes_removed() {
        let d = Debouncer::new();
        let p = Path::new("/m/a.txt");
        d.observe(p, ChangeKind::Created, Some(1), 0);
        d.observe(p, ChangeKind::Removed, Some(1), 10);
        let ready = d.drain_ready(500);
        assert_eq!(ready[0].kind, ChangeKind::Removed);
    }

    #[test]
    fn drain_is_ordered_by_first_seen() {
        let d = Debouncer::new();
        d.observe(Path::new("/m/b.txt"), ChangeKind::Created, Some(1), 200);
        d.observe(Path::new("/m/a.txt"), ChangeKind::Created, Some(1), 100);
        let ready = d.drain_ready(1000);
        assert_eq!(ready[0].path, PathBuf::from("/m/a.txt"));
        assert_eq!(ready[1].path, PathBuf::from("/m/b.txt"));
    }

    #[test]
    fn noisy_observe_is_reported_and_not_queued() {
        let d = Debouncer::new();
        assert!(d.observe(Path::new("/m/.git/x"), ChangeKind::Modified, None, 0));
        assert_eq!(d.pending_count(), 0);
    }

    #[test]
    fn queue_overflow_counts_instead_of_blocking() {
        let d = Debouncer::new();
        for i in 0..(MAX_PENDING_PATHS + 10) {
            d.observe(
                Path::new(&format!("/m/f{i}.txt")),
                ChangeKind::Created,
                Some(1),
                0,
            );
        }
        assert_eq!(d.pending_count(), MAX_PENDING_PATHS);
        assert_eq!(d.overflowed(), 10);
    }

    #[test]
    fn clear_empties_queue() {
        let d = Debouncer::new();
        d.observe(Path::new("/m/a.txt"), ChangeKind::Created, Some(1), 0);
        d.clear();
        assert_eq!(d.pending_count(), 0);
    }

    #[test]
    fn plan_roots_drops_nested_under_recursive_parent() {
        let roots = vec![
            WatchRoot::new("/media/staging", true),
            WatchRoot::new("/media", true),
            WatchRoot::new("/other", false),
        ];
        let planned = plan_roots(&roots);
        let paths: Vec<String> = planned
            .iter()
            .map(|r| r.path.display().to_string())
            .collect();
        assert!(paths.contains(&"/media".to_string()));
        assert!(!paths.contains(&"/media/staging".to_string()));
        assert!(paths.contains(&"/other".to_string()));
    }

    #[test]
    fn plan_roots_keeps_nested_under_non_recursive_parent() {
        // 父根不递归时，子根必须单独保留，否则子目录的变更收不到。
        let roots = vec![
            WatchRoot::new("/media", false),
            WatchRoot::new("/media/staging", true),
        ];
        let planned = plan_roots(&roots);
        assert_eq!(planned.len(), 2);
    }

    #[test]
    fn plan_roots_dedupes_identical() {
        let roots = vec![
            WatchRoot::new("/media", true),
            WatchRoot::new("/media", true),
        ];
        assert_eq!(plan_roots(&roots).len(), 1);
    }

    #[test]
    fn progress_percent_and_terminal() {
        let p = UpdateProgress::downloading(50, Some(200));
        assert_eq!(p.percent(), Some(25.0));
        assert!(!p.is_terminal());
        let unknown = UpdateProgress::downloading(50, None);
        assert_eq!(unknown.percent(), None);
        let mut done = UpdateProgress::downloading(200, Some(200));
        done.phase = "done".into();
        assert!(done.is_terminal());
        let mut failed = UpdateProgress::downloading(10, Some(200));
        failed.error = Some("boom".into());
        assert!(failed.is_terminal());
    }

    #[test]
    fn throttle_limits_progress_rate_but_always_passes_terminal() {
        let t = ProgressThrottle::new();
        let p = UpdateProgress::downloading(1, Some(100));
        assert!(t.should_emit(1000, &p));
        assert!(!t.should_emit(1100, &p));
        assert!(t.should_emit(1200, &p));
        let mut done = p.clone();
        done.phase = "done".into();
        assert!(t.should_emit(1210, &done));
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn verify_package_rejects_missing_hash() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.bin");
        std::fs::write(&p, b"abc").unwrap();
        assert!(verify_package(&p, None).is_err());
        assert!(verify_package(&p, Some("  ")).is_err());
    }

    #[test]
    fn verify_package_accepts_matching_hash() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.bin");
        std::fs::write(&p, b"abc").unwrap();
        let expected = sha256_hex(b"abc");
        assert!(verify_package(&p, Some(&expected)).is_ok());
        assert!(verify_package(&p, Some(&expected.to_uppercase())).is_ok());
        assert!(verify_package(&p, Some(&"0".repeat(64))).is_err());
    }

    #[test]
    fn replace_plan_derives_backup_beside_target() {
        let plan = ReplacePlan::new("/tmp/vigilrecd.new", "/usr/local/bin/vigilrecd");
        assert_eq!(plan.backup, PathBuf::from("/usr/local/bin/vigilrecd.old"));
    }

    #[test]
    fn shell_script_waits_rolls_back_and_restarts() {
        let plan = ReplacePlan::new("/tmp/new", "/opt/vigilrecd");
        let script = plan.shell_script(4242, &["--config".into(), "/etc/a b.yml".into()]);
        assert!(script.contains("PARENT=4242"));
        assert!(script.contains("kill -0 \"$PARENT\""));
        assert!(script.contains("mv -f \"$TARGET\" \"$BACKUP\" || exit 1"));
        // 两条回滚路径：替换失败、启动失败。
        assert_eq!(script.matches("mv -f \"$BACKUP\" \"$TARGET\"").count(), 2);
        assert!(script.contains("'/etc/a b.yml'"));
    }

    #[test]
    fn batch_script_polls_with_tasklist_not_timeout() {
        let plan = ReplacePlan::new("C:\\tmp\\new.exe", "C:\\bin\\vigilrecd.exe");
        let script = plan.batch_script(99, &["--config".into(), "C:\\a.yml".into()]);
        assert!(script.contains("set PARENT=99"));
        assert!(script.contains("tasklist"));
        // `timeout` 在无控制台的服务里会直接失败。
        assert!(!script.contains("timeout /t"));
        assert!(script.contains("\"C:\\a b.yml\"") || script.contains("\"C:\\a.yml\""));
    }

    #[test]
    fn self_updater_writes_executable_script() {
        let dir = tempfile::tempdir().unwrap();
        let up = SelfUpdater::new("/opt/vigilrecd", dir.path().join("staging"));
        let plan = up.plan("vigilrecd");
        assert!(plan.staged.ends_with("vigilrecd.new"));
        let path = up.write_script(&plan, 1, &[]).unwrap();
        assert!(path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111);
        }
    }

    #[test]
    fn debounce_delays_match_doc() {
        assert_eq!(DebounceClass::Dir.delay(), Duration::from_millis(400));
        assert_eq!(DebounceClass::LargeFile.delay(), Duration::from_millis(800));
        assert_eq!(DebounceClass::Preview.delay(), Duration::from_millis(500));
    }

    #[test]
    fn update_error_codes_are_stable() {
        assert_eq!(
            UpdateError::Download("x".into()).code(),
            "update.download_failed"
        );
        assert_eq!(
            UpdateError::Verify("x".into()).code(),
            "update.verify_failed"
        );
        assert_eq!(
            UpdateError::Io {
                path: "a".into(),
                detail: "b".into()
            }
            .code(),
            "update.io_failed"
        );
        assert_eq!(UpdateError::Spawn("x".into()).code(), "update.spawn_failed");
    }
}
