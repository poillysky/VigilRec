//! 三段解耦主循环（`docs/2-分层设计/10-L3录制核心.md` §7.1）。
//!
//! ```text
//! 轮询(Session)          下载(Downloader)              写盘(Writer)
//! 拉playlist→解析解密     并发拉分片(permit并发)         单消费有序 channel
//! 算新分片/缺口           保序 emit(ReorderBuffer)       顺序写 .mp4
//!   │                      [len][idx][bytes] ───►        flush/轮转/收尾
//!   └── 派发 DoDownload                                  已写→回执
//! ```
//!
//! # 三段为什么必须分开
//!
//! - **轮询**只碰清单，一拍一个 RTT。它和下载共用一个任务的话，清单一慢，已经在
//!   跑的下载就全被拖住；反过来分片一多，清单也会延迟一拍。
//! - **下载**并发但**完成顺序随机**：8 路里第 3 片可能比第 1 片先回来。
//! - **写盘**必须严格有序。乱序写进 mp4 就是时间轴错乱，播放器直接跳帧。
//!
//! 三者用「清单 → 下载任务 → 重排缓冲 → 单写线程」串起来，中间**不共享锁**：
//! 轮询只读自己的账本，下载只写自己的完成槽，写盘只吃有序流。
//!
//! # 重排缓冲（[`ReorderBuffer`]）
//!
//! 下载完成先落进重排缓冲，只有**紧接上一个已写序号**的那片才允许出队。永久
//! 失效的片用 [`ReorderBuffer::skip`] 顶掉水位线——否则后面的片会永远等一个
//! 不会到的序号，整段录制卡死在这里。
//!
//! # 预取
//!
//! 本轮末尾就把下一轮清单的拉取 `spawn` 出去，省掉一拍的空等。预取失败不影响
//! 本轮——下一轮照常同步拉。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::task::JoinSet;
use vigilrec_media::ingest::IngestError;
use vigilrec_media::m3u8::{HlsKey, HlsSegment, MediaPlaylist};
use vigilrec_media::sniff::{check_head, is_init_segment, sniff_head, HeadContext, HeadVerdict};

use crate::concurrency::ConcurrencyGate;
use crate::gap::GapLedger;
/// 墙钟毫秒（L3a 不得依赖 L3b 的 janitor，时钟统一走 config）。
fn now_ms() -> i64 {
    vigilrec_config::clock::wall_ms()
}
use crate::limiter::{CancelFlag, DownloadRateLimiter};
use crate::ordered::{judge_tail_404, InitCache, OrderedSegments, TailVerdict, WriteDecision};
use crate::segment::{ByteRange, SegmentKey, SegmentOutcome, SegmentRequest};
use crate::stopline::{
    RoundKind, SegmentFailures, StopLines, StopReason, StopVerdict,
    MAX_CONSECUTIVE_PENDING_RETRIES, MAX_EMPTY_PLAYLISTS, MAX_PLAYLIST_REFRESH_FAILURES,
    MAX_SEGMENT_FAILURES, MAX_STALL_REFRESHES, POLL_INTERVAL_MS, SEG_JOB_PERMITS,
    STALL_ERR_DIVISOR, STALL_REFRESH_AFTER_MS, STALL_REFRESH_INTERVAL_MS, STALL_TIMEOUT_MS,
    WARM_REFRESH_INTERVAL_MS,
};
use crate::writer::{Fragment, SessionWriter, WriterConfig, WriterProgress, WRITE_QUEUE_CAP};

/// 有分片在飞时的短轮询间隔（ms）。不能等于 `poll_interval`：CDN 下载完成
/// 后仍要等满一整拍才收割，取消时会把已下载的片连同在飞任务一起丢掉。
pub const ACTIVE_DOWNLOAD_POLL_MS: u64 = 20;

/// 一轮清单拉取的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedPlaylist {
    /// 实际使用的清单 URL（CDN 竞速/换源后可能与入参不同）。
    pub url: String,
    /// 解析后的媒体清单。
    pub playlist: MediaPlaylist,
}

impl FetchedPlaylist {
    /// 构造。
    pub fn new(url: impl Into<String>, playlist: MediaPlaylist) -> Self {
        Self {
            url: url.into(),
            playlist,
        }
    }
}

/// 重新解析清单 URL 的结果（对齐参考 `refs/StripchatRecorder` `PlaylistRefresh`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaylistRefresh {
    /// 拿到新 URL（与当前相同也算 `Swapped`，由会话比较后决定成败）。
    Swapped(String),
    /// 主播已经换了一场直播（BIGO `roomId` 变了）：旧场次应正常收尾。
    RoomChanged,
    /// 主播当前不可录制（离线/私密等）：应正常结束，而不是当失败重试。
    NotRecordable(String),
    /// 可录制但没返回 URL。
    NoUrl(String),
    /// 解析请求本身失败。
    Failed(String),
    /// 来源不支持重新解析（DASH 等）。
    Unsupported,
}

/// 清单来源。
#[async_trait]
pub trait PlaylistSource: Send + Sync {
    /// 拉一次清单。`Err(IngestError::Ended)` 表示源已下播/清单带 ENDLIST。
    async fn fetch(&self) -> Result<FetchedPlaylist, IngestError>;

    /// 响应式重拉：CDN 连续失败触发 `RefreshPlaylist` 后主循环**真的**调它一次。
    ///
    /// 默认退化为 `fetch()`；`HttpPlaylistSource` 覆盖为重新走网络解析。
    /// 返回清单的 `url` 与上次轮询的 URL 比较，决定喂 `PlaylistSameUrl` 还是
    /// `PlaylistSwapped`。
    async fn refresh(&self) -> Result<FetchedPlaylist, IngestError> {
        self.fetch().await
    }

    /// 重新解析清单 URL（预热刷新 / 响应式刷新）。
    ///
    /// 参考实现每 30s 在后台重取一次播放地址，并在 CDN 连续失败时走同一条
    /// 解析路径；只有拿到**不同的** URL 才算命中。默认不支持（DASH 等）。
    async fn re_resolve(&self) -> PlaylistRefresh {
        PlaylistRefresh::Unsupported
    }

    /// 换掉内部当前清单 URL（`re_resolve` 返回 `Swapped` 后由会话落地）。
    ///
    /// 返回是否真的变了。
    fn set_url(&self, _url: &str) -> bool {
        false
    }

    /// 当前清单**基址**（`re_resolve` 解析所依据的 URL，通常是 master 地址）。
    ///
    /// 会话用它判断 `re_resolve` 返回的 URL 是否与**当前在用的基址**相同——
    /// 这才是「换源与否」的正确判据。不能用上一轮 `fetch()` 的 `FetchedPlaylist.url`
    /// 来比：那个是**选档后的变体地址**（如 `/20/playlist`），与 master 基址必然
    /// 不同，否则每次 CDN 抖动都会被误判成「换到新清单」，陷入
    /// fetch→失败→re_resolve(同一 master)→判为新 URL→再 fetch 的无限空转。
    /// 默认 `None` 表示该源不支持判源（回退到历史比较行为）。
    fn current_url(&self) -> Option<String> {
        None
    }
}

/// 一个待下载分片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadJob {
    /// 分片序号。
    pub seq: u64,
    /// 分片地址。
    pub url: String,
    /// 清单声明的时长（毫秒）。
    pub duration_ms: u64,
    /// 字节区间（`#EXT-X-BYTERANGE`）。
    pub byte_range: Option<ByteRange>,
    /// 已解析的 AES 密钥（断点续录 / 外部注入时由调用方直接给）。
    pub key: Option<SegmentKey>,
    /// 清单里原始的 `#EXT-X-KEY` 声明（`URI` 是**密钥地址**，还没取回）。
    ///
    /// 与 [`DownloadJob::key`] 互斥：`key` 是现成的密钥字节，`key_spec` 需要
    /// fetcher 发一次请求取回。主循环只填 `key_spec`——session 没有任何 HTTP
    /// 能力（这是它能被纯单测的前提），密钥取回是 fetcher 的职责。
    pub key_spec: Option<HlsKey>,
    /// 是否本轮窗口里的最后一片（尾片 404 双判用）。
    pub is_tail: bool,
    /// 入队时生效的 init URL（沿用最近一次 `EXT-X-MAP` 变更点）。
    ///
    /// 与参考实现一致：每个分片精确携带自己对应的 init，mid-stream init
    /// 变更不会漏；任务在写盘前取回（共享缓存，通常已预热）。
    pub init_url: Option<String>,
    /// 清单编号世代：换 URL/源侧重编号时递增，旧世代在飞结果一律丢弃。
    pub generation: u64,
    /// BIGO 保护头 seed（`#EXT-X-BIGO-WEB-PROTECTION:VERSION=1,SEED=N`）。
    ///
    /// `Some(seed)` 表示下载后要还原前两个 TS 包头；`None` 表示普通分片。
    pub bigo_web_protection: Option<u32>,
}

impl DownloadJob {
    /// 构造。
    pub fn new(seq: u64, url: impl Into<String>, duration_ms: u64) -> Self {
        Self {
            seq,
            url: url.into(),
            duration_ms,
            byte_range: None,
            key: None,
            key_spec: None,
            is_tail: false,
            init_url: None,
            generation: 0,
            bigo_web_protection: None,
        }
    }

    /// 时长（秒）。
    pub fn duration_secs(&self) -> f64 {
        self.duration_ms as f64 / 1000.0
    }

    /// 转成下载请求。
    pub fn to_request(&self, headers: &[(String, String)]) -> SegmentRequest {
        let mut req =
            SegmentRequest::new(self.url.clone(), self.seq).with_headers(headers.to_vec());
        if let Some(r) = &self.byte_range {
            req = req.with_range(*r);
        }
        if let Some(k) = &self.key {
            req = req.with_key(k.clone());
        }
        req
    }
}

/// 分片取回器。
///
/// **返回内存字节**（`SegmentOutcome::Downloaded.data`），对齐参考实现：
/// 网络 → 内存 → 写出。调用方不再提供落盘路径，避免每片多两次磁盘 IO。
#[async_trait]
pub trait SegmentFetcher: Send + Sync {
    /// 取一个分片。
    async fn fetch(
        &self,
        job: &DownloadJob,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
    ) -> SegmentOutcome;

    /// 后台预热一个 init 段（默认不预热）。
    ///
    /// 实现方应做按 URL 去重：同一 URL 的并发预热只真的下一次。
    fn prefetch_init(&self, _url: &str) {}

    /// 取 init 段字节。
    ///
    /// 与普通分片分开：init 只有 ~1KB，不能受「小分片残体」阈值影响。
    /// 默认退化为普通 `fetch`（测试/无特殊实现）。
    async fn fetch_init(
        &self,
        url: &str,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
    ) -> SegmentOutcome {
        let job = DownloadJob::new(0, url.to_string(), 0);
        self.fetch(&job, limiter, cancel).await
    }
}

/// 一个分片任务的回报（含 init 世代快照）。
#[derive(Debug)]
struct JobReport {
    seq: u64,
    duration_ms: u64,
    is_tail: bool,
    generation: u64,
    /// `(init URL, 取回的字节；`None` = 取回失败)`。
    init: Option<(String, Option<Vec<u8>>)>,
    outcome: SegmentOutcome,
}

/// 单拍收割统计。
#[derive(Debug, Default)]
struct HarvestStats {
    /// 写盘成功片数。
    progressed: u32,
    /// 写盘字节数。
    bytes: u64,
    /// 普通下载失败片数（喂连续 CDN 失败线）。
    cdn_failures: u32,
    /// 尾片 404 等待发布（不喂 CDN 失败线）。
    tail_waiting: u32,
    /// 被取消。
    cancelled: bool,
}

/// 可被取消打断的等待；返回 `true` 表示等待期间收到取消。
///
/// 对齐 `refs/screc` 的 `interruptible_sleep`：停止录制时不必等满一个轮询
/// 节拍，关闭延迟从「最多 1.2s」降到「立即」。
async fn sleep_or_cancel(cancel: &CancelFlag, ms: u64) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(ms)) => false,
        _ = cancel.cancelled() => true,
    }
}

/// part 的第一份媒体是否可以当作「片首」落盘。
///
/// `has_init == true` 表示本 part 已经写过 `EXT-X-MAP` init，媒体必须是 ISO
/// BMFF；无 init 的 HLS 只可能是经典 TS 或自初始化 MP4。两个分支都要排除
/// 「只有容器头」的残片——否则整片从第一帧就不可播，还会把整组合并拖死。
fn part_head_playable(data: &[u8], has_init: bool) -> bool {
    // 统一判定口径在 `vigilrec_media::sniff::check_head`：已写过 init 只能是
    // ISO BMFF；无 init 放行 TS（含 ID3 前导）或自初始化 MP4。两者都排除
    // 「只有容器头/元数据」的残片。
    let ctx = if has_init {
        HeadContext::Fmp4
    } else {
        HeadContext::Auto
    };
    check_head(data, ctx) == HeadVerdict::Playable
}

/// 一个下载任务的完整生命周期：媒体 → init → 回报。
///
/// init 取回放在任务内（而不是轮询线程）正是参考实现的做法：轮询节拍不受
/// init 网络耗时影响；同一 URL 的 init 由取回器内部缓存去重，实际只下一次。
/// init 取不回时该片按普通下载失败处理（没有 moov 的媒体片写不进去）。
async fn run_job(
    fetcher: Arc<dyn SegmentFetcher>,
    job: DownloadJob,
    limiter: Arc<DownloadRateLimiter>,
    cancel: CancelFlag,
) -> JobReport {
    let seq = job.seq;
    let duration_ms = job.duration_ms;
    let is_tail = job.is_tail;
    let generation = job.generation;
    let init_url = job.init_url.clone();
    let outcome = fetcher.fetch(&job, &limiter, &cancel).await;
    let init = match (&outcome, init_url) {
        (SegmentOutcome::Downloaded { .. }, Some(url)) => {
            let got = fetcher.fetch_init(&url, &limiter, &cancel).await;
            let bytes = match got {
                SegmentOutcome::Downloaded { data, .. } if !data.is_empty() => Some(data),
                SegmentOutcome::Cancelled => {
                    return JobReport {
                        seq,
                        duration_ms,
                        is_tail,
                        generation,
                        init: None,
                        outcome: SegmentOutcome::Cancelled,
                    };
                }
                _ => None,
            };
            Some((url, bytes))
        }
        _ => None,
    };
    JobReport {
        seq,
        duration_ms,
        is_tail,
        generation,
        init,
        outcome,
    }
}

