//! 分块直链下载 + validator 续传（对齐 `docs/2-分层设计/09-L2.5收流协议适配层.md` §6.5.4
//! 「分块直链下载（`direct`）」）。
//!
//! 单文件 MP4 用 Range 续传（见 [`crate::mp4`]）；但归档型大文件（几 GB 的 MP4/图片包）
//! 单连接续传有两个死穴：断点只能一个、尾部 `moov` 要等整文件下完才拿得到。
//! 因此直链走**分块并行**：
//!
//! - `manifest.json` 记 `version/total/chunk_size/validator/filename`；
//! - 每块一个 `{index:08}.part`，块内断点续（从实际文件长度继续 Range）；
//! - 每块一个 `{index:08}.json` 记 `attempts/error`（失败原因要能显示给用户）；
//! - `validator`（强 ETag 优先，否则 Last-Modified）用 `If-Range` 钉住版本，
//!   **变了就整份重下**，否则会把两个版本拼成一个坏文件；
//! - 首块与尾块优先调度（尾块拿 `moov`，首块拿 `ftyp`，播放器才能秒开）。
//!
//! 与 HLS 分片的差别：HLS 分片是「一次成功或跳过」，直链块是「必须全齐才能拼」，
//! 少一块就整份失败——所以块级失败会保留 `.json` 里的错误供重试。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use vigilrec_net::{ChunkSink, HttpClient, NetError, StreamHead};

use crate::concurrency::ConcurrencyGate;
use crate::limiter::{CancelFlag, DownloadRateLimiter, DownloadTimeouts};
use crate::mp4::parse_content_range;

/// 分块大小（2 MiB）。
pub const CHUNK_SIZE: u64 = 2 * 1024 * 1024;
/// 单块最大尝试次数。
pub const BLOCK_MAX_ATTEMPTS: u32 = 4;
/// manifest 版本（不匹配即视为无效，强制重建）。
pub const MANIFEST_VERSION: u32 = 1;
/// 拼接时的读缓冲。
const ASSEMBLE_BUF: usize = 256 * 1024;

/// 分块清单。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Manifest {
    /// 版本，必须等于 [`MANIFEST_VERSION`]。
    pub version: u32,
    /// 远端总字节数。
    pub total: u64,
    /// 分块大小，必须等于 [`CHUNK_SIZE`]。
    pub chunk_size: u64,
    /// 版本校验器（强 ETag 或 Last-Modified）。
    pub validator: Option<String>,
    /// 输出文件名（**只允许纯文件名**，防止路径穿越）。
    pub filename: String,
}

impl Manifest {
    /// 分块数。
    pub fn count(&self) -> usize {
        self.total.div_ceil(self.chunk_size) as usize
    }

    /// 第 `index` 块应有的字节数。
    pub fn length(&self, index: usize) -> u64 {
        let start = index as u64 * self.chunk_size;
        self.chunk_size.min(self.total.saturating_sub(start))
    }

    /// 自检：版本/块大小/文件名必须合规。
    pub fn is_valid(&self) -> bool {
        self.version == MANIFEST_VERSION
            && self.total > 0
            && self.chunk_size == CHUNK_SIZE
            && is_plain_filename(&self.filename)
    }
}

/// 文件名是否安全（纯文件名，无目录成分）。
pub fn is_plain_filename(name: &str) -> bool {
    !name.is_empty()
        && Path::new(name).file_name().and_then(|s| s.to_str()) == Some(name)
        && !name.contains("..")
}

/// 单块状态（持久化，供重试时展示错误）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BlockState {
    /// 已尝试次数。
    pub attempts: u32,
    /// 最后一次错误。
    pub error: Option<String>,
}

/// 续传检查结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectResume {
    /// 可续传（或可开始），已有这么多字节。
    Ready {
        /// 已落盘字节数。
        downloaded_bytes: u64,
    },
    /// 远端文件或 Range 支持变了，必须重新下载。
    RestartRequired {
        /// 已落盘字节数（重下会丢弃）。
        downloaded_bytes: u64,
    },
}

impl DirectResume {
    /// 已落盘字节。
    pub fn downloaded_bytes(self) -> u64 {
        match self {
            Self::Ready { downloaded_bytes } | Self::RestartRequired { downloaded_bytes } => {
                downloaded_bytes
            }
        }
    }

    /// 是否需要重下。
    pub fn needs_restart(self) -> bool {
        matches!(self, Self::RestartRequired { .. })
    }
}

/// 分块目录（`out_dir/.direct`）。
pub fn block_dir(out_dir: &Path) -> PathBuf {
    out_dir.join(".direct")
}

/// 第 `index` 块的 `.part` 路径。
pub fn block_path(dir: &Path, index: usize) -> PathBuf {
    dir.join(format!("{index:08}.part"))
}

/// 第 `index` 块的状态文件路径。
pub fn block_state_path(dir: &Path, index: usize) -> PathBuf {
    dir.join(format!("{index:08}.json"))
}

