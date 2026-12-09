//! 分片下载：原子落盘 + 限速 + 解密 + 重试（对齐 `docs/2-分层设计/09-L2.5收流协议适配层.md` §6.5.2–§6.5.4）。
//!
//! 核心不变量：
//! 1. **生产路径零临时文件**：分片边收边进内存（[`SegmentDownloader::download_to_memory`]），
//!    网络 → 内存 → 写出，与参考实现一致；落盘版 [`SegmentDownloader::download`]
//!    仍保留「先写 `.part` 再 rename」的原子语义给非录制场景。
//! 2. **字节账本可回滚**：`SegmentByteCounter` 在 Drop 时把未 commit 的字节从进度里扣掉，
//!    否则崩溃/取消后配额账本会越跑越虚。
//! 3. **单片失败不毒死整任务**：重试耗尽归 `Skipped`，上层记 GAP 继续录（§6.5.2）。
//! 4. **限速按块生效**：边收边预约带宽（[`crate::limiter::DownloadRateLimiter`]），
//!    不是读完再限。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use vigilrec_media::aes::decrypt_cbc;
use vigilrec_media::policy::{SegmentPolicy, SegmentReject, SegmentResponse};
use vigilrec_net::{
    CdnCandidate, CdnError, CdnRacer, ChunkSink, HttpClient, HttpResponse, NetError, StreamHead,
};

use crate::limiter::{CancelFlag, DownloadRateLimiter, DownloadTimeouts};

/// `.part` 后缀（与正式文件同目录，保证 rename 是同一文件系统内的原子操作）。
pub const PART_SUFFIX: &str = ".part";
/// 默认重试次数（§6.5.2「失败重试 3 次」）。
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;
/// 重试退避基数（毫秒，`backoff = 500ms * attempt`）。
pub const RETRY_BACKOFF_MS: u64 = 500;
/// CDN 竞速全灭后，串行兜底的**单次**上限。
///
/// 竞速已耗 4s（首轮）+ 12s（全 TLD）＝ 16s；再给 8s 是最后机会（源 URL 可达
/// 但比竞速窗口慢的情形）。总预算 ~24s，低于 session 45s 停顿判死线，彻底
/// 消除「一片挂 300s → 整场 0 B」。
pub const RACED_FALLBACK_TIMEOUT: Duration = Duration::from_secs(8);

/// 分片解密参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentKey {
    /// AES 密钥（16/24/32 字节）。
    pub key: Vec<u8>,
    /// 显式 IV（`#EXT-X-KEY:IV=`）；`None` 时按媒体序号兜底。
    pub iv: Option<[u8; 16]>,
}

impl SegmentKey {
    /// 新建（无显式 IV）。
    pub fn new(key: impl Into<Vec<u8>>) -> Self {
        Self {
            key: key.into(),
            iv: None,
        }
    }

    /// 带显式 IV。
    pub fn with_iv(mut self, iv: [u8; 16]) -> Self {
        self.iv = Some(iv);
        self
    }
}

/// 字节区间（DASH / 单文件多分片）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// 起点。
    pub offset: u64,
    /// 长度，0 表示到结尾。
    pub length: u64,
}

impl ByteRange {
    /// 新建。
    pub fn new(offset: u64, length: u64) -> Self {
        Self { offset, length }
    }

    /// 拼 `Range` 头。
    ///
    /// 三种形态必须分清：`bytes=a-`（到结尾）、`bytes=a-b`（区间）、
    /// `bytes=a-a`（单字节探针）——把 `length=0` 写成 `bytes=a-a` 会让
    /// 服务器只回 1 字节，分片就悄悄变成 1 字节。
    pub fn header(&self) -> String {
        if self.length == 0 {
            format!("bytes={}-", self.offset)
        } else {
            let end = self.offset.saturating_add(self.length - 1);
            format!("bytes={}-{}", self.offset, end)
        }
    }
}

/// 一次分片下载请求。
#[derive(Debug, Clone)]
pub struct SegmentRequest {
    /// 分片地址。
    pub url: String,
    /// 请求头（UA/Referer/Cookie）。
    pub headers: Vec<(String, String)>,
    /// 字节区间（可选）。
    pub byte_range: Option<ByteRange>,
    /// 解密参数（可选）。
    pub key: Option<SegmentKey>,
    /// 归一序号（无 IV 时作 AES IV 兜底）。
    pub seq: u64,
}

impl SegmentRequest {
    /// 新建。
    pub fn new(url: impl Into<String>, seq: u64) -> Self {
        Self {
            url: url.into(),
            headers: Vec::new(),
            byte_range: None,
            key: None,
            seq,
        }
    }

    /// 带请求头。
    pub fn with_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.headers = headers;
        self
    }

    /// 带区间。
    pub fn with_range(mut self, range: ByteRange) -> Self {
        self.byte_range = Some(range);
        self
    }

    /// 带解密参数。
    pub fn with_key(mut self, key: SegmentKey) -> Self {
        self.key = Some(key);
        self
    }
}

/// 分片下载结果。
///
/// `Downloaded` 直接携带分片字节（对齐参考实现：网络 → 内存 → 写出），
/// 不再落临时文件再读回，避免长直播下每片多两次磁盘 IO。
#[derive(Clone, PartialEq, Eq)]
pub enum SegmentOutcome {
    /// 下载成功（字节在 `data` 里）。
    Downloaded {
        /// 最终文件字节数（= `data.len()`）。
        bytes: u64,
        /// 实际尝试次数（1 = 一次成功）。
        attempts: u32,
        /// 分片内容（已解密）。
        data: Vec<u8>,
    },
    /// 重试耗尽，永久跳过（上层记 GAP 继续）。
    Skipped {
        /// 最后一次失败原因。
        reason: String,
        /// 尝试次数。
        attempts: u32,
        /// 是否 CDN 边缘 404（已逐出）。
        ///
        /// 404 与普通下载失败必须分开：参考实现里非尾片 404 是**终判逐出**，
        /// 立即记缺失、不喂「连续 CDN 失败」线（清单本身健康，刷 URL 没用）；
        /// 而 5xx/超时耗尽才喂失败线、触发清单 URL 刷新。
        evicted: bool,
    },
    /// 被取消。
    Cancelled,
}

