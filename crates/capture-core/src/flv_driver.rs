//! FLV 直链录制驱动（`StreamPlan::Flv`）。
//!
//! ## 为什么 FLV 是独立的一条链
//!
//! HLS 是「拉清单 → 按片下载」，天然可以跳片、乱序、重试单片刻。
//! FLV 是一条**连续字节流**：断流就是断流，重连后必须把时间戳接上，
//! 否则播放器看到时间轴跳回 0 会直接卡死。所以这条链的核心不是下载，
//! 而是 [`vigilrec_media::flv::FlvSplicer`]（时间戳续接 + 丢重复 script tag）
//! 与 [`vigilrec_capture::flv_session`]（跨连接边界去重、分片轮转）。
//!
//! ## 三件必须按顺序做的事
//!
//! 1. **先 `FlvPreambleCache::observe_chunk`，再 `FlvBoundaryDedupe::trim`**。
//!    重连后第一包收到的往往就是重复的文件头 + onMetaData + sequence header，
//!    先 trim 会把「新的前导」当成重复裁掉，结果这一段没有前导，独立播放全是黑屏。
//! 2. **分片边界只看关键帧**。按字节数硬切会把一个视频帧切两半，两个文件都放不出来。
//! 3. **每个新分片要重写前导**（文件头 + onMetaData + sequence header，时间戳归零），
//!    否则第二段起没有解码参数。
//!
//! ## 断流重连
//!
//! 单次连接读失败不算录制失败：直播断流是常态（推流端抖动、CDN 掐连接）。
//! 用指数退避重连，**每次重连调 `begin_reconnect(墙钟间隔)`** 让时间戳保留
//! 真实断流时长——这样产物时间轴与实际时间对齐，用户拖进度条不会错位。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::flv_session::{
    split_tags_any_header, FlvBoundaryDedupe, FlvPreambleCache, FlvRotate, FlvSplitRuntime,
};
use crate::ts_writer::{TsInputKind, TsWriter};
use crate::{
    next_part_media_path, CancelFlag, Fragment, ProgressCounters, SessionWriter, WriteSummary,
    WriterConfig, WRITE_QUEUE_CAP,
};
use vigilrec_contract::{
    MediaEnd, PartBoundary, PartRef, PartSealed, Recovery, SplitReason, StreamEnd,
};
use vigilrec_media::flv::{
    file_header_block, parse_audio_tag, parse_video_tag, write_tag, FlvHeader, FlvSplicer, FlvTag,
    TagType,
};
use vigilrec_net::{ChunkSink, HttpClient, NetError, StreamHead};

/// 首次重连退避（上限与增长由 `recorder.flv.reconnect_delay_max` 决定）。
pub const RECONNECT_BACKOFF_MIN_MS: u64 = 1_000;
/// 连续多少次重连都拿不到任何字节就判死。
pub const MAX_IDLE_RECONNECTS: u32 = 30;
/// `recorder.flv.rw_timeout_sec = 0` 时的内置读超时基线（秒）。
pub const DEFAULT_RW_TIMEOUT_SEC: u64 = 15;
/// `recorder.flv.reconnect_delay_max = 0` 时的内置退避上限（秒）。
pub use vigilrec_config::normalize::DEFAULT_RECONNECT_DELAY_MAX_SEC;
/// `recorder.flv.buf_size_kb = 0` 时的内置单次读缓冲（KB）。
pub const DEFAULT_BUF_SIZE_KB: u64 = 64;
/// 读缓冲收敛区间（KB），见 11-媒体面 §6.3。
const BUF_SIZE_RANGE: (u64, u64) = (32, 256);
/// 首个媒体 tag 之前缓存的前导 tag 上限（script + 音视频 sequence header）。
const MAX_PENDING_HEAD_TAGS: usize = 8;
/// 首轮音视频 tag 到齐前最多缓存的媒体字节；超过视为缺轨源，拒绝建文件。
const MAX_PENDING_MEDIA_BYTES: usize = 16 << 20;
/// 关键前导（script / sequence header）与首轮缓存媒体在写队列满载时的最长等待。
/// 这些字节决定能否解析出音视频轨，宁可变慢/终止也绝不丢弃。
const CRITICAL_TAG_WAIT_MS: u64 = 10_000;

/// 配置值 → 读超时基线（秒）。`0`/负数取内置 15s。
pub fn effective_rw_timeout_sec(cfg: i64) -> u64 {
    if cfg > 0 {
        cfg as u64
    } else {
        DEFAULT_RW_TIMEOUT_SEC
    }
}

/// 停滞告警阈值：`max(1, rw/2)` 秒。
pub fn stall_threshold_ms(rw_sec: u64) -> u64 {
    (rw_sec / 2).max(1).saturating_mul(1000)
}

/// 判死阈值：`rw` 秒内一个字节都没收到就断开重连。
pub fn give_up_threshold_ms(rw_sec: u64) -> u64 {
    rw_sec.max(1).saturating_mul(1000)
}

/// 配置值 → 重连退避上限（毫秒）。`0`/负数取 5s，收敛到 1–30s。
pub fn effective_reconnect_delay_max_ms(cfg: i64) -> u64 {
    vigilrec_config::normalize::effective_reconnect_delay_max_ms(cfg)
}

/// 配置值 → 单次读缓冲（字节）。`0`/负数取 64KB，收敛到 32–256KB。
pub fn effective_buf_size_bytes(cfg: i64) -> usize {
    let kb = if cfg > 0 {
        cfg as u64
    } else {
        DEFAULT_BUF_SIZE_KB
    };
    let (lo, hi) = BUF_SIZE_RANGE;
    usize::try_from(kb.clamp(lo, hi).saturating_mul(1024)).unwrap_or(usize::MAX)
}

/// 剥掉路径 stem 末尾已有的 `-Pnn` 分片后缀（若存在）。
///
/// engine 生成的 run 分片文件名本身带 `-P01`；FLV 录制器再切分时以该 stem 为基准，
/// 若不剥除就会叠成 `...-P01-P02` 这样的双后缀。
/// 一次 FLV 录制任务。
pub struct FlvJob {
    pub client: Arc<dyn HttpClient>,
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// ffmpeg 可执行路径（FLV → TS 实时转封）。
    pub ffmpeg_path: String,
    /// 录制 staging 是否统一输出 TS（转推旁路为 false，保持原 FLV 流）。
    pub ts_output: bool,
    /// 重连前重新解析取流地址的刷新器（HLS `PlaylistResolver` 的 FLV 对等物）。
    ///
    /// 抖音等平台 FLV 直链带时效、会随 CDN 轮换；没有它时长录断线后只能拿
    /// 旧地址重试到判死。`None` 表示不刷新（只用于不支持重解析的调用方）。
    pub resolver: Option<Arc<dyn FlvResolver>>,
    pub media: PathBuf,
    pub max_duration_sec: i64,
    pub max_size_mb: i64,
    /// 连续「一个字节都没写出来」的重连上限（`recorder.max_retries`）。
    ///
    /// `0` 表示不设用户上限，但仍沿用内置 [`MAX_IDLE_RECONNECTS`] 兜底：
    /// 下播后 CDN 仍可能以 200 正常关闭连接，纯 0=无限会让任务永远重连、
    /// 既不出片也不再回探测队列。
    pub max_retries: i64,
    /// `recorder.flv.rw_timeout_sec`：读超时基线，`0` = 内置 15s。
    pub rw_timeout_sec: i64,
    /// `recorder.flv.buf_size_kb`：单次读缓冲，`0` = 内置 64KB。
    pub buf_size_kb: i64,
    /// `recorder.flv.reconnect_delay_max`：退避上限，`0` = 内置 5s。
    pub reconnect_delay_max: i64,
    /// 本次 run 开录时刻（墙钟毫秒）：part0 的 `started_ms` 取它，必须与
    /// 会话台账里那条 part0 记录的 `started_at` 一致，否则合并按时间轴
    /// 判连续会把 part0 与 part1 判成不连续。
    pub started_ms: i64,
    /// 轮转出一个新分片时的回调（engine 用它当场登记会话台账）。
    ///
    /// 必须**当场**登记而不是等 `record_flv` 返回后补登：滚动合并就在边上跑，
    /// 若等到收尾才补台账，中间 P02.. 已经写盘却"不存在"，那一轮合并又会只看到
    /// 一片，"每 3 片转一次" 的节奏被打空、staging 也清不干净。
    pub on_part: Option<PartHook>,
    /// 当前分片写线程的进度账本槽（UI 实时字节用）；`None` 时退化为文件大小。
    pub progress: Option<ProgressSlot>,
    pub cancel: CancelFlag,
}