/// 重排缓冲：把乱序完成的下载还原成严格递增的写出序列。
///
/// # 为什么需要 `expect`
///
/// 光有「下一个该写谁」不够：源序号可能跳（`#EXT-X-MEDIA-SEQUENCE` 一次跳 3 条
/// 很常见），也可能某片永久失效。两者在缓冲里长得一样——**该序号不会再来**。
/// 分不清就会死等：一个永久失效片卡住水位线，后面所有片永远出不了队。
///
/// 所以调用方必须先 [`Self::expect_all`] 声明本轮真正会到的序号：
/// - 在 `expected` 里 → 还在路上，**等**；
/// - 不在 `expected` 里也没进 `ready` → 源上不存在，**直接推进**；
/// - 进了 `skipped` → 已判永久失效，**直接推进**。
#[derive(Debug, Default)]
pub struct ReorderBuffer {
    ready: BTreeMap<u64, Vec<u8>>,
    /// 下一个应当写出的序号；`None` 表示还没见过任何分片。
    next: Option<u64>,
    /// 本轮声明会到的序号。
    expected: std::collections::BTreeSet<u64>,
    /// 已判永久失效的序号。
    skipped: std::collections::BTreeSet<u64>,
    dropped_old: u64,
}

impl ReorderBuffer {
    /// 空缓冲。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设定起点（断点续录时用已写序号 + 1）。
    pub fn start_at(&mut self, seq: u64) {
        self.next = Some(seq);
    }

    /// 声明本轮会到的序号。
    pub fn expect(&mut self, seq: u64) {
        self.expected.insert(seq);
    }

    /// 批量声明。
    pub fn expect_all(&mut self, seqs: &[u64]) {
        for s in seqs {
            self.expected.insert(*s);
        }
    }

    /// 下一个待写序号。
    pub fn next_seq(&self) -> Option<u64> {
        self.next
    }

    /// 已到但被前面卡住的片数。
    pub fn waiting(&self) -> usize {
        self.ready.len()
    }

    /// 丢弃的回退片数。
    pub fn dropped_old(&self) -> u64 {
        self.dropped_old
    }

    /// 放入一片的字节。
    ///
    /// **早于水位线的片直接丢弃**：它要么是重复下载，要么断点续录后回放的旧片，
    /// 写进去会让时间轴倒退。
    pub fn push(&mut self, seq: u64, bytes: Vec<u8>) {
        match self.next {
            None => self.next = Some(seq),
            Some(n) if seq < n => {
                self.dropped_old += 1;
                return;
            }
            _ => {}
        }
        self.ready.insert(seq, bytes);
    }

    /// 顶掉一个**永远不会到**的序号（永久失效片）。
    ///
    /// 不顶的话后面的片永远等它，整段录制卡死。
    pub fn skip(&mut self, seq: u64) {
        if let Some(n) = self.next {
            if seq < n {
                return;
            }
        }
        self.expected.remove(&seq);
        self.skipped.insert(seq);
    }

    /// 把一片塞回队首（写盘队列满时用）。
    ///
    /// 调用前该片必须刚从 [`Self::drain_ready`] 里取出来——`next` 已推到它之后，
    /// 这里把水位线拨回来并重新插入。
    pub fn requeue(&mut self, seq: u64, bytes: Vec<u8>) {
        self.ready.insert(seq, bytes);
        self.next = Some(seq);
    }

    /// 排空当前可写的连续前缀。
    ///
    /// **必须有上界**：`expected` 与 `ready` 都空时，光判「不在 expected 里就推进」
    /// 会一路把 `next` 加到 `u64::MAX`（死循环）。所以先把「最后一个可能相关的
    /// 序号」算出来，越过它就停。
    pub fn drain_ready(&mut self) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        let horizon = self
            .ready
            .keys()
            .chain(self.expected.iter())
            .chain(self.skipped.iter())
            .copied()
            .max();
        let Some(horizon) = horizon else { return out };
        while let Some(n) = self.next {
            if n > horizon {
                break;
            }
            if self.skipped.remove(&n) {
                self.expected.remove(&n);
                self.next = Some(n + 1);
                continue;
            }
            if let Some(bytes) = self.ready.remove(&n) {
                self.expected.remove(&n);
                out.push((n, bytes));
                self.next = Some(n + 1);
                continue;
            }
            if self.expected.contains(&n) {
                // 还在路上，等
                break;
            }
            // 源上本来就没有这个序号：直接推进
            self.next = Some(n + 1);
        }
        out
    }

    /// 校准期望集合：把「不会再到的序号」顶掉。
    ///
    /// 尾片 404 后若该序号滑出清单窗口，就再也不会被派发；此时它还躺在
    /// `expected` 里会让 `drain_ready` 在它处 `break`，后面的分片全部只进内存
    /// 不写盘，45s 后判 Stall。参考实现在任务内 3 次退避后直接 `Evicted`，
    /// 从不挂全局期望——这里用「清单已无 + 不在飞/待派」作为等价的放弃条件。
    ///
    /// 返回被顶掉的条数。
    pub fn retain_expected(&mut self, keep: impl Fn(u64) -> bool) -> usize {
        let stale: Vec<u64> = self
            .expected
            .iter()
            .copied()
            .filter(|seq| !keep(*seq))
            .collect();
        for seq in &stale {
            self.skip(*seq);
        }
        stale.len()
    }

    /// 源换编号且新编号回退：丢弃旧期望/已到缓冲，从新清单首片重新起算。
    ///
    /// 对齐参考「URL 换了，seq 编号可能重排」：新清单最大 seq 小于当前水位线时，
    /// 不重定基会让所有新片被当成「早于水位线的旧片」直接丢弃，整段录制停摆。
    pub fn rebaseline(&mut self, first_seq: u64) {
        self.ready.clear();
        self.expected.clear();
        self.skipped.clear();
        self.next = Some(first_seq);
    }

    /// 批量塞回队首（写队列满 / init 未就绪时用）。
    ///
    /// 必须批量：逐片 `requeue` 会把 `next` 设成**最后一次**的序号，
    /// 后面的片反而全部卡死。
    pub fn requeue_batch(&mut self, items: impl IntoIterator<Item = (u64, Vec<u8>)>) {
        let items: Vec<(u64, Vec<u8>)> = items.into_iter().collect();
        let Some(min) = items.iter().map(|(s, _)| *s).min() else {
            return;
        };
        for (seq, bytes) in items {
            self.ready.insert(seq, bytes);
        }
        self.next = Some(min);
    }

    /// 清空。
    pub fn clear(&mut self) {
        self.ready.clear();
        self.expected.clear();
        self.skipped.clear();
        self.next = None;
        self.dropped_old = 0;
    }
}

/// 会话配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfig {
    /// 分片并发上限。
    pub seg_job_permits: usize,
    /// 写盘队列容量。
    pub write_queue: usize,
    /// 是否对 fMP4 打 tfdt 补丁。
    pub patch_tfdt: bool,
    /// 下载限速（KB/s，0 = 不限）。
    pub limit_kbps: u64,
    /// 进度停滞判死阈值（ms，`recorder.stall_timeout` × 1000）。
    pub stall_timeout_ms: u64,
    /// CDN 故障加速判死倍数（`recorder.stall_err_divisor`，`<=1` 关闭）。
    pub stall_err_divisor: u32,
    /// 无新分片时的轮询间隔（ms，`record.poll_interval_ms`）。
    pub poll_interval_ms: u64,
    /// 连续空轮判下播阈值（`record.empty_round_limit`）。
    pub empty_round_limit: u32,
    /// 连续失败轮重建 Session 阈值（`record.pending_limit`）。
    pub pending_limit: u32,
    /// 单分片跨轮失败永久跳过阈值（`record.segment_fail_limit`）。
    pub segment_fail_limit: u32,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            seg_job_permits: SEG_JOB_PERMITS,
            write_queue: WRITE_QUEUE_CAP,
            patch_tfdt: true,
            limit_kbps: 0,
            stall_timeout_ms: STALL_TIMEOUT_MS,
            stall_err_divisor: STALL_ERR_DIVISOR,
            poll_interval_ms: POLL_INTERVAL_MS,
            empty_round_limit: MAX_EMPTY_PLAYLISTS,
            pending_limit: MAX_CONSECUTIVE_PENDING_RETRIES,
            segment_fail_limit: MAX_SEGMENT_FAILURES,
        }
    }
}

impl SessionConfig {
    /// 构造。
    pub fn new() -> Self {
        Self::default()
    }

    /// 覆盖并发（下限 1）。
    pub fn with_permits(mut self, n: usize) -> Self {
        self.seg_job_permits = n.max(1);
        self
    }

    /// 覆盖限速。
    pub fn with_limit_kbps(mut self, kbps: u64) -> Self {
        self.limit_kbps = kbps;
        self
    }

    /// 关 tfdt 补丁（TS/FLV 源不需要）。
    pub fn without_tfdt_patch(mut self) -> Self {
        self.patch_tfdt = false;
        self
    }
}

/// 会话结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    /// 清单 `#EXT-X-ENDLIST`，正常结束。
    Ended {
        /// 写出的分片数。
        fragments: u64,
        /// 写出字节数。
        bytes: u64,
    },
    /// 判停线触发。
    Stopped {
        /// 触发原因。
        reason: StopReason,
        /// 写出的分片数。
        fragments: u64,
        /// 写出字节数。
        bytes: u64,
    },
    /// 被取消。
    Cancelled {
        /// 写出的分片数。
        fragments: u64,
        /// 写出字节数。
        bytes: u64,
    },
    /// 达单文件切分阈值（`recorder.max_duration`/`max_size_mb`）主动封口。
    ///
    /// 流本身没断、run 未结束——上层应立即开新 part 续录（同 `run_id`、
    /// `part_no+1`），见 `docs/3-专题/18-分片落盘与转移.md` §3。
    /// `last_seq` 是本 part 最后写出的分片序号，新 part 从这里之后续录。
    SplitSealed {
        /// 写出的分片数。
        fragments: u64,
        /// 写出字节数。
        bytes: u64,
        /// 本 part 最后写出的分片序号（续录用）。
        last_seq: u64,
    },
}

impl SessionOutcome {
    /// 写出字节数。
    pub fn bytes(&self) -> u64 {
        match self {
            Self::Ended { bytes, .. }
            | Self::Stopped { bytes, .. }
            | Self::Cancelled { bytes, .. }
            | Self::SplitSealed { bytes, .. } => *bytes,
        }
    }

    /// 写出分片数。
    pub fn fragments(&self) -> u64 {
        match self {
            Self::Ended { fragments, .. }
            | Self::Stopped { fragments, .. }
            | Self::Cancelled { fragments, .. }
            | Self::SplitSealed { fragments, .. } => *fragments,
        }
    }

    /// 是否正常结束。
    pub fn is_ended(&self) -> bool {
        matches!(self, Self::Ended { .. })
    }

    /// 是否被取消。
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled { .. })
    }

    /// 是否因达切分阈值主动封口（需续录新 part）。
    pub fn is_split_sealed(&self) -> bool {
        matches!(self, Self::SplitSealed { .. })
    }
}

/// 三段解耦的录制会话。
pub struct SessionRunner {
    cfg: SessionConfig,
    source: Arc<dyn PlaylistSource>,
    fetcher: Arc<dyn SegmentFetcher>,
    writer: SessionWriter,
    ordered: OrderedSegments,
    stops: StopLines,
    gaps: GapLedger,
    failures: SegmentFailures,
    init_cache: InitCache,
    gate: ConcurrencyGate,
    limiter: Arc<DownloadRateLimiter>,
    cancel: CancelFlag,
    work_dir: PathBuf,
    headers: Vec<(String, String)>,
    reorder: ReorderBuffer,
    /// 上一轮常规轮询拿到的清单 URL，作为响应式重拉时判 Same/Swapped 的基线。
    ///
    /// **只在常规轮询更新**：重拉时要么同 URL（累加失败）、要么换 URL（清零），
    /// 绝不能把「正常直播每轮同一个 URL」误判成失败。
    last_playlist_url: Option<String>,
    /// 已写出的 init 段 URL（同一 init 只写一次；变更点前重写）。
    sent_init: Option<String>,
    /// 当前生效的 init URL（按清单行推进，跨拍沿用）。
    cur_init_url: Option<String>,
    /// seq → 入队时的 init URL。
    seg_init: std::collections::HashMap<u64, Option<String>>,
    /// 是否还没处理过任何一份非空清单。
    ///
    /// 只为「从直播边缘起录」服务：首份清单里压着已播完的回看窗口（实测鲍鱼
    /// 约 21s / 5MB），全量下载会让刚开录就写出几十秒旧内容、`正在录制` 瞬时
    /// 虚高、首片时长失真。首轮只取最后一片，之后照常逐片追。
    ///
    /// 续录（`resume_from`）必须关掉：那是在同一场里接 `last_seq` 往后录，
    /// 跳到边缘会漏掉中间还没下的片。
    first_playlist: bool,
    /// 清单编号世代（换 URL/重编号时递增）。
    generation: u64,
    /// 已换 URL，等待下一份清单确认是否真的重编号。
    renumber_pending: bool,
    /// 上次预热刷新时刻（墙钟毫秒）。
    last_warm_refresh_ms: u64,
    /// 在飞的预热刷新任务（one-shot，不叠加）。
    warm_task: Option<tokio::task::JoinHandle<PlaylistRefresh>>,
    /// 上次卡顿软刷新时刻（墙钟毫秒）。
    last_stall_refresh_ms: u64,
    /// 本段卡顿已软刷新次数；一有写盘进展即清零。
    stall_refreshes: u32,
    /// 上次观测到的已写片数，用于检测进展并重置 `stall_refreshes`。
    last_progress_written: u64,
    /// 已交给写线程的分片数。
    ///
    /// **刻意不用写线程的 `progress`**：那是另一条线程的异步计数，`try_send` 返回
    /// 时它还没跑。用它会得到「刚录完却报 0 片」的结论。
    written: u64,
    /// 已交给写线程的字节数。
    written_bytes: u64,
    /// run/part 切分追踪（`None` = 不切分，行为与旧版完全一致）。
    ///
    /// 挂上后每写完一片就 `add_fragment`，达 `SplitLimits` 阈值时主动封口并
    /// 返回 [`SessionOutcome::SplitSealed`]，由上层开新 part 续录。
    tracker: Option<crate::run::RunTracker>,
    /// 已下载完成、尚未写出的 seq → 分片时长（毫秒）。
    ///
    /// 切分追踪必须用**分片自己的 EXTINF**，不能查当拍清单：下载解耦后分片
    /// 完成可能滞后于它出现的清单轮次，那时该 seq 已滑出窗口，查清单只能拿到
    /// 0 秒 → tracker 永不累计时长 → part 无限增长直到 Stall（P02 36.7MB 未切分）。
    seg_durations: std::collections::HashMap<u64, u64>,
}