/// 手写 Debug：`data` 可能有几十 MB，打日志时绝不能整块打印。
impl std::fmt::Debug for SegmentOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Downloaded {
                bytes,
                attempts,
                data,
            } => f
                .debug_struct("Downloaded")
                .field("bytes", bytes)
                .field("attempts", attempts)
                .field("data_len", &data.len())
                .finish(),
            Self::Skipped {
                reason,
                attempts,
                evicted,
            } => f
                .debug_struct("Skipped")
                .field("reason", reason)
                .field("attempts", attempts)
                .field("evicted", evicted)
                .finish(),
            Self::Cancelled => f.write_str("Cancelled"),
        }
    }
}

impl SegmentOutcome {
    /// 是否成功。
    pub fn is_downloaded(&self) -> bool {
        matches!(self, Self::Downloaded { .. })
    }

    /// 是否被跳过。
    pub fn is_skipped(&self) -> bool {
        matches!(self, Self::Skipped { .. })
    }

    /// 是否「源/边缘尚未就绪」，而不是链路拥塞。
    ///
    /// - 404（`evicted`）：资源根本没发布/已被逐出；
    /// - 418 teapot：CDN 边缘明确表示分片尚未同步。
    ///
    /// 这两类不能喂自适应并发的失败率：否则源端还没就绪时，并发会被误判成
    /// 链路拥塞而减半，反而把「等发布」拖得更久。对齐 `refs/screc` 对 418 的
    /// 显式处理（`downloader.rs` L559-L566）。
    pub fn is_source_not_ready(&self) -> bool {
        match self {
            Self::Skipped {
                evicted, reason, ..
            } => *evicted || reason.contains("status=418") || reason.contains("HTTP 418"),
            _ => false,
        }
    }
}

/// 进度字节账本（§6.5.2 `SegmentByteCounter`）。
///
/// `add` 先加后记，`commit` 校准成实际大小，**未 commit 就 Drop 则回滚**——
/// 崩溃/取消时不会留下「进度已加、文件不存在」的假账。
#[derive(Debug)]
pub struct SegmentByteCounter {
    sink: Option<Arc<AtomicU64>>,
    pending: u64,
    committed: bool,
}

impl SegmentByteCounter {
    /// 新建（`sink=None` 时只记账不外报）。
    pub fn new(sink: Option<Arc<AtomicU64>>) -> Self {
        Self {
            sink,
            pending: 0,
            committed: false,
        }
    }

    /// 记入一块字节。
    pub fn add(&mut self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        if let Some(sink) = &self.sink {
            sink.fetch_add(bytes, Ordering::Relaxed);
        }
        self.pending = self.pending.saturating_add(bytes);
    }

    /// 校准为最终大小并标记已提交。
    pub fn commit(&mut self, final_size: u64) {
        if let Some(sink) = &self.sink {
            if final_size > self.pending {
                sink.fetch_add(final_size - self.pending, Ordering::Relaxed);
            } else if self.pending > final_size {
                atomic_saturating_sub(sink, self.pending - final_size);
            }
        }
        self.pending = final_size;
        self.committed = true;
    }

    /// 已累计（未 commit 的）字节数。
    pub fn pending(&self) -> u64 {
        self.pending
    }
}

impl Drop for SegmentByteCounter {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Some(sink) = &self.sink {
            atomic_saturating_sub(sink, self.pending);
        }
    }
}

/// 原子饱和减法（`fetch_sub` 会下溢回绕成天文数字）。
fn atomic_saturating_sub(atom: &AtomicU64, n: u64) {
    let mut cur = atom.load(Ordering::Relaxed);
    loop {
        let new = cur.saturating_sub(n);
        match atom.compare_exchange_weak(cur, new, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

/// 把响应块写进 `.part` 并施加限速。
struct PartSink<'a> {
    file: tokio::fs::File,
    limiter: &'a DownloadRateLimiter,
    cancel: &'a CancelFlag,
    counter: SegmentByteCounter,
    received: u64,
    first_byte: Option<u8>,
    cancelled: bool,
}

#[async_trait::async_trait]
impl ChunkSink for PartSink<'_> {
    async fn chunk(&mut self, data: &[u8]) -> Result<(), NetError> {
        if self.cancel.is_cancelled() {
            self.cancelled = true;
            return Err(NetError::RateLimited("下载已取消".into()));
        }
        if data.is_empty() {
            return Ok(());
        }
        if self.first_byte.is_none() {
            self.first_byte = data.iter().find(|b| !b.is_ascii_whitespace()).copied();
        }
        if !self.limiter.wait_for_bytes(data.len(), self.cancel).await {
            self.cancelled = true;
            return Err(NetError::RateLimited("限速等待被取消".into()));
        }
        self.file
            .write_all(data)
            .await
            .map_err(|e| NetError::Request(format!("写 .part 失败: {e}")))?;
        self.counter.add(data.len() as u64);
        self.received = self.received.saturating_add(data.len() as u64);
        Ok(())
    }
}

/// 内存 sink：边收边攒进 `Vec<u8>`，不碰磁盘（对齐参考实现的 `Bytes` 通路）。
struct MemSink<'a> {
    data: Vec<u8>,
    limiter: &'a DownloadRateLimiter,
    cancel: &'a CancelFlag,
    counter: SegmentByteCounter,
    first_byte: Option<u8>,
    cancelled: bool,
}