/// 重连时重新解析 FLV 取流地址的结果（与 HLS `PlaylistRefresh` 对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlvRefresh {
    /// 拿到新的取流地址与请求头。
    Swapped {
        url: String,
        headers: Vec<(String, String)>,
    },
    /// 平台确认当前不可播（下播/私密/限流等）：本场按正常结束收尾。
    NotRecordable(String),
    /// 平台可播但没有返回 FLV 地址（例如降级到 HLS）：继续旧地址重试。
    NoUrl(String),
    /// 重新解析本身失败（探测/网络错误）：继续旧地址重试。
    Failed(String),
}

/// FLV 取流地址刷新器（由引擎注入，capture-core 不依赖平台适配层）。
#[async_trait::async_trait]
pub trait FlvResolver: Send + Sync {
    /// 重新探活并解析 FLV 地址。
    async fn re_resolve(&self) -> FlvRefresh;
}

/// part 边界回调：驱动所在线程同步调用，**不能阻塞**（实现方只做一次库写入）。
pub type PartHook = Box<dyn Fn(&PartBoundary) + Send + Sync>;

/// 共享后的回调（`FlvSink` 与 `FlvJob` 同时持有，故套一层 Arc）。
type SharedPartHook = Arc<dyn Fn(&PartBoundary) + Send + Sync>;

/// 当前分片写线程的进度账本槽。
///
/// 驱动每次新开分片都会把新的 `SessionWriter` 账本放进槽里；engine 的秒级
/// 采样任务从槽里取当前分片的实时字节，UI 的「正在录制」才不会一直显示 0 B。
pub type ProgressSlot = Arc<std::sync::Mutex<Option<Arc<crate::ProgressCounters>>>>;

/// 录制结果。
#[derive(Debug)]
pub struct FlvResult {
    pub bytes: u64,
    pub fragments: u64,
    /// 本次 run 实际落盘的分片（按 part 序）。
    ///
    /// FLV 的切分在驱动内部完成（`rotate_now`），engine 只登记 part0 一条会话；
    /// 不带回这份清单，DB 里就永远只有一片，`parts_per_group` 永远凑不满，
    /// 后续 P02.. 也永远进不了合并/清理流程。
    pub parts: Vec<PartRef>,
}

fn now_ms() -> i64 {
    vigilrec_config::clock::wall_ms()
}

fn writer_cfg(path: &Path) -> WriterConfig {
    WriterConfig::new(path.to_path_buf())
        .without_tfdt_patch()
        .with_queue_cap(WRITE_QUEUE_CAP)
}

/// 连续 HTTP 404/410 上限：CDN 明确回答「没有这个流」= 主播下播/流已撤下。
///
/// 比 [`MAX_IDLE_RECONNECTS`]（30 次 ≈ 5 分钟）短得多：404 不是网络抖动，
/// 拖着只会让面板「还在录」多挂几分钟，还把每轮重连刷成 WARN。
const NOT_FOUND_LIMIT: u32 = 3;

/// 连续零字节重连上限：配置为正数时按配置，`0` 沿用内置兜底。
fn idle_reconnect_limit(max_retries: i64) -> u32 {
    if max_retries > 0 {
        u32::try_from(max_retries).unwrap_or(u32::MAX)
    } else {
        MAX_IDLE_RECONNECTS
    }
}