/// manifest 路径。
pub fn manifest_path(dir: &Path) -> PathBuf {
    dir.join("manifest.json")
}

/// 原子写记录（`.pending` → rename）。
///
/// 先写 `.pending` 再 rename：进程在 remove/rename 之间退出时，`.pending`
/// 仍是一份**完整**记录，读侧优先取它，不会读到半个 JSON。
pub async fn write_record<T: serde::Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let pending = path.with_extension("pending");
    let bytes = serde_json::to_vec(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut file = tokio::fs::File::create(&pending).await?;
    file.write_all(&bytes).await?;
    file.sync_all().await?;
    drop(file);
    if path.exists() {
        let _ = tokio::fs::remove_file(path).await;
    }
    tokio::fs::rename(&pending, path).await
}

/// 读记录：`.pending` 完整优先，损坏的 `.pending` 忽略。
pub async fn read_record<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> std::io::Result<Option<T>> {
    if let Ok(bytes) = tokio::fs::read(path.with_extension("pending")).await {
        if let Ok(v) = serde_json::from_slice(&bytes) {
            return Ok(Some(v));
        }
    }
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("记录损坏 {}: {e}", path.display()),
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 读 manifest（不存在返回 `None`；存在但无效报错）。
pub async fn read_manifest(dir: &Path) -> std::io::Result<Option<Manifest>> {
    let Some(m) = read_record::<Manifest>(&manifest_path(dir)).await? else {
        return Ok(None);
    };
    if !m.is_valid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "分块记录无效，需重新创建下载任务",
        ));
    }
    Ok(Some(m))
}

/// 从响应头取版本校验器。
///
/// 弱 ETag（`W/"..."`）不能用于 `If-Range`（RFC 7233 要求强校验），跳过它改用
/// `Last-Modified`。
pub fn validator_of(headers: &[(String, String)]) -> Option<String> {
    let get = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    if let Some(etag) = get("etag") {
        if !etag.starts_with("W/") {
            return Some(etag.to_string());
        }
    }
    get("last-modified").map(str::to_string)
}

/// 响应是否为 identity 编码（压缩过的字节不能按偏移拼）。
pub fn identity_encoded(headers: &[(String, String)]) -> bool {
    match headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
    {
        None => true,
        Some((_, v)) => v.trim().eq_ignore_ascii_case("identity"),
    }
}

/// 探针 sink：只允许收 1 字节，多余立刻中止（防缓冲整文件）。
struct ProbeSink {
    head: Arc<parking_lot::Mutex<Option<StreamHead>>>,
    received: u64,
}

#[async_trait::async_trait]
impl ChunkSink for ProbeSink {
    async fn on_head(&mut self, head: &StreamHead) -> Result<(), NetError> {
        *self.head.lock() = Some(head.clone());
        Ok(())
    }

    async fn chunk(&mut self, data: &[u8]) -> Result<(), NetError> {
        self.received = self.received.saturating_add(data.len() as u64);
        if self.received > 1 {
            // 服务器无视 Range 回了整份：立即中止，不能把它读进内存
            return Err(NetError::Request("探针收到超过 1 字节，已中止".into()));
        }
        Ok(())
    }
}

/// 探远端响应头：`Range: bytes=0-0` 只读 1 字节，返回收到的 `StreamHead`
///（可能是任意状态码）。供调用方按状态码分类鉴权/永久错误。
pub async fn probe_head(
    client: &dyn HttpClient,
    url: &str,
    headers: &[(String, String)],
    timeout: std::time::Duration,
) -> Option<StreamHead> {
    let mut req = headers.to_vec();
    req.push(("Range".to_string(), "bytes=0-0".to_string()));
    req.push(("Accept-Encoding".to_string(), "identity".to_string()));

    let shared = Arc::new(parking_lot::Mutex::new(None::<StreamHead>));
    let mut sink = ProbeSink {
        head: shared.clone(),
        received: 0,
    };
    // 中止是预期路径（收到 >1 字节），错误忽略；判定只看 head + received
    let _ = tokio::time::timeout(timeout, client.get_stream(url, &req, &mut sink)).await;
    let head = shared.lock().clone();
    head
}

/// 探远端：`Range: bytes=0-0` 只读 1 字节，返回 `(total, validator)`。
///
/// 返回 `None` 表示「不支持分块」（非 206 / 非 identity / 区间不合法），
/// 调用方应退回单连接下载。
pub async fn probe(
    client: &dyn HttpClient,
    url: &str,
    headers: &[(String, String)],
    timeout: std::time::Duration,
) -> Option<(u64, Option<String>)> {
    let mut req = headers.to_vec();
    req.push(("Range".to_string(), "bytes=0-0".to_string()));
    req.push(("Accept-Encoding".to_string(), "identity".to_string()));

    let shared = Arc::new(parking_lot::Mutex::new(None::<StreamHead>));
    let mut sink = ProbeSink {
        head: shared.clone(),
        received: 0,
    };
    // 中止是预期路径（收到 >1 字节），错误忽略；判定只看 head + received
    let _ = tokio::time::timeout(timeout, client.get_stream(url, &req, &mut sink)).await;

    let head = shared.lock().clone()?;
    if head.status == 416 {
        return None;
    }
    if head.status != 206 {
        return None;
    }
    let total = head.header("content-range").and_then(parse_content_range)?;
    if total.0 != 0 || total.1 != 0 {
        return None;
    }
    if !identity_encoded(&head.headers) {
        return None;
    }
    if sink.received != 1 {
        return None;
    }
    Some((total.2, validator_of(&head.headers)))
}