#[async_trait::async_trait]
impl ChunkSink for MemSink<'_> {
    async fn chunk(&mut self, data: &[u8]) -> Result<(), NetError> {
        if self.cancel.is_cancelled() {
            self.cancelled = true;
            return Err(NetError::RateLimited("下载已取消".into()));
        }
        if data.is_empty() {
            return Ok(());
        }
        if self.first_byte.is_none() {
            self.first_byte = data.iter().find(|b| !b.is_ascii_whitespace()).copied();
        }
        if !self.limiter.wait_for_bytes(data.len(), self.cancel).await {
            self.cancelled = true;
            return Err(NetError::RateLimited("限速等待被取消".into()));
        }
        self.data.extend_from_slice(data);
        self.counter.add(data.len() as u64);
        Ok(())
    }
}

/// 下载配置（一次任务内不变）。
#[derive(Clone)]
pub struct SegmentDownloader {
    /// 重试上限。
    pub max_attempts: u32,
    /// 退避基数（毫秒）。
    pub backoff_ms: u64,
    /// 分片验收策略。
    pub policy: SegmentPolicy,
    /// 三套独立超时。
    pub timeouts: DownloadTimeouts,
    /// 跨 TLD 候选生成器（`None` 表示不做候选竞速）。
    ///
    /// 由装配层注入 `vigilrec_sources::cdn::cdn_candidates_for`；本层不认识平台名，
    /// 只把 URL 交给生成器，返回空 vec 就走单腿（06§5.2）。
    pub candidates: Option<vigilrec_contract::CdnCandidateFn>,
    /// CDN 竞速器（多 TLD 平台）：分片下载优先走两阶段竞速 + ECH 腿。
    ///
    /// `None` 时保持原有「串行重试 → 候选竞速兜底」路径；`Some` 时候选非空
    /// 就只走竞速优先，避免单腿黑洞把分片超时（默认 300s）整段耗满。
    pub racer: Option<Arc<CdnRacer>>,
}

/// 手写 Debug：`CdnRacer` 不带 Debug，且这里只关心是否挂载竞速器。
impl std::fmt::Debug for SegmentDownloader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SegmentDownloader")
            .field("max_attempts", &self.max_attempts)
            .field("backoff_ms", &self.backoff_ms)
            .field("policy", &self.policy)
            .field("timeouts", &self.timeouts)
            .field("has_candidates", &self.candidates.is_some())
            .field("has_racer", &self.racer.is_some())
            .finish()
    }
}

impl Default for SegmentDownloader {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            backoff_ms: RETRY_BACKOFF_MS,
            policy: SegmentPolicy::default(),
            timeouts: DownloadTimeouts::default(),
            candidates: None,
            racer: None,
        }
    }
}

impl SegmentDownloader {
    /// 新建默认配置。
    pub fn new() -> Self {
        Self::default()
    }

    /// 挂跨 TLD 候选生成器（启用分片级候选竞速）。
    pub fn with_candidates(mut self, candidates: vigilrec_contract::CdnCandidateFn) -> Self {
        self.candidates = Some(candidates);
        self
    }

    /// 挂 CDN 竞速器（两阶段竞速 + ECH 腿）。
    pub fn with_racer(mut self, racer: Arc<CdnRacer>) -> Self {
        self.racer = Some(racer);
        self
    }

    /// 覆盖重试次数（0 会被钳到 1）。
    pub fn with_attempts(mut self, attempts: u32) -> Self {
        self.max_attempts = attempts.max(1);
        self
    }

    /// 覆盖分片超时。
    pub fn with_timeouts(mut self, t: DownloadTimeouts) -> Self {
        self.timeouts = t;
        self
    }

    /// 覆盖验收策略。
    pub fn with_policy(mut self, p: SegmentPolicy) -> Self {
        self.policy = p;
        self
    }

    /// 下载一个分片到 `dest`。
    ///
    /// `progress` 为可选的进度字节账本（多 worker 共享一个 `AtomicU64`）。
    pub async fn download(
        &self,
        client: &dyn HttpClient,
        req: &SegmentRequest,
        dest: &Path,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
        progress: Option<Arc<AtomicU64>>,
    ) -> SegmentOutcome {
        let part = part_path(dest);
        let mut attempts = 0u32;
        let mut last_reason = String::new();

        while attempts < self.max_attempts {
            if cancel.is_cancelled() {
                cleanup(&part, dest).await;
                return SegmentOutcome::Cancelled;
            }
            attempts += 1;

            match self
                .attempt_once(client, req, dest, &part, limiter, cancel, progress.clone())
                .await
            {
                Ok(AttemptOk::Done { bytes }) => {
                    return SegmentOutcome::Downloaded {
                        bytes,
                        attempts,
                        // 落盘路径不携带内容；分片录制一律走 `download_to_memory`。
                        data: Vec::new(),
                    };
                }
                Ok(AttemptOk::Permanent(reason)) => {
                    // 永久错误（404/HTML/解密失败）重试无意义，直接跳过
                    cleanup(&part, dest).await;
                    return SegmentOutcome::Skipped {
                        reason,
                        attempts,
                        evicted: false,
                    };
                }
                Err(AttemptErr::Cancelled) => {
                    cleanup(&part, dest).await;
                    return SegmentOutcome::Cancelled;
                }
                Err(AttemptErr::Permanent(reason)) => {
                    // 解密失败等永久错误：重试只会拖死整段录制，直接跳过
                    cleanup(&part, dest).await;
                    return SegmentOutcome::Skipped {
                        reason,
                        attempts,
                        evicted: false,
                    };
                }
                Err(AttemptErr::Retry(reason)) => {
                    last_reason = reason;
                    cleanup(&part, dest).await;
                    if attempts < self.max_attempts {
                        let wait = self.backoff_ms.saturating_mul(attempts as u64);
                        tokio::time::sleep(Duration::from_millis(wait)).await;
                    }
                }
            }
        }

        SegmentOutcome::Skipped {
            reason: last_reason,
            attempts,
            evicted: false,
        }
    }

