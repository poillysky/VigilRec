//! 会话数据形状：清单快照、下载任务、两个 trait、会话配置与结局。

use async_trait::async_trait;
use vigilrec_media::ingest::IngestError;
use vigilrec_media::m3u8::{HlsKey, MediaPlaylist};

use crate::limiter::{CancelFlag, DownloadRateLimiter};
use crate::segment::{ByteRange, SegmentKey, SegmentOutcome, SegmentRequest};
use crate::stopline::{
    StopReason, MAX_CONSECUTIVE_PENDING_RETRIES, MAX_EMPTY_PLAYLISTS, MAX_SEGMENT_FAILURES,
    POLL_INTERVAL_MS, SEG_JOB_PERMITS, STALL_ERR_DIVISOR, STALL_TIMEOUT_MS,
};
use crate::writer::WRITE_QUEUE_CAP;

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

    /// 强制**完整**重新解析（清单停更 / stall 时用）。
    ///
    /// 默认等同 [`Self::re_resolve`]；`HttpPlaylistSource` 覆盖为直接走平台
    /// 完整 probe（跳过轻量换址缓存）——轻量路径常拿回同一个地址，只有完整
    /// 解析才等价用户手动「停止再开始」。
    async fn re_resolve_fresh(&self) -> PlaylistRefresh {
        self.re_resolve().await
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
    /// stall 抖动内层原地等待最大次数（默认 8；测试可压为 0 直接判停）。
    pub stall_hold_max_waits: u32,
    /// stall 原地等待退避基数毫秒（默认 1000ms，按次数指数递增并封顶 15s）。
    pub stall_hold_backoff_base_ms: u64,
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
            stall_hold_max_waits: 8,
            stall_hold_backoff_base_ms: 1_000,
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
        /// 封口动因字符串（`threshold` 或 `discontinuity`，与 `SplitReason::as_str` 一致）。
        reason: &'static str,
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