/// 扫描已落盘分块，返回 `(完整块, 失败块, 已落盘字节)`，序号 **1-based**。
pub async fn inspect_blocks(
    dir: &Path,
    m: &Manifest,
) -> std::io::Result<(Vec<usize>, Vec<usize>, u64)> {
    let mut complete = Vec::new();
    let mut failed = Vec::new();
    let mut bytes = 0u64;
    for index in 0..m.count() {
        let size = tokio::fs::metadata(block_path(dir, index))
            .await
            .map(|md| md.len())
            .unwrap_or(0);
        let expected = m.length(index);
        if size > expected {
            // 超出应有长度说明内容不可信（可能是别的文件/上一版残留）
            let _ = tokio::fs::remove_file(block_path(dir, index)).await;
            failed.push(index + 1);
            continue;
        }
        bytes = bytes.saturating_add(size);
        if size == expected {
            complete.push(index + 1);
        } else if read_record::<BlockState>(&block_state_path(dir, index))
            .await?
            .is_some_and(|s| s.error.is_some())
        {
            failed.push(index + 1);
        }
    }
    Ok((complete, failed, bytes))
}

/// 续传检查：本地已全齐 → Ready；否则探远端校验 `total + validator`。
pub async fn check_resume(
    client: &dyn HttpClient,
    url: &str,
    headers: &[(String, String)],
    dir: &Path,
    timeout: std::time::Duration,
) -> std::io::Result<DirectResume> {
    let Some(m) = read_manifest(dir).await? else {
        // 没有 manifest：没有任何本任务的产物，直接从头开始
        return Ok(DirectResume::Ready {
            downloaded_bytes: 0,
        });
    };
    let (complete, _, bytes) = inspect_blocks(dir, &m).await?;
    if complete.len() == m.count() {
        return Ok(DirectResume::Ready {
            downloaded_bytes: m.total,
        });
    }
    match probe(client, url, headers, timeout).await {
        Some((size, identity))
            if size == m.total && m.validator.is_some() && identity == m.validator =>
        {
            Ok(DirectResume::Ready {
                downloaded_bytes: bytes,
            })
        }
        _ => Ok(DirectResume::RestartRequired {
            downloaded_bytes: bytes,
        }),
    }
}

/// 单块下载失败类型。
#[derive(Debug, Clone, PartialEq, Eq)]
enum BlockError {
    /// 可重试。
    Retry(String),
    /// 服务器无视 Range：整份重来无意义，任务级失败。
    RangeIgnored,
    /// 远端资源变了（区间/长度/validator 不一致）：任务级失败。
    ResourceChanged,
    /// 被取消。
    Cancelled,
}

/// 分块下载 sink（追加写，长度超限即判资源变化）。
struct BlockSink<'a> {
    file: tokio::fs::File,
    limiter: &'a DownloadRateLimiter,
    cancel: &'a CancelFlag,
    written: u64,
    limit: u64,
    cancelled: bool,
    overflow: bool,
    expected_start: u64,
    expected_end: u64,
    expected_total: u64,
    invalid_head: bool,
    head_ignored_range: bool,
}

#[async_trait::async_trait]
impl ChunkSink for BlockSink<'_> {
    async fn on_head(&mut self, head: &StreamHead) -> Result<(), NetError> {
        // 必须在正文写入前验 Range：否则错误起点/200 全量的字节先 append 进块文件，
        // 一旦随后超时/断流就走 Retry，下次按文件实际长度续传即拼出错位坏 MP4。
        let range_ok = head.header("content-range").and_then(parse_content_range);
        if head.status != 206
            || !identity_encoded(&head.headers)
            || !matches!(range_ok, Some((s, e, t)) if s == self.expected_start && e == self.expected_end && t == self.expected_total)
        {
            self.invalid_head = true;
            self.head_ignored_range = head.status != 206 || !identity_encoded(&head.headers);
            return Err(NetError::Request(
                "分块响应非预期 206/Content-Range，已拒写".into(),
            ));
        }
        Ok(())
    }

    async fn chunk(&mut self, data: &[u8]) -> Result<(), NetError> {
        if self.cancel.is_cancelled() {
            self.cancelled = true;
            return Err(NetError::RateLimited("下载已取消".into()));
        }
        if data.is_empty() {
            return Ok(());
        }
        if self.written + data.len() as u64 > self.limit {
            self.overflow = true;
            return Err(NetError::Request("分块响应超出应有长度".into()));
        }
        if !self.limiter.wait_for_bytes(data.len(), self.cancel).await {
            self.cancelled = true;
            return Err(NetError::RateLimited("限速等待被取消".into()));
        }
        self.file
            .write_all(data)
            .await
            .map_err(|e| NetError::Request(format!("写分块失败: {e}")))?;
        // 立刻 flush：崩溃后能按实际长度续传（读侧只认已 flush 的字节）
        self.file
            .flush()
            .await
            .map_err(|e| NetError::Request(format!("flush 分块失败: {e}")))?;
        self.written = self.written.saturating_add(data.len() as u64);
        Ok(())
    }
}