    /// 单次尝试。
    ///
    /// 参数确实多：一次尝试要用到请求、落盘路径、限速器、取消标志与进度账本，
    /// 收进结构体反而让「谁在持有 limiter/cancel」变得不直观。
    #[allow(clippy::too_many_arguments)]
    async fn attempt_once(
        &self,
        client: &dyn HttpClient,
        req: &SegmentRequest,
        dest: &Path,
        part: &Path,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
        progress: Option<Arc<AtomicU64>>,
    ) -> Result<AttemptOk, AttemptErr> {
        // 分片内不做续传：残留 .part 一律丢弃重下（§6.5.2）
        if part.exists() {
            let _ = tokio::fs::remove_file(part).await;
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| AttemptErr::Retry(format!("创建目录失败: {e}")))?;
        }

        let file = tokio::fs::File::create(part)
            .await
            .map_err(|e| AttemptErr::Retry(format!("创建 .part 失败: {e}")))?;

        let mut headers = req.headers.clone();
        if let Some(r) = req.byte_range {
            headers.push(("Range".to_string(), r.header()));
        }

        let mut sink = PartSink {
            file,
            limiter,
            cancel,
            counter: SegmentByteCounter::new(progress),
            received: 0,
            first_byte: None,
            cancelled: false,
        };

        let head: StreamHead = match tokio::time::timeout(
            self.timeouts.segment(),
            client.get_stream(&req.url, &headers, &mut sink),
        )
        .await
        {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => {
                if sink.cancelled {
                    return Err(AttemptErr::Cancelled);
                }
                return Err(AttemptErr::Retry(format!("请求失败: {e}")));
            }
            Err(_) => {
                if sink.cancelled {
                    return Err(AttemptErr::Cancelled);
                }
                return Err(AttemptErr::Retry(format!(
                    "分片超时 {}s",
                    self.timeouts.segment().as_secs()
                )));
            }
        };

        if cancel.is_cancelled() || sink.cancelled {
            return Err(AttemptErr::Cancelled);
        }

        sink.file
            .flush()
            .await
            .map_err(|e| AttemptErr::Retry(format!("flush .part 失败: {e}")))?;
        drop(sink.file);

        // 验收：状态码 / HTML 错误页 / 体积 / Content-Length 一致性
        let body_len = sink.received;
        let first = sink.first_byte;
        let mut resp = SegmentResponse::new(head.status, &[]);
        resp.received_bytes = usize::try_from(body_len).unwrap_or(usize::MAX);
        resp.first_byte = first;
        if let Some(cl) = head.content_length() {
            // 只有「非区间请求」才能比对 Content-Length：Range 请求的
            // Content-Length 是区间长度，拿全量长度比会误判成截断。
            if req.byte_range.is_none() {
                resp.content_length = Some(cl);
            }
        }
        resp.content_type = head.header("content-type");
        match self.policy.judge(&resp) {
            SegmentReject::Accept => {}
            SegmentReject::Permanent => {
                return Ok(AttemptOk::Permanent(format!(
                    "永久拒绝 status={} bytes={body_len}",
                    head.status
                )));
            }
            SegmentReject::Retry => {
                return Err(AttemptErr::Retry(format!(
                    "分片不完整 status={} bytes={body_len}",
                    head.status
                )));
            }
        }

        // 解密或直接落盘
        let final_size = match &req.key {
            Some(k) => {
                let cipher = tokio::fs::read(part)
                    .await
                    .map_err(|e| AttemptErr::Retry(format!("读 .part 失败: {e}")))?;
                let iv =
                    k.iv.unwrap_or_else(|| vigilrec_media::aes::iv_from_sequence(req.seq));
                let plain = decrypt_cbc(&cipher, &k.key, &iv).map_err(|e| {
                    // 解密失败属永久错误：密钥/IV 错了重试多少次都一样，
                    // 继续重试只会把整段录制拖死（§21 §1.4「禁浏览器兜底」）。
                    AttemptErr::Permanent(format!("解密失败: {e}"))
                })?;
                tokio::fs::write(dest, &plain)
                    .await
                    .map_err(|e| AttemptErr::Retry(format!("写正式文件失败: {e}")))?;
                let _ = tokio::fs::remove_file(part).await;
                plain.len() as u64
            }
            None => {
                tokio::fs::rename(part, dest)
                    .await
                    .map_err(|e| AttemptErr::Retry(format!("rename 失败: {e}")))?;
                tokio::fs::metadata(dest)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(body_len)
            }
        };