impl SessionRunner {
    /// 组装。
    pub fn new(
        cfg: SessionConfig,
        source: Arc<dyn PlaylistSource>,
        fetcher: Arc<dyn SegmentFetcher>,
        writer: SessionWriter,
        work_dir: impl Into<PathBuf>,
        opened_ms: u64,
    ) -> Self {
        // 初始必须给满配置并发：`new(1, max)` 会让下载永远只有一个许可，
        // 而本会话从未调用 `rebalance()` 动态扩容——实测就退化成逐片串行，
        // 吞吐 ~220KB/s 追不上 2s/片 ~290KB/s 的需求，累积落后后分片过期 404。
        let permits = cfg.seg_job_permits.max(1);
        let gate = ConcurrencyGate::new(permits, permits);
        let limiter = Arc::new(DownloadRateLimiter::new(cfg.limit_kbps));
        Self {
            ordered: OrderedSegments::with_default_cap(),
            // `opened_ms <= 0` 视为「现在」：判停线用墙钟，起点填 0 会立刻判 Stall
            stops: StopLines::new(if opened_ms > 0 {
                opened_ms
            } else {
                now_ms().max(0) as u64
            })
            .with_stall_timeout(cfg.stall_timeout_ms.max(1))
            .with_stall_err_divisor(cfg.stall_err_divisor)
            .with_limits(
                cfg.empty_round_limit.max(1),
                cfg.pending_limit.max(1),
                MAX_PLAYLIST_REFRESH_FAILURES,
            ),
            gaps: GapLedger::new(),
            failures: SegmentFailures::new().with_max(cfg.segment_fail_limit.max(1)),
            init_cache: InitCache::with_default_cap(),
            gate,
            limiter,
            cancel: CancelFlag::new(),
            work_dir: work_dir.into(),
            headers: Vec::new(),
            reorder: ReorderBuffer::new(),
            last_playlist_url: None,
            sent_init: None,
            cur_init_url: None,
            seg_init: std::collections::HashMap::new(),
            first_playlist: true,
            generation: 0,
            renumber_pending: false,
            last_warm_refresh_ms: 0,
            warm_task: None,
            last_stall_refresh_ms: 0,
            stall_refreshes: 0,
            last_progress_written: 0,
            written: 0,
            written_bytes: 0,
            tracker: None,
            seg_durations: std::collections::HashMap::new(),
            cfg,
            source,
            fetcher,
            writer,
        }
    }

    /// 从已写序号断点续录。
    pub fn resume_from(mut self, last_seq: Option<u64>, duration_secs: f64) -> Self {
        // 续录是接着上一片往后写，不能再「跳回直播边缘」——那会漏掉
        // `last_seq` 与边缘之间尚未下载的片。
        self.first_playlist = false;
        self.ordered.resume_from(last_seq, duration_secs);
        if let Some(seq) = last_seq {
            self.reorder.start_at(seq + 1);
        }
        self
    }