/// 分块直链下载器。
#[derive(Debug, Clone)]
pub struct DirectDownloader {
    /// 单块尝试上限。
    pub max_attempts: u32,
    /// 超时配置（块用 segment 那套）。
    pub timeouts: DownloadTimeouts,
}

impl Default for DirectDownloader {
    fn default() -> Self {
        Self {
            max_attempts: BLOCK_MAX_ATTEMPTS,
            timeouts: DownloadTimeouts::default(),
        }
    }
}

impl DirectDownloader {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 覆盖尝试上限（0 钳到 1）。
    pub fn with_attempts(mut self, n: u32) -> Self {
        self.max_attempts = n.max(1);
        self
    }

    /// 覆盖超时。
    pub fn with_timeouts(mut self, t: DownloadTimeouts) -> Self {
        self.timeouts = t;
        self
    }

    /// 完整流程：探针 → 建/读 manifest → 并发下块 → 拼接 → 落正式文件。
    ///
    /// 返回最终文件路径与字节数。
    #[allow(clippy::too_many_arguments)]
    pub async fn download(
        &self,
        client: Arc<dyn HttpClient>,
        url: &str,
        headers: &[(String, String)],
        out_dir: &Path,
        filename: &str,
        limiter: Arc<DownloadRateLimiter>,
        cancel: Arc<CancelFlag>,
        gate: Arc<ConcurrencyGate>,
        progress: Option<Arc<AtomicU64>>,
    ) -> Result<(PathBuf, u64), String> {
        if !is_plain_filename(filename) {
            return Err(format!("文件名不安全：{filename}"));
        }
        let dir = block_dir(out_dir);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("创建分块目录失败: {e}"))?;

        // 探针：不支持 Range 就直接失败，交给上层退回单连接
        let (total, identity) = probe(client.as_ref(), url, headers, self.timeouts.metadata())
            .await
            .ok_or_else(|| "服务器不支持分块下载（无 206/Content-Range）".to_string())?;

        let existing = read_manifest(&dir)
            .await
            .map_err(|e| e.to_string())?
            .filter(|m| m.total == total && m.filename == filename);
        let m = match existing {
            Some(m) if m.validator.is_some() && identity == m.validator => m,
            _ => {
                // 远端变了（或首次）：清掉旧分块，重建 manifest
                let _ = tokio::fs::remove_dir_all(&dir).await;
                tokio::fs::create_dir_all(&dir)
                    .await
                    .map_err(|e| format!("重建分块目录失败: {e}"))?;
                let m = Manifest {
                    version: MANIFEST_VERSION,
                    total,
                    chunk_size: CHUNK_SIZE,
                    validator: identity,
                    filename: filename.to_string(),
                };
                write_record(&manifest_path(&dir), &m)
                    .await
                    .map_err(|e| format!("写 manifest 失败: {e}"))?;
                m
            }
        };
        let m = Arc::new(m);

        let (complete, _, bytes) = inspect_blocks(&dir, &m).await.map_err(|e| e.to_string())?;
        let complete: BTreeSet<usize> = complete.into_iter().collect();
        let done_bytes = Arc::new(AtomicU64::new(bytes));
        if let Some(p) = &progress {
            p.store(bytes, Ordering::Relaxed);
        }

        // 待办：未完成的块，首块与尾块优先（尾块带 moov，首块带 ftyp）
        let mut pending: Vec<usize> = (0..m.count())
            .filter(|i| !complete.contains(&(i + 1)))
            .collect();
        pending.sort_by_key(|i| {
            let is_edge = *i == 0 || *i + 1 == m.count();
            (u8::from(!is_edge), *i)
        });

        let mut set = tokio::task::JoinSet::new();
        let pending = Arc::new(parking_lot::Mutex::new(pending));
        let mut failed: BTreeSet<usize> = BTreeSet::new();
        let mut fatal: Option<String> = None;