        sink.counter.commit(final_size);
        Ok(AttemptOk::Done { bytes: final_size })
    }

    /// 下载一个分片到内存（生产录制 / 转推路径，对齐参考实现）。
    ///
    /// 重试、验收、解密语义与 [`Self::download`] 完全一致，只是不落 `.part`：
    /// 长直播下每片少两次磁盘 IO，staging 目录也不会出现临时分片文件。
    pub async fn download_to_memory(
        &self,
        client: &dyn HttpClient,
        req: &SegmentRequest,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
        progress: Option<Arc<AtomicU64>>,
    ) -> SegmentOutcome {
        // 多 TLD CDN 平台（stripchat）：竞速优先。单腿黑洞最多耗两阶段窗口
        // （4s + 12s），不再把 `segment_timeout_sec`（默认 300s）整段耗满。
        if self.racer.is_some() {
            if let Some(cands) = self.candidates.as_ref().map(|f| f(&req.url)) {
                if !cands.is_empty() {
                    return self
                        .download_to_memory_raced(client, req, cands, limiter, cancel, progress)
                        .await;
                }
            }
        }
        self.download_to_memory_serial(client, req, limiter, cancel, progress)
            .await
    }

    /// 原有串行路径：源地址多轮重试 → 候选竞速兜底（未挂竞速器时使用）。
    async fn download_to_memory_serial(
        &self,
        client: &dyn HttpClient,
        req: &SegmentRequest,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
        progress: Option<Arc<AtomicU64>>,
    ) -> SegmentOutcome {
        let mut attempts = 0u32;
        let mut last_reason = String::new();
        while attempts < self.max_attempts {
            if cancel.is_cancelled() {
                return SegmentOutcome::Cancelled;
            }
            attempts += 1;
            match self
                .attempt_once_memory(client, req, limiter, cancel, progress.clone())
                .await
            {
                Ok(MemAttempt::Done(data)) => {
                    return SegmentOutcome::Downloaded {
                        bytes: data.len() as u64,
                        attempts,
                        data,
                    };
                }
                Ok(MemAttempt::Permanent(reason)) => {
                    return SegmentOutcome::Skipped {
                        reason,
                        attempts,
                        evicted: false,
                    };
                }
                Ok(MemAttempt::Evicted(reason)) => {
                    return SegmentOutcome::Skipped {
                        reason,
                        attempts,
                        evicted: true,
                    };
                }
                Err(AttemptErr::Cancelled) => return SegmentOutcome::Cancelled,
                Err(AttemptErr::Permanent(reason)) => {
                    return SegmentOutcome::Skipped {
                        reason,
                        attempts,
                        evicted: false,
                    };
                }
                Err(AttemptErr::Retry(reason)) => {
                    last_reason = reason;
                    if attempts < self.max_attempts {
                        let wait = self.backoff_ms.saturating_mul(attempts as u64);
                        tokio::time::sleep(Duration::from_millis(wait)).await;
                    }
                }
            }
        }
        // 源地址多轮重试耗尽 → 对跨 TLD 候选竞速兜底（仅 stripchat 有候选）。
        if !cancel.is_cancelled() {
            if let Some(outcome) = self.race_memory(client, req, progress.clone()).await {
                return outcome;
            }
        }
        SegmentOutcome::Skipped {
            reason: last_reason,
            attempts,
            evicted: false,
        }
    }

    /// 竞速优先路径：一次两阶段竞速（含 ECH 腿）→ 全灭后仅一次短超时串行兜底。
    ///
    /// 与 [`Self::race_memory`] 的区别：走 `CdnRacer`（首选 TLD 记忆 + ECH 兜底
    /// + 404 仲裁），且**不**在竞速前先串行耗完 `max_attempts × segment_timeout`。
    async fn download_to_memory_raced(
        &self,
        client: &dyn HttpClient,
        req: &SegmentRequest,
        cands: Vec<(String, String)>,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
        progress: Option<Arc<AtomicU64>>,
    ) -> SegmentOutcome {
        let Some(racer) = self.racer.as_deref() else {
            // 调用方已判 `Some`；这里只做防御性退化，绝不静默丢片。
            return self
                .download_to_memory_serial(client, req, limiter, cancel, progress)
                .await;
        };
        if cancel.is_cancelled() {
            return SegmentOutcome::Cancelled;
        }
        let mut headers = req.headers.clone();
        if let Some(r) = req.byte_range {
            headers.push(("Range".to_string(), r.header()));
        }

        // 源 URL 作为第一条腿参加竞速（候选只含跨 TLD 改写、不含源）。
        let mut candidates = Vec::with_capacity(cands.len() + 1);
        candidates.push(CdnCandidate::new("src", req.url.clone()));
        candidates.extend(
            cands
                .into_iter()
                .map(|(tld, url)| CdnCandidate::new(tld, url)),
        );

        let policy = &self.policy;
        let ranged = req.byte_range.is_some();
        let win = racer
            .race(&candidates, &headers, |_tld, res, _ms| match res {
                Ok(resp) => judge_memory_response(policy, resp, ranged),
                Err(_) => false,
            })
            .await;

        match win {
            Ok(win) => match decode_memory_body(req, win.response.body) {
                Ok(data) => {
                    if cancel.is_cancelled() {
                        return SegmentOutcome::Cancelled;
                    }
                    // 竞速返回的是整片缓冲结果，这里按总字节补一次限速等待
                    // （流式路径的限速在 MemSink 里按块生效）。
                    if !data.is_empty() && !limiter.wait_for_bytes(data.len(), cancel).await {
                        return SegmentOutcome::Cancelled;
                    }
                    let bytes = data.len() as u64;
                    if let Some(p) = &progress {
                        p.fetch_add(bytes, Ordering::Relaxed);
                    }
                    SegmentOutcome::Downloaded {
                        bytes,
                        attempts: 1,
                        data,
                    }
                }
                Err(reason) => SegmentOutcome::Skipped {
                    reason,
                    attempts: 1,
                    evicted: false,
                },
            },
            Err(CdnError::NotFound(_)) => SegmentOutcome::Skipped {
                reason: "CDN 404（资源未发布或已逐出）".to_string(),
                attempts: 1,
                evicted: true,
            },
            Err(e) => {
                // 竞速全灭：给源 URL 最后一次短超时机会，绝不回落到 300s。
                let limit = self.timeouts.segment().min(RACED_FALLBACK_TIMEOUT);
                match tokio::time::timeout(
                    limit,
                    self.attempt_once_memory(client, req, limiter, cancel, progress),
                )
                .await
                {
                    Ok(Ok(MemAttempt::Done(data))) => SegmentOutcome::Downloaded {
                        bytes: data.len() as u64,
                        attempts: 2,
                        data,
                    },
                    Ok(Ok(MemAttempt::Permanent(reason)))
                    | Ok(Err(AttemptErr::Permanent(reason))) => SegmentOutcome::Skipped {
                        reason,
                        attempts: 2,
                        evicted: false,
                    },
                    Ok(Ok(MemAttempt::Evicted(reason))) => SegmentOutcome::Skipped {
                        reason,
                        attempts: 2,
                        evicted: true,
                    },
                    Ok(Err(AttemptErr::Cancelled)) => SegmentOutcome::Cancelled,
                    Ok(Err(AttemptErr::Retry(reason))) => SegmentOutcome::Skipped {
                        reason: format!("CDN 竞速全灭（{e}），兜底失败: {reason}"),
                        attempts: 2,
                        evicted: false,
                    },
                    Err(_) => SegmentOutcome::Skipped {
                        reason: format!("CDN 竞速全灭（{e}），兜底超时 {}s", limit.as_secs()),
                        attempts: 2,
                        evicted: false,
                    },
                }
            }
        }
    }

    /// 源地址尝试耗尽后，对跨 TLD 候选并发竞速兜底（对齐 girlscam `download_race`）。
    ///
    /// 仅当平台有候选（stripchat）才生效。语义对齐参考：源地址多轮重试失败后，
    /// 对每条候选 URL 并发发一次 GET（缓冲整片），按同一 `policy.judge` 验收，
    /// 取首个验收集合内的响应解密返回。失败/拒绝的候选丢弃，全部不成就返回 None
    /// 让调用方按 `Skipped` 收场（是否 is_tail 的 404 特殊处理在调用方已经做过）。
    async fn race_memory(
        &self,
        client: &dyn HttpClient,
        req: &SegmentRequest,
        progress: Option<Arc<AtomicU64>>,
    ) -> Option<SegmentOutcome> {
        let cands = self.candidates.as_ref().map(|f| f(&req.url))?;
        if cands.is_empty() {
            return None;
        }
        let mut headers = req.headers.clone();
        if let Some(r) = req.byte_range {
            headers.push(("Range".to_string(), r.header()));
        }
        let limit = self.timeouts.segment();

        // 每条候选并发一次缓冲 GET；首个「验收通过」的胜出。
        let mut futs = Vec::with_capacity(cands.len());
        for (_tld, url) in &cands {
            let url = url.clone();
            let headers = headers.clone();
            futs.push(async move {
                match tokio::time::timeout(limit, client.get(&url, &headers)).await {
                    Ok(Ok(resp)) => Some(resp),
                    _ => None,
                }
            });
        }
        // tokio::join 全等：全部完成后再逐条挑（候选最多 4~5 条，代价可接受）。
        let results = futures_util::future::join_all(futs).await;
        for resp in results.into_iter().flatten() {
            let mut sresp = SegmentResponse::new(resp.status, &[]);
            sresp.received_bytes = resp.body.len();
            sresp.first_byte = resp.body.iter().find(|b| !b.is_ascii_whitespace()).copied();
            if req.byte_range.is_none() {
                sresp.content_length = resp
                    .header("content-length")
                    .and_then(|v| v.parse::<u64>().ok());
            }
            sresp.content_type = resp.header("content-type");
            if !matches!(self.policy.judge(&sresp), SegmentReject::Accept) {
                continue;
            }
            // 解密（若有密钥）
            let mut data = resp.body;
            if let Some(k) = &req.key {
                let iv =
                    k.iv.unwrap_or_else(|| vigilrec_media::aes::iv_from_sequence(req.seq));
                match decrypt_cbc(&data, &k.key, &iv) {
                    Ok(plain) => data = plain,
                    Err(_) => continue,
                }
            }
            let bytes = data.len() as u64;
            if let Some(p) = &progress {
                p.fetch_add(bytes, Ordering::Relaxed);
            }
            return Some(SegmentOutcome::Downloaded {
                bytes,
                attempts: 1,
                data,
            });
        }
        None
    }

    /// 单次内存尝试：流式收进 `Vec<u8>` → 验收 → 解密。
    async fn attempt_once_memory(
        &self,
        client: &dyn HttpClient,
        req: &SegmentRequest,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
        progress: Option<Arc<AtomicU64>>,
    ) -> Result<MemAttempt, AttemptErr> {
        let mut headers = req.headers.clone();
        if let Some(r) = req.byte_range {
            headers.push(("Range".to_string(), r.header()));
        }

        let mut sink = MemSink {
            data: Vec::new(),
            limiter,
            cancel,
            counter: SegmentByteCounter::new(progress),
            first_byte: None,
            cancelled: false,
        };

        let head: StreamHead = match tokio::time::timeout(
            self.timeouts.segment(),
            client.get_stream(&req.url, &headers, &mut sink),
        )
        .await
        {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => {
                if sink.cancelled {
                    return Err(AttemptErr::Cancelled);
                }
                return Err(AttemptErr::Retry(format!("请求失败: {e}")));
            }
            Err(_) => {
                if sink.cancelled {
                    return Err(AttemptErr::Cancelled);
                }
                return Err(AttemptErr::Retry(format!(
                    "分片超时 {}s",
                    self.timeouts.segment().as_secs()
                )));
            }
        };

        if cancel.is_cancelled() || sink.cancelled {
            return Err(AttemptErr::Cancelled);
        }

        // 404 是**终判逐出**，不是普通永久失败：参考实现里非尾片 404 立即记缺失，
        // 不进入跨轮失败计数、更不喂「连续 CDN 失败」线（清单健康，刷 URL 没用）。
        if head.status == 404 {
            return Ok(MemAttempt::Evicted(
                "CDN 404（资源未发布或已逐出）".to_string(),
            ));
        }

        // 验收：状态码 / HTML 错误页 / 体积 / Content-Length 一致性
        let body_len = sink.data.len() as u64;
        let mut resp = SegmentResponse::new(head.status, &[]);
        resp.received_bytes = sink.data.len();
        resp.first_byte = sink.first_byte;
        if let Some(cl) = head.content_length() {
            if req.byte_range.is_none() {
                resp.content_length = Some(cl);
            }
        }
        resp.content_type = head.header("content-type");
        match self.policy.judge(&resp) {
            SegmentReject::Accept => {}
            SegmentReject::Permanent => {
                return Ok(MemAttempt::Permanent(format!(
                    "永久拒绝 status={} bytes={body_len}",
                    head.status
                )));
            }
            SegmentReject::Retry => {
                return Err(AttemptErr::Retry(format!(
                    "分片不完整 status={} bytes={body_len}",
                    head.status
                )));
            }
        }

        let mut data = std::mem::take(&mut sink.data);
        if let Some(k) = &req.key {
            let iv =
                k.iv.unwrap_or_else(|| vigilrec_media::aes::iv_from_sequence(req.seq));
            // 解密失败属永久错误：密钥/IV 错了重试多少次都一样。
            data = decrypt_cbc(&data, &k.key, &iv)
                .map_err(|e| AttemptErr::Permanent(format!("解密失败: {e}")))?;
        }
        sink.counter.commit(data.len() as u64);
        Ok(MemAttempt::Done(data))
    }
}