/// 跑一条 FLV 录制。
///
/// 结束类别由每个产生点当场给出（下播/撤流 → `StreamEnded`，解码/落盘 → `Fatal`），
/// 编排层不再按原始码反查表。
pub async fn record_flv(mut job: FlvJob) -> Result<FlvResult, StreamEnd> {
    let max_duration_ms = if job.max_duration_sec > 0 {
        (job.max_duration_sec as u64).saturating_mul(1000)
    } else {
        0
    };
    let max_bytes = vigilrec_config::units::mb_to_bytes_i64(job.max_size_mb);
    if let Some(parent) = job.media.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            StreamEnd::storage(
                MediaEnd::Fatal,
                "io_failed",
                format!("创建目录失败 {}: {e}", parent.display()),
            )
            .with_recovery(Recovery::PausePermanent)
        })?;
    }
    // 首片的文件**不在这里创建**：等第一个音视频 tag 到齐、确定有真实媒体后
    // 再 `File::create`（见 `FlvSink::ensure_writer`）。开录时只建目录，
    // 这样连接只给元数据就断时不会留下一个 0 字节的 P01 占位，第一个有用的
    // 分片才会是 P01。

    // 读超时 / 退避 / 读缓冲：配置 0 一律回落内置默认，越界按 11-媒体面 §6.3 收敛。
    let rw_sec = effective_rw_timeout_sec(job.rw_timeout_sec);
    let stall_ms = stall_threshold_ms(rw_sec);
    let give_up_ms = give_up_threshold_ms(rw_sec);
    let max_backoff_ms = effective_reconnect_delay_max_ms(job.reconnect_delay_max);
    let read_buf = effective_buf_size_bytes(job.buf_size_kb);
    let activity = Arc::new(AtomicI64::new(now_ms()));

    let mut sink = FlvSink {
        media: job.media.clone(),
        ffmpeg: job.ffmpeg_path.clone(),
        ts_output: job.ts_output,
        splicer: FlvSplicer::new(),
        preamble: FlvPreambleCache::new(),
        dedupe: FlvBoundaryDedupe::new(),
        rotate: FlvSplitRuntime::new(max_duration_ms, max_bytes, 0),
        writer: None,
        seq: 0,
        head_written: false,
        part_ts_base: None,
        pending_head: Vec::new(),
        audio_media_seen: false,
        video_media_seen: false,
        pending_media: Vec::new(),
        pending_media_bytes: 0,
        written_this_connection: 0,
        last_write_wall_ms: now_ms(),
        part_list: vec![PartRef {
            run_id: 0,
            part_no: 0,
            media_path: job.media.clone(),
            index_path: vigilrec_state::layout::index_path(&job.media),
            started_ms: job.started_ms,
            container: if job.ts_output { "ts" } else { "flv" }.to_string(),
        }],
        part_started_ms: job.started_ms,
        split_initialized: false,
        on_part: job.on_part.take().map(|f| Arc::from(f) as SharedPartHook),
        progress: job.progress,
        total_bytes: 0,
        total_fragments: 0,
        read_buf,
        pending: Vec::with_capacity(read_buf),
        activity: activity.clone(),
        cancel: job.cancel.clone(),
        finished: false,
        fatal: None,
    };

    // 首片的文件与文件头**都不在这里创建/写入**：等第一个音视频 tag 到齐，
    // 再创建 P01 并连同 script / sequence header 一起落盘。连接只给元数据
    // 就断时连文件都不会出现（不是留一个 0 字节 P01），不会产出
    // 「FLV 头 + onMetaData」的坏开头，也不会白占一个分片编号。

    let mut backoff = RECONNECT_BACKOFF_MIN_MS.min(max_backoff_ms);
    let mut idle_rounds = 0u32;
    let mut not_found_rounds = 0u32;
    let idle_limit = idle_reconnect_limit(job.max_retries);
    let resolver = job.resolver.clone();
    // 重连期间地址可被 resolver 替换；headers 只在刷新返回非空时一起更新。
    let mut active_url = job.url.clone();
    let mut active_headers = job.headers.clone();
    let mut last_error = String::new();

    loop {
        if job.cancel.is_cancelled() || sink.finished {
            break;
        }
        activity.store(now_ms(), Ordering::Relaxed);
        // 读超时看门狗：`stall` 记一次停滞告警，`give_up` 到了直接掐连接重连。
        // 用 select 包住流式下载而不是给整条流设总超时——总超时会把正常直播
        // 在固定秒数后掐断。
        let outcome = {
            let stream = job
                .client
                .get_stream(&active_url, &active_headers, &mut sink);
            tokio::pin!(stream);
            tokio::select! {
                r = &mut stream => r,
                _ = wait_for_idle(activity.clone(), stall_ms, give_up_ms, idle_rounds < 2) => Err(
                    NetError::Timeout(format!("FLV 连续 {rw_sec} 秒没有收到数据"))
                ),
            }
        };
        // 每次连接结束（成功或中断）都把缓冲余量喂进拼接器：残留字节跨连接
        // 会与新连接的文件头/script tag 错位。
        if let Err(e) = sink.flush_pending() {
            sink.close();
            return Err(StreamEnd::infra(
                MediaEnd::Fatal,
                "flv_decode",
                format!("FLV 收尾余量解析失败：{e}"),
            ));
        }

        // 单一口径的三类计数：
        // - idle_rounds：所有「本轮没有写出任何新媒体」的失败都累加（退出依据）；
        // - not_found_rounds：仅连续 404/410 累加，其余结果清零（快速收尾快路径）；
        // - backoff：写出过数据的连接成功后复位，避免长录断线后卡在最大退避。
        let mut should_refresh = false;
        match outcome {
            Ok(head) if head.status == 200 => {
                not_found_rounds = 0;
                // 正常收尾（服务器关闭连接）：直播流只有下播才会走到这里。
                if sink.written_this_connection == 0 {
                    idle_rounds += 1;
                    last_error = "连接正常关闭但没有新媒体数据".to_string();
                } else {
                    idle_rounds = 0;
                    backoff = RECONNECT_BACKOFF_MIN_MS.min(max_backoff_ms);
                }
                sink.end_connection();
            }
            Ok(head) if matches!(head.status, 404 | 410) => {
                // CDN 明确回答「没有这个流」= 主播下播/流已被撤下（抖音下播后
                // 原 FLV 地址立刻回 404），也可能是旧直链过期。先尝试刷新地址，
                // 刷新出新地址就把连续 404 计数归零；刷新无效则到达阈值快速收尾。
                sink.end_connection();
                not_found_rounds += 1;
                idle_rounds += 1;
                last_error = format!("HTTP {}", head.status);
                should_refresh = true;
            }
            Ok(head) => {
                // 403/429/5xx 等非 200：可能只是直链 token 过期或 CDN 抖动，
                // 不再立即判死；先刷新地址，按统一重试预算收敛。
                sink.end_connection();
                not_found_rounds = 0;
                idle_rounds += 1;
                last_error = format!("HTTP {}", head.status);
                should_refresh = idle_rounds == 1 || idle_rounds.is_multiple_of(3);
                if idle_rounds <= 2 {
                    tracing::warn!(
                        status = head.status,
                        rounds = idle_rounds,
                        "FLV 取流返回非 200，刷新地址后重试"
                    );
                } else {
                    tracing::debug!(
                        status = head.status,
                        rounds = idle_rounds,
                        "FLV 取流返回非 200，继续重试"
                    );
                }
            }
            Err(e) => {
                // `FlvSink::on_head` 会把非 200 响应转成 `NetError::Status` 抛出，
                // 所以 404/410 实际走到这里而不是上面的 `Ok(head)` 分支。
                if let NetError::Status { status, .. } = &e {
                    let status = *status;
                    sink.end_connection();
                    idle_rounds += 1;
                    last_error = format!("HTTP {status}");
                    if matches!(status, 404 | 410) {
                        not_found_rounds += 1;
                        should_refresh = true;
                    } else {
                        not_found_rounds = 0;
                        should_refresh = idle_rounds == 1 || idle_rounds.is_multiple_of(3);
                        if idle_rounds <= 2 {
                            tracing::warn!(
                                status,
                                rounds = idle_rounds,
                                "FLV 取流返回非 200，刷新地址后重试"
                            );
                        } else {
                            tracing::debug!(
                                status,
                                rounds = idle_rounds,
                                "FLV 取流返回非 200，继续重试"
                            );
                        }
                    }
                } else {
                    not_found_rounds = 0;
                    if job.cancel.is_cancelled() {
                        break;
                    }
                    idle_rounds += 1;
                    last_error = e.to_string();
                    if idle_rounds <= 2 {
                        tracing::warn!(error = %e, rounds = idle_rounds, "FLV 连接中断，准备重连");
                    } else {
                        tracing::debug!(
                            error = %e,
                            rounds = idle_rounds,
                            "FLV 连接中断，准备重连（后续轮次降为 debug）"
                        );
                    }
                    // 普通断流/超时：第 1 轮立即刷新（直链可能已过期），之后每
                    // 3 轮刷新一次，既保证快速恢复又避免探测风暴。
                    should_refresh = idle_rounds == 1 || idle_rounds.is_multiple_of(3);
                    // 错误中断同样必须复位拼接器：否则 header_sent 仍为 true、splicing 仍为
                    // false，下条连接会被当成「同一连接的续接」直接从断点继续 next_tag，
                    // 而缓冲头部残留的是断连瞬间的半个 tag → next_tag 读到垃圾 tag 长度，
                    // 从此永久错位（日志里那个恒定不变的 14600983）。begin_reconnect 会
                    // 清 splicer.pending、重置 header_sent=false / drop_header=true，让下条
                    // 连接重新吞文件头并对齐到 tag 边界。残留的半个 tag 本就无法补全，丢弃。
                    sink.end_connection();
                }
            }
        }

        // 重连前刷新取流地址：成功换到新地址只清连续 404 计数（给新地址
        // 机会），总零数据预算不清零，保证任何「刷新成功但新地址仍不可用」
        // 组合都能在有限轮内收敛。
        if should_refresh && !job.cancel.is_cancelled() {
            match refresh_flv_source(
                resolver.as_deref(),
                &mut active_url,
                &mut active_headers,
                idle_rounds,
            )
            .await
            {
                RefreshOutcome::Swapped => {
                    not_found_rounds = 0;
                }
                RefreshOutcome::NotRecordable(status) => {
                    let (bytes, fragments) = sink.close();
                    return Err(StreamEnd::protocol(
                        MediaEnd::StreamEnded,
                        "stream_ended",
                        format!(
                            "平台确认当前不可播（{status}），结束本次录制（已落盘 {bytes} 字节 / {fragments} 片）"
                        ),
                    )
                    .with_retryable(false));
                }
                RefreshOutcome::Same | RefreshOutcome::Unavailable => {}
            }
        }

        if not_found_rounds >= NOT_FOUND_LIMIT {
            let (bytes, fragments) = sink.close();
            return Err(StreamEnd::protocol(
                MediaEnd::StreamEnded,
                "stream_ended",
                format!(
                    "连续 {not_found_rounds} 次 HTTP 404/410，流已撤下（已落盘 {bytes} 字节 / {fragments} 片）"
                ),
            )
            .with_retryable(false));
        }
        if idle_rounds >= idle_limit {
            let (bytes, fragments) = sink.close();
            return Err(StreamEnd::protocol(
                // 统一结束码：所有「媒体层没有流了」的收尾都用 `stream_ended`
                // （与 HLS 会话一致），编排层据此重探区分下播与真故障；
                // 自造码（旧 `flv_dead`）会被归成「未知事件」刷成房间错误。
                MediaEnd::StreamEnded,
                "stream_ended",
                format!(
                    "连续 {idle_rounds} 次重连都没有数据，判定流已结束（最近错误：{last_error}；已落盘 {bytes} 字节 / {fragments} 片）"
                ),
            )
            .with_retryable(false));
        }
        if job.cancel.is_cancelled() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(backoff)).await;
        backoff = (backoff * 2).min(max_backoff_ms);
    }

    let (bytes, fragments) = sink.close();
    if let Some(end) = sink.fatal.take() {
        return Err(end);
    }
    Ok(FlvResult {
        bytes,
        fragments,
        parts: sink.part_list.clone(),
    })
}

enum RefreshOutcome {
    Swapped,
    Same,
    NotRecordable(String),
    Unavailable,
}

/// 调 resolver 刷新 FLV 地址；拿到不同地址才替换 active_url。
async fn refresh_flv_source(
    resolver: Option<&dyn FlvResolver>,
    active_url: &mut String,
    active_headers: &mut Vec<(String, String)>,
    rounds: u32,
) -> RefreshOutcome {
    let Some(resolver) = resolver else {
        return RefreshOutcome::Unavailable;
    };
    match resolver.re_resolve().await {
        FlvRefresh::Swapped { url, headers } => {
            let url = url.trim().to_string();
            if url.is_empty() {
                tracing::debug!(rounds, "FLV 刷新返回空地址，继续旧地址重试");
                return RefreshOutcome::Unavailable;
            }
            if url == *active_url {
                tracing::debug!(
                    rounds,
                    url = %crate::hls::short_url(&url),
                    "FLV 刷新仍返回同一地址"
                );
                return RefreshOutcome::Same;
            }
            tracing::info!(
                rounds,
                old = %crate::hls::short_url(active_url),
                new = %crate::hls::short_url(&url),
                "FLV 重连刷新：取流地址已换新"
            );
            *active_url = url;
            if !headers.is_empty() {
                *active_headers = headers;
            }
            RefreshOutcome::Swapped
        }
        FlvRefresh::NotRecordable(status) => {
            tracing::warn!(rounds, status = %status, "FLV 刷新：平台确认当前不可播，结束本场");
            RefreshOutcome::NotRecordable(status)
        }
        FlvRefresh::NoUrl(status) => {
            tracing::debug!(
                rounds,
                status = %status,
                "FLV 刷新：平台可播但未返回 FLV 地址，继续旧地址重试"
            );
            RefreshOutcome::Unavailable
        }
        FlvRefresh::Failed(error) => {
            tracing::debug!(rounds, error = %error, "FLV 刷新失败，继续旧地址重试");
            RefreshOutcome::Unavailable
        }
    }
}