        loop {
            if cancel.is_cancelled() {
                fatal = Some("下载已取消".into());
                break;
            }
            // 按 gate 目标并发派活
            while set.len() < gate.target() {
                let index = {
                    let mut q = pending.lock();
                    match q.pop() {
                        Some(i) => i,
                        None => break,
                    }
                };
                let _permit = gate.try_acquire();
                let (c, u, h, d, mm, l, cc) = (
                    client.clone(),
                    url.to_string(),
                    headers.to_vec(),
                    dir.clone(),
                    m.clone(),
                    limiter.clone(),
                    cancel.clone(),
                );
                let done = done_bytes.clone();
                let timeout = self.timeouts.segment();
                let attempts = self.max_attempts;
                set.spawn(async move {
                    let r = run_block(
                        c.as_ref(),
                        &u,
                        &h,
                        &d,
                        &mm,
                        index,
                        &l,
                        &cc,
                        &done,
                        timeout,
                        attempts,
                    )
                    .await;
                    (index, r)
                });
            }
            if set.is_empty() {
                break;
            }
            let joined = set.join_next().await;
            let Some(Ok((index, result))) = joined else {
                continue;
            };
            match result {
                Ok(()) => {
                    complete_check(&mut failed, index);
                }
                Err(BlockError::Cancelled) => {
                    fatal = Some("下载已取消".into());
                    break;
                }
                Err(BlockError::RangeIgnored) => {
                    fatal = Some("服务器忽略了 Range 请求，无法分块下载".into());
                    break;
                }
                Err(BlockError::ResourceChanged) => {
                    fatal = Some("分块响应与原文件不一致，请重新下载".into());
                    break;
                }
                Err(BlockError::Retry(msg)) => {
                    let _ = write_record(
                        &block_state_path(&dir, index),
                        &BlockState {
                            attempts: self.max_attempts,
                            error: Some(msg.clone()),
                        },
                    )
                    .await;
                    failed.insert(index + 1);
                }
            }
        }
        // 等所有在途 worker 收尾，避免与后面的拼接/清理抢文件句柄
        set.shutdown().await;

        if let Some(e) = fatal {
            return Err(e);
        }
        let (disk_complete, _, _) = inspect_blocks(&dir, &m).await.map_err(|e| e.to_string())?;
        if disk_complete.len() != m.count() {
            let mut missing: Vec<usize> = (1..=m.count())
                .filter(|i| !disk_complete.contains(i))
                .collect();
            missing.truncate(5);
            return Err(format!(
                "{} 个分块未完成（如 {:?}），可重试",
                m.count() - disk_complete.len(),
                missing
            ));
        }

        let out = out_dir.join(&m.filename);
        assemble(&dir, &m, &out, &cancel)
            .await
            .map_err(|e| format!("拼接失败: {e}"))?;
        Ok((out, m.total))
    }
}

/// 记录成功块（从失败集合里摘掉）。
fn complete_check(failed: &mut BTreeSet<usize>, index: usize) {
    failed.remove(&(index + 1));
}