    /// 挂请求头（Referer 等）。
    pub fn with_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.headers = headers;
        self
    }

    /// 续录 part 继承上一 part 的 init URL。
    ///
    /// HLS 的 `EXT-X-MAP` 是「变化点」标签：清单滑窗不保证每份快照都重复它，
    /// 切分后的新 part 若首份清单恰好没带该标签，会把 init 全丢掉 → 新 part
    /// 没有 moov，归档合并直接判「缺 moov」并丢弃整组（表现为缺 P02/P03）。
    /// run 层记住并在新 runner 上注入即可兜住这种滑窗竞态。
    pub fn with_init_url(mut self, url: Option<String>) -> Self {
        self.cur_init_url = url;
        self
    }

    /// 当前生效的 init URL（run 层跨 part 继承用）。
    pub fn init_url(&self) -> Option<&str> {
        self.cur_init_url.as_deref()
    }

    /// 挂 run/part 追踪器以启用单文件切分（`docs/3-专题/18-分片落盘与转移.md` §3）。
    ///
    /// 每写完一片计入 tracker，达 `SplitLimits` 阈值即封口并返回
    /// [`SessionOutcome::SplitSealed`]。不调用此方法时行为与旧版完全一致。
    pub fn with_tracker(mut self, tracker: crate::run::RunTracker) -> Self {
        self.tracker = Some(tracker);
        self
    }

    /// 当前 part 序号（未挂 tracker 时恒为 0）。
    pub fn part_no(&self) -> u32 {
        self.tracker.as_ref().map(|t| t.part_no()).unwrap_or(0)
    }

    /// 本 part 最后写出的分片序号（无写出时为 `None`）。
    pub fn last_seq(&self) -> Option<u64> {
        self.ordered.last_written()
    }

    /// 取取消标志（外部停录用）。
    pub fn cancel_flag(&self) -> CancelFlag {
        self.cancel.clone()
    }

    /// 写盘进度。
    pub fn progress(&self) -> WriterProgress {
        self.writer.progress()
    }

    /// 写盘进度句柄（录制期间可从其它任务按秒快照）。
    pub fn progress_handle(&self) -> std::sync::Arc<crate::writer::ProgressCounters> {
        self.writer.progress_handle()
    }

    /// 缺口账本。
    pub fn gaps(&self) -> &GapLedger {
        &self.gaps
    }

    /// 已交出的分片数。
    pub fn written(&self) -> u64 {
        self.written
    }

    /// 会话配置。
    pub fn config(&self) -> &SessionConfig {
        &self.cfg
    }

    /// 真实录制轮次结算：L2 六类语义 → L1 三态 → 判停线。
    ///
    /// `into_outcome` 把本轮分片数/字节数带进 `Progress`，把三类失败带进
    /// `Retry{reason,after}`；随后由三态的 `is_progress` / `is_retry` 裁定
    /// 该刷写盘时钟还是该喂失败线。`RoundKind` 只在三态内部细分计数落点，
    /// 不再各自维护一套「算不算进展」的判定——那是 L1/L2 语义分叉的根源。
    fn settle_round(
        &mut self,
        kind: RoundKind,
        segments: u32,
        bytes: u64,
        now_ms: u64,
    ) -> StopVerdict {
        let outcome = kind.into_outcome(segments, bytes);
        let mut verdict = self.stops.observe_outcome(&outcome, kind, now_ms);
        if outcome.is_progress() {
            tracing::debug!(segments, bytes, "轮次结算：Progress（已刷写盘时钟）");
        } else if outcome.is_retry() {
            tracing::debug!(?kind, "轮次结算：Retry（失败计数已更新）");
        }

        // CDN 失败线：`PendingRetry` 是「有新片但一个都没下下来」的 DownloadFailed
        // 终判，才喂这条线。`Evicted`（尾片被逐出）走 skip_permanent 不经过
        // settle_round，天然不喂；`PlaylistSwapped`/`PlaylistSameUrl` 走清单线，也不喂。
        if kind == RoundKind::PendingRetry {
            match self.stops.observe_cdn_failure() {
                StopVerdict::RefreshPlaylist if !verdict.is_stop() => {
                    verdict = StopVerdict::RefreshPlaylist;
                }
                _ => {}
            }
        }
        verdict
    }

    /// 把 `settle_round` 的动作翻成「停录原因 / 待重拉」。
    ///
    /// `Stop` 直接停；`RefreshPlaylist` 记入 `need_refresh`，由主循环顶部
    /// **真的调用 `source.refresh()`** 重拉一次清单（不是打日志）。
    fn take_verdict(verdict: StopVerdict, need_refresh: &mut bool) -> Option<StopReason> {
        match verdict {
            StopVerdict::Stop(reason) => Some(reason),
            StopVerdict::RefreshPlaylist => {
                *need_refresh = true;
                None
            }
            StopVerdict::Continue => None,
        }
    }

    /// 跑完整条会话直到结束/判停/取消。
    ///
    /// `now_ms` 是开录墙钟。判停线全程用墙钟毫秒（不是 `Instant`）——「暂停两
    /// 小时再恢复」这种场景必须能判出超时。
    pub async fn run(&mut self, start_ms: i64) -> SessionOutcome {
        // `start_ms <= 0` 视为「现在」——判停线用墙钟，用 0 会立刻判 Stall
        let mut clock = if start_ms > 0 {
            start_ms as u64
        } else {
            now_ms().max(0) as u64
        };
        // 预取下一轮清单：本轮派发完立刻开始拉，省一个 RTT
        let mut prefetch: Option<tokio::task::JoinHandle<Result<FetchedPlaylist, IngestError>>> =
            None;
        // 上一轮 settle 给出 `RefreshPlaylist` 时置位：下一轮顶部真的重拉一次清单。
        let mut need_refresh = false;
        // 预热刷新按墙钟 30s 一次；基线取会话开始时刻，避免一启动就重解析。
        self.last_warm_refresh_ms = clock;
        // 跨拍存活的在飞下载任务：轮询**不再等它们**，每拍只非阻塞收割已完成的。
        //
        // 这是「清单节拍不被下载耗时拖住」的关键（对齐参考
        // `refs/StripchatRecorder` `fetch_loop`：1.2s 固定节拍拉清单 + report
        // 通道异步收结果）。旧实现 `join_next().await` 要等本轮 8 片全下完，
        // 实测一拍 8–19s，而 live 清单窗口只有 ~3 片（6s）——下载期间整段
        // 窗口滑过，每轮稳定丢 1–2 片，日志就是 `清单出现缺口`。
        let mut in_flight: JoinSet<JobReport> = JoinSet::new();
        // 已建任务但尚未收尾的 seq（在飞 + 等并发许可），防同一片跨拍重复派发。
        let mut queued: std::collections::HashSet<u64> = std::collections::HashSet::new();
        // 已建任务但没抢到并发许可，留到下一拍继续派发。
        let mut pending_jobs: std::collections::VecDeque<DownloadJob> =
            std::collections::VecDeque::new();

        loop {
            if self.cancel.is_cancelled() {
                return self.outcome_cancelled();
            }
            // 每拍以当前墙钟为准：清单/init 等 await 可能耗时，沿用上一拍时钟
            // 会把停滞窗口判短（参考实现同样每轮取一次 now）。
            clock = now_ms().max(0) as u64;
            if let Some(err) = self.writer.take_error() {
                tracing::error!(error = %err, "写线程报错，录制中止");
                return self.outcome_stopped(StopReason::Stall);
            }
            // 本拍有入队/缺口/换 URL 时跳过轮间 sleep，立刻追下一拍。
            let mut skip_sleep = false;

            // ---- 段 0：预热刷新（每 30s 后台重取清单 URL） ----
            // 对齐参考 `fetch_loop`：周期重取让在用 URL 的年龄有上界；只有拿到
            // **不同的** URL 才换。失败静默（debug），旧 URL 继续服役。
            if self.warm_task.as_ref().is_some_and(|h| h.is_finished()) {
                if let Some(handle) = self.warm_task.take() {
                    match handle.await {
                        Ok(PlaylistRefresh::Swapped(url)) if self.is_new_source_url(&url) => {
                            tracing::info!(url = %url, "预热刷新：清单 URL 已换新");
                            if let Some(handle) = prefetch.take() {
                                handle.abort();
                            }
                            self.apply_playlist_swap(&url, clock, false);
                        }
                        Ok(PlaylistRefresh::NotRecordable(status)) => {
                            tracing::warn!(%status, "预热刷新：流已不可录制，结束会话");
                            if let Some(out) = self
                                .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                                .await
                            {
                                return out;
                            }
                            return self.outcome_ended();
                        }
                        Ok(PlaylistRefresh::RoomChanged) => {
                            tracing::info!("预热刷新：主播已换场次，结束当前会话");
                            if let Some(out) = self
                                .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                                .await
                            {
                                return out;
                            }
                            return self.outcome_ended();
                        }
                        Ok(PlaylistRefresh::NoUrl(status)) => {
                            tracing::debug!(%status, "预热刷新：暂无可录制 URL");
                        }
                        Ok(PlaylistRefresh::Failed(e)) => {
                            tracing::debug!(%e, "预热刷新失败（旧 URL 继续服役）");
                        }
                        Ok(PlaylistRefresh::Swapped(_)) | Ok(PlaylistRefresh::Unsupported) => {}
                        Err(e) => tracing::debug!(%e, "预热刷新任务异常"),
                    }
                }
            }
            if self.warm_task.is_none()
                && clock.saturating_sub(self.last_warm_refresh_ms) >= WARM_REFRESH_INTERVAL_MS
            {
                self.last_warm_refresh_ms = clock;
                let src = self.source.clone();
                self.warm_task = Some(vigilrec_task::TaskSet::process_global().spawn(
                    "capture-warm-re-resolve",
                    async move { src.re_resolve().await },
                ));
            }

            // ---- 段 0：非阻塞收割已完成分片 ----
            // 只取「已经回来的」，没回来的继续飞——轮询节拍因此恒定，
            // 不会随下载耗时漂移，清单窗口不再整段滑过。
            let mut stats = HarvestStats::default();
            while let Some(joined) = in_flight.try_join_next() {
                let Ok(report) = joined else { continue };
                queued.remove(&report.seq);
                let one = self.handle_report(report);
                stats.progressed = stats.progressed.saturating_add(one.progressed);
                stats.bytes = stats.bytes.saturating_add(one.bytes);
                stats.cdn_failures = stats.cdn_failures.saturating_add(one.cdn_failures);
                stats.tail_waiting = stats.tail_waiting.saturating_add(one.tail_waiting);
                stats.cancelled |= one.cancelled;
            }
            if stats.cancelled {
                return self.outcome_cancelled();
            }
            // 同拍既有写盘又有个别失败时，按「有进展」结算——CDN 活着，不该被
            // 抖动期的零星失败推进判停线。
            if stats.progressed > 0 {
                if let Some(reason) = Self::take_verdict(
                    self.settle_round(RoundKind::Downloaded, stats.progressed, stats.bytes, clock),
                    &mut need_refresh,
                ) {
                    let _ = self.flush_ready(&[]);
                    return self.outcome_stopped(reason);
                }
            } else {
                // 对齐参考：没有「连续空轮 / 连续 pending」提前判死，只有
                // 「45s 没有任何分片写盘」这一条兜底线。
                if let StopVerdict::Stop(reason) = self.stops.check_idle(clock) {
                    let _ = self.flush_ready(&[]);
                    return self.outcome_stopped(reason);
                }
                // 每个普通失败喂一次连续 CDN 失败线；达阈值即响应式重解析。
                for _ in 0..stats.cdn_failures {
                    if self.stops.on_cdn_failure() {
                        need_refresh = true;
                    }
                }
                if stats.tail_waiting > 0 {
                    tracing::debug!(
                        count = stats.tail_waiting,
                        "尾片尚未发布，下轮重试（不喂 CDN 失败线）"
                    );
                }
            }

            // ---- 段 0：响应式重解析 ----
            // 参考实现：CDN 连续失败时重新解析播放地址；拿到**不同** URL 才算命中，
            // 同 URL 按刷新失败计数，不回退到「拿死 URL 做热循环」。
            if need_refresh {
                need_refresh = false;
                if let Some(handle) = prefetch.take() {
                    handle.abort();
                }
                self.stops.reset_cdn_failures();
                match self.source.re_resolve().await {
                    PlaylistRefresh::Swapped(url) if self.is_new_source_url(&url) => {
                        tracing::info!(url = %url, "重新解析到新清单 URL");
                        self.apply_playlist_swap(&url, clock, true);
                        continue;
                    }
                    PlaylistRefresh::Swapped(_) => {
                        tracing::warn!("重解析仍返回同一清单 URL，按刷新失败计数");
                        if self.stops.on_playlist_refresh_failure() {
                            let _ = self.flush_ready(&[]);
                            return self.outcome_stopped(StopReason::PlaylistErrors);
                        }
                    }
                    PlaylistRefresh::RoomChanged => {
                        tracing::info!("主播已换到新直播，结束当前场次");
                        if let Some(out) = self
                            .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                            .await
                        {
                            return out;
                        }
                        return self.outcome_ended();
                    }
                    PlaylistRefresh::NotRecordable(status) => {
                        tracing::warn!(%status, "流当前不可录制，结束会话");
                        if let Some(out) = self
                            .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                            .await
                        {
                            return out;
                        }
                        return self.outcome_ended();
                    }
                    PlaylistRefresh::NoUrl(status) => {
                        tracing::warn!(%status, "可录制但未返回播放地址");
                        if self.stops.on_playlist_refresh_failure() {
                            return self.outcome_stopped(StopReason::PlaylistErrors);
                        }
                    }
                    PlaylistRefresh::Failed(e) => {
                        tracing::warn!(%e, "重新解析清单 URL 失败");
                        if self.stops.on_playlist_refresh_failure() {
                            return self.outcome_stopped(StopReason::PlaylistErrors);
                        }
                    }
                    PlaylistRefresh::Unsupported => {}
                }
            }

            // ---- 段 1：轮询 ----
            let fetched = match prefetch.take() {
                Some(handle) => match handle.await {
                    Ok(r) => r,
                    Err(_) => self.source.fetch().await,
                },
                None => self.source.fetch().await,
            };

            let fetched = match fetched {
                Ok(f) => {
                    // 常规轮询才更新基线；重拉的比较在上面单独做。
                    self.last_playlist_url = Some(f.url.clone());
                    f
                }
                Err(e) if e.is_normal_end() => {
                    // 源已下播：把待派发/在飞分片全部收完、剩余连续前缀写完再收工。
                    // 直接返回会把拆解后仍在下载的最后几片整段丢掉。
                    tracing::info!(error = %e, "清单返回正常结束，等待在飞分片收尾");
                    if let Some(out) = self
                        .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                        .await
                    {
                        return out;
                    }
                    return self.outcome_ended();
                }
                Err(e) => {
                    tracing::warn!(error = %e, "清单拉取失败");
                    // 对齐参考：拉取失败先清零分片失败线，再走响应式重解析。
                    self.stops.reset_cdn_failures();
                    match self.source.re_resolve().await {
                        PlaylistRefresh::Swapped(url) if self.is_new_source_url(&url) => {
                            tracing::info!(url = %url, "清单拉取失败后重新解析到新 URL");
                            self.apply_playlist_swap(&url, clock, true);
                            continue;
                        }
                        PlaylistRefresh::Swapped(_)
                        | PlaylistRefresh::NoUrl(_)
                        | PlaylistRefresh::Failed(_)
                        | PlaylistRefresh::Unsupported => {
                            if self.stops.on_playlist_refresh_failure() {
                                return self.outcome_stopped(StopReason::PlaylistErrors);
                            }
                        }
                        PlaylistRefresh::RoomChanged => {
                            tracing::info!("主播已换到新直播，结束当前场次");
                            if let Some(out) = self
                                .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                                .await
                            {
                                return out;
                            }
                            return self.outcome_ended();
                        }
                        PlaylistRefresh::NotRecordable(status) => {
                            tracing::warn!(%status, "流已不可录制，结束会话");
                            if let Some(out) = self
                                .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                                .await
                            {
                                return out;
                            }
                            return self.outcome_ended();
                        }
                    }
                    if sleep_or_cancel(&self.cancel, self.cfg.poll_interval_ms).await {
                        return self.outcome_cancelled();
                    }
                    continue;
                }
            };

            // 换 URL 后若清单编号真的回退（源侧重基线），重置序号水位线；
            // 这里只在新清单最大 seq 小于当前水位线时动手，正常换 URL 不触发。
            if self.renumber_pending {
                self.renumber_pending = false;
                let first = fetched.playlist.segments.first().map(|s| s.seq);
                let last = fetched.playlist.segments.last().map(|s| s.seq);
                if let (Some(first), Some(last), Some(next)) =
                    (first, last, self.reorder.next_seq())
                {
                    if last < next {
                        tracing::info!(first, last, next, "清单编号回退，重置序号水位线");
                        self.generation = self.generation.wrapping_add(1);
                        self.reorder.rebaseline(first);
                        self.ordered.rebaseline(first);
                        queued.clear();
                        pending_jobs.clear();
                    }
                }
            }

            // 解析清单 → 缺口账本
            let all: Vec<u64> = fetched.playlist.segments.iter().map(|s| s.seq).collect();
            let report = self
                .gaps
                .observe(Some(fetched.playlist.media_sequence), &all);
            if report.has_gap() {
                tracing::warn!(gap = %report.render(), missing = report.missing, "清单出现缺口");
            }

            // 期望校准：清单里已消失、且不在飞/待派的序号永远不会再来。不顶掉
            // 的话水位线会死等它（尾片 404 滑出窗口是典型），后面所有片只进内存
            // 不写盘，最后 45s 判 Stall。
            let live: std::collections::HashSet<u64> = all.iter().copied().collect();
            let dropped = self
                .reorder
                .retain_expected(|seq| live.contains(&seq) || queued.contains(&seq));
            if dropped > 0 {
                tracing::debug!(dropped, "清单滑窗：顶掉已不会再到的期望序号");
            }

            // init 变更点按**整份清单**推进（含已处理过的条目），并立即后台预热。
            // 参考实现同样在扫描时更新 `cur_init_url` 并 spawn 预取，等任务真正
            // 写盘时缓存基本已就绪，不占轮询节拍。
            for seg in &fetched.playlist.segments {
                if let Some(init) = &seg.init {
                    self.cur_init_url = Some(init.clone());
                    self.fetcher.prefetch_init(init);
                }
            }

            // 首份非空清单只从直播边缘（最后一片）开始：窗口里的前几片是
            // **开录之前**就已经播完的内容。全量下载会让「正在录制」在头两秒
            // 跳到整窗大小、首个分片时长被拉长，也白白多写几 MB 回看。
            // 缺口账本仍用**整份清单**做首轮基线（见上面的 `gaps.observe`），
            // 所以跳过的前缀不会被误报成录制缺口；重排缓冲也会从首个真正
            // 入队的序号起步，不会死等前面那些片。
            let edge_skip = if self.first_playlist && !fetched.playlist.segments.is_empty() {
                self.first_playlist = false;
                let last = fetched.playlist.segments.last().map(|s| s.seq);
                if let Some(seq) = last {
                    tracing::info!(
                        skipped = fetched.playlist.segments.len().saturating_sub(1),
                        from_seq = seq,
                        "首轮清单：跳过已播回看窗口，从直播边缘开始"
                    );
                }
                last
            } else {
                None
            };

            let new_segments: Vec<HlsSegment> = fetched
                .playlist
                .segments
                .iter()
                .filter(|s| {
                    // 已在飞/等许可的片不能再建一次任务：它们还没写进 dedupe
                    // 水位线，下一拍清单里仍在窗口内，只靠 `should_write` 会重复派发。
                    edge_skip.is_none_or(|edge| s.seq >= edge)
                        && self.ordered.dedupe().should_write(s.seq)
                        && !queued.contains(&s.seq)
                })
                .cloned()
                .collect();

            // 只有「清单没新片 + 没有在飞/待派发」才算空闲拍。空闲不判死：
            // 每拍只查 45s 无写盘兜底线（对齐参考 fetch_loop）。
            if new_segments.is_empty() && pending_jobs.is_empty() && in_flight.is_empty() {
                if let StopVerdict::Stop(reason) = self.stops.check_idle(clock) {
                    let _ = self.flush_ready(&[]);
                    return self.outcome_stopped(reason);
                }
                if self.written != self.last_progress_written {
                    self.last_progress_written = self.written;
                    self.stall_refreshes = 0;
                }
                // ENDLIST 或长静默（>=20s）都先自救一次：重解析播放地址，
                // 确认是换 CDN / 换场次 / 真下播。参考 `hls_recovery.go`：
                // ENDLIST ≠ 立刻收工；每段最多 3 次刷新，失败后退回收尾。
                let end_list = fetched.playlist.end_list;
                if end_list && self.stall_refreshes >= MAX_STALL_REFRESHES {
                    tracing::info!("ENDLIST 后刷新次数用尽，确认直播结束");
                    let _ = self.flush_ready(&[]);
                    return self.outcome_ended();
                }
                let idle_ms = self.stops.idle_ms(clock);
                let want_refresh = end_list || idle_ms >= STALL_REFRESH_AFTER_MS;
                let throttle_ok =
                    clock.saturating_sub(self.last_stall_refresh_ms) >= STALL_REFRESH_INTERVAL_MS;
                if want_refresh && throttle_ok && self.stall_refreshes < MAX_STALL_REFRESHES {
                    self.last_stall_refresh_ms = clock;
                    self.stall_refreshes = self.stall_refreshes.saturating_add(1);
                    tracing::info!(
                        attempt = self.stall_refreshes,
                        idle_ms,
                        end_list,
                        "清单空闲/ENDLIST：重解析播放地址确认是否换源或换场"
                    );
                    match self.source.re_resolve().await {
                        PlaylistRefresh::Swapped(url) if self.is_new_source_url(&url) => {
                            tracing::info!(url = %url, "重新解析到新清单 URL，继续录制");
                            self.apply_playlist_swap(&url, clock, true);
                            continue;
                        }
                        PlaylistRefresh::RoomChanged => {
                            tracing::info!("确认主播已换场，结束当前场次");
                            return self.outcome_ended();
                        }
                        PlaylistRefresh::NotRecordable(status) => {
                            tracing::info!(%status, "确认直播已结束");
                            return self.outcome_ended();
                        }
                        PlaylistRefresh::Swapped(_)
                        | PlaylistRefresh::NoUrl(_)
                        | PlaylistRefresh::Failed(_)
                        | PlaylistRefresh::Unsupported => {}
                    }
                    // 刷不到新源：ENDLIST 已经是终态，没有等待意义，直接收尾；
                    // 普通静默则继续等下一拍/判死线，给 CDN 抖动留恢复窗口。
                    if end_list {
                        tracing::info!("ENDLIST 后无可用新源，收尾当前录制");
                        let _ = self.flush_ready(&[]);
                        return self.outcome_ended();
                    }
                }
                self.spawn_prefetch(&mut prefetch);
                if !skip_sleep && sleep_or_cancel(&self.cancel, self.cfg.poll_interval_ms).await {
                    return self.outcome_cancelled();
                }
                continue;
            }

            // ---- 段 2：下载 ----
            let playlist_last = fetched.playlist.segments.last().map(|s| s.seq);
            let mut jobs: Vec<DownloadJob> = Vec::new();
            for seg in &new_segments {
                let duration_secs = seg.duration_ms as f64 / 1000.0;
                if self.ordered.admit(seg.seq, duration_secs) == WriteDecision::Skip {
                    continue;
                }
                let mut job = DownloadJob::new(seg.seq, seg.url.clone(), seg.duration_ms);
                job.byte_range = seg
                    .byte_range
                    .map(|r| ByteRange::new(r.offset.unwrap_or(0), r.length));
                // 加密清单的密钥地址必须一路带到 fetcher，否则分片会以密文落盘
                // （解密后的时长、tfdt 全对不上，播放器直接黑屏）。
                job.key_spec = seg.key.clone();
                // BIGO 保护头是分片级属性，必须随任务带给 fetcher 还原。
                job.bigo_web_protection = seg.bigo_web_protection;
                // init / 尾片 / 世代都在入队时快照；跨拍收割后仍然准确。
                job.init_url = self.cur_init_url.clone();
                job.generation = self.generation;
                // 对齐参考：尾片是**整份清单的最后一条**，不是本拍最后一条新任务。
                job.is_tail = playlist_last == Some(seg.seq);
                jobs.push(job);
            }

            // 先声明本轮会到的序号，重排缓冲才能分清「还没到」和「不会来」
            let admitted: Vec<u64> = jobs.iter().map(|j| j.seq).collect();
            if self.reorder.next_seq().is_none() {
                if let Some(first) = admitted.first() {
                    self.reorder.start_at(*first);
                }
            }
            self.reorder.expect_all(&admitted);
            for seq in &admitted {
                queued.insert(*seq);
            }
            pending_jobs.extend(jobs);
            // 有入队或有缺口：不睡，立刻追下一拍（对齐参考 skip_sleep）。
            if !admitted.is_empty() || report.has_gap() {
                skip_sleep = true;
            }

            // ---- 段 2：非阻塞派发 ----
            // 抢到并发许可就飞，抢不到留到下一拍继续——**绝不能在这里 await
            // 许可**，否则又把轮询节拍拖死在下载上，回到 8–19s 一拍的老路。
            let mut still_pending: std::collections::VecDeque<DownloadJob> =
                std::collections::VecDeque::new();
            while let Some(job) = pending_jobs.pop_front() {
                let Some(permit) = self.gate.try_acquire() else {
                    still_pending.push_back(job);
                    // 许可已满：后面的也派不出去，整体留到下一拍
                    still_pending.extend(pending_jobs.drain(..));
                    break;
                };
                let fetcher = self.fetcher.clone();
                let limiter = self.limiter.clone();
                let cancel = self.cancel.clone();
                in_flight.spawn(async move {
                    let report = run_job(fetcher, job, limiter, cancel).await;
                    drop(permit);
                    report
                });
            }
            pending_jobs = still_pending;

            // ---- 段 3：保序写出 ----
            // 排空可写的连续前缀
            let durations: Vec<(u64, u64)> = fetched
                .playlist
                .segments
                .iter()
                .map(|s| (s.seq, s.duration_ms))
                .collect();
            if self.flush_ready(&durations) {
                // 达切分阈值：封口当前 part，交上层开新 part 续录。
                return self.outcome_split_sealed();
            }

            // ENDLIST 表示源不再发布新片，但**不等于立刻收工**（参考实现
            // `hls_recovery.go`：先确认是换 CDN、换场次还是真下播）。本拍已
            // 派发的片继续收；不预取死清单，下一拍空闲时走 ENDLIST 分支做一次
            // 真实 `re_resolve` 再决定换源继续还是收尾。
            //
            // 这里不能 `skip_sleep`：清单已是 ENDLIST 且分片仍在飞时，立即重进
            // 循环会在 current-thread runtime 上忙等，下载任务拿不到调度，
            // 表现就是永远收不齐（Stall）。
            if !fetched.playlist.end_list {
                self.spawn_prefetch(&mut prefetch);
            }
            // 有分片在飞时用短轮询：既不让当前线程空转（下载任务拿不到调度），
            // 也不能按 `poll_interval` 睡满——否则下载早就完成了，主循环还没
            // 收割/落盘，取消时就只能丢在飞片的成果。
            let sleep_ms = if in_flight.is_empty() {
                self.cfg.poll_interval_ms
            } else {
                ACTIVE_DOWNLOAD_POLL_MS
            };
            if !skip_sleep && sleep_or_cancel(&self.cancel, sleep_ms).await {
                return self.outcome_cancelled();
            }
        }
    }

    /// `re_resolve` 返回的 `url` 是否代表**真的换源**。
    ///
    /// 判据优先级：
    /// 1. 源提供 `current_url()`（master 基址）时，比它——这才是 `re_resolve`
    ///    解析所依据的地址。**不能用 `last_playlist_url`**：那个每轮 `fetch()`
    ///    之后会被写成选档后的**变体地址**（如 `/20/playlist`），与 master 基址
    ///    必然不同，否则每次 CDN 抖动都会被误判成「换到新清单」，陷入
    ///    fetch→失败→re_resolve(同一 master)→判为新 URL→再 fetch 的无限空转。
    /// 2. 源不提供时，回退到历史行为（与 `last_playlist_url` 比）。
    fn is_new_source_url(&self, url: &str) -> bool {
        match self.source.current_url() {
            Some(cur) => cur != url,
            None => self.last_playlist_url.as_deref() != Some(url),
        }
    }

    /// 落地一次「换清单 URL」。
    ///
    /// 对齐参考：换 URL 后缺口覆盖端点作废（新清单可能换基线），序号时间轴
    /// 重编号；响应式换 URL 还刷新一次停滞时钟（参考在拉取失败路径同样这么
    /// 做），预热换 URL 不算进展。
    fn apply_playlist_swap(&mut self, url: &str, clock: u64, reactive: bool) {
        self.source.set_url(url);
        self.last_playlist_url = Some(url.to_string());
        self.gaps.reset_coverage();
        self.ordered.renumber();
        self.renumber_pending = true;
        self.stops.on_playlist_swapped();
        if reactive {
            self.stops.on_written(clock);
        }
    }

    /// 收割一个任务回报，更新账本并给出本拍统计。
    fn handle_report(&mut self, report: JobReport) -> HarvestStats {
        let mut stats = HarvestStats::default();
        if report.generation != self.generation {
            tracing::debug!(
                seq = report.seq,
                report_gen = report.generation,
                current_gen = self.generation,
                "丢弃旧编号世代的分片回报"
            );
            return stats;
        }
        let seq = report.seq;
        let duration_ms = report.duration_ms;
        match report.outcome {
            SegmentOutcome::Downloaded { data, .. } => {
                if let Some((url, bytes)) = report.init {
                    match bytes {
                        Some(bytes) if is_init_segment(&bytes) => {
                            self.init_cache.put(url.clone(), bytes);
                            self.seg_init.insert(seq, Some(url));
                        }
                        Some(bytes) => {
                            // init 字节必须是 ISO BMFF；错误页/媒体片被当 init
                            // 写进片首会直接产出不可播的 part，比丢一片更糟。
                            tracing::warn!(
                                seq,
                                url = %url,
                                len = bytes.len(),
                                "init 段不是合法 ISO BMFF，按获取失败处理"
                            );
                            self.failures.record_failure(seq);
                            if self
                                .ordered
                                .skip_permanent(seq, duration_ms as f64 / 1000.0)
                            {
                                self.gaps.note_loss(1);
                            }
                            self.reorder.skip(seq);
                            stats.cdn_failures = stats.cdn_failures.saturating_add(1);
                            return stats;
                        }
                        None => {
                            // 没有 moov 的媒体片写不进去：按普通下载失败处理，
                            // 喂 CDN 失败线（参考 init 失败同样是 DownloadFailed）。
                            tracing::warn!(seq, url = %url, "init 段获取失败，分片按下载失败处理");
                            self.failures.record_failure(seq);
                            if self
                                .ordered
                                .skip_permanent(seq, duration_ms as f64 / 1000.0)
                            {
                                self.gaps.note_loss(1);
                            }
                            self.reorder.skip(seq);
                            stats.cdn_failures = stats.cdn_failures.saturating_add(1);
                            return stats;
                        }
                    }
                } else {
                    self.seg_init.insert(seq, None);
                }
                self.failures.record_success(seq);
                let bytes = data.len() as u64;
                // 记下分片自己的 EXTINF：写盘时按它累计切分时长。
                self.seg_durations.insert(seq, duration_ms);
                self.reorder.push(seq, data);
                stats.progressed = stats.progressed.saturating_add(1);
                stats.bytes = stats.bytes.saturating_add(bytes);
            }
            SegmentOutcome::Skipped {
                reason, evicted, ..
            } => {
                if evicted {
                    let attempt = self.failures.count(seq) + 1;
                    if report.is_tail && judge_tail_404(true, attempt) == TailVerdict::NotReadyYet {
                        // 尾片 404 只等发布，不喂 CDN 失败线（清单健康）。
                        self.failures.record_failure(seq);
                        tracing::debug!(seq, attempt, "尾片尚未发布，下轮重试");
                        stats.tail_waiting = stats.tail_waiting.saturating_add(1);
                        return stats;
                    }
                    // 终判逐出：立即记缺口，不喂 CDN 失败线（刷 URL 也没用）。
                    tracing::warn!(
                        seq,
                        reason = %reason,
                        tail = report.is_tail,
                        "分片被 CDN 逐出，记缺口继续"
                    );
                    self.failures.record_failure(seq);
                    if self
                        .ordered
                        .skip_permanent(seq, duration_ms as f64 / 1000.0)
                    {
                        self.gaps.note_loss(1);
                    }
                    self.reorder.skip(seq);
                    return stats;
                }
                if self.failures.record_failure(seq) {
                    // 永久失效：不写数据但占住时长，缺口记一笔，后续片才能继续
                    tracing::warn!(seq, reason = %reason, "分片永久失效，记缺口继续");
                    if self
                        .ordered
                        .skip_permanent(seq, duration_ms as f64 / 1000.0)
                    {
                        self.gaps.note_loss(1);
                    }
                    self.reorder.skip(seq);
                } else {
                    // 普通下载失败（非永久）：降级为 debug，避免 403/重试风暴刷屏。
                    tracing::debug!(seq, reason = %reason, tail = report.is_tail, "分片下载失败(可重试)");
                }
                stats.cdn_failures = stats.cdn_failures.saturating_add(1);
            }
            SegmentOutcome::Cancelled => stats.cancelled = true,
        }
        stats
    }

    /// 收尾：把还没派发的分片全部派出去、等它们落地，再写出剩余连续前缀。
    ///
    /// 正常结束（源下播/ENDLIST）时调用。**必须先派完 `pending_jobs`**——解耦后
    /// 下载不再阻塞轮询，并发许可紧张时会有分片停在待派发队列里，直接
    /// `return` 会把它们整段丢掉（旧实现靠 `acquire().await` 阻塞派完全部，
    /// 不存在这个队列）。
    ///
    /// 返回 `Some(outcome)` 表示封口（切分）或被取消；`None` 表示已正常收尾。
    async fn drain_in_flight(
        &mut self,
        in_flight: &mut JoinSet<JobReport>,
        queued: &mut std::collections::HashSet<u64>,
        pending_jobs: &mut std::collections::VecDeque<DownloadJob>,
    ) -> Option<SessionOutcome> {
        while let Some(job) = pending_jobs.pop_front() {
            let Some(permit) = self.gate.acquire().await else {
                break;
            };
            let fetcher = self.fetcher.clone();
            let limiter = self.limiter.clone();
            let cancel = self.cancel.clone();
            in_flight.spawn(async move {
                let report = run_job(fetcher, job, limiter, cancel).await;
                drop(permit);
                report
            });
        }
        while let Some(joined) = in_flight.join_next().await {
            let Ok(report) = joined else { continue };
            queued.remove(&report.seq);
            if self.handle_report(report).cancelled {
                return Some(self.outcome_cancelled());
            }
        }
        if self.flush_ready(&[]) {
            return Some(self.outcome_split_sealed());
        }
        None
    }

    /// 把重排缓冲里的连续前缀交给写线程。
    ///
    /// 写队列满时**把片退回缓冲并立刻停手**（§7.5「调用方本轮停」）——继续
    /// `try_send` 只会全部失败，把分片静默丢掉。
    ///
    /// 返回 `true` 表示挂着的 tracker 判定已达切分阈值，调用方应立刻封口
    /// 收尾（返回 [`SessionOutcome::SplitSealed`]）。
    fn flush_ready(&mut self, durations: &[(u64, u64)]) -> bool {
        // 先整体取出再逐片写：任一片卡住时要把**剩余所有片**原样退回，
        // 否则 `drain_ready` 已经推进水位线，队尾的片会被静默丢掉。
        let mut ready: std::collections::VecDeque<(u64, Vec<u8>)> =
            self.reorder.drain_ready().into();
        while let Some((seq, data)) = ready.pop_front() {
            // 分片自带的 init 世代：mid-stream `EXT-X-MAP` 变更时在正确位置
            // 重写一次 init（参考实现同样逐片 prepend 各自的 init）。
            let init_url = self.seg_init.get(&seq).cloned().flatten();
            if let Some(url) = init_url {
                if self.sent_init.as_deref() != Some(url.as_str()) {
                    let Some(bytes) = self.init_cache.get(&url) else {
                        // init 还没落地：把片和后续片一起退回，等下一拍（不丢数据）。
                        ready.push_front((seq, data));
                        self.reorder.requeue_batch(ready);
                        return false;
                    };
                    if !self.writer.try_send(Fragment::init(0, bytes.to_vec())) {
                        ready.push_front((seq, data));
                        self.reorder.requeue_batch(ready);
                        return false;
                    }
                    self.sent_init = Some(url);
                }
            }
            // 片首闸门：part 的第一份媒体决定整片可播性。坏片首（错误页、
            // 只有容器头、init 段误当媒体）不落盘，推水位线占住时长后等下一片
            // 作为新片首；不中断会话，也不给整组合并留下坏开头。
            if self.written == 0 && !part_head_playable(&data, self.sent_init.is_some()) {
                tracing::warn!(
                    seq,
                    bytes = data.len(),
                    kind = ?sniff_head(&data),
                    has_init = self.sent_init.is_some(),
                    "片首容器不可播，丢弃等待下一片作为新片首"
                );
                self.ordered.commit(seq);
                self.seg_durations.remove(&seq);
                self.gaps.note_loss(1);
                // 不喂 CDN 失败线：单片坏片首不该触发换源。若源持续给垃圾，
                // 「45s 没有分片写盘」的 idle 停录线会兜住，不会静默空转。
                continue;
            }
            // 优先用分片下载时记下的 EXTINF；清单兜底只覆盖「当拍就写完」的快路径。
            let duration_ms = self
                .seg_durations
                .get(&seq)
                .copied()
                .or_else(|| durations.iter().find(|(s, _)| *s == seq).map(|(_, d)| *d))
                .unwrap_or(0);
            let data_len = data.len() as u64;
            if !self
                .writer
                .try_send(Fragment::media(seq, duration_ms, data.clone()))
            {
                ready.push_front((seq, data));
                self.reorder.requeue_batch(ready);
                tracing::warn!(seq, "写队列已满，本轮停止写出");
                return false;
            }
            self.ordered.commit(seq);
            self.seg_durations.remove(&seq);
            self.written += 1;
            self.written_bytes += data_len;
            // 计入切分追踪：达阈值即请求封口（片上界不会超，因为一片写满后才判）。
            if let Some(t) = self.tracker.as_mut() {
                t.add_fragment(duration_ms as f64 / 1000.0, data_len);
                if t.should_split() {
                    tracing::info!(
                        part_no = t.part_no(),
                        duration = t.part_duration_sec(),
                        bytes = t.part_bytes(),
                        "达单文件切分阈值，封口当前 part"
                    );
                    return true;
                }
            }
        }
        false
    }

    fn spawn_prefetch(
        &self,
        slot: &mut Option<tokio::task::JoinHandle<Result<FetchedPlaylist, IngestError>>>,
    ) {
        let src = self.source.clone();
        *slot = Some(
            vigilrec_task::TaskSet::process_global()
                .spawn("capture-fetch", async move { src.fetch().await }),
        );
    }

    fn outcome_ended(&self) -> SessionOutcome {
        self.cleanup_work_files();
        SessionOutcome::Ended {
            fragments: self.written,
            bytes: self.written_bytes,
        }
    }

    fn outcome_cancelled(&self) -> SessionOutcome {
        self.cleanup_work_files();
        SessionOutcome::Cancelled {
            fragments: self.written,
            bytes: self.written_bytes,
        }
    }

    fn outcome_stopped(&self, reason: StopReason) -> SessionOutcome {
        self.cleanup_work_files();
        SessionOutcome::Stopped {
            reason,
            fragments: self.written,
            bytes: self.written_bytes,
        }
    }

    /// 达单文件切分阈值封口：交出本 part 的统计与最后写出的 seq。
    ///
    /// 与 `Ended/Stopped/Cancelled` 一样清掉 `work_dir` 临时分片——本 part 的媒体
    /// 已经全部交给写线程并在 `finish()` 时 flush 落盘，剩余 `seg-*.bin` 只是
    /// 尚未被帧内重排消费的中间态，可安全清掉。
    fn outcome_split_sealed(&self) -> SessionOutcome {
        self.cleanup_work_files();
        SessionOutcome::SplitSealed {
            fragments: self.written,
            bytes: self.written_bytes,
            last_seq: self.ordered.last_written().unwrap_or(0),
        }
    }

    /// 清掉本轮会话在 `work_dir` 里留下的分片临时文件。
    ///
    /// 正常路径上每片下载完就 `remove_file` 了，但**取消与判停是从循环中间直接
    /// `return` 的**——那一刻 `JoinSet` 里可能还有没落地的下载任务，它们写下的
    /// `seg-*.bin` / `*.part` 再没人管。不清就会在 staging 里越积越多，直到
    /// 磁盘生命周期扫描把它们当成「未知残留」清掉为止（那可能是几小时后）。
    ///
    /// 只删本模块自己命名的两类前缀，绝不动同目录下的媒体与 `.idx`。
    fn cleanup_work_files(&self) {
        let removed = cleanup_work_dir(&self.work_dir);
        if removed > 0 {
            tracing::debug!(removed, dir = %self.work_dir.display(), "已清理分片临时文件");
        }
    }

    /// 收尾写线程，返回最终摘要。
    pub fn finish(self) -> Option<crate::writer::WriteSummary> {
        self.writer.finish()
    }
}