/// 等到读流闲置超过 `give_up_ms` 才返回；越过 `stall_ms` 先记一次告警。
async fn wait_for_idle(activity: Arc<AtomicI64>, stall_ms: u64, give_up_ms: u64, warn: bool) {
    let mut warned = false;
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let idle_ms =
            u64::try_from((now_ms() - activity.load(Ordering::Relaxed)).max(0)).unwrap_or(u64::MAX);
        if idle_ms >= give_up_ms {
            return;
        }
        if !warned && idle_ms >= stall_ms {
            warned = true;
            if warn {
                tracing::warn!(idle_ms, "FLV 读流停滞，超过告警阈值");
            } else {
                tracing::debug!(idle_ms, "FLV 读流停滞（重试轮次较多，降为 debug）");
            }
        }
    }
}

/// 把 FLV 字节流写成分片文件。
/// FLV 分片写入端：录制 staging 走 TsWriter 实时转 TS；转推 FIFO 保持原 FLV。
enum FlvPartWriter {
    Raw(SessionWriter),
    Ts(Box<TsWriter>),
}

impl FlvPartWriter {
    fn send_wait(&self, frag: Fragment, wait_ms: u64) -> bool {
        match self {
            Self::Raw(w) => w.send_wait(frag, wait_ms),
            Self::Ts(w) => w.send_wait(frag, wait_ms),
        }
    }

    fn take_error(&self) -> Option<String> {
        match self {
            Self::Raw(w) => w.take_error(),
            Self::Ts(w) => w.take_error(),
        }
    }

    fn progress_handle(&self) -> Arc<ProgressCounters> {
        match self {
            Self::Raw(w) => w.progress_handle(),
            Self::Ts(w) => w.progress_handle(),
        }
    }

    fn finish(self) -> Option<WriteSummary> {
        match self {
            Self::Raw(w) => w.finish(),
            Self::Ts(w) => w.finish(),
        }
    }
}

struct FlvSink {
    media: PathBuf,
    ffmpeg: String,
    ts_output: bool,
    splicer: FlvSplicer,
    preamble: FlvPreambleCache,
    dedupe: FlvBoundaryDedupe,
    rotate: FlvSplitRuntime,
    writer: Option<FlvPartWriter>,
    seq: u64,
    written_this_connection: u64,
    last_write_wall_ms: i64,
    /// 已落盘分片清单（part0 在前，按轮转顺序追加）。
    part_list: Vec<PartRef>,
    /// 当前分片的开录时刻（墙钟毫秒），轮转时重置。
    part_started_ms: i64,
    /// 切分基准是否已对齐到首个媒体 tag 的时间戳。
    ///
    /// FLV 直播的时间戳是**绝对流时长**（常见几小时），若基准取 0，首个关键帧
    /// 就会立刻「超阈值」触发轮转，产出只有 onMetaData 的首片。
    split_initialized: bool,
    /// 轮转回调（登记会话台账）。
    on_part: Option<SharedPartHook>,
    /// 当前分片是否已经把文件头/前导写进写线程。
    ///
    /// 首片必须等到**首个音视频 tag** 才写前导：连接只给元数据就断时，part
    /// 保持 0 字节，由合并侧清理并判 Failed，绝不产出「FLV 头 + onMetaData」
    /// 的坏开头（ffprobe 判 invalid，整组 concat 会卡死）。
    head_written: bool,
    /// 本片媒体时间戳基准：前导 sequence header 归零，媒体 tag 以本片首媒体 ts 为 0 平移，
    /// 避免「序列头在 0、首帧在几小时绝对 ts」导致转 MP4/合并出现巨型空洞。
    part_ts_base: Option<u32>,
    /// 首个媒体 tag 之前收到的 script/sequence header 原始字节。
    ///
    /// 前导缓存通常已包含它们（`FlvPreambleCache::render`）；缓存没拿到文件头
    /// （续接块从 tag 中间开始）时用这份兜底，保证 part 仍可独立解码。
    pending_head: Vec<Vec<u8>>,
    /// 当前片是否已见到真实音频媒体 tag（非 sequence header）。
    audio_media_seen: bool,
    /// 当前片是否已见到真实视频媒体 tag（非 sequence header）。
    /// 与音频一起作为建文件闸门：文件出现时必须已经带音视频双轨，避免产出无视频轨 TS。
    video_media_seen: bool,
    /// 首轮音视频 tag 都到齐前缓存的媒体 tag（保证文件出现即带双轨且画面不丢）。
    pending_media: Vec<Vec<u8>>,
    pending_media_bytes: usize,
    /// 当前分片写线程的进度账本槽。
    progress: Option<ProgressSlot>,
    total_bytes: u64,
    total_fragments: u64,
    /// 单次读缓冲：攒够这么多字节再喂拼接器（`recorder.flv.buf_size_kb`）。
    read_buf: usize,
    /// 未达 `read_buf` 的余量；连接结束前必须 flush。
    pending: Vec<u8>,
    /// 最近一次收到数据的墙钟毫秒，供读超时看门狗判断。
    activity: Arc<AtomicI64>,
    cancel: CancelFlag,
    finished: bool,
    /// 写线程建立/轮转失败的终局错误：`finished` 只是让读循环收工，不能把 Err 吞成 Ok。
    fatal: Option<StreamEnd>,
}

/// tag 是否是编解码 sequence header（AVC/AAC 配置包）。
///
/// 这类 tag 时间戳恒为 0、不占时间轴，不能用来初始化分片切分基准；
/// 否则第一个真实媒体帧的绝对时间戳会被当成「片内已过几小时」直接触发轮转。
fn is_seq_header(tag: &FlvTag<'_>) -> bool {
    match tag.tag_type {
        TagType::Video => parse_video_tag(tag.data).is_some_and(|v| v.is_sequence_header()),
        TagType::Audio => parse_audio_tag(tag.data).is_some_and(|a| a.is_sequence_header()),
        _ => false,
    }
}

/// 拼出 part 开头的文件头字节。
///
/// 前导缓存命中时直接用缓存（文件头 + script tag + sequence header）；缓存
/// 没拿到文件头（续接块从 tag 中间开始）时用标准头兜底，再补上先于媒体
/// 收到的前导 tag，保证 part 至少结构合法。
fn compose_head(preamble: &FlvPreambleCache, pending: &[Vec<u8>]) -> Vec<u8> {
    let Some(mut out) = preamble.render() else {
        let mut out = file_header_block().to_vec();
        for tag in pending {
            out.extend_from_slice(tag);
        }
        return out;
    };
    // 前导缓存按「第一块数据」捕获；读缓冲可能把 sequence header 切到下一块，
    // 缓存里没有的类型再用 pending 补上，避免 part 有文件头但缺解码参数。
    for tag in pending {
        let Some(&tag_type) = tag.first() else {
            continue;
        };
        let missing = match tag_type {
            0x12 => preamble.script_tag.is_none(),
            0x09 => preamble.video_seq_header.is_none(),
            0x08 => preamble.audio_seq_header.is_none(),
            _ => false,
        };
        if missing {
            out.extend_from_slice(tag);
        }
    }
    out
}

/// 缺少音视频轨时的终局错误：首段必须有音频轨和视频轨才能创建可见分片。
fn missing_track_end(audio_seen: bool, video_seen: bool) -> StreamEnd {
    if !audio_seen {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "flv.missing_audio",
            "FLV 流首段未出现音频 tag，拒绝录制无音轨文件".to_string(),
        )
    } else {
        debug_assert!(!video_seen);
        StreamEnd::infra(
            MediaEnd::Fatal,
            "flv.missing_video",
            "FLV 流首段未出现视频 tag，拒绝录制无视频轨文件".to_string(),
        )
    }
}

/// 把流内绝对时间戳换算成本片内相对时间戳（纯函数，便于单测）。
fn part_relative_ts(base: &mut Option<u32>, tag: &FlvTag<'_>) -> u32 {
    if is_seq_header(tag) {
        // 首媒体前的前导缓存头写 0；已开始写媒体的片内重发 sequence header
        // 必须按同一基准平移，不能在 65000ms 片中间插入 ts=0 造成 DTS 回跳。
        base.map_or(0, |b| tag.timestamp.saturating_sub(b))
    } else if matches!(tag.tag_type, TagType::Audio | TagType::Video) {
        let b = *base.get_or_insert(tag.timestamp);
        tag.timestamp.saturating_sub(b)
    } else {
        base.map_or(0, |b| tag.timestamp.saturating_sub(b))
    }
}

impl FlvSink {
    /// 一次连接结束：记墙钟、标记续接。
    fn end_connection(&mut self) {
        let gap = (now_ms() - self.last_write_wall_ms).max(0);
        self.splicer.begin_reconnect(gap);
        self.written_this_connection = 0;
    }