/// 下载并校验单块（带块内续传与重试）。
#[allow(clippy::too_many_arguments)]
async fn run_block(
    client: &dyn HttpClient,
    url: &str,
    headers: &[(String, String)],
    dir: &Path,
    m: &Manifest,
    index: usize,
    limiter: &DownloadRateLimiter,
    cancel: &CancelFlag,
    done: &AtomicU64,
    timeout: std::time::Duration,
    max_attempts: u32,
) -> Result<(), BlockError> {
    for attempt in 1..=max_attempts {
        match download_block(
            client, url, headers, dir, m, index, limiter, cancel, done, timeout,
        )
        .await
        {
            Ok(()) => {
                let _ = write_record(&block_state_path(dir, index), &BlockState::default()).await;
                return Ok(());
            }
            Err(BlockError::Retry(msg)) => {
                let _ = write_record(
                    &block_state_path(dir, index),
                    &BlockState {
                        attempts: attempt,
                        error: Some(msg.clone()),
                    },
                )
                .await;
                if attempt == max_attempts {
                    return Err(BlockError::Retry(msg));
                }
                let delay = std::time::Duration::from_secs(1u64 << attempt.min(5));
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = cancel.cancelled() => return Err(BlockError::Cancelled),
                }
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// 单次块下载（从块内已有长度续）。
#[allow(clippy::too_many_arguments)]
async fn download_block(
    client: &dyn HttpClient,
    url: &str,
    headers: &[(String, String)],
    dir: &Path,
    m: &Manifest,
    index: usize,
    limiter: &DownloadRateLimiter,
    cancel: &CancelFlag,
    done: &AtomicU64,
    timeout: std::time::Duration,
) -> Result<(), BlockError> {
    let path = block_path(dir, index);
    let have = tokio::fs::metadata(&path)
        .await
        .map(|md| md.len())
        .unwrap_or(0);
    let length = m.length(index);
    if have == length {
        return Ok(());
    }
    if have > length {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(BlockError::Retry("分块长度超限，已重置".into()));
    }

    let base = index as u64 * m.chunk_size;
    let start = base + have;
    let end = base + length - 1;
    let mut req = headers.to_vec();
    req.push(("Range".to_string(), format!("bytes={start}-{end}")));
    req.push(("Accept-Encoding".to_string(), "identity".to_string()));
    if let Some(v) = &m.validator {
        req.push(("If-Range".to_string(), v.clone()));
    }

    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await
        .map_err(|e| BlockError::Retry(format!("打开分块失败: {e}")))?;

    let mut sink = BlockSink {
        file,
        limiter,
        cancel,
        written: have,
        limit: length,
        cancelled: false,
        overflow: false,
        expected_start: start,
        expected_end: end,
        expected_total: m.total,
        invalid_head: false,
        head_ignored_range: false,
    };

    let head = tokio::select! {
        _ = cancel.cancelled() => return Err(BlockError::Cancelled),
        r = tokio::time::timeout(timeout, client.get_stream(url, &req, &mut sink)) => r,
    };

    let head = match head {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => {
            if sink.cancelled {
                return Err(BlockError::Cancelled);
            }
            if sink.invalid_head {
                let _ = tokio::fs::remove_file(&path).await;
                return Err(if sink.head_ignored_range {
                    // 200 忽略 Range / 非 identity 编码：交上层回退单连接完整下载。
                    BlockError::RangeIgnored
                } else {
                    BlockError::ResourceChanged
                });
            }
            // 中止/超时前可能已 append 半截正文：回滚到本次请求起点，下次重新拉这段。
            let _ = sink.file.set_len(have).await;
            let _ = sink.file.flush().await;
            return Err(BlockError::Retry(format!("请求失败: {e}")));
        }
        Err(_) => {
            if sink.cancelled {
                return Err(BlockError::Cancelled);
            }
            let _ = sink.file.set_len(have).await;
            let _ = sink.file.flush().await;
            return Err(BlockError::Retry("分块请求超时".into()));
        }
    };

    if cancel.is_cancelled() || sink.cancelled {
        return Err(BlockError::Cancelled);
    }
    if sink.overflow {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(BlockError::ResourceChanged);
    }
    if head.status == 200 {
        // 服务器忽略 Range：整份重来毫无意义，任务级失败
        let _ = tokio::fs::remove_file(&path).await;
        return Err(BlockError::RangeIgnored);
    }
    if head.status != 206 {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(BlockError::Retry(format!("HTTP {}", head.status)));
    }
    match head.header("content-range").and_then(parse_content_range) {
        Some((s, e, t)) if s == start && e == end && t == m.total => {}
        _ => {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(BlockError::ResourceChanged);
        }
    }
    if !identity_encoded(&head.headers) {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(BlockError::ResourceChanged);
    }
    if let (Some(want), Some(got)) = (&m.validator, validator_of(&head.headers)) {
        if want != &got {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(BlockError::ResourceChanged);
        }
    }
    if sink.written != length {
        return Err(BlockError::Retry(format!(
            "分块响应提前结束：{}/{} 字节",
            sink.written, length
        )));
    }
    done.fetch_add(length - have, Ordering::Relaxed);
    Ok(())
}

/// 按序拼接分块到 `out`（先写 `.part` 再 rename）。
pub async fn assemble(
    dir: &Path,
    m: &Manifest,
    out: &Path,
    cancel: &CancelFlag,
) -> std::io::Result<()> {
    if let Some(parent) = out.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let part = out.with_extension(format!(
        "{}.part",
        out.extension().and_then(|s| s.to_str()).unwrap_or("mp4")
    ));
    let mut dst = tokio::fs::File::create(&part).await?;
    let mut buf = vec![0u8; ASSEMBLE_BUF];
    for index in 0..m.count() {
        let mut src = tokio::fs::File::open(block_path(dir, index)).await?;
        if src.metadata().await?.len() != m.length(index) {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("分块 {index} 长度不匹配，请重试"),
            ));
        }
        loop {
            if cancel.is_cancelled() {
                let _ = tokio::fs::remove_file(&part).await;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "拼接被取消",
                ));
            }
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await?;
        }
    }
    dst.sync_all().await?;
    drop(dst);
    tokio::fs::rename(&part, out).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn manifest(total: u64) -> Manifest {
        Manifest {
            version: MANIFEST_VERSION,
            total,
            chunk_size: CHUNK_SIZE,
            validator: Some("\"v1\"".to_string()),
            filename: "video.mp4".to_string(),
        }
    }

    #[test]
    fn chunk_arithmetic() {
        let m = manifest(CHUNK_SIZE * 2 + 1000);
        assert_eq!(m.count(), 3);
        assert_eq!(m.length(0), CHUNK_SIZE);
        assert_eq!(m.length(1), CHUNK_SIZE);
        assert_eq!(m.length(2), 1000);
        // 整除时不应多出一个空块
        let exact = manifest(CHUNK_SIZE * 3);
        assert_eq!(exact.count(), 3);
        assert_eq!(exact.length(2), CHUNK_SIZE);
    }

    #[test]
    fn manifest_validation() {
        assert!(manifest(1024).is_valid());
        let mut bad = manifest(1024);
        bad.version = 2;
        assert!(!bad.is_valid());
        let mut bad = manifest(0);
        bad.version = MANIFEST_VERSION;
        assert!(!bad.is_valid(), "total 为 0 无效");
        let mut bad = manifest(1024);
        bad.chunk_size = 1024;
        assert!(!bad.is_valid(), "块大小必须等于 CHUNK_SIZE");
    }

    #[test]
    fn filename_must_be_plain() {
        assert!(is_plain_filename("video.mp4"));
        assert!(!is_plain_filename("../etc/passwd"));
        assert!(!is_plain_filename("a/b.mp4"));
        assert!(!is_plain_filename(""));
        assert!(!is_plain_filename(".."));
    }

    #[test]
    fn validator_prefers_strong_etag() {
        let h = |etag: &str, lm: &str| {
            vec![
                ("ETag".to_string(), etag.to_string()),
                ("Last-Modified".to_string(), lm.to_string()),
            ]
        };
        assert_eq!(
            validator_of(&h("\"abc\"", "Mon, 01 Jan 2024 00:00:00 GMT")),
            Some("\"abc\"".to_string())
        );
        // 弱 ETag 不能用于 If-Range
        assert_eq!(
            validator_of(&h("W/\"abc\"", "Mon, 01 Jan 2024 00:00:00 GMT")),
            Some("Mon, 01 Jan 2024 00:00:00 GMT".to_string())
        );
        assert_eq!(validator_of(&[]), None);
    }

    struct PartialDropClient;

    #[async_trait::async_trait]
    impl HttpClient for PartialDropClient {
        async fn get(
            &self,
            _: &str,
            _: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, NetError> {
            Err(NetError::Request("unused".into()))
        }
        async fn post(
            &self,
            _: &str,
            _: &vigilrec_net::Headers,
            _: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, NetError> {
            Err(NetError::Request("unused".into()))
        }
        async fn head(&self, _: &str, _: &vigilrec_net::Headers) -> Result<u16, NetError> {
            Ok(206)
        }
        async fn get_stream(
            &self,
            _: &str,
            _: &vigilrec_net::Headers,
            sink: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            let head = StreamHead {
                status: 206,
                headers: vec![("Content-Range".into(), "bytes 2-3/8".into())],
            };
            sink.on_head(&head).await?;
            sink.chunk(&[0x99, 0x99]).await?;
            Err(NetError::Request("模拟正文途中断流".into()))
        }
    }

    #[tokio::test]
    async fn block_download_rolls_back_partial_bytes_on_drop_and_rejects_bad_head() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let m = Manifest {
            version: MANIFEST_VERSION,
            total: 8,
            chunk_size: 4,
            validator: None,
            filename: "v.mp4".to_string(),
        };
        tokio::fs::write(block_path(dir, 0), vec![1u8, 2])
            .await
            .unwrap();
        let limiter = DownloadRateLimiter::new(0);
        let cancel = CancelFlag::new();
        let done = AtomicU64::new(0);
        let err = download_block(
            &PartialDropClient,
            "http://example.invalid/v.mp4",
            &[],
            dir,
            &m,
            0,
            &limiter,
            &cancel,
            &done,
            std::time::Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, BlockError::Retry(_)), "got {err:?}");
        assert_eq!(
            tokio::fs::read(block_path(dir, 0)).await.unwrap(),
            vec![1u8, 2],
            "断流留下的脏尾必须回滚到请求前长度，不能留在块尾错位续传"
        );

        // 服务器忽略 Range 回 200：on_head 直接拒写正文。
        let file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(block_path(dir, 0))
            .await
            .unwrap();
        let mut sink = BlockSink {
            file,
            limiter: &limiter,
            cancel: &cancel,
            written: 2,
            limit: 4,
            cancelled: false,
            overflow: false,
            expected_start: 2,
            expected_end: 7,
            expected_total: 8,
            head_ignored_range: false,
            invalid_head: false,
        };
        let head200 = StreamHead {
            status: 200,
            headers: vec![],
        };
        assert!(sink.on_head(&head200).await.is_err());
        assert!(sink.invalid_head);
    }

    #[test]
    fn identity_encoding_check() {
        assert!(identity_encoded(&[]));
        assert!(identity_encoded(&[(
            "Content-Encoding".into(),
            "identity".into()
        )]));
        assert!(identity_encoded(&[(
            "content-encoding".into(),
            "IDENTITY".into()
        )]));
        assert!(!identity_encoded(&[(
            "Content-Encoding".into(),
            "gzip".into()
        )]));
    }

    #[tokio::test]
    async fn manifest_roundtrip_and_pending_priority() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let m = manifest(1234);
        write_record(&manifest_path(dir), &m).await.unwrap();
        assert_eq!(read_manifest(dir).await.unwrap(), Some(m.clone()));

        // 完整 .pending 应优先于旧文件（模拟 rename 前崩溃留下的新记录）
        let newer = manifest(9999);
        tokio::fs::write(
            manifest_path(dir).with_extension("pending"),
            serde_json::to_vec(&newer).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(read_manifest(dir).await.unwrap(), Some(newer));

        // 损坏的 .pending 被忽略，回落到主文件
        tokio::fs::write(manifest_path(dir).with_extension("pending"), b"{bad")
            .await
            .unwrap();
        assert_eq!(read_manifest(dir).await.unwrap(), Some(m));
    }

    #[tokio::test]
    async fn invalid_manifest_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut bad = manifest(100);
        bad.filename = "../escape.mp4".to_string();
        write_record(&manifest_path(dir), &bad).await.unwrap();
        assert!(read_manifest(dir).await.is_err());
    }

    #[tokio::test]
    async fn inspect_detects_complete_partial_and_oversized() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let m = manifest(CHUNK_SIZE + 100);
        tokio::fs::create_dir_all(dir).await.unwrap();
        // 块 0 完整
        tokio::fs::write(block_path(dir, 0), vec![0u8; CHUNK_SIZE as usize])
            .await
            .unwrap();
        // 块 1 只写了一半，且记了错误
        tokio::fs::write(block_path(dir, 1), vec![0u8; 50])
            .await
            .unwrap();
        write_record(
            &block_state_path(dir, 1),
            &BlockState {
                attempts: 4,
                error: Some("reset".into()),
            },
        )
        .await
        .unwrap();
        let (complete, failed, bytes) = inspect_blocks(dir, &m).await.unwrap();
        assert_eq!(complete, vec![1]);
        assert_eq!(failed, vec![2]);
        assert_eq!(bytes, CHUNK_SIZE + 50);

        // 超长块被删除并记失败
        tokio::fs::write(block_path(dir, 1), vec![0u8; 200])
            .await
            .unwrap();
        let (complete, failed, _) = inspect_blocks(dir, &m).await.unwrap();
        assert_eq!(complete, vec![1]);
        assert_eq!(failed, vec![2]);
        assert!(!block_path(dir, 1).exists());
    }

    #[tokio::test]
    async fn check_resume_without_manifest_is_ready_from_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let client = vigilrec_net::PlainClient::new();
        let r = check_resume(
            client.as_ref(),
            "http://127.0.0.1:1/x",
            &[],
            tmp.path(),
            std::time::Duration::from_millis(10),
        )
        .await
        .unwrap();
        assert_eq!(
            r,
            DirectResume::Ready {
                downloaded_bytes: 0
            }
        );
        assert!(!r.needs_restart());
    }

    #[tokio::test]
    async fn check_resume_with_all_blocks_ready_skips_network() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let m = manifest(8);
        tokio::fs::create_dir_all(dir).await.unwrap();
        write_record(&manifest_path(dir), &m).await.unwrap();
        tokio::fs::write(block_path(dir, 0), vec![7u8; 8])
            .await
            .unwrap();
        let client = vigilrec_net::PlainClient::new();
        let r = check_resume(
            client.as_ref(),
            "http://127.0.0.1:1/x",
            &[],
            dir,
            std::time::Duration::from_millis(10),
        )
        .await
        .unwrap();
        assert_eq!(
            r,
            DirectResume::Ready {
                downloaded_bytes: 8
            }
        );
    }

    #[tokio::test]
    async fn assemble_concatenates_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("blocks");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let m = Manifest {
            version: MANIFEST_VERSION,
            total: 8,
            chunk_size: 4,
            validator: None,
            filename: "v.mp4".to_string(),
        };
        // 注意：chunk_size 不是 CHUNK_SIZE，但 assemble 只用 length()
        tokio::fs::write(block_path(&dir, 0), b"aaaa")
            .await
            .unwrap();
        tokio::fs::write(block_path(&dir, 1), b"bbbb")
            .await
            .unwrap();
        let out = tmp.path().join("out.mp4");
        let cancel = CancelFlag::new();
        assemble(&dir, &m, &out, &cancel).await.unwrap();
        assert_eq!(tokio::fs::read(&out).await.unwrap(), b"aaaabbbb");
    }

    #[tokio::test]
    async fn assemble_rejects_short_block() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("blocks");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let m = Manifest {
            version: MANIFEST_VERSION,
            total: 8,
            chunk_size: 4,
            validator: None,
            filename: "v.mp4".to_string(),
        };
        tokio::fs::write(block_path(&dir, 0), b"aa").await.unwrap();
        tokio::fs::write(block_path(&dir, 1), b"bbbb")
            .await
            .unwrap();
        let out = tmp.path().join("out.mp4");
        let cancel = CancelFlag::new();
        assert!(assemble(&dir, &m, &out, &cancel).await.is_err());
        assert!(!out.exists());
    }

    #[test]
    fn block_paths_are_zero_padded() {
        let dir = Path::new("/tmp/x");
        assert_eq!(block_path(dir, 7), PathBuf::from("/tmp/x/00000007.part"));
        assert_eq!(
            block_state_path(dir, 7),
            PathBuf::from("/tmp/x/00000007.json")
        );
        assert_eq!(manifest_path(dir), PathBuf::from("/tmp/x/manifest.json"));
        assert_eq!(
            block_dir(Path::new("/tmp/out")),
            PathBuf::from("/tmp/out/.direct")
        );
    }
}