/// 竞速返回整片字节后的验收（与流式路径同一套 `policy.judge` 口径）。
fn judge_memory_response(policy: &SegmentPolicy, resp: &HttpResponse, ranged: bool) -> bool {
    let mut sresp = SegmentResponse::new(resp.status, &[]);
    sresp.received_bytes = resp.body.len();
    sresp.first_byte = resp.body.iter().find(|b| !b.is_ascii_whitespace()).copied();
    if !ranged {
        sresp.content_length = resp
            .header("content-length")
            .and_then(|v| v.trim().parse::<u64>().ok());
    }
    sresp.content_type = resp.header("content-type");
    matches!(policy.judge(&sresp), SegmentReject::Accept)
}

/// 竞速胜出分片的解密（失败即永久错误，不再换 TLD 重试）。
fn decode_memory_body(req: &SegmentRequest, mut body: Vec<u8>) -> Result<Vec<u8>, String> {
    if let Some(k) = &req.key {
        let iv =
            k.iv.unwrap_or_else(|| vigilrec_media::aes::iv_from_sequence(req.seq));
        body = decrypt_cbc(&body, &k.key, &iv).map_err(|e| format!("解密失败: {e}"))?;
    }
    Ok(body)
}

enum AttemptOk {
    Done { bytes: u64 },
    Permanent(String),
}