    /// 把一个 tag 写进当前分片。
    fn push_tag(&mut self, tag: &FlvTag<'_>) {
        let mut buf = Vec::with_capacity(tag.total_len);
        let ts = part_relative_ts(&mut self.part_ts_base, tag);
        write_tag(&mut buf, tag, ts);
        if matches!(tag.tag_type, TagType::Script) || is_seq_header(tag) {
            if !self.head_written {
                // 首个媒体 tag 之前的前导只缓存：连接只给元数据就断时，
                // part 必须保持 0 字节，绝不能产出「FLV 头 + onMetaData」。
                if self.pending_head.len() < MAX_PENDING_HEAD_TAGS {
                    self.pending_head.push(buf);
                }
            } else {
                // 片内重发的 sequence header 决定后续能否解码出视频/音频轨，绝不丢弃。
                self.send_media(buf, true);
            }
            return;
        }
        if !self.head_written {
            match tag.tag_type {
                TagType::Audio => self.audio_media_seen = true,
                TagType::Video => self.video_media_seen = true,
                _ => {}
            }
            if !(self.audio_media_seen && self.video_media_seen) {
                // 真实音视频 tag 都到齐前不创建可见文件/写头：先缓存已有媒体，
                // 避免首段只有音频（或只有视频）时产出缺轨 TS。
                self.pending_media_bytes = self.pending_media_bytes.saturating_add(buf.len());
                self.pending_media.push(buf);
                if self.pending_media_bytes > MAX_PENDING_MEDIA_BYTES {
                    let end = missing_track_end(self.audio_media_seen, self.video_media_seen);
                    tracing::error!(code = %end.code, "FLV 流首段长时间缺少音视频轨，拒绝创建分片");
                    self.fatal = Some(end);
                    self.cancel.cancel();
                    self.pending_media.clear();
                    self.pending_media_bytes = 0;
                }
                return;
            }
            self.write_head();
            if !self.head_written {
                // 前导没写成功，媒体 tag 也不能先落盘（否则文件头不在最前）。
                return;
            }
            for pending in std::mem::take(&mut self.pending_media) {
                // 首轮媒体包含首个关键帧/音频帧，满载时等待而不是丢弃。
                self.send_media(pending, true);
            }
            self.pending_media_bytes = 0;
        }
        self.send_media(buf, false);
    }

    /// 写一个已编码好的 FLV 媒体 tag 字节块。
    ///
    /// `critical=true`（script/sequence header、首轮缓存媒体）时写队列满载
    /// 绝不丢包：等待排空，超过 `CRITICAL_TAG_WAIT_MS` 或转封进程报错则终止本轮，
    /// 避免丢掉视频参数/首帧后产出无视频轨或不可解码的 TS。
    fn send_media(&mut self, buf: Vec<u8>, critical: bool) {
        let len = buf.len() as u64;
        let Some(w) = self.writer.as_ref() else {
            return;
        };
        // FLV tag 的 timestamp 是流内绝对时间，不是片内时长；传给写线程会
        // 被当 duration 累加（UI 曾因此显示 1113 小时）。FLV 不做 tfdt patch，
        // 进度时长统一由 engine 按 run 墙钟算，这里传 0。
        let frag = Fragment::media(self.seq, 0, buf);
        if !w.send_wait(frag.clone(), 500) {
            // 写线程（或 TS 转封进程）已报错时不能当「队列满载」静默丢 tag：
            // 否则文件冻结、读流仍在刷新 activity，永远判不到停。
            if let Some(err) = w.take_error() {
                tracing::error!(error = %err, "FLV 写线程失败，终止录制");
                self.finished = true;
                self.fatal = Some(StreamEnd::storage(
                    MediaEnd::Fatal,
                    "flv_io_failed",
                    format!("FLV 写入失败：{err}"),
                ));
                self.cancel.cancel();
                return;
            }
            if critical {
                let deadline =
                    vigilrec_config::clock::mono() + Duration::from_millis(CRITICAL_TAG_WAIT_MS);
                loop {
                    if self.cancel.is_cancelled() {
                        return;
                    }
                    if w.send_wait(frag.clone(), 500) {
                        break;
                    }
                    if let Some(err) = w.take_error() {
                        tracing::error!(error = %err, "FLV 关键 tag 写入失败，终止录制");
                        self.finished = true;
                        self.fatal = Some(StreamEnd::storage(
                            MediaEnd::Fatal,
                            "flv_io_failed",
                            format!("FLV 写入失败：{err}"),
                        ));
                        self.cancel.cancel();
                        return;
                    }
                    if vigilrec_config::clock::mono() >= deadline {
                        tracing::error!(
                            media = %self.media.display(),
                            wait_ms = CRITICAL_TAG_WAIT_MS,
                            "FLV 关键 tag 写队列长时间满载，终止录制避免产出缺轨文件"
                        );
                        self.finished = true;
                        self.fatal = Some(StreamEnd::storage(
                            MediaEnd::Fatal,
                            "flv_io_failed",
                            "FLV 关键前导/首轮媒体写入超时，终止录制避免缺轨".to_string(),
                        ));
                        self.cancel.cancel();
                        return;
                    }
                }
            } else {
                tracing::warn!(
                    media = %self.media.display(),
                    "FLV 写队列持续满载 500ms，丢一个 tag"
                );
                return;
            }
        }
        self.seq += 1;
        self.rotate.add_bytes(len);
        self.written_this_connection += len;
        self.total_bytes += len;
        self.total_fragments += 1;
        self.last_write_wall_ms = now_ms();
    }

    /// 首个真实媒体落盘前才创建 part0 文件。
    ///
    /// 开录时只登记 P01 路径、不创建文件：否则连接只给元数据就断会留下
    /// 0 字节 P01，随后被清理，第一个有用的分片被迫叫 P02。延迟到这里，
    /// P01 一定对应第一份真实媒体。
    fn ensure_writer(&mut self) -> bool {
        if self.writer.is_some() {
            return true;
        }
        let path = self
            .part_list
            .first()
            .map(|p| p.media_path.clone())
            .unwrap_or_else(|| self.media.clone());
        let spawned = if self.ts_output {
            TsWriter::spawn(writer_cfg(&path), &self.ffmpeg, TsInputKind::Flv)
                .map(|w| FlvPartWriter::Ts(Box::new(w)))
        } else {
            SessionWriter::spawn(writer_cfg(&path)).map(FlvPartWriter::Raw)
        };
        match spawned {
            Ok(w) => {
                if let Some(slot) = &self.progress {
                    if let Ok(mut guard) = slot.lock() {
                        *guard = Some(w.progress_handle());
                    }
                }
                self.writer = Some(w);
                true
            }
            Err(e) => {
                tracing::error!(
                    error = %e,
                    path = %path.display(),
                    "FLV 创建首片文件失败，结束录制"
                );
                self.finished = true;
                self.fatal = Some(StreamEnd::storage(
                    MediaEnd::Fatal,
                    "flv_io_failed",
                    format!("FLV 创建首片文件失败：{e}"),
                ));
                false
            }
        }
    }

    /// 写当前 part 的文件头与前导（每个 part 只写一次）。
    ///
    /// 只有第一个音视频 tag 到来时才调用：文件也是此刻才创建，没有媒体就
    /// 相等于没有 part，不会留下任何残片。
    fn write_head(&mut self) {
        if self.head_written || self.fatal.is_some() {
            return;
        }
        let head = compose_head(&self.preamble, &self.pending_head);
        // 全平台音视频轨闸门（提前拦截）：FLV 文件头声明缺音频/视频轨时直接报错收工，
        // 不创建 P01、不写任何媒体字节，绝不产出无音轨或无视频轨文件。
        if let Ok(header) = FlvHeader::parse(&head) {
            if !header.has_audio() {
                tracing::error!("FLV 流文件头声明无音频轨，拒绝录制无音频文件");
                self.fatal = Some(StreamEnd::infra(
                    MediaEnd::Fatal,
                    "flv.missing_audio",
                    "FLV 流文件头声明无音频轨，拒绝录制无音频文件".to_string(),
                ));
                self.cancel.cancel();
                return;
            }
            if !header.has_video() {
                tracing::error!("FLV 流文件头声明无视频轨，拒绝录制无视频轨文件");
                self.fatal = Some(StreamEnd::infra(
                    MediaEnd::Fatal,
                    "flv.missing_video",
                    "FLV 流文件头声明无视频轨，拒绝录制无视频轨文件".to_string(),
                ));
                self.cancel.cancel();
                return;
            }
        }
        if !self.ensure_writer() {
            return;
        }
        let Some(w) = self.writer.as_ref() else {
            return;
        };
        if !w.send_wait(Fragment::init(0, head), 500) {
            if let Some(err) = w.take_error() {
                tracing::error!(error = %err, "FLV 写线程失败，终止录制");
                self.finished = true;
                self.fatal = Some(StreamEnd::storage(
                    MediaEnd::Fatal,
                    "flv_io_failed",
                    format!("FLV 写入失败：{err}"),
                ));
                self.cancel.cancel();
                return;
            }
            tracing::warn!("FLV 前导写队列持续满载 500ms，等待下一个 tag 重试");
            return;
        }
        self.pending_head.clear();
        self.head_written = true;
    }

