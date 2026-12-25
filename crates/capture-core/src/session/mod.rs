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
//! # 分段为什么必须分开
//!
//! - **轮询**只碰清单，一拍一个 RTT。它和下载共用一个任务的话，清单一慢，已经在
//!   跑的下载就全被拖住；反过来分片一多，清单也会延迟一拍。
//! - **下载**并发但**完成顺序随机**：8 路里第 3 片可能比第 1 片先回来。
//! - **写盘**必须严格有序。乱序写进 mp4 就是时间轴错乱，播放器直接跳帧。
//!
//! 三者用「清单 → 下载任务 → 重排缓冲 → 单写线程」串起来，中间**不共享锁**：
//! 轮询只读自己的账本，下载只写自己的完成槽，写盘只吃有序流。
//!
//! # 目录职责
//!
//! - `types`：清单/任务/配置/结局等数据形状与两个 trait（取流、取分片）。
//! - `ledger`：重排缓冲 [`ReorderBuffer`]——把乱序完成还原成严格递增的写出序列。
//! - `resume`：续录起点与换源落地（`resume_from` / `apply_playlist_swap`）。
//! - `seal`：封口与收尾（片首闸门、写队列退回、outcome、临时文件清理）。
//! - `run`：写入协调主循环（轮询节拍、非阻塞收割、判停线结算、派发）。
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

use std::path::PathBuf;
use std::sync::Arc;

use crate::concurrency::ConcurrencyGate;
use crate::gap::GapLedger;
use crate::limiter::{CancelFlag, DownloadRateLimiter};
use crate::ordered::{InitCache, OrderedSegments};
use crate::stopline::{SegmentFailures, StopLines, MAX_PLAYLIST_REFRESH_FAILURES};
use crate::ts_writer::PartWriter;
use crate::writer::WriterProgress;

mod ledger;
mod resume;
mod run;
mod seal;
mod types;

#[cfg(test)]
mod tests;

pub use ledger::ReorderBuffer;
pub use seal::{cleanup_work_dir, writer_config, INIT_TMP_PREFIX, SEGMENT_TMP_PREFIX};
pub use types::{
    plan_jobs, DownloadJob, FetchedPlaylist, PlaylistRefresh, PlaylistSource, SegmentFetcher,
    SessionConfig, SessionOutcome,
};

/// 墙钟毫秒（L3a 不得依赖 L3b 的 janitor，时钟统一走 config）。
fn now_ms() -> i64 {
    vigilrec_config::clock::wall_ms()
}

/// 有分片在飞时的短轮询间隔（ms）。不能等于 `poll_interval`：CDN 下载完成
/// 后仍要等满一整拍才收割，取消时会把已下载的片连同在飞任务一起丢掉。
pub const ACTIVE_DOWNLOAD_POLL_MS: u64 = 20;