enum MemAttempt {
    Done(Vec<u8>),
    Permanent(String),
    /// CDN 边缘 404：终判逐出（与普通永久失败分开，不喂 CDN 失败线）。
    Evicted(String),
}

enum AttemptErr {
    Retry(String),
    Cancelled,
    Permanent(String),
}

/// 清理残留文件（失败/取消后不留垃圾）。
async fn cleanup(part: &Path, dest: &Path) {
    let _ = tokio::fs::remove_file(part).await;
    let _ = tokio::fs::remove_file(dest).await;
}

/// 分片对应的 `.part` 路径。
pub fn part_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_os_string();
    s.push(PART_SUFFIX);
    PathBuf::from(s)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// 极简 mock：按 URL 子串返回固定响应，用于竞速测试。
    struct RaceMock {
        ok_fragment: &'static str,
        body: Vec<u8>,
    }

    #[async_trait::async_trait]
    impl HttpClient for RaceMock {
        async fn get(
            &self,
            url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, NetError> {
            if url.contains(self.ok_fragment) {
                Ok(vigilrec_net::HttpResponse {
                    status: 200,
                    body: self.body.clone(),
                    headers: vec![("content-length".to_string(), self.body.len().to_string())],
                })
            } else {
                Err(NetError::Decode("mock dead cdn".into()))
            }
        }
        async fn post(
            &self,
            _u: &str,
            _h: &vigilrec_net::Headers,
            _b: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, NetError> {
            unreachable!()
        }
        async fn head(&self, _u: &str, _h: &vigilrec_net::Headers) -> Result<u16, NetError> {
            Ok(404)
        }
        async fn get_stream(
            &self,
            _u: &str,
            _h: &vigilrec_net::Headers,
            _s: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn race_memory_none_for_non_doppiocdn() {
        let d = SegmentDownloader::new().with_candidates(std::sync::Arc::new(
            vigilrec_sources::cdn::cdn_candidates_for,
        ));
        let client = RaceMock {
            ok_fragment: "never",
            body: vec![],
        };
        let req = SegmentRequest::new("https://cdn.example.com/hls/a/seg.ts", 0);
        let out = d.race_memory(&client, &req, None).await;
        assert!(out.is_none(), "非 doppiocdn 无候选，应返回 None");
    }

    #[tokio::test]
    async fn race_memory_downloads_from_fallback_tld() {
        // 源 URL 是 live 节点，候选里含 media-hls.doppiocdn.com；让该候选返回 200。
        let d = SegmentDownloader::new().with_candidates(std::sync::Arc::new(
            vigilrec_sources::cdn::cdn_candidates_for,
        ));
        let client = RaceMock {
            ok_fragment: "media-hls.doppiocdn.com",
            body: vec![7u8; 1024],
        };
        let req = SegmentRequest::new("https://b-hls-1.doppiocdn.live/hls/a/seg.ts", 0);
        let out = d.race_memory(&client, &req, None).await;
        match out {
            Some(SegmentOutcome::Downloaded { bytes, data, .. }) => {
                assert_eq!(bytes, 1024);
                assert_eq!(data.len(), 1024);
            }
            other => panic!("期望从候选 TLD 竞速命中，实际 {other:?}"),
        }
    }

    #[test]
    fn byte_range_headers() {
        assert_eq!(ByteRange::new(0, 0).header(), "bytes=0-");
        assert_eq!(ByteRange::new(100, 0).header(), "bytes=100-");
        assert_eq!(ByteRange::new(100, 50).header(), "bytes=100-149");
        assert_eq!(ByteRange::new(7, 1).header(), "bytes=7-7");
    }

    #[test]
    fn part_path_appends_suffix() {
        let p = part_path(Path::new("/tmp/a/b/seg_1.mp4"));
        assert_eq!(p, PathBuf::from("/tmp/a/b/seg_1.mp4.part"));
    }

    #[test]
    fn counter_commits_final_size() {
        let sink = Arc::new(AtomicU64::new(0));
        let mut c = SegmentByteCounter::new(Some(sink.clone()));
        c.add(100);
        c.add(50);
        assert_eq!(sink.load(Ordering::Relaxed), 150);
        // 实际只有 120（例如尾部被截断）
        c.commit(120);
        assert_eq!(sink.load(Ordering::Relaxed), 120);
        drop(c);
        assert_eq!(sink.load(Ordering::Relaxed), 120, "已 commit 不应回滚");
    }

    #[test]
    fn counter_rolls_back_when_not_committed() {
        let sink = Arc::new(AtomicU64::new(10));
        {
            let mut c = SegmentByteCounter::new(Some(sink.clone()));
            c.add(500);
            assert_eq!(sink.load(Ordering::Relaxed), 510);
            assert_eq!(c.pending(), 500);
        }
        assert_eq!(
            sink.load(Ordering::Relaxed),
            10,
            "未 commit 的字节必须在 Drop 时回滚"
        );
    }

    #[test]
    fn counter_rollback_saturates() {
        let sink = Arc::new(AtomicU64::new(3));
        {
            let mut c = SegmentByteCounter::new(Some(sink.clone()));
            c.add(100);
            // 外部把账本清零（例如任务重置）
            sink.store(0, Ordering::Relaxed);
        }
        assert_eq!(
            sink.load(Ordering::Relaxed),
            0,
            "回滚必须饱和，不能下溢成天文数字"
        );
    }

    #[test]
    fn counter_without_sink_is_noop() {
        let mut c = SegmentByteCounter::new(None);
        c.add(123);
        assert_eq!(c.pending(), 123);
        c.commit(100);
        assert_eq!(c.pending(), 100);
    }

    #[test]
    fn segment_key_builders() {
        let k = SegmentKey::new(vec![0u8; 16]);
        assert!(k.iv.is_none());
        let k2 = k.with_iv([7u8; 16]);
        assert_eq!(k2.iv, Some([7u8; 16]));
        assert_eq!(k2.key.len(), 16);
    }

    #[test]
    fn downloader_defaults() {
        let d = SegmentDownloader::new();
        assert_eq!(d.max_attempts, 3);
        assert_eq!(d.backoff_ms, 500);
        // 0 次重试等于必然失败，必须钳到 1
        assert_eq!(SegmentDownloader::new().with_attempts(0).max_attempts, 1);
    }

    #[test]
    fn outcome_predicates() {
        assert!(SegmentOutcome::Downloaded {
            bytes: 1,
            attempts: 1,
            data: vec![7],
        }
        .is_downloaded());
        assert!(SegmentOutcome::Skipped {
            reason: "x".into(),
            attempts: 3,
            evicted: false,
        }
        .is_skipped());
        assert!(!SegmentOutcome::Cancelled.is_downloaded());
    }

    #[test]
    fn source_not_ready_excludes_congestion_signals() {
        let evicted = SegmentOutcome::Skipped {
            reason: "CDN 404".into(),
            attempts: 1,
            evicted: true,
        };
        let teapot = SegmentOutcome::Skipped {
            reason: "分片不完整 status=418 bytes=0".into(),
            attempts: 3,
            evicted: false,
        };
        let raced_teapot = SegmentOutcome::Skipped {
            reason: "全部 CDN 腿失败（[(\"a\", \"HTTP 418\")]）".into(),
            attempts: 2,
            evicted: false,
        };
        let congested = SegmentOutcome::Skipped {
            reason: "分片不完整 status=503 bytes=0".into(),
            attempts: 3,
            evicted: false,
        };
        assert!(evicted.is_source_not_ready());
        assert!(teapot.is_source_not_ready());
        assert!(raced_teapot.is_source_not_ready());
        assert!(!congested.is_source_not_ready());
        assert!(!SegmentOutcome::Downloaded {
            bytes: 1,
            attempts: 1,
            data: vec![1],
        }
        .is_source_not_ready());
    }
}