    /// 轮转：收尾当前分片，开新文件并重写前导。
    fn rotate_now(&mut self, base_ts: u32) {
        // 首片还没有任何媒体落盘（文件都没创建）：此刻切 P02 只会白留一个
        // 空 P01，把「第一个有用的分片」挤成 P02。忽略这次轮转，只把切分
        // 基准重置到当前帧；媒体随后写入 P01，后续再按真实阈值切。
        if self.writer.is_none() {
            self.rotate.restart(u64::from(base_ts));
            self.seq = 0;
            return;
        }
        if let Some(w) = self.writer.take() {
            let _ = w.finish();
        }
        // 关闭合并时 part0 走单片模板、名字里没有 `-Pnn`：先把它就地改名成
        // `-P01`，否则第一个续片会拼成 `-P02`，编号出现空档（§6）。
        self.promote_part0();
        // 会话台账的 part_no 是 0 起的（part0=0），文件名 `-Pnn` 是 1 起的，
        // 两者差 1。绝不能用「轮转次数」直接拼文件名：part0 本身已命名为
        // `-P01` 时（开启合并的默认路径），第一次轮转会拼出同名文件，
        // `File::create` 会把首片整个截断。
        let next_part_no = u32::try_from(self.part_list.len()).unwrap_or(u32::MAX);
        let started = now_ms();
        // `self.media` 是本次 run 的分片路径，名字里可能已带 `-Pnn`。公共
        // helper 会剥掉旧后缀、把基名时间戳换成**本片自己的开录时刻**，再拼
        // `-P{part_no+1:02}`——与 HLS 续录片同一命名口径（§6）。
        let next = next_part_media_path(&self.media, started, next_part_no);
        // 防御：自定义模板没有时间戳时仍可能撞上当前文件，追加开录时刻兜底，
        // 绝不能对正在/已录的 part0 做 `File::create`（那等于清空首片）。
        let next = if next == self.media {
            let dir = self.media.parent().unwrap_or_else(|| Path::new(""));
            let stem = self
                .media
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("flv");
            let ext = self
                .media
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("flv");
            dir.join(format!("{stem}-{started}.{ext}"))
        } else {
            next
        };
        let spawned = if self.ts_output {
            TsWriter::spawn(writer_cfg(&next), &self.ffmpeg, TsInputKind::Flv)
                .map(|w| FlvPartWriter::Ts(Box::new(w)))
        } else {
            SessionWriter::spawn(writer_cfg(&next)).map(FlvPartWriter::Raw)
        };
        match spawned {
            Ok(w) => {
                if let Some(slot) = &self.progress {
                    if let Ok(mut guard) = slot.lock() {
                        *guard = Some(w.progress_handle());
                    }
                }
                self.part_started_ms = started;
                let info = PartRef {
                    run_id: 0,
                    part_no: next_part_no,
                    media_path: next.clone(),
                    index_path: vigilrec_state::layout::index_path(&next),
                    started_ms: started,
                    container: if self.ts_output { "ts" } else { "flv" }.to_string(),
                };
                // 先登记再开写：写线程可能几千毫秒就把阈值打满，台账必须早于
                // 第一字节存在，否则滚动合并/清理都会漏掉这一片。
                // 同一次回调把「上一片封口 + 本片开写」一起交出去：消费方
                // 只消费事件，不用再靠 part_no 差一推断谁刚结束。
                if let (Some(prev), Some(hook)) = (self.part_list.last(), self.on_part.as_ref()) {
                    let sealed = PartSealed {
                        run_id: prev.run_id,
                        part_no: prev.part_no,
                        media_path: prev.media_path.clone(),
                        index_path: prev.index_path.clone(),
                        started_ms: prev.started_ms,
                        ended_ms: started,
                        bytes: self.rotate.bytes(),
                        duration_ms: u64::try_from((started - prev.started_ms).max(0))
                            .unwrap_or(u64::MAX),
                        container: prev.container.clone(),
                        split_reason: SplitReason::Threshold,
                    };
                    hook(&PartBoundary::rotate(sealed, info.clone()));
                }
                self.part_list.push(info);
                self.writer = Some(w);
                // 新分片同样等第一个真实音频 tag 到达后再落头写盘：
                // 文件出现时已带音轨。轮转由媒体关键帧触发，当前 tag 随后的
                // `push_tag` 会在音频到达时补写前导与缓存的视频 tag。
                self.head_written = false;
                self.part_ts_base = None;
                self.pending_head.clear();
                self.audio_media_seen = false;
                self.video_media_seen = false;
                self.pending_media.clear();
                self.pending_media_bytes = 0;
                self.rotate.restart(u64::from(base_ts));
                self.seq = 0;
            }
            Err(e) => {
                tracing::error!(error = %e, path = %next.display(), "FLV 轮转开新文件失败，结束录制");
                self.finished = true;
                self.fatal = Some(StreamEnd::storage(
                    MediaEnd::Fatal,
                    "flv_io_failed",
                    format!("FLV 轮转开新文件失败：{e}"),
                ));
            }
        }
    }

    /// 首次切分前把未带 `-Pnn` 的 part0 就地改名成 `-P01`（媒体 + `.idx`）。
    ///
    /// 只在关闭合并的单片模板下发生：开启合并时 part0 本来就是 `-P01`。
    /// 此刻 part0 已封口（写线程已 finish），rename 不会与写入竞争。
    fn promote_part0(&mut self) {
        if self.part_list.len() != 1 {
            return;
        }
        let Some(part0) = self.part_list.first_mut() else {
            return;
        };
        let raw = part0
            .media_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if vigilrec_state::layout::strip_part_suffix(raw) != raw {
            return;
        }
        let dir = part0
            .media_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_path_buf();
        let ext = part0
            .media_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("flv");
        let media = dir.join(format!("{raw}-P01.{ext}"));
        let index = vigilrec_state::layout::index_path(&media);
        if let Err(e) = std::fs::rename(&part0.media_path, &media) {
            tracing::warn!(
                error = %e,
                path = %part0.media_path.display(),
                "part0 改名 -P01 失败，首个续片编号仍从 P02 起"
            );
            return;
        }
        let _ = std::fs::rename(&part0.index_path, &index);
        part0.media_path = media;
        part0.index_path = index;
    }

    /// 收尾，返回 `(字节, 分片)`。
    fn close(&mut self) -> (u64, u64) {
        if let Err(e) = self.flush_pending() {
            tracing::warn!(error = %e, "FLV 关闭前余量解析失败，已写数据保留");
        }
        let had_writer = self.writer.is_some();
        if let Some(w) = self.writer.take() {
            if let Some(s) = w.finish() {
                self.total_bytes = self.total_bytes.max(s.bytes);
                self.total_fragments = self.total_fragments.max(s.fragments);
            }
        }
        // 整条 run 没有任何媒体落盘（P01 文件从未创建）：不伪造封口事件，
        // 交给 engine 把 part0 判 Failed。0 字节文件从未存在，也无需清理，
        // 更不会占掉「第一个有用的分片」的 P01 编号。
        if !had_writer && self.total_bytes == 0 {
            self.finished = true;
            return (0, 0);
        }
        // run 收尾：最后一片也要发封口事件，否则 L3a 的台账里这片永远是
        // Recording，合并/清理都看不到它。字节数以文件实际大小为准（写线程
        // 可能丢过尾部，台账要反映真实落盘量）。
        let now = now_ms();
        if let (Some(last), Some(hook)) = (self.part_list.last(), self.on_part.as_ref()) {
            let bytes = std::fs::metadata(&last.media_path)
                .map(|m| m.len())
                .unwrap_or(0);
            let sealed = PartSealed {
                run_id: last.run_id,
                part_no: last.part_no,
                media_path: last.media_path.clone(),
                index_path: last.index_path.clone(),
                started_ms: last.started_ms,
                ended_ms: now,
                bytes,
                duration_ms: u64::try_from((now - last.started_ms).max(0)).unwrap_or(u64::MAX),
                container: last.container.clone(),
                split_reason: SplitReason::Interrupted,
            };
            hook(&PartBoundary::final_seal(sealed));
        }
        self.finished = true;
        (self.total_bytes, self.total_fragments)
    }