/// 三段解耦的录制会话。
pub struct SessionRunner {
    cfg: SessionConfig,
    source: Arc<dyn PlaylistSource>,
    fetcher: Arc<dyn SegmentFetcher>,
    writer: Box<dyn PartWriter>,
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
    /// 上一轮清单的 `#EXT-X-MEDIA-SEQUENCE`，用于识别「回退 / 大跳号」。
    last_media_sequence: Option<u64>,
    /// 上一次「回退 / 大跳号复核」的时刻（墙钟毫秒，限频用）。
    last_verify_ms: u64,
    /// 上一次成功拉清单的 host。换 host = 换了边缘节点，序号体系可能完全不同，
    /// 必须重置水位线，而不是当成「序号回退」。
    last_source_host: Option<String>,
    /// stall 抖动在**内层**原地等待的次数（同一 part 继续写，不封口、不切分）。
    ///
    /// 预算耗尽才交回判停；单轮真正写出分片即清零。
    stall_waits: u32,
    /// 已写出的 init 段 URL（同一 init 只写一次；变更点前重写）。
    sent_init: Option<String>,
    /// 当前生效的 init URL（按清单行推进，跨拍沿用）。
    cur_init_url: Option<String>,
    /// seq → 入队时的 init URL。
    seg_init: std::collections::HashMap<u64, Option<String>>,
    /// 清单标了 `EXT-X-DISCONTINUITY` 的 seq 集合（只记日志，不再切 part）。
    seg_discontinuities: std::collections::HashSet<u64>,
    /// 下一次 `SplitSealed` 的封口动因（`SplitReason::as_str()` 静态串）。
    split_sealed_reason: &'static str,
    /// 首个媒体片缺音轨的原因（`Some` = 已拒绝写盘并取消本会话）。
    ///
    /// 全平台不允许产出无音频文件：首个媒体片写盘前就确认无音轨时记在这里，
    /// 上层收到 `SessionOutcome::Cancelled` 后用 [`Self::audio_missing_error`]
    /// 区分「用户取消」与「缺音轨失败」。
    audio_missing: Option<String>,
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
    /// 清单时间轴游标（毫秒）：下一个应写出分片的起点。
    ///
    /// 与墙钟无关，只由 `#EXTINF` 累加推进（缺失序号按 `#EXT-X-TARGETDURATION`
    /// 补），结果随分片写进 `.idx` 的 `timeline_start_ms`，合并侧据此算
    /// `preserved` 偏移（`docs/02` §4.3 / `docs/03` §4.0）。
    timeline_ms: u64,
    /// 上一个计入时间轴的 seq（缺口按它与当前 seq 的差额补时长）。
    timeline_prev_seq: Option<u64>,
    /// 最近一份清单的 `#EXT-X-TARGETDURATION`（毫秒，0 = 未知）。
    ///
    /// 只用于给「缺失序号」补时长：缺了 k 片就按 `k × target_duration` 推进，
    /// 这段空洞在归档成品里必须留出来，不能压掉。
    target_duration_ms: u64,
    /// 「清单跳号」告警的最近输出时刻（会话内限频，避免抖动画出告警瀑布）。
    last_gap_warn: Option<std::time::Instant>,
    /// 「分片序号回退」告警的最近输出时刻（同上）。
    last_regress_warn: Option<std::time::Instant>,
}

impl SessionRunner {
    pub fn new<W: PartWriter + 'static>(
        cfg: SessionConfig,
        source: Arc<dyn PlaylistSource>,
        fetcher: Arc<dyn SegmentFetcher>,
        writer: W,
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
            writer: Box::new(writer),
            reorder: ReorderBuffer::new(),
            last_playlist_url: None,
            last_media_sequence: None,
            last_verify_ms: 0,
            last_source_host: None,
            stall_waits: 0,
            audio_missing: None,
            sent_init: None,
            cur_init_url: None,
            seg_init: std::collections::HashMap::new(),
            seg_discontinuities: std::collections::HashSet::new(),
            split_sealed_reason: vigilrec_contract::SplitReason::Threshold.as_str(),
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
            timeline_ms: 0,
            timeline_prev_seq: None,
            target_duration_ms: 0,
            last_gap_warn: None,
            last_regress_warn: None,
            cfg,
            source,
            fetcher,
        }
    }
    /// 挂请求头（Referer 等）。
    pub fn with_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.headers = headers;
        self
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

    /// 本 part 已累计的时长（秒，来自挂着的 tracker；未挂时 0）。
    ///
    /// run 层切分续录时用它累计下一 part 的时长基线（`resume_from` 的
    /// `accumulated_sec`）。必须在 `finish()` 之前读（`finish()` 会消费 runner）。
    pub fn part_duration_sec(&self) -> f64 {
        self.tracker
            .as_ref()
            .map(|t| t.part_duration_sec())
            .unwrap_or(0.0)
    }

    /// 本 part 最后写出的分片序号（无写出时为 `None`）。
    pub fn last_seq(&self) -> Option<u64> {
        self.ordered.last_written()
    }

    /// 本 part 已消费到的清单时间轴位置（毫秒）。
    ///
    /// run 层切分续录时用它做下一 part 的时间轴基准，保证同一 run 内
    /// `timeline_start_ms` 跨 part 单调接续（不因切分/重连归零）。
    pub fn timeline_ms(&self) -> u64 {
        self.timeline_ms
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

    /// 首个媒体片缺音轨的失败原因（`None` = 未触发音轨闸门）。
    pub fn audio_missing_error(&self) -> Option<String> {
        self.audio_missing.clone()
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
}