/// 由配置构造写盘配置。
pub fn writer_config(cfg: &SessionConfig, media_path: impl Into<PathBuf>) -> WriterConfig {
    let mut wc = WriterConfig::new(media_path).with_queue_cap(cfg.write_queue);
    if !cfg.patch_tfdt {
        wc = wc.without_tfdt_patch();
    }
    wc
}

/// 分片临时文件的两个前缀（`seg-` 普通分片、`init-` fMP4 初始化段）。
pub const SEGMENT_TMP_PREFIX: &str = "seg-";
/// init 段临时文件前缀。
pub const INIT_TMP_PREFIX: &str = "init-";

/// 清掉 `work_dir` 里本模块命名的临时分片文件，返回删除个数。
///
/// **只认这两个前缀**：`work_dir` 就是会话目录，同目录里还有 `<stem>.mp4` 与
/// `<stem>.idx` 正在被写线程持有，按扩展名或「整目录清空」都会把录制本身删掉。
pub fn cleanup_work_dir(work_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(work_dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(SEGMENT_TMP_PREFIX) && !name.starts_with(INIT_TMP_PREFIX) {
            continue;
        }
        if entry.path().is_file() && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
fn hash_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// 把清单里的分片转成待下载任务（纯函数，便于单测）。
pub fn plan_jobs(playlist: &MediaPlaylist, already_written: Option<u64>) -> Vec<DownloadJob> {
    let last_seq = playlist.segments.last().map(|s| s.seq);
    let mut cur_init: Option<String> = None;
    playlist
        .segments
        .iter()
        .filter(|s| already_written.map(|w| s.seq > w).unwrap_or(true))
        .map(|s| {
            if let Some(init) = &s.init {
                cur_init = Some(init.clone());
            }
            let mut job = DownloadJob::new(s.seq, s.url.clone(), s.duration_ms);
            job.byte_range = s
                .byte_range
                .map(|r| ByteRange::new(r.offset.unwrap_or(0), r.length));
            job.is_tail = last_seq == Some(s.seq);
            job.key_spec = s.key.clone();
            job.bigo_web_protection = s.bigo_web_protection;
            job.init_url = cur_init.clone();
            job
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use vigilrec_media::m3u8::parse_media_playlist;

    const BASE: &str = "https://cdn.example.com/hls/";

    fn playlist(text: &str) -> MediaPlaylist {
        parse_media_playlist(text, BASE, None).unwrap()
    }

    /// 合法最小 TS 片首：0/188/376 三处 `0x47`，尾部补零到指定长度。
    ///
    /// 片首闸门会拒掉非 TS/MP4 或只有容器头的假数据，测试分片必须结构合法，
    /// 否则一片也写不出来。长度下限 377 由第三个同步字节决定。
    fn ts_payload(len: usize) -> Vec<u8> {
        let mut v = vec![0u8; len.max(377)];
        v[0] = 0x47;
        v[188] = 0x47;
        v[376] = 0x47;
        v
    }

    #[test]
    fn part_head_gate_blocks_garbage_but_keeps_real_heads() {
        fn ts() -> Vec<u8> {
            let mut v = vec![0u8; 576];
            v[0] = 0x47;
            v[188] = 0x47;
            v[376] = 0x47;
            v
        }
        fn mp4(boxes: &[(&[u8; 4], usize)]) -> Vec<u8> {
            let mut v = Vec::new();
            for (ty, payload) in boxes {
                v.extend_from_slice(&((8 + payload) as u32).to_be_bytes());
                v.extend_from_slice(*ty);
                v.extend(std::iter::repeat_n(0u8, *payload));
            }
            v
        }

        // 无 init 的经典 TS 合法；带 ID3 前导也不能误杀。
        let ts_bytes = ts();
        assert!(part_head_playable(&ts_bytes, false));
        let mut id3_ts = b"\x49\x44\x33\x04\x00\x00\x00\x00\x00\x00\x0a".to_vec();
        id3_ts.extend_from_slice(&ts_bytes);
        assert!(part_head_playable(&id3_ts, false));
        // 有 init 时 TS 不属于本 part 的容器。
        assert!(!part_head_playable(&ts_bytes, true));
        // sidx/emsg 打头的 fMP4 媒体片仍应放行。
        assert!(part_head_playable(
            &mp4(&[(b"styp", 4), (b"sidx", 4), (b"moof", 8)]),
            true
        ));
        // 只有 init/moov 的「空媒体片」不能当片首。
        assert!(!part_head_playable(
            &mp4(&[(b"ftyp", 4), (b"moov", 8)]),
            true
        ));
        // 错误页 / 未知容器 / HLS 里混进 FLV 一律拒绝。
        assert!(!part_head_playable(b"<html>502 bad gateway</html>", false));
        assert!(!part_head_playable(b"FLV\x01\x05\x00\x00\x00\x09", false));
    }

    #[test]
    fn part_head_gate_rejects_bad_first_fragments() {
        fn ts() -> Vec<u8> {
            let mut v = vec![0u8; 576];
            v[0] = 0x47;
            v[188] = 0x47;
            v[376] = 0x47;
            v
        }
        assert!(part_head_playable(&ts(), false));
        assert!(!part_head_playable(&ts(), true));
    }

    const THREE: &str = "#EXTM3U\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:100\n\
#EXTINF:2.0,\n\
seg_100.ts\n\
#EXTINF:2.0,\n\
seg_101.ts\n\
#EXTINF:2.0,\n\
seg_102.ts\n";

    #[test]
    fn session_config_round_limits_default_to_stopline_constants() {
        let c = SessionConfig::default();
        assert_eq!(c.empty_round_limit, MAX_EMPTY_PLAYLISTS);
        assert_eq!(c.pending_limit, MAX_CONSECUTIVE_PENDING_RETRIES);
        assert_eq!(c.segment_fail_limit, MAX_SEGMENT_FAILURES);
        assert_eq!(c.stall_err_divisor, STALL_ERR_DIVISOR);
    }

    #[test]
    fn reorder_releases_in_sequence() {
        let mut buf = ReorderBuffer::new();
        buf.start_at(100);
        buf.expect_all(&[100, 101, 102]);
        buf.push(102, b"c".to_vec());
        buf.push(101, b"b".to_vec());
        assert!(buf.drain_ready().is_empty(), "前一片没到，不该写出任何东西");
        buf.push(100, b"a".to_vec());
        let out = buf.drain_ready();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], (100, b"a".to_vec()));
        assert_eq!(out[2], (102, b"c".to_vec()));
        assert_eq!(buf.next_seq(), Some(103));
    }

    #[test]
    fn reorder_drops_old_segments() {
        let mut buf = ReorderBuffer::new();
        buf.push(10, b"x".to_vec());
        let _ = buf.drain_ready();
        buf.push(9, b"old".to_vec());
        assert!(buf.drain_ready().is_empty(), "回退的旧片必须丢弃");
        assert_eq!(buf.waiting(), 0);
        assert_eq!(buf.dropped_old(), 1);
    }

    #[test]
    fn reorder_skip_unblocks_watermark() {
        let mut buf = ReorderBuffer::new();
        buf.expect_all(&[5, 6, 7]);
        buf.push(5, b"a".to_vec());
        buf.push(7, b"c".to_vec());
        buf.skip(6);
        let out = buf.drain_ready();
        assert_eq!(out.len(), 2, "跳过 6 后 7 应该能写出");
        assert_eq!(out[1].0, 7);
    }

    #[test]
    fn reorder_skip_jump_advances() {
        let mut buf = ReorderBuffer::new();
        buf.push(20, b"a".to_vec());
        let _ = buf.drain_ready();
        assert_eq!(buf.next_seq(), Some(21));
        // 21..25 源上都不存在：不声明就不会被等，drain 直接推过 25
        buf.skip(25);
        assert!(buf.drain_ready().is_empty());
        assert_eq!(buf.next_seq(), Some(26));
    }

    #[test]
    fn reorder_waits_for_expected_segment() {
        let mut buf = ReorderBuffer::new();
        buf.expect_all(&[1, 2]);
        buf.push(1, b"a".to_vec());
        assert_eq!(buf.drain_ready().len(), 1);
        // 2 已声明会到 → 必须等，不能跳
        assert_eq!(buf.next_seq(), Some(2));
        assert!(buf.drain_ready().is_empty());
        buf.push(2, b"b".to_vec());
        assert_eq!(buf.drain_ready().len(), 1);
    }

    #[test]
    fn reorder_empty_does_not_spin() {
        let mut buf = ReorderBuffer::new();
        buf.start_at(0);
        // 没有任何 ready/expected/skipped：必须立刻返回，不能一路推到 u64::MAX
        assert!(buf.drain_ready().is_empty());
        assert_eq!(buf.next_seq(), Some(0));
    }

    #[test]
    fn reorder_skip_below_watermark_is_noop() {
        let mut buf = ReorderBuffer::new();
        buf.start_at(100);
        buf.skip(50);
        assert_eq!(buf.next_seq(), Some(100));
    }

    #[test]
    fn reorder_requeue_rewinds_watermark() {
        let mut buf = ReorderBuffer::new();
        buf.push(1, b"a".to_vec());
        let out = buf.drain_ready();
        assert_eq!(out.len(), 1);
        let (seq, data) = out.into_iter().next().unwrap();
        buf.requeue(seq, data);
        assert_eq!(buf.next_seq(), Some(1));
        assert_eq!(buf.drain_ready().len(), 1);
    }

    #[test]
    fn reorder_start_at_resumes() {
        let mut buf = ReorderBuffer::new();
        buf.start_at(500);
        buf.push(499, b"old".to_vec());
        assert!(buf.drain_ready().is_empty());
        buf.push(500, b"new".to_vec());
        assert_eq!(buf.drain_ready().len(), 1);
    }

    #[test]
    fn plan_jobs_marks_tail_and_filters_written() {
        let p = playlist(THREE);
        let jobs = plan_jobs(&p, Some(100));
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].seq, 101);
        assert!(!jobs[0].is_tail);
        assert!(jobs[1].is_tail, "最后一片必须标尾片");
    }

    #[test]
    fn plan_jobs_carries_byte_range() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n\
#EXT-X-BYTERANGE:1024@0\nseg.ts\n";
        let p = playlist(text);
        let jobs = plan_jobs(&p, None);
        let r = jobs[0].byte_range.as_ref().unwrap();
        assert_eq!(r.offset, 0);
        assert_eq!(r.length, 1024);
    }

    #[test]
    fn job_duration_and_request() {
        let job = DownloadJob::new(7, "https://x/y.ts", 1500);
        assert!((job.duration_secs() - 1.5).abs() < 1e-9);
        let req = job.to_request(&[("Referer".into(), "r".into())]);
        assert_eq!(req.seq, 7);
        assert_eq!(req.headers.len(), 1);
    }

    #[test]
    fn session_config_defaults_match_doc() {
        let c = SessionConfig::default();
        assert_eq!(c.seg_job_permits, SEG_JOB_PERMITS);
        assert_eq!(c.write_queue, WRITE_QUEUE_CAP);
        assert_eq!(c.clone().with_permits(0).seg_job_permits, 1, "并发下限是 1");
        assert!(!c.without_tfdt_patch().patch_tfdt);
    }

    #[test]
    fn writer_config_honours_session_settings() {
        let c = SessionConfig::new().without_tfdt_patch();
        let wc = writer_config(&c, "/tmp/x.mp4");
        assert!(!wc.patch_tfdt);
        assert_eq!(wc.queue_cap, WRITE_QUEUE_CAP);
        assert!(SessionConfig::new().patch_tfdt);
    }

    #[test]
    fn outcome_accessors() {
        let o = SessionOutcome::Ended {
            fragments: 3,
            bytes: 99,
        };
        assert_eq!(o.bytes(), 99);
        assert_eq!(o.fragments(), 3);
        assert!(o.is_ended());
        let s = SessionOutcome::Stopped {
            reason: StopReason::Stall,
            fragments: 0,
            bytes: 0,
        };
        assert!(!s.is_ended());
        assert!(!s.is_cancelled());
        let c = SessionOutcome::Cancelled {
            fragments: 1,
            bytes: 2,
        };
        assert!(c.is_cancelled());
    }

    #[test]
    fn gap_ledger_reads_media_sequence() {
        let p = playlist(THREE);
        assert_eq!(p.media_sequence, 100);
    }

    // ---- 端到端：假源 + 假取回器 ----

    struct FakeSource {
        rounds: Mutex<Vec<Result<FetchedPlaylist, IngestError>>>,
    }

    #[async_trait]
    impl PlaylistSource for FakeSource {
        async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
            let mut g = self.rounds.lock().unwrap();
            if g.is_empty() {
                return Err(IngestError::Ended);
            }
            g.remove(0)
        }
    }

    struct FakeFetcher {
        payload: Vec<u8>,
    }

    #[async_trait]
    impl SegmentFetcher for FakeFetcher {
        async fn fetch(
            &self,
            _job: &DownloadJob,
            _limiter: &DownloadRateLimiter,
            _cancel: &CancelFlag,
        ) -> SegmentOutcome {
            SegmentOutcome::Downloaded {
                bytes: self.payload.len() as u64,
                attempts: 1,
                data: self.payload.clone(),
            }
        }
    }

    fn runner(
        dir: &Path,
        rounds: Vec<Result<FetchedPlaylist, IngestError>>,
        payload: &[u8],
    ) -> SessionRunner {
        let media = dir.join("out.mp4");
        let writer = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        SessionRunner::new(
            SessionConfig::default().with_permits(2),
            Arc::new(FakeSource {
                rounds: Mutex::new(rounds),
            }),
            Arc::new(FakeFetcher {
                payload: payload.to_vec(),
            }),
            writer,
            work,
            0,
        )
    }

    /// 尾片 404 滑出窗口后，期望集合必须能顶掉它，后续分片才能继续写出。
    ///
    /// 复现：seq 0 声明会到但实际没来（404 且已滑出清单），seq 1 已到内存；
    /// 不校准的话 `drain_ready` 会在 0 处 break，1 永远写不出去，45s 后 Stall。
    #[test]
    fn retain_expected_drops_vanished_seq_and_unblocks_later_segments() {
        let mut r = ReorderBuffer::new();
        r.start_at(0);
        r.expect_all(&[0, 1, 2]);
        r.push(1, vec![0xA1]);
        // 本拍清单只剩 1、2，0 已滑出且不在飞/待派
        let dropped = r.retain_expected(|seq| seq == 1 || seq == 2);
        assert_eq!(dropped, 1, "只顶掉不会再到的 0");
        assert_eq!(
            r.drain_ready(),
            vec![(1, vec![0xA1])],
            "顶掉 0 后，1 必须立刻可写"
        );
    }

    #[test]
    fn reorder_rebaseline_drops_old_numbering() {
        let mut r = ReorderBuffer::new();
        r.start_at(500);
        r.expect_all(&[500, 501]);
        r.push(499, vec![0x01]);
        // 源重编号回退到 0：旧期望/旧片全部作废，从 0 起重新排空。
        r.rebaseline(0);
        assert_eq!(r.next_seq(), Some(0));
        r.expect(0);
        r.push(0, vec![0xAA]);
        assert_eq!(r.drain_ready(), vec![(0, vec![0xAA])]);
    }

    #[tokio::test]
    async fn sleep_is_interrupted_by_cancel() {
        use std::time::Instant;
        let cancel = CancelFlag::new();
        let hit = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            hit.cancel();
        });
        let started = Instant::now();
        assert!(sleep_or_cancel(&cancel, 10_000).await, "应被取消唤醒");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "关闭不应等满轮询节拍"
        );
    }

    #[test]
    fn plan_jobs_carries_init_snapshot() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\nseg_0.m4s\n#EXTINF:2.0,\nseg_1.m4s\n";
        let p = playlist(text);
        let jobs = plan_jobs(&p, None);
        assert_eq!(
            jobs[0].init_url.as_deref(),
            Some("https://cdn.example.com/hls/init.mp4")
        );
        assert_eq!(
            jobs[1].init_url.as_deref(),
            Some("https://cdn.example.com/hls/init.mp4"),
            "后续分片沿用最近一次 EXT-X-MAP"
        );
        assert!(jobs[1].is_tail);
        assert!(!jobs[0].is_tail);
    }

    #[tokio::test]
    async fn session_writes_segments_in_order_then_ends() {
        let dir = tempfile::tempdir().unwrap();
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXT-X-ENDLIST\n";
        // 首轮只有一片（直播边缘即起点），第二轮再追加一片，验证跨轮顺序写。
        let first = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n";
        let payload = ts_payload(400);
        let mut r = runner(
            dir.path(),
            vec![
                Ok(FetchedPlaylist::new(
                    "https://cdn.example.com/hls/index.m3u8",
                    playlist(first),
                )),
                Ok(FetchedPlaylist::new(
                    "https://cdn.example.com/hls/index.m3u8",
                    playlist(text),
                )),
            ],
            &payload,
        );
        let outcome = r.run(0).await;
        assert!(outcome.is_ended(), "应正常结束：{outcome:?}");
        assert_eq!(outcome.fragments(), 2);
        assert_eq!(outcome.bytes(), 800);
        let summary = r.finish().unwrap();
        assert_eq!(summary.bytes, 800);
        assert_eq!(summary.fragments, 2);
    }

    #[tokio::test]
    async fn session_seals_part_when_size_threshold_reached() {
        // 每片 400 字节；阈值 700 字节 → 写出第 2 片后（累计 800）即封口。
        // 清单给 3 片但阈值在第 2 片后触发，故 outcome 应为 SplitSealed，
        // 且 last_seq 指向第 2 片（seq=1），fragments=2、bytes=800。
        let dir = tempfile::tempdir().unwrap();
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXTINF:2.0,\nseg_2.ts\n";
        let first = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n";
        let media = dir.path().join("out.mp4");
        let writer = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let tracker = crate::run::RunTracker::new(
            1,
            0,
            crate::run::SplitLimits {
                max_duration_sec: 0.0,
                max_size_bytes: 700,
            },
        );
        let mut r = SessionRunner::new(
            SessionConfig::default().with_permits(2),
            Arc::new(FakeSource {
                rounds: Mutex::new(vec![
                    Ok(FetchedPlaylist::new(
                        "https://cdn.example.com/hls/index.m3u8",
                        playlist(first),
                    )),
                    Ok(FetchedPlaylist::new(
                        "https://cdn.example.com/hls/index.m3u8",
                        playlist(text),
                    )),
                ]),
            }),
            Arc::new(FakeFetcher {
                payload: ts_payload(400),
            }),
            writer,
            work,
            0,
        )
        .with_tracker(tracker);
        let outcome = r.run(0).await;
        match &outcome {
            crate::SessionOutcome::SplitSealed {
                fragments,
                bytes,
                last_seq,
            } => {
                assert_eq!(*fragments, 2, "应在第 2 片后封口");
                assert_eq!(*bytes, 800);
                assert_eq!(*last_seq, 1, "last_seq 应为第 2 片的序号");
            }
            other => panic!("应因达阈值封口：{other:?}"),
        }
        // 封口后 finish 应把已写分片落盘。
        let summary = r.finish().unwrap();
        assert_eq!(summary.fragments, 2);
    }

    #[tokio::test]
    async fn session_no_split_when_threshold_not_reached() {
        // 阈值远超实际数据 → 不封口，正常按 ENDLIST 结束（行为与旧版一致）。
        let dir = tempfile::tempdir().unwrap();
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXT-X-ENDLIST\n";
        let first = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n";
        let media = dir.path().join("out.mp4");
        let writer = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let tracker = crate::run::RunTracker::new(
            1,
            0,
            crate::run::SplitLimits {
                max_duration_sec: 0.0,
                max_size_bytes: 1_000_000,
            },
        );
        let mut r = SessionRunner::new(
            SessionConfig::default().with_permits(2),
            Arc::new(FakeSource {
                rounds: Mutex::new(vec![
                    Ok(FetchedPlaylist::new(
                        "https://cdn.example.com/hls/index.m3u8",
                        playlist(first),
                    )),
                    Ok(FetchedPlaylist::new(
                        "https://cdn.example.com/hls/index.m3u8",
                        playlist(text),
                    )),
                ]),
            }),
            Arc::new(FakeFetcher {
                payload: ts_payload(400),
            }),
            writer,
            work,
            0,
        )
        .with_tracker(tracker);
        let outcome = r.run(0).await;
        assert!(outcome.is_ended(), "未达阈值应正常结束：{outcome:?}");
        assert_eq!(outcome.fragments(), 2);
    }

    /// 首份清单只从直播边缘起录：窗口里的前三片是开录前已播完的回看，
    /// 不能一开录就先写出几十秒旧内容。
    #[tokio::test]
    async fn first_playlist_starts_at_live_edge() {
        let dir = tempfile::tempdir().unwrap();
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXTINF:2.0,\nseg_2.ts\n#EXT-X-ENDLIST\n";
        let mut r = runner(
            dir.path(),
            vec![Ok(FetchedPlaylist::new(
                "https://cdn.example.com/hls/index.m3u8",
                playlist(text),
            ))],
            &ts_payload(400),
        );
        let outcome = r.run(0).await;
        assert_eq!(
            outcome.fragments(),
            1,
            "首轮应只从最后一片（seq=2）开始：{outcome:?}"
        );
        let summary = r.finish().unwrap();
        assert_eq!(summary.fragments, 1, "落盘分片数必须与下载数一致");
    }

    /// 续录不能套用「跳边缘」：那是同一场里接着 `last_seq` 往后写，
    /// 跳边缘会漏掉中间尚未下载的片。
    #[tokio::test]
    async fn resumed_part_does_not_skip_to_live_edge() {
        let dir = tempfile::tempdir().unwrap();
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXTINF:2.0,\nseg_2.ts\n#EXT-X-ENDLIST\n";
        let mut r = runner(
            dir.path(),
            vec![Ok(FetchedPlaylist::new(
                "https://cdn.example.com/hls/index.m3u8",
                playlist(text),
            ))],
            &ts_payload(400),
        )
        .resume_from(Some(0), 0.0);
        let outcome = r.run(0).await;
        assert_eq!(
            outcome.fragments(),
            2,
            "续录应从 last_seq 之后继续（seq=1、2）：{outcome:?}"
        );
    }

    #[tokio::test]
    async fn session_stops_when_nothing_written_for_stall_window() {
        let dir = tempfile::tempdir().unwrap();
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n";
        let first = Ok(FetchedPlaylist::new(
            "https://cdn.example.com/hls/index.m3u8",
            playlist(text),
        ));
        let more = Ok(FetchedPlaylist::new(
            "https://cdn.example.com/hls/index.m3u8",
            playlist(text),
        ));
        let mut rounds = vec![first];
        for _ in 0..12 {
            rounds.push(more.clone());
        }
        let writer = SessionWriter::spawn(
            WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch(),
        )
        .unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        // 对齐参考：没有「连续空轮」提前判死，只有 45s 无写盘；测试把窗口压小。
        let cfg = SessionConfig {
            stall_timeout_ms: 100,
            ..Default::default()
        }
        .with_permits(2);
        let mut r = SessionRunner::new(
            cfg,
            Arc::new(FakeSource {
                rounds: Mutex::new(rounds),
            }),
            Arc::new(FakeFetcher {
                payload: ts_payload(400),
            }),
            writer,
            work,
            0,
        );
        match r.run(0).await {
            SessionOutcome::Stopped { reason, .. } => {
                assert_eq!(reason, StopReason::Stall);
            }
            other => panic!("应判停而非 {other:?}"),
        }
    }

    #[tokio::test]
    async fn session_ends_when_source_signals_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = runner(dir.path(), vec![Err(IngestError::Ended)], b"x");
        assert!(r.run(0).await.is_ended());
    }

    /// C-3：CDN 连续失败给出的刷新动作必须驱动一次真实的**重新解析**，
    /// 拿到新 URL 后下一拍拉新清单；而不是只打日志。
    #[tokio::test]
    async fn cdn_failures_trigger_real_re_resolve() {
        struct RefreshProbe {
            re_resolves: AtomicUsize,
            media: MediaPlaylist,
            swapped: std::sync::atomic::AtomicBool,
        }

        #[async_trait]
        impl PlaylistSource for RefreshProbe {
            async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
                if self.swapped.load(Ordering::SeqCst) {
                    return Err(IngestError::Ended);
                }
                Ok(FetchedPlaylist::new(
                    "https://cdn.example.com/hls/index.m3u8",
                    self.media.clone(),
                ))
            }

            async fn re_resolve(&self) -> PlaylistRefresh {
                self.re_resolves.fetch_add(1, Ordering::SeqCst);
                self.swapped.store(true, Ordering::SeqCst);
                PlaylistRefresh::Swapped("https://cdn2.example.com/hls/index.m3u8".to_string())
            }
        }

        struct FailFetcher;

        #[async_trait]
        impl SegmentFetcher for FailFetcher {
            async fn fetch(
                &self,
                _job: &DownloadJob,
                _limiter: &DownloadRateLimiter,
                _cancel: &CancelFlag,
            ) -> SegmentOutcome {
                SegmentOutcome::Skipped {
                    reason: "cdn 503".into(),
                    attempts: 3,
                    evicted: false,
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXTINF:2.0,\nseg_2.ts\n";
        let src = Arc::new(RefreshProbe {
            re_resolves: AtomicUsize::new(0),
            media: playlist(text),
            swapped: std::sync::atomic::AtomicBool::new(false),
        });
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let writer = SessionWriter::spawn(
            WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch(),
        )
        .unwrap();
        let mut r = SessionRunner::new(
            SessionConfig::default().with_permits(3),
            src.clone(),
            Arc::new(FailFetcher),
            writer,
            work,
            0,
        );

        let outcome = r.run(0).await;
        assert!(
            outcome.is_ended(),
            "换 URL 后清单结束应正常收尾：{outcome:?}"
        );
        assert!(
            src.re_resolves.load(Ordering::SeqCst) >= 1,
            "CDN 连续失败必须真的调用一次 source.re_resolve()"
        );
    }

    /// ENDLIST 不等于结束：同一场次换源后继续录，直到确认场次结束。
    ///
    /// 对齐参考 `hls_recovery.go`：带 ENDLIST 的空闲拍先 `re_resolve`，
    /// 拿到新 URL 就换源继续；只有 `RoomChanged`（主播换了一场）才收尾。
    #[tokio::test]
    async fn endlist_swap_continues_then_ends_on_room_changed() {
        struct EndlistProbe {
            swapped: std::sync::atomic::AtomicBool,
            post_swap: AtomicUsize,
            re_resolves: AtomicUsize,
        }

        #[async_trait]
        impl PlaylistSource for EndlistProbe {
            async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
                if !self.swapped.load(Ordering::SeqCst) {
                    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXT-X-ENDLIST\n";
                    return Ok(FetchedPlaylist::new(
                        "https://cdn.example.com/hls/a.m3u8",
                        playlist(text),
                    ));
                }
                let n = self.post_swap.fetch_add(1, Ordering::SeqCst);
                let text = if n == 0 {
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n"
                } else {
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXT-X-ENDLIST\n"
                };
                Ok(FetchedPlaylist::new(
                    "https://cdn.example.com/hls/c.m3u8",
                    playlist(text),
                ))
            }

            async fn re_resolve(&self) -> PlaylistRefresh {
                self.re_resolves.fetch_add(1, Ordering::SeqCst);
                if !self.swapped.swap(true, Ordering::SeqCst) {
                    PlaylistRefresh::Swapped("https://cdn.example.com/hls/c.m3u8".to_string())
                } else {
                    PlaylistRefresh::RoomChanged
                }
            }

            fn set_url(&self, _url: &str) -> bool {
                true
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let src = Arc::new(EndlistProbe {
            swapped: std::sync::atomic::AtomicBool::new(false),
            post_swap: AtomicUsize::new(0),
            re_resolves: AtomicUsize::new(0),
        });
        let writer = SessionWriter::spawn(
            WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch(),
        )
        .unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let mut r = SessionRunner::new(
            SessionConfig::default().with_permits(2),
            src.clone(),
            Arc::new(FakeFetcher {
                payload: ts_payload(400),
            }),
            writer,
            work,
            0,
        );

        let outcome = r.run(0).await;
        let fragments = match outcome {
            SessionOutcome::Ended { fragments, .. } => fragments,
            other => panic!("换源续录后确认换场应正常收尾：{other:?}"),
        };
        assert!(
            fragments > 0,
            "换源后应继续写出媒体，而不是空手收尾（实际 {fragments} 片）"
        );
        assert!(
            src.re_resolves.load(Ordering::SeqCst) >= 2,
            "ENDLIST 后必须真实重解析一次，之后才确认换场（实际 {} 次）",
            src.re_resolves.load(Ordering::SeqCst),
        );
    }

    /// 回归：master→变体的源，`fetch()` 的 `url` 是变体（≠master），
    /// `re_resolve` 反复返回**同一** master。旧逻辑拿 `last_playlist_url`（变体）
    /// 与 master 比，恒判「换到新清单」，陷入 fetch→失败→re_resolve→再 fetch
    /// 的无限空转（FC2 偶发 0 字节真因）。修好后靠 `current_url()`（master 基址）
    /// 判定为**同源**，走刷新失败线，有限次后以 `PlaylistErrors` 收尾。
    #[tokio::test]
    async fn re_resolve_same_master_is_not_mistaken_for_new_url() {
        struct VariantProbe {
            re_resolves: AtomicUsize,
        }
        #[async_trait]
        impl PlaylistSource for VariantProbe {
            async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
                // 返回选档后的**变体**地址，故意与 master 基址不同。
                Ok(FetchedPlaylist::new(
                    "https://cdn.example.com/hls/20/playlist.m3u8",
                    playlist(
                        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n",
                    ),
                ))
            }
            async fn re_resolve(&self) -> PlaylistRefresh {
                self.re_resolves.fetch_add(1, Ordering::SeqCst);
                // 永远返回同一 master（模拟死 token：解析成功但分片全失败）。
                PlaylistRefresh::Swapped("https://cdn.example.com/hls/master.m3u8".to_string())
            }
            fn set_url(&self, _url: &str) -> bool {
                false
            }
            fn current_url(&self) -> Option<String> {
                Some("https://cdn.example.com/hls/master.m3u8".to_string())
            }
        }
        struct FailFetcher;
        #[async_trait]
        impl SegmentFetcher for FailFetcher {
            async fn fetch(
                &self,
                _job: &DownloadJob,
                _limiter: &DownloadRateLimiter,
                _cancel: &CancelFlag,
            ) -> SegmentOutcome {
                SegmentOutcome::Skipped {
                    reason: "cdn 403".into(),
                    attempts: 3,
                    evicted: false,
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let src = Arc::new(VariantProbe {
            re_resolves: AtomicUsize::new(0),
        });
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let writer = SessionWriter::spawn(
            WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch(),
        )
        .unwrap();
        let mut r = SessionRunner::new(
            SessionConfig::default().with_permits(2),
            src.clone(),
            Arc::new(FailFetcher),
            writer,
            work,
            0,
        );

        let outcome = r.run(0).await;
        assert!(
            matches!(outcome, SessionOutcome::Stopped { .. }),
            "同 master 反复失败应有限次后判停，而非无限空转：{outcome:?}"
        );
        // 关键：re_resolve 次数必须有上界（判停线），不能无限增长。
        assert!(
            src.re_resolves.load(Ordering::SeqCst) < 200,
            "同 master 不应被反复当成新 URL 无限重解析（实际 {} 次）",
            src.re_resolves.load(Ordering::SeqCst)
        );
    }

    /// `re_resolve` 返回**不同** master（真换源，如 FC2 每次下发新 token 的
    /// master）时，务必判为换源并继续录，不能被误判成「同一清单 URL」判停。
    ///
    /// 回归背景：`HttpPlaylistSource::re_resolve` 曾先 `set_url(新址)` 再返回，
    /// 导致 session 侧 `current_url()==新址` → `is_new_source_url` 恒假 → 每次
    /// 重解析都按失败计数 → 连续 5 次 `PlaylistErrors` 停录（0 分片）。本测试用
    /// 一个会随 `set_url` 改变 `current_url` 的源，锁死「解析前基址用于比较」的
    /// 语义：只要 `re_resolve` 在比较前没改基址，换源就应被识别。
    #[tokio::test]
    async fn re_resolve_new_master_is_recognized_as_swap() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Mutex;

        struct SwapProbe {
            re_resolves: AtomicUsize,
            cur: Mutex<String>,
            fetches: AtomicUsize,
        }
        #[async_trait]
        impl PlaylistSource for SwapProbe {
            async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
                let n = self.fetches.fetch_add(1, Ordering::SeqCst);
                // 前两次（首轮+首次失败轮）给含分片的正常清单，之后给空清单让测试自然收尾。
                let text = if n < 2 {
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n"
                        .to_string()
                } else {
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_1.ts\n"
                        .to_string()
                };
                Ok(FetchedPlaylist::new(
                    self.cur.lock().unwrap().clone(),
                    playlist(&text),
                ))
            }
            async fn re_resolve(&self) -> PlaylistRefresh {
                self.re_resolves.fetch_add(1, Ordering::SeqCst);
                // 模拟 FC2：每次下发的新 master 地址（token 不同）。
                // 注意本实现**不**改 self.cur —— 模拟修复后的 hls.rs（解析不落地）。
                PlaylistRefresh::Swapped("https://cdn.example.com/hls/master_v2.m3u8".to_string())
            }
            fn set_url(&self, url: &str) -> bool {
                *self.cur.lock().unwrap() = url.to_string();
                true
            }
            fn current_url(&self) -> Option<String> {
                Some(self.cur.lock().unwrap().clone())
            }
        }
        // 分片一律失败，逼出 need_refresh → re_resolve。
        struct FailFetcher;
        #[async_trait]
        impl SegmentFetcher for FailFetcher {
            async fn fetch(
                &self,
                _job: &DownloadJob,
                _limiter: &DownloadRateLimiter,
                _cancel: &CancelFlag,
            ) -> SegmentOutcome {
                SegmentOutcome::Skipped {
                    reason: "cdn 403".into(),
                    attempts: 3,
                    evicted: false,
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let src = Arc::new(SwapProbe {
            re_resolves: AtomicUsize::new(0),
            cur: Mutex::new("https://cdn.example.com/hls/master_v1.m3u8".to_string()),
            fetches: AtomicUsize::new(0),
        });
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let writer = SessionWriter::spawn(
            WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch(),
        )
        .unwrap();
        let mut r = SessionRunner::new(
            SessionConfig::default().with_permits(2),
            src.clone(),
            Arc::new(FailFetcher),
            writer,
            work,
            0,
        );

        let _ = r.run(0).await;
        // 换源被识别 → set_url 把基址改成新 master。若被误判同 URL（旧 bug），
        // 基址永远停留在旧 master_v1，re_resolve 也被判失败而非触发 swap 落地。
        assert_eq!(
            src.current_url().as_deref(),
            Some("https://cdn.example.com/hls/master_v2.m3u8"),
            "re_resolve 返回不同 master 必须被识别为换源并落地新址",
        );
    }

    /// ENDLIST 后确认主播换场（RoomChanged）应正常结束当前场次。
    #[tokio::test]
    async fn endlist_room_changed_ends_session() {
        struct RoomChange;
        #[async_trait]
        impl PlaylistSource for RoomChange {
            async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
                let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-ENDLIST\n";
                Ok(FetchedPlaylist::new(
                    "https://cdn.example.com/hls/a.m3u8",
                    playlist(text),
                ))
            }
            async fn re_resolve(&self) -> PlaylistRefresh {
                PlaylistRefresh::RoomChanged
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let writer = SessionWriter::spawn(
            WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch(),
        )
        .unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let mut r = SessionRunner::new(
            SessionConfig::default().with_permits(2),
            Arc::new(RoomChange),
            Arc::new(FakeFetcher {
                payload: b"x".to_vec(),
            }),
            writer,
            work,
            0,
        );
        assert!(r.run(0).await.is_ended());
    }

    #[tokio::test]
    async fn session_cancel_is_observed() {
        let dir = tempfile::tempdir().unwrap();
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n";
        let mut rounds = Vec::new();
        for _ in 0..20 {
            rounds.push(Ok(FetchedPlaylist::new(
                "https://cdn.example.com/hls/index.m3u8",
                playlist(text),
            )));
        }
        let mut r = runner(dir.path(), rounds, b"x");
        r.cancel_flag().cancel();
        assert!(r.run(0).await.is_cancelled());
    }

    #[test]
    fn hash_is_stable() {
        assert_eq!(hash_str("abc"), hash_str("abc"));
        assert_ne!(hash_str("abc"), hash_str("abd"));
    }

    #[test]
    fn cleanup_removes_only_segment_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::write(p.join("seg-00000000.bin"), b"a").unwrap();
        std::fs::write(p.join("seg-00000001.bin.part"), b"b").unwrap();
        std::fs::write(p.join("init-0123456789abcdef.bin"), b"c").unwrap();
        // 录制本体与索引必须留下：清错就等于把这一场录没了
        std::fs::write(p.join("stream_20261205_010101.mp4"), b"d").unwrap();
        std::fs::write(p.join("stream_20261205_010101.idx"), b"e").unwrap();

        assert_eq!(cleanup_work_dir(p), 3);
        assert!(p.join("stream_20261205_010101.mp4").exists());
        assert!(p.join("stream_20261205_010101.idx").exists());
        assert!(!p.join("seg-00000000.bin").exists());
        // 幂等：再清一次没有可删的
        assert_eq!(cleanup_work_dir(p), 0);
    }

    #[test]
    fn cleanup_on_missing_dir_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("nope");
        assert_eq!(cleanup_work_dir(&gone), 0);
    }
}