    /// 把未达 `read_buf` 的余量喂给拼接器。
    fn flush_pending(&mut self) -> Result<(), NetError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.pending);
        let result = self.process(&batch);
        // 保留容量，避免每批重新分配。
        let mut reuse = batch;
        reuse.clear();
        self.pending = reuse;
        result
    }

    /// 解析一批字节：先缓存前导，再去重，最后交给拼接器与 tag 切分。
    fn process(&mut self, data: &[u8]) -> Result<(), NetError> {
        // 顺序铁律：先缓存前导，再去重（见模块文档第 1 条）。
        self.preamble.observe_chunk(data);
        let (trimmed, _dropped) = self.dedupe.trim(data);
        if trimmed.is_empty() {
            return Ok(());
        }
        let spliced = self
            .splicer
            .feed(&trimmed)
            .map_err(|e| NetError::Decode(format!("FLV 解析失败：{e}")))?;
        if spliced.is_empty() {
            return Ok(());
        }
        let (tags, _consumed) = split_tags_any_header(&spliced)
            .map_err(|e| NetError::Decode(format!("FLV 切分失败：{e}")))?;
        for tag in tags {
            // 分片基准必须锚在**第一帧真正的媒体**上，不能锚在 sequence header。
            //
            // 实测（草莓/鲍鱼）：前三个 tag 是 script、AVC seq header、AAC seq
            // header，时间戳都是 0；第一个真实视频帧的绝对时间戳是 12955164ms。
            // 旧逻辑把 seq header 当成「首个媒体 tag」把基准 rest 到 0，于是第一
            // 个真实帧立刻被判定「超过 max_duration」触发轮转，切出一个只有
            // 前导的 215B 空片——每个连接都发生一次，所有平台都可能踩到。
            let seq = is_seq_header(&tag);
            if !self.split_initialized && !matches!(tag.tag_type, TagType::Script) && !seq {
                self.rotate.restart(u64::from(tag.timestamp));
                self.split_initialized = true;
            }
            // 分片边界只看关键帧：按字节硬切会把一个视频帧切两半。
            if matches!(self.rotate.observe(&tag), FlvRotate::Rotate) {
                self.rotate_now(tag.timestamp);
            }
            self.push_tag(&tag);
            if self.finished {
                break;
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ChunkSink for FlvSink {
    async fn on_head(&mut self, head: &StreamHead) -> Result<(), NetError> {
        if head.status != 200 {
            return Err(NetError::Status {
                status: head.status,
                url: String::new(),
            });
        }
        Ok(())
    }

    async fn chunk(&mut self, data: &[u8]) -> Result<(), NetError> {
        if self.cancel.is_cancelled() {
            // 用 `Timeout` 而不是自造变体：取消对上层就是「这条流不该继续读了」，
            // 主循环看到取消标志后不会再重连。
            return Err(NetError::Timeout("已取消".to_string()));
        }
        self.activity.store(now_ms(), Ordering::Relaxed);
        if data.is_empty() {
            return Ok(());
        }
        // 攒够一次读缓冲再解析：小包频繁进拼接器会让 tag 切分反复搬移，
        // `recorder.flv.buf_size_kb` 就是这里的批大小。
        self.pending.extend_from_slice(data);
        if self.pending.len() < self.read_buf {
            return Ok(());
        }
        self.flush_pending()
    }
}

/// 判一个路径是否像 FLV 文件。
pub fn looks_like_flv(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("flv"))
}

/// 判一个 tag 是不是关键帧（诊断用）。
pub fn is_keyframe(tag: &FlvTag<'_>) -> bool {
    parse_video_tag(tag.data).is_some_and(|v| v.is_keyframe())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn flv_extension_is_detected() {
        assert!(looks_like_flv(Path::new("a/b/c.FLV")));
        assert!(!looks_like_flv(Path::new("a/b/c.mp4")));
    }

    #[test]
    fn new_part_media_timestamps_are_relative_to_first_media_tag() {
        let tag = |t: TagType, data: &'static [u8], ts: u32| FlvTag {
            tag_type: t,
            timestamp: ts,
            data,
            offset: 0,
            total_len: 11 + data.len() + 4,
        };
        let mut base = None;
        // 新 part 前导配置头为 0；源绝对流时间已 4 小时（14_400_000ms）。
        assert_eq!(
            part_relative_ts(&mut base, &tag(TagType::Video, &[0x17, 0x00], 14_400_000)),
            0
        );
        assert_eq!(
            part_relative_ts(&mut base, &tag(TagType::Audio, &[0xaf, 0x00], 14_400_000)),
            0
        );
        assert_eq!(
            part_relative_ts(&mut base, &tag(TagType::Video, &[0x17, 0x01], 14_400_000)),
            0
        );
        assert_eq!(
            part_relative_ts(&mut base, &tag(TagType::Audio, &[0xaf, 0x01], 14_400_020)),
            20
        );
    }

    #[test]
    fn missing_track_gate_rejects_audio_only_and_video_only() {
        let no_video = missing_track_end(true, false);
        assert_eq!(no_video.code, "flv.missing_video");
        assert_eq!(no_video.kind, MediaEnd::Fatal);
        let no_audio = missing_track_end(false, true);
        assert_eq!(no_audio.code, "flv.missing_audio");
        assert_eq!(no_audio.kind, MediaEnd::Fatal);
    }

    #[test]
    fn seq_header_tags_are_recognized_but_media_are_not() {
        let tag = |t: TagType, data: &'static [u8]| FlvTag {
            tag_type: t,
            timestamp: 0,
            data,
            offset: 0,
            total_len: 11 + data.len() + 4,
        };
        // AVC seq header [0x17,0x00] / AAC seq header [0xAF,0x00]
        assert!(is_seq_header(&tag(TagType::Video, &[0x17, 0x00])));
        assert!(is_seq_header(&tag(TagType::Audio, &[0xAF, 0x00])));
        // 真实媒体帧不是 sequence header
        assert!(!is_seq_header(&tag(TagType::Video, &[0x17, 0x01])));
        assert!(!is_seq_header(&tag(TagType::Audio, &[0xAF, 0x01])));
        // script tag 单独按类型排除，不属于 sequence header 判定
        assert!(!is_seq_header(&tag(TagType::Script, &[])));
    }

    #[test]
    fn compose_head_falls_back_to_standard_header_plus_pending() {
        let pending = vec![vec![
            0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]];
        let head = compose_head(&FlvPreambleCache::new(), &pending);
        assert!(head.starts_with(b"FLV"));
        assert!(head.ends_with(&pending[0]));
    }

    #[test]
    fn compose_head_backfills_seq_header_captured_after_header_chunk() {
        let header = vigilrec_media::flv::FlvHeader::parse(&file_header_block()).unwrap();
        let mut preamble = FlvPreambleCache::new();
        preamble.file_header = Some(header);
        // 读缓冲把视频 sequence header 切到下一块：前导缓存没它，pending 有。
        let pending = vec![vec![0x09u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]];
        let head = compose_head(&preamble, &pending);
        assert!(head.starts_with(b"FLV"));
        assert!(head.ends_with(&pending[0]));
    }

    #[test]
    fn tuning_defaults_and_clamps_match_doc() {
        // reconnect_delay_max：0 → 5s；显式值收敛到 1–30s。
        assert_eq!(effective_reconnect_delay_max_ms(0), 5_000);
        assert_eq!(effective_reconnect_delay_max_ms(-1), 5_000);
        assert_eq!(effective_reconnect_delay_max_ms(1), 1_000);
        assert_eq!(effective_reconnect_delay_max_ms(60), 30_000);
        // buf_size_kb：0 → 64KB；显式值收敛到 32–256KB。
        assert_eq!(effective_buf_size_bytes(0), 64 * 1024);
        assert_eq!(effective_buf_size_bytes(1), 32 * 1024);
        assert_eq!(effective_buf_size_bytes(999), 256 * 1024);
        // rw_timeout_sec：0 → 15s；stall = max(1, rw/2)，give_up = rw。
        assert_eq!(effective_rw_timeout_sec(0), 15);
        assert_eq!(stall_threshold_ms(15), 7_000);
        assert_eq!(give_up_threshold_ms(15), 15_000);
        assert_eq!(stall_threshold_ms(1), 1_000);
        assert!(RECONNECT_BACKOFF_MIN_MS <= effective_reconnect_delay_max_ms(1));
    }

    #[test]
    fn idle_limit_uses_config_and_falls_back_to_builtin() {
        assert_eq!(idle_reconnect_limit(0), MAX_IDLE_RECONNECTS);
        assert_eq!(idle_reconnect_limit(-3), MAX_IDLE_RECONNECTS);
        assert_eq!(idle_reconnect_limit(2), 2);
        assert_eq!(idle_reconnect_limit(i64::MAX), u32::MAX);
    }

    /// 一个永远不返回数据的客户端：验证读超时看门狗真的会掐连接并按
    /// `max_retries` 判死，而不是无限挂着。
    struct HangingClient;

    #[async_trait::async_trait]
    impl HttpClient for HangingClient {
        async fn get(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, NetError> {
            Err(NetError::Request("测试未实现".into()))
        }

        async fn post(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _body: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, NetError> {
            Err(NetError::Request("测试未实现".into()))
        }

        async fn head(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<u16, NetError> {
            Ok(0)
        }

        async fn get_stream(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _sink: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            std::future::pending::<()>().await;
            unreachable!("pending 永不返回")
        }
    }

    #[tokio::test]
    async fn read_timeout_fires_and_gives_up_after_idle_limit() {
        let dir = tempfile::tempdir().unwrap();
        let job = FlvJob {
            client: Arc::new(HangingClient),
            url: "http://127.0.0.1/stream.flv".into(),
            headers: Vec::new(),
            ffmpeg_path: "ffmpeg".into(),
            ts_output: false,
            resolver: None,
            media: dir.path().join("idle.flv"),
            max_duration_sec: 0,
            max_size_mb: 0,
            max_retries: 1,
            rw_timeout_sec: 1,
            buf_size_kb: 0,
            reconnect_delay_max: 0,
            started_ms: 0,
            on_part: None,
            progress: None,
            cancel: CancelFlag::new(),
        };
        let end = record_flv(job).await.unwrap_err();
        assert_eq!(end.code, "stream_ended");
        assert_eq!(end.kind, MediaEnd::StreamEnded);
    }

    /// 一个永远回 404 的客户端：验证「CDN 已撤流」走统一结束码，且不必等满
    /// 零字节重连上限（否则主播下播后面板要多挂 5 分钟，日志还会刷 WARN）。
    struct GoneClient;

    #[async_trait::async_trait]
    impl HttpClient for GoneClient {
        async fn get(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, NetError> {
            Err(NetError::Request("测试未实现".into()))
        }

        async fn post(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _body: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, NetError> {
            Err(NetError::Request("测试未实现".into()))
        }

        async fn head(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<u16, NetError> {
            Ok(404)
        }

        async fn get_stream(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _sink: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            Ok(StreamHead {
                status: 404,
                headers: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn consecutive_not_found_ends_with_stream_ended() {
        let dir = tempfile::tempdir().unwrap();
        let job = FlvJob {
            client: Arc::new(GoneClient),
            url: "http://127.0.0.1/stream.flv".into(),
            headers: Vec::new(),
            ffmpeg_path: "ffmpeg".into(),
            ts_output: false,
            resolver: None,
            media: dir.path().join("gone.flv"),
            max_duration_sec: 0,
            max_size_mb: 0,
            max_retries: 30,
            rw_timeout_sec: 1,
            buf_size_kb: 0,
            reconnect_delay_max: 0,
            started_ms: 0,
            on_part: None,
            progress: None,
            cancel: CancelFlag::new(),
        };
        let end = record_flv(job).await.unwrap_err();
        assert_eq!(end.code, "stream_ended");
        assert!(end.message.contains("404"), "{}", end.message);
    }

    /// 按调用序号返回预设失败的客户端（用于验证重试计数与地址刷新）。
    enum Reply {
        NotFound,
        Timeout,
    }

    struct ScriptedClient {
        calls: Arc<std::sync::Mutex<Vec<String>>>,
        replies: Vec<Reply>,
    }

    #[async_trait::async_trait]
    impl HttpClient for ScriptedClient {
        async fn get(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, NetError> {
            Err(NetError::Request("测试未实现".into()))
        }

        async fn post(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _body: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, NetError> {
            Err(NetError::Request("测试未实现".into()))
        }

        async fn head(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<u16, NetError> {
            Ok(0)
        }

        async fn get_stream(
            &self,
            url: &str,
            _headers: &vigilrec_net::Headers,
            _sink: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            let idx = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(url.to_string());
                calls.len() - 1
            };
            match self.replies.get(idx) {
                Some(Reply::NotFound) => Err(NetError::Status {
                    status: 404,
                    url: String::new(),
                }),
                Some(Reply::Timeout) => Err(NetError::Timeout("测试超时".into())),
                None => Err(NetError::Request("脚本已耗尽".into())),
            }
        }
    }

    struct FixedResolver {
        reply: FlvRefresh,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl FlvResolver for FixedResolver {
        async fn re_resolve(&self) -> FlvRefresh {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.reply.clone()
        }
    }

    #[tokio::test]
    async fn mixed_404_and_timeout_still_hits_idle_budget() {
        // 404 与超时交替时，两个计数不能互相抵消导致无限重连：总零数据预算
        // 必须照常累加并在 max_retries 后收敛。
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let client = ScriptedClient {
            calls: calls.clone(),
            replies: vec![
                Reply::NotFound,
                Reply::Timeout,
                Reply::NotFound,
                Reply::Timeout,
            ],
        };
        let job = FlvJob {
            client: Arc::new(client),
            url: "http://127.0.0.1/old.flv".into(),
            headers: Vec::new(),
            ffmpeg_path: "ffmpeg".into(),
            ts_output: false,
            resolver: None,
            media: dir.path().join("mixed.flv"),
            max_duration_sec: 0,
            max_size_mb: 0,
            max_retries: 4,
            rw_timeout_sec: 1,
            buf_size_kb: 0,
            reconnect_delay_max: 1,
            started_ms: 0,
            on_part: None,
            progress: None,
            cancel: CancelFlag::new(),
        };
        let end = record_flv(job).await.unwrap_err();
        assert_eq!(end.code, "stream_ended");
        assert!(end.message.contains("连续 4 次"), "{}", end.message);
        assert_eq!(calls.lock().unwrap().len(), 4, "不能继续重试或死循环");
    }

    #[tokio::test]
    async fn reconnect_swaps_to_fresh_url_from_resolver() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let resolver_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let client = ScriptedClient {
            calls: calls.clone(),
            replies: vec![Reply::NotFound, Reply::Timeout],
        };
        let job = FlvJob {
            client: Arc::new(client),
            url: "http://127.0.0.1/old.flv".into(),
            headers: Vec::new(),
            ffmpeg_path: "ffmpeg".into(),
            ts_output: false,
            resolver: Some(Arc::new(FixedResolver {
                reply: FlvRefresh::Swapped {
                    url: "http://127.0.0.1/new.flv".into(),
                    headers: vec![("x-test".into(), "1".into())],
                },
                calls: resolver_calls.clone(),
            })),
            media: dir.path().join("swap.flv"),
            max_duration_sec: 0,
            max_size_mb: 0,
            max_retries: 2,
            rw_timeout_sec: 1,
            buf_size_kb: 0,
            reconnect_delay_max: 1,
            started_ms: 0,
            on_part: None,
            progress: None,
            cancel: CancelFlag::new(),
        };
        let end = record_flv(job).await.unwrap_err();
        assert_eq!(end.code, "stream_ended");
        let urls = calls.lock().unwrap().clone();
        assert_eq!(
            urls,
            vec![
                "http://127.0.0.1/old.flv".to_string(),
                "http://127.0.0.1/new.flv".to_string(),
            ],
            "404 后必须用刷新出的新地址继续重连"
        );
        assert_eq!(resolver_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn not_recordable_refresh_ends_as_stream_ended() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let resolver_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let client = ScriptedClient {
            calls: calls.clone(),
            replies: vec![Reply::NotFound],
        };
        let job = FlvJob {
            client: Arc::new(client),
            url: "http://127.0.0.1/old.flv".into(),
            headers: Vec::new(),
            ffmpeg_path: "ffmpeg".into(),
            ts_output: false,
            resolver: Some(Arc::new(FixedResolver {
                reply: FlvRefresh::NotRecordable("offline".into()),
                calls: resolver_calls.clone(),
            })),
            media: dir.path().join("offline.flv"),
            max_duration_sec: 0,
            max_size_mb: 0,
            max_retries: 30,
            rw_timeout_sec: 1,
            buf_size_kb: 0,
            reconnect_delay_max: 1,
            started_ms: 0,
            on_part: None,
            progress: None,
            cancel: CancelFlag::new(),
        };
        let end = record_flv(job).await.unwrap_err();
        assert_eq!(end.code, "stream_ended");
        assert!(end.message.contains("不可播"), "{}", end.message);
        assert_eq!(calls.lock().unwrap().len(), 1, "平台确认不可播后应立刻收尾");
        assert_eq!(resolver_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }
}

#[cfg(test)]
mod part_ts_tests {
    use super::part_relative_ts;
    use vigilrec_media::flv::{FlvTag, TagType};

    #[test]
    fn mid_part_seq_header_keeps_relative_ts() {
        let mut base = None;
        let media0 = FlvTag {
            tag_type: TagType::Video,
            timestamp: 100_000,
            data: &[0x17, 0x01],
            offset: 0,
            total_len: 17,
        };
        assert_eq!(part_relative_ts(&mut base, &media0), 0);
        // 首媒体前的前导 seq header（另一片 base=None）写 0。
        let mut lead_base = None;
        let lead_sh = FlvTag {
            tag_type: TagType::Video,
            timestamp: 99_900,
            data: &[0x17, 0x00],
            offset: 0,
            total_len: 17,
        };
        assert_eq!(part_relative_ts(&mut lead_base, &lead_sh), 0);
        // 片内 165s 处重连/重发 sequence header：必须平移到 65s 而非 0，避免 DTS 回跳。
        let mid_sh = FlvTag {
            tag_type: TagType::Video,
            timestamp: 165_000,
            data: &[0x17, 0x00],
            offset: 0,
            total_len: 17,
        };
        assert_eq!(part_relative_ts(&mut base, &mid_sh), 65_000);
    }
}
