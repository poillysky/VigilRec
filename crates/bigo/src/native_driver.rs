//! BIGO 原生（Native TCP）录制驱动（`StreamPlan::Native`）。
//!
//! 与 FLV 一样是一条连续媒体流，但字节由 [`crate::NativeTsMux`] 直接
//! 封装成 MPEG-TS：**零转码、零 remux**，落盘后缀固定 `.ts`。参考实现：
//! `refs/bigo-live-recorder/internal/bigo/native_capture.go`。
//!
//! ## 关键行为
//!
//! - **分片只在关键帧切**：按字节硬切会把 GOP 切两半，两个文件都花屏。
//! - **每个 part 一套 TS 时钟**（PAT/PMT/连续计数器从零开始），断线重连
//!   复用同一时钟，保证同一 part 内时间轴连续。
//! - **断线重连**：原生 TCP 抖动是常态。重连前通过 `refresh` 重新解析房间，
//!   拿到新票据/新代理；重连成功后在**同一 part 内** reset 续写（共享时钟接续
//!   媒体时间轴），只有视频 codec 变化才切新分片。若房间已换或下播，立即正常
//!   收尾。
//! - **时钟错误也重连**：`NativeTsError::Clock` 表示时间戳跳变，参考实现
//!   新建媒体连接后继续写同一个文件。

use std::io::{self, Write as IoWrite};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::sleep;
use vigilrec_contract::{
    MediaEnd, PartBoundary, PartRef, PartSealed, Recovery, SplitReason, StreamEnd,
};
use vigilrec_media::writer::{
    Fragment, ProgressCounters, SessionWriter, WriteSummary, WriterConfig, WRITE_QUEUE_CAP,
};
use vigilrec_media::CancelFlag;
use vigilrec_state::layout::next_part_media_path;

use crate::{
    CancelToken, NativeMediaFrame, NativeMediaSession, NativeTsClock, NativeTsError, NativeTsMux,
    PJoinChannelRes,
};

/// 参考 `nativeRecoveryAttempts = 3`：连续多次恢复失败就收尾。
pub const MAX_RECONNECT_ATTEMPTS: u32 = 3;
/// 参考 `nativeRecoveryDelay = 5s`：两次恢复尝试之间的固定间隔。
pub const RECONNECT_DELAY_MS: u64 = 5_000;
/// 单次完整重新解析的超时（对齐参考 `25s`）。
pub const REFRESH_TIMEOUT: Duration = Duration::from_secs(25);
/// 单个 TS 写分片的目标批大小。TS 包只有 188 字节，逐包入队会压垮写线程。
const TS_SINK_BUFFER: usize = 64 * 1024;

/// part 边界回调：驱动所在线程同步调用，**不能阻塞**。
pub type PartHook = Box<dyn Fn(&PartBoundary) + Send + Sync>;
pub(crate) type SharedPartHook = Arc<dyn Fn(&PartBoundary) + Send + Sync>;

/// 分片路径命名回调：`(part_no, started_ms) -> path`。
///
/// 单流沿用 `next_part_media_path`；分轨需要带 `_u<uid>` 的命名（docs/03 §6），
/// 由调用方注入，录制器不认识房间/发言人语义。
pub(crate) type PartNamer = Arc<dyn Fn(u32, i64) -> PathBuf + Send + Sync>;

/// 当前分片写线程的进度账本槽。
pub type ProgressSlot = Arc<std::sync::Mutex<Option<Arc<ProgressCounters>>>>;

/// 断线后重新解析房间的结果。
pub enum NativeRefreshOutcome {
    /// 同一场直播、同一主播：用新票据/新代理重连。
    Channel(PJoinChannelRes),
    /// 已下播 / 换房 / 已切换为网页播放：正常收尾，交给下一轮编排。
    Ended,
    /// 临时失败：保留现有票据继续重试。
    Failed(String),
}

/// 平台重新解析回调。
pub type NativeRefresh = Arc<
    dyn Fn() -> Pin<Box<dyn std::future::Future<Output = NativeRefreshOutcome> + Send>>
        + Send
        + Sync,
>;

/// 一次 Native 录制任务。
pub struct NativeJob {
    /// 首次连接使用的 pJoinChannel 票据与路由。
    ///
    /// 只收票据本身而不收 `sources::NativePlan`：`sources` 已依赖本 crate，
    /// 反向取 plan 会成环；`proxy` 由装配层解析成 `media_proxy` 后传入。
    pub channel: PJoinChannelRes,
    /// 开播主播 uid（Native 登录/订阅要用）。
    pub owner_uid: u32,
    /// part0 的 `.ts` 落盘路径。
    pub media: PathBuf,
    /// 单 part 最长时长（秒，0=不限）。
    pub max_duration_sec: i64,
    /// 单 part 最大体积（MiB，0=不限）。
    pub max_size_mb: i64,
    /// 单次恢复尝试上限（`recorder.max_retries`，0=内置 3）。
    pub max_retries: i64,
    /// 重连退避上限（`recorder.flv.reconnect_delay_max`，0=内置 5s）。
    pub reconnect_delay_max: i64,
    /// part0 开录墙钟毫秒。
    pub started_ms: i64,
    /// 轮转出一个新分片时的回调（engine 当场登记台账）。
    pub on_part: Option<PartHook>,
    /// 当前分片写线程的进度账本槽。
    pub progress: Option<ProgressSlot>,
    /// 断线重连前的重新解析回调。
    pub refresh: Option<NativeRefresh>,
    /// 原生媒体 TCP 拨号所用的代理（`http(s)://` / `socks5://`；空/`direct` = 直连）。
    ///
    /// BIGO 原生媒体服务器同样对源 IP 做地域限制，直连时频繁超时/被取消；与
    /// Linkd 复用同一 api 腿代理出口，可显著降低重连与无效切片。
    pub media_proxy: Option<String>,
    pub cancel: CancelFlag,
}

/// 录制结果。
#[derive(Debug)]
pub struct NativeResult {
    pub bytes: u64,
    pub fragments: u64,
    /// 本次 run 实际落盘的全部分片（part0 在前）。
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

fn reconnect_attempt_limit(max_retries: i64) -> u32 {
    if max_retries > 0 {
        u32::try_from(max_retries).unwrap_or(u32::MAX)
    } else {
        MAX_RECONNECT_ATTEMPTS
    }
}

/// 把 TS 字节流批量送给写线程。
struct TsSink {
    writer: SessionWriter,
    seq: u64,
    buffer: Vec<u8>,
    /// 已入队字节。
    bytes: u64,
    /// 已入队分片数。
    fragments: u64,
}

impl TsSink {
    fn new(writer: SessionWriter) -> Self {
        Self {
            writer,
            seq: 0,
            buffer: Vec::with_capacity(TS_SINK_BUFFER),
            bytes: 0,
            fragments: 0,
        }
    }

    fn flush_buffer(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let bytes = std::mem::take(&mut self.buffer);
        let len = bytes.len() as u64;
        if !self
            .writer
            .send_wait(Fragment::media(self.seq, 0, bytes), 2_000)
        {
            return Err(io::Error::other("BIGO 原生 TS 写队列持续满载"));
        }
        self.seq += 1;
        self.bytes = self.bytes.saturating_add(len);
        self.fragments = self.fragments.saturating_add(1);
        // 保留容量，避免每批重新分配。
        self.buffer = Vec::with_capacity(TS_SINK_BUFFER);
        Ok(())
    }

    /// 当前 part 已产生/待写的总字节。
    fn pending_bytes(&self) -> u64 {
        self.bytes.saturating_add(self.buffer.len() as u64)
    }

    fn finish(mut self) -> Option<WriteSummary> {
        let _ = self.flush_buffer();
        self.writer.finish()
    }
}

impl IoWrite for TsSink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        self.buffer.extend_from_slice(data);
        if self.buffer.len() >= TS_SINK_BUFFER {
            self.flush_buffer()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buffer()
    }
}

/// 首音频前最多缓存的视频帧数。
const MAX_PENDING_FRAMES: usize = 300;
/// 首音频前最多缓存的视频字节。
const MAX_PENDING_BYTES: usize = 16 << 20;

/// 当前分片的封装状态。
pub(crate) struct NativeRecorder {
    /// 本次 run 的入口路径（用作后续 part 命名的基准）。
    run_media: PathBuf,
    /// 全部分片（part0 在前）。
    part_list: Vec<PartRef>,
    /// 当前分片开录墙钟毫秒。
    part_started_ms: i64,
    mux: Option<NativeTsMux<TsSink>>,
    on_part: Option<SharedPartHook>,
    /// 后续分片的命名回调；`None` 时沿用 [`next_part_media_path`]。
    namer: Option<PartNamer>,
    /// 纯音频输出（分轨的语音轨）。
    audio_only: bool,
    /// 当前音频是否 Opus：跨 `rotate` 切分持久保留，防止新 mux 退回默认 AAC PMT 写 Opus 负载。
    opus: bool,
    /// 当前片开写前缓存的视频帧（从关键帧起）。
    pending_video: Vec<NativeMediaFrame>,
    /// 当前片开写前缓存的音频帧。
    pending_audio: Vec<NativeMediaFrame>,
    pending_video_bytes: usize,
    pending_audio_bytes: usize,
    waiting_key: bool,
    progress: Option<ProgressSlot>,
    total_bytes: u64,
    total_fragments: u64,
    finished: bool,
}

/// 单轨录制器的构造参数（单流与分轨共用）。
pub(crate) struct RecorderSpec {
    /// part0 的落盘路径。
    pub part0: PathBuf,
    pub started_ms: i64,
    /// 台账 run id（分轨每路一个，单流是本次会话 id）。
    pub run_id: u64,
    /// 后续分片命名；`None` 表示 `next_part_media_path`。
    pub namer: Option<PartNamer>,
    pub on_part: Option<SharedPartHook>,
    pub progress: Option<ProgressSlot>,
    /// 是否纯音频文件（PMT 不写视频流）。
    pub audio_only: bool,
}

impl NativeRecorder {
    fn new(job: &mut NativeJob) -> Result<Self, StreamEnd> {
        Self::new_with(RecorderSpec {
            part0: job.media.clone(),
            started_ms: job.started_ms,
            run_id: 0,
            namer: None,
            on_part: job.on_part.take().map(|f| Arc::from(f) as SharedPartHook),
            progress: job.progress.clone(),
            audio_only: false,
        })
    }

    pub(crate) fn new_with(spec: RecorderSpec) -> Result<Self, StreamEnd> {
        let writer = SessionWriter::spawn(writer_cfg(&spec.part0)).map_err(|e| {
            StreamEnd::storage(
                MediaEnd::Fatal,
                "io_failed",
                format!("打开写线程失败 {}: {e}", spec.part0.display()),
            )
            .with_recovery(Recovery::PausePermanent)
        })?;
        if let Some(slot) = &spec.progress {
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(writer.progress_handle());
            }
        }
        let clock = Arc::new(NativeTsClock::new());
        let mut mux = NativeTsMux::with_clock(TsSink::new(writer), clock);
        // 帧按到达顺序直接写：关闭封装器的跨轨时钟判定，只保留时间戳归一化。
        // BIGO 不同房间的音视频 PTS 基线可能相差十秒以上，开启判定会把正常
        // 直播误判成「时钟分叉」并反复重连（对齐参考 ordered 语义）。
        mux.set_ordered(true);
        // 分轨里同一 uid 可能先只有语音、随后才开摄像头：文件允许以音频起头。
        mux.set_start_with_audio(true);
        mux.set_audio_only(spec.audio_only);
        Ok(Self {
            run_media: spec.part0.clone(),
            part_list: vec![PartRef {
                run_id: spec.run_id,
                part_no: 0,
                media_path: spec.part0.clone(),
                index_path: spec.part0.with_extension("idx"),
                started_ms: spec.started_ms,
                container: "ts".to_string(),
            }],
            part_started_ms: spec.started_ms,
            mux: Some(mux),
            on_part: spec.on_part,
            namer: spec.namer,
            audio_only: spec.audio_only,
            opus: false,
            pending_video: Vec::new(),
            pending_audio: Vec::new(),
            pending_video_bytes: 0,
            pending_audio_bytes: 0,
            waiting_key: false,
            progress: spec.progress,
            total_bytes: 0,
            total_fragments: 0,
            finished: false,
        })
    }

    pub(crate) fn write(&mut self, frame: &NativeMediaFrame) -> Result<(), NativeTsError> {
        // 纯音频分轨（语音嘉宾 / 纯语音阶段）本身就有音轨，直接写。
        if self.audio_only {
            return self
                .mux
                .as_mut()
                .ok_or_else(|| NativeTsError::Io("BIGO 原生封装器已关闭".into()))?
                .write_frame(frame);
        }
        // 已经开写当前片：后续帧直接写，无需再缓存。
        if self.mux.as_ref().is_some_and(|m| m.started()) {
            return self
                .mux
                .as_mut()
                .ok_or_else(|| NativeTsError::Io("BIGO 原生封装器已关闭".into()))?
                .write_frame(frame);
        }
        // 音轨闸门：当前片还没开始写时，必须同时等到「首个音频帧 + 首个视频
        // 关键帧」后一起写（音频在前、视频在后），文件一旦出现就带音轨且画面完整。
        if frame.video {
            if !frame.key {
                // 还没等到首个关键帧：P/B 帧无法解码，直接丢。
                // 已有待写关键帧时，其后的 P/B 帧一起缓存，避免首音频到达前的 GOP 缺帧。
                if self.pending_video.is_empty() {
                    return Ok(());
                }
            }
            if self.pending_video.len() >= MAX_PENDING_FRAMES
                || self.pending_video_bytes.saturating_add(frame.data.len()) > MAX_PENDING_BYTES
            {
                self.pending_video.clear();
                self.pending_video_bytes = 0;
                self.waiting_key = true;
                return Ok(());
            }
            self.pending_video_bytes = self.pending_video_bytes.saturating_add(frame.data.len());
            self.pending_video.push(frame.clone());
            if self.pending_audio.is_empty() {
                return Ok(());
            }
        } else {
            if self.pending_audio_bytes.saturating_add(frame.data.len()) > MAX_PENDING_BYTES {
                self.pending_audio.clear();
                self.pending_audio_bytes = 0;
            }
            self.pending_audio_bytes = self.pending_audio_bytes.saturating_add(frame.data.len());
            self.pending_audio.push(frame.clone());
            if self.pending_video.is_empty() {
                return Ok(());
            }
        }
        self.start_with_audio_and_video()
    }

    /// 把缓存的音频帧与视频关键帧一起写入当前片（先音后画，保证首块含双轨）。
    fn start_with_audio_and_video(&mut self) -> Result<(), NativeTsError> {
        let Some(video_first) = self.pending_video.first() else {
            return Ok(());
        };
        let video_codec = crate::native::native_video_type(video_first.codec).unwrap_or(0x1b);
        let audio = std::mem::take(&mut self.pending_audio);
        let video = std::mem::take(&mut self.pending_video);
        self.pending_audio_bytes = 0;
        self.pending_video_bytes = 0;
        self.waiting_key = false;
        let mux = self
            .mux
            .as_mut()
            .ok_or_else(|| NativeTsError::Io("BIGO 原生封装器已关闭".into()))?;
        mux.set_video_codec(video_codec);
        if mux.started() {
            for f in audio.iter().chain(video.iter()) {
                mux.write_frame(f)?;
            }
            return Ok(());
        }
        // 封装器以「首帧 pts」为时间轴基准：若音频首帧 pts 比视频关键帧大，
        // 固定先写音频会让视频首帧算成负 pts 被 ordered 分支直接丢弃（首 IDR 丢失）。
        // 按两路首帧 pts 较小者先写，保证首帧时间基准不晚于另一路。
        let audio_first = audio
            .first()
            .zip(video.first())
            .is_none_or(|(a, v)| a.pts <= v.pts);
        if audio_first {
            for f in audio {
                mux.write_frame(&f)?;
            }
            for f in video {
                mux.write_frame(&f)?;
            }
        } else {
            for f in video {
                mux.write_frame(&f)?;
            }
            for f in audio {
                mux.write_frame(&f)?;
            }
        }
        Ok(())
    }

    /// 当前分片是否已经写过可播内容。
    pub(crate) fn started(&self) -> bool {
        self.mux.as_ref().is_some_and(|mux| mux.started())
    }

    /// 已落盘的全部分片（part0 在前）。
    pub(crate) fn parts(&self) -> &[PartRef] {
        &self.part_list
    }

    /// 切换当前分片的纯音频属性（分轨里某 uid 中途开摄像头时用）。
    pub(crate) fn set_audio_only(&mut self, value: bool) {
        self.audio_only = value;
        if value {
            self.pending_video.clear();
            self.pending_audio.clear();
            self.pending_video_bytes = 0;
            self.pending_audio_bytes = 0;
            self.waiting_key = false;
        }
        if let Some(mux) = self.mux.as_mut() {
            mux.set_audio_only(value);
        }
    }

    /// 切换音频 codec（Opus / AAC）。
    pub(crate) fn set_opus(&mut self, value: bool) {
        self.opus = value;
        if let Some(mux) = self.mux.as_mut() {
            mux.set_opus(value);
        }
    }

    pub(crate) fn opus(&self) -> bool {
        self.opus
    }

    pub(crate) fn split_due(&self, frame: &NativeMediaFrame, interval: Duration) -> bool {
        self.mux
            .as_ref()
            .is_some_and(|mux| mux.split_due(frame, interval))
    }

    pub(crate) fn current_bytes(&self) -> u64 {
        self.mux
            .as_ref()
            .map_or(0, |mux| mux.inner().pending_bytes())
    }

    /// 当前 part 是否已经写过可播内容（mux 已 started）。
    ///
    /// 断线重连前用它判断是否需要重置封装状态：一次连接一帧都没收到时 mux
    /// 本就没启动，无需 reset，也不会凭空多出一个 0 字节空片。
    fn has_current_part(&self) -> bool {
        self.mux.as_ref().is_some_and(|mux| mux.started())
    }

    /// 断线重连成功后重置封装状态，但**不封口文件**。
    ///
    /// 对齐参考 `native_capture.go:222-237`：重连成功后在原文件内投递 reset
    /// 标记，保留共享时钟与写出目标（同一个 `SessionWriter`），只清空本次连接
    /// 的起始点、节目表、连续计数器与参数集缓存。下一帧从新的关键帧重新起头，
    /// 媒体时间轴由共享时钟接续——不再每次断连就切一个新分片。
    fn reset_after_reconnect(&mut self) {
        self.pending_video.clear();
        self.pending_audio.clear();
        self.pending_video_bytes = 0;
        self.pending_audio_bytes = 0;
        self.waiting_key = false;
        if let Some(mux) = self.mux.as_mut() {
            mux.reset();
        }
    }

    /// 收尾当前分片并开新分片（只在关键帧调用）。
    ///
    /// `reason` 决定封口片的合并语义：
    /// - [`SplitReason::Threshold`]：按阈值/体积到达切分，流本身连续，可与前后片
    ///   同组合并。
    /// - [`SplitReason::Discontinuity`]：**流不连续**（视频编码变化 / 跨连接换了
    ///   codec 或分辨率）。此时该片的 `rollover` 必须为真，`group_parts` 会在此
    ///   切断合并组——否则把 h264 片和 hevc 片塞进同一组，合并器比 codec 直接判
    ///   「格式与首片不一致」硬失败，整组永远留在 staging。
    pub(crate) fn rotate(&mut self, started_ms: i64, reason: SplitReason) -> Result<(), StreamEnd> {
        let media_ms = self.mux.as_ref().map_or(0, |mux| mux.media_duration_ms());
        let Some(mux) = self.mux.take() else {
            return Err(
                StreamEnd::storage(MediaEnd::Fatal, "io_failed", "BIGO 原生封装器已关闭")
                    .with_recovery(Recovery::PausePermanent),
            );
        };
        let mut sink = mux.into_inner();
        let _ = sink.flush();
        let bytes = sink.pending_bytes();
        let fragments = sink.fragments;
        let summary = sink.finish();
        self.total_bytes = self
            .total_bytes
            .saturating_add(summary.as_ref().map_or(bytes, |s| s.bytes));
        self.total_fragments = self
            .total_fragments
            .saturating_add(summary.as_ref().map_or(fragments, |s| s.fragments));

        // 关闭合并时 part0 走单片模板（无 `-P` 后缀）：首次切分前改名 `-P01`，
        // 否则首个续片会是 `-P02`，编号出现空档且与归档合并的 part0 约定不一致。
        // 分轨由 namer 生成带 `-P01` 的路径，跳过。
        if self.namer.is_none() && self.part_list.len() == 1 {
            if let Some(part0) = self.part_list.first_mut() {
                let (media, index) = vigilrec_state::layout::promote_part0_files(
                    &part0.media_path,
                    &part0.index_path,
                );
                part0.media_path = media;
                part0.index_path = index;
            }
        }

        let next_part_no = u32::try_from(self.part_list.len()).unwrap_or(u32::MAX);
        let next = match &self.namer {
            Some(namer) => namer(next_part_no, started_ms),
            None => {
                let next = next_part_media_path(&self.run_media, started_ms, next_part_no);
                if next == self.run_media {
                    let dir = self.run_media.parent().unwrap_or_else(|| Path::new(""));
                    let stem = self
                        .run_media
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("native");
                    dir.join(format!("{stem}-{started_ms}.ts"))
                } else {
                    next
                }
            }
        };
        let writer = SessionWriter::spawn(writer_cfg(&next)).map_err(|e| {
            StreamEnd::storage(
                MediaEnd::Fatal,
                "io_failed",
                format!("BIGO 原生轮转开新文件失败 {}: {e}", next.display()),
            )
            .with_recovery(Recovery::PausePermanent)
        })?;
        if let Some(slot) = &self.progress {
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(writer.progress_handle());
            }
        }
        self.part_started_ms = started_ms;
        let run_id = self.part_list.first().map_or(0, |part| part.run_id);
        let info = PartRef {
            run_id,
            part_no: next_part_no,
            media_path: next.clone(),
            index_path: next.with_extension("idx"),
            started_ms,
            container: "ts".to_string(),
        };
        if let (Some(prev), Some(hook)) = (self.part_list.last(), self.on_part.as_ref()) {
            let sealed = PartSealed {
                run_id: prev.run_id,
                part_no: prev.part_no,
                media_path: prev.media_path.clone(),
                index_path: prev.index_path.clone(),
                started_ms: prev.started_ms,
                ended_ms: started_ms,
                bytes,
                duration_ms: if media_ms > 0 {
                    media_ms
                } else {
                    u64::try_from((started_ms - prev.started_ms).max(0)).unwrap_or(u64::MAX)
                },
                container: prev.container.clone(),
                split_reason: reason,
            };
            hook(&PartBoundary::rotate(sealed, info.clone()));
        }
        self.part_list.push(info);
        let clock = Arc::new(NativeTsClock::new());
        let mut mux = NativeTsMux::with_clock(TsSink::new(writer), clock);
        mux.set_ordered(true);
        mux.set_start_with_audio(true);
        mux.set_audio_only(self.audio_only);
        mux.set_opus(self.opus);
        self.mux = Some(mux);
        self.pending_video.clear();
        self.pending_audio.clear();
        self.pending_video_bytes = 0;
        self.pending_audio_bytes = 0;
        self.waiting_key = false;
        // 切分基准由新分片自己的首帧重新锚定（新时钟从零开始）。
        self.part_started_ms = started_ms;
        Ok(())
    }

    /// 收尾，返回 `(总字节, 总片数)`。
    pub(crate) fn close(&mut self) -> (u64, u64) {
        // 始终没有凑齐音视频的缓存不能落盘（否则会出现无音轨/无画面文件）。
        self.pending_video.clear();
        self.pending_audio.clear();
        self.pending_video_bytes = 0;
        self.pending_audio_bytes = 0;
        self.waiting_key = false;
        let media_ms = self.mux.as_ref().map_or(0, |mux| mux.media_duration_ms());
        if let Some(mux) = self.mux.take() {
            let mut sink = mux.into_inner();
            let _ = sink.flush();
            let bytes = sink.pending_bytes();
            let fragments = sink.fragments;
            let summary = sink.finish();
            self.total_bytes = self
                .total_bytes
                .saturating_add(summary.as_ref().map_or(bytes, |s| s.bytes));
            self.total_fragments = self
                .total_fragments
                .saturating_add(summary.as_ref().map_or(fragments, |s| s.fragments));
        }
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
                duration_ms: if media_ms > 0 {
                    media_ms
                } else {
                    u64::try_from((now - last.started_ms).max(0)).unwrap_or(u64::MAX)
                },
                container: last.container.clone(),
                split_reason: SplitReason::Interrupted,
            };
            hook(&PartBoundary::final_seal(sealed));
        }
        self.finished = true;
        (self.total_bytes, self.total_fragments)
    }
}

/// 跑一条 BIGO 原生录制。
///
/// 结束类别（连续重连无帧 → `StreamEnded`，封装/落盘 → `Fatal`）由产生点直接给出，
/// 编排层不再按原始码反查。
pub async fn record_native(mut job: NativeJob) -> Result<NativeResult, StreamEnd> {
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
    let max_duration_ms = if job.max_duration_sec > 0 {
        u64::try_from(job.max_duration_sec)
            .unwrap_or(0)
            .saturating_mul(1000)
    } else {
        0
    };
    let split_interval = Duration::from_millis(max_duration_ms);
    let max_bytes = vigilrec_config::units::mb_to_bytes_i64(job.max_size_mb);
    let max_backoff_ms =
        vigilrec_config::normalize::effective_reconnect_delay_max_ms(job.reconnect_delay_max);
    // 参考固定 5s 间隔；配置的退避上限更小时以配置为准。
    let reconnect_delay = Duration::from_millis(RECONNECT_DELAY_MS.min(max_backoff_ms));

    let mut recorder = NativeRecorder::new(&mut job)?;

    let mut channel = job.channel.clone();
    let owner_uid = job.owner_uid;
    // 连续恢复失败次数：拿到帧即清零，达到上限就收尾（对齐参考 3 次）。
    let mut recovery_failures = 0u32;
    let attempt_limit = reconnect_attempt_limit(job.max_retries);
    // 首次连接不需要 reset；之后每次重连成功都在同一 part 内重置封装状态。
    let mut connected_before = false;

    /// 一次失败后的统一恢复动作：重新解析房间并更新频道票据。
    ///
    /// `Ok(true)` = 可继续重连；`Ok(false)` = 房间已结束，正常收尾；
    /// `Err` = 已达恢复上限（`native_dead`）。
    async fn recover(
        job: &NativeJob,
        channel: &mut PJoinChannelRes,
        failures: &mut u32,
        limit: u32,
        delay: Duration,
        reason: &str,
    ) -> Result<bool, StreamEnd> {
        *failures = failures.saturating_add(1);
        if *failures >= limit {
            return Err(StreamEnd::protocol(
                MediaEnd::StreamEnded,
                "native_dead",
                format!("连续 {failures} 次{reason}"),
            ));
        }
        if let Some(refresh) = &job.refresh {
            match refresh_with_timeout(refresh).await {
                NativeRefreshOutcome::Channel(ch) => *channel = ch,
                NativeRefreshOutcome::Ended => return Ok(false),
                NativeRefreshOutcome::Failed(msg) => {
                    tracing::warn!(error = %msg, "BIGO 原生断线重解析失败");
                }
            }
        }
        // 参考第一次恢复尝试立即执行，只有后续尝试之间等待固定 5s。
        // 等待期间响应取消，避免停止录制时被重连拖住。
        if *failures > 1 {
            tokio::select! {
                _ = job.cancel.cancelled() => return Ok(false),
                _ = sleep(delay) => {}
            }
        }
        Ok(true)
    }

    let outcome: Result<(), StreamEnd> = 'outer: loop {
        if job.cancel.is_cancelled() {
            break 'outer Ok(());
        }
        // 每次建连都用独立取消令牌：上一条会话退出时，它派生出的任务可能已经
        // 把共享令牌置为取消；复用旧令牌会让下一次 open 立刻返回 Cancelled，
        // 表现为「断线后连续重连全部失败、最后 native_dead」。
        let cancel_token = CancelToken::new();
        let watcher = {
            let cancel = job.cancel.clone();
            let token = cancel_token.clone();
            vigilrec_task::TaskSet::process_global().spawn("bigo-cancel-bridge", async move {
                cancel.cancelled().await;
                token.cancel();
            })
        };
        let mut session = match NativeMediaSession::open_proxied(
            &channel,
            owner_uid,
            &cancel_token,
            job.media_proxy.clone(),
        )
        .await
        {
            Ok(session) => {
                if connected_before && recorder.has_current_part() {
                    // 同一 part 续写：只重置封装状态，保留共享时钟与写线程。
                    recorder.reset_after_reconnect();
                }
                connected_before = true;
                session
            }
            Err(err) => {
                watcher.abort();
                if job.cancel.is_cancelled() {
                    break 'outer Ok(());
                }
                tracing::warn!(error = %err, failures = recovery_failures, "BIGO 原生媒体连接失败，准备重连");
                match recover(
                    &job,
                    &mut channel,
                    &mut recovery_failures,
                    attempt_limit,
                    reconnect_delay,
                    "无法建立原生媒体会话",
                )
                .await
                {
                    Ok(true) => continue,
                    Ok(false) => break 'outer Ok(()),
                    Err(e) => break 'outer Err(e),
                }
            }
        };

        let pumped = pump_session(
            &mut session,
            &mut recorder,
            split_interval,
            max_bytes,
            &job.cancel,
        )
        .await;
        session.close().await;
        watcher.abort();
        let frames_this_connection = match pumped {
            Ok(frames) => frames,
            Err(e) => break 'outer Err(e),
        };

        if job.cancel.is_cancelled() {
            break 'outer Ok(());
        }
        // 连接已断开、即将重连：**同一个 part 继续写**（对齐参考
        // `native_capture.go:222-237`）。重连成功后由 reset_after_reconnect
        // 重置封装状态；只有视频 codec 变化才在 pump_session 里切新分片。
        if frames_this_connection > 0 {
            recovery_failures = 0;
        }
        match recover(
            &job,
            &mut channel,
            &mut recovery_failures,
            attempt_limit,
            reconnect_delay,
            "重连都没有收到原生媒体",
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => break 'outer Ok(()),
            Err(e) => break 'outer Err(e),
        }
    };

    let (bytes, fragments) = recorder.close();
    match outcome {
        Ok(()) => Ok(NativeResult {
            bytes,
            fragments,
            parts: recorder.part_list.clone(),
        }),
        Err(e) => Err(e),
    }
}

/// 持续消费一条已建立的媒体会话，直到取消、读失败或房间结束。
///
/// 返回本条连接收到的帧数；致命写错误直接上抛。
///
/// **刻意保持最简**：帧按到达顺序直接写 TS，不做音视频重排，也不做连接内的
/// 时钟分叉判定。BIGO 不同房间的音频/视频 PTS 基线可能相差十秒以上，任何
/// 跨轨比较都会把正常直播误判成「时钟分叉」并频繁重连。时间戳归一化交给
/// [`crate::NativeTsMux`] 的共享时钟，只有封装器明确报 `Clock` 才重建
/// 连接。
async fn pump_session(
    session: &mut NativeMediaSession<tokio::net::TcpStream>,
    recorder: &mut NativeRecorder,
    split_interval: Duration,
    max_bytes: u64,
    cancel: &CancelFlag,
) -> Result<u64, StreamEnd> {
    let mut frames = 0u64;
    'session: while !cancel.is_cancelled() {
        let Some(item) = session.next_frame().await else {
            // 会话已结束：先把已缓冲的帧写盘再收尾。
            drain_buffered(session, recorder, &mut frames, split_interval, max_bytes)?;
            break;
        };
        let frame = match item {
            Ok(frame) => frame,
            Err(err) => {
                tracing::warn!(error = %err, "BIGO 原生媒体读取中断");
                // 对齐参考 drainNativeMedia：故障发生前已收到的帧先写盘。
                drain_buffered(session, recorder, &mut frames, split_interval, max_bytes)?;
                break;
            }
        };
        frames = frames.saturating_add(1);
        match feed_frame(recorder, &frame, split_interval, max_bytes)? {
            FeedOutcome::Continue => {}
            FeedOutcome::Reconnect => break 'session,
        }
    }
    Ok(frames)
}

/// 把会话里已经缓冲的帧一次性写盘。
fn drain_buffered(
    session: &mut NativeMediaSession<tokio::net::TcpStream>,
    recorder: &mut NativeRecorder,
    frames: &mut u64,
    split_interval: Duration,
    max_bytes: u64,
) -> Result<(), StreamEnd> {
    let buffered = session.drain_buffered();
    if buffered.is_empty() {
        return Ok(());
    }
    tracing::info!(
        frames = buffered.len(),
        "BIGO 原生连接中断，先写盘已收到的帧"
    );
    for frame in buffered {
        *frames = frames.saturating_add(1);
        if feed_frame(recorder, &frame, split_interval, max_bytes)? == FeedOutcome::Reconnect {
            break;
        }
    }
    Ok(())
}

/// 单帧写出（到达顺序）。
fn feed_frame(
    recorder: &mut NativeRecorder,
    frame: &NativeMediaFrame,
    split_interval: Duration,
    max_bytes: u64,
) -> Result<FeedOutcome, StreamEnd> {
    if frame.video && frame.key {
        let timed = split_interval > Duration::ZERO && recorder.split_due(frame, split_interval);
        let sized = max_bytes > 0 && recorder.current_bytes() >= max_bytes;
        if timed || sized {
            recorder.rotate(now_ms(), SplitReason::Threshold)?;
        }
    }
    match recorder.write(frame) {
        Ok(()) => Ok(FeedOutcome::Continue),
        // 编码变化只在该关键帧到达时切新分片；非关键帧先丢弃，
        // 等下一个可解码的关键帧（对齐参考 writePart）。
        Err(NativeTsError::VideoCodecChanged) if !frame.key => Ok(FeedOutcome::Continue),
        Err(NativeTsError::VideoCodecChanged) => {
            tracing::warn!("BIGO 原生视频编码变化，切换到新分片");
            // 编码变化 = 流不连续：必须切合并组，否则 h264/hevc 混组无法直拼。
            recorder.rotate(now_ms(), SplitReason::Discontinuity)?;
            match recorder.write(frame) {
                Ok(()) => Ok(FeedOutcome::Continue),
                Err(NativeTsError::Clock(msg)) => {
                    tracing::warn!(error = %msg, "BIGO 原生媒体时钟跳变，重建媒体连接");
                    Ok(FeedOutcome::Reconnect)
                }
                Err(err) => Err(StreamEnd::storage(
                    MediaEnd::Fatal,
                    "native_write",
                    format!("BIGO 原生 TS 写入失败：{err}"),
                )),
            }
        }
        Err(NativeTsError::Clock(msg)) => {
            tracing::warn!(error = %msg, "BIGO 原生媒体时钟跳变，重建媒体连接");
            Ok(FeedOutcome::Reconnect)
        }
        Err(err) => Err(StreamEnd::storage(
            MediaEnd::Fatal,
            "native_write",
            format!("BIGO 原生 TS 写入失败：{err}"),
        )),
    }
}

/// 单帧处理结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeedOutcome {
    Continue,
    /// 封装器要求重建媒体连接（时钟异常），不算致命错误。
    Reconnect,
}

async fn refresh_with_timeout(refresh: &NativeRefresh) -> NativeRefreshOutcome {
    match tokio::time::timeout(REFRESH_TIMEOUT, refresh()).await {
        Ok(outcome) => outcome,
        Err(_) => NativeRefreshOutcome::Failed("BIGO 断线重解析超时".to_string()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn attempt_limit_uses_config_and_falls_back_to_builtin() {
        assert_eq!(reconnect_attempt_limit(0), MAX_RECONNECT_ATTEMPTS);
        assert_eq!(reconnect_attempt_limit(-1), MAX_RECONNECT_ATTEMPTS);
        assert_eq!(reconnect_attempt_limit(5), 5);
    }

    #[test]
    fn ts_sink_batches_bytes_and_reports_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ts");
        let writer = SessionWriter::spawn(writer_cfg(&path)).unwrap();
        let mut sink = TsSink::new(writer);
        sink.write_all(&[0x47; 188]).unwrap();
        assert_eq!(sink.pending_bytes(), 188);
        sink.flush().unwrap();
        assert_eq!(sink.pending_bytes(), 188);
        let summary = sink.finish().unwrap();
        assert_eq!(summary.bytes, 188);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 188);
    }

    /// 构造一个待写入的空 recorder（媒体路径在临时目录，plan 用默认值）。
    fn dummy_recorder(
        dir: &Path,
        captured: Arc<std::sync::Mutex<Vec<PartBoundary>>>,
    ) -> NativeRecorder {
        let media = dir.join("run.ts");
        let hook = move |b: &PartBoundary| {
            captured.lock().unwrap().push(b.clone());
        };
        let mut job = NativeJob {
            channel: Default::default(),
            owner_uid: 0,
            media,
            max_duration_sec: 0,
            max_size_mb: 0,
            max_retries: 0,
            reconnect_delay_max: 0,
            started_ms: 1_700_000_000_000,
            on_part: Some(Box::new(hook)),
            progress: None,
            refresh: None,
            media_proxy: None,
            cancel: CancelFlag::new(),
        };
        NativeRecorder::new(&mut job).unwrap()
    }

    /// 关闭态封口用 Interrupted，普通切分用 Threshold，编码变化/重连用
    /// Discontinuity——三者必须原样写进 `PartBoundary` 的 `sealed.split_reason`，
    /// 因为 engine 的 `part_records` 只把 discontinuity/interrupted 翻译成
    /// `rollover=true`，再由 `group_parts` 切断合并组。若这里退化成 Threshold，
    /// 不同 codec 的片会被并进同一组，合并器报「格式与首片不一致」永远合不上。
    #[test]
    fn rotate_propagates_split_reason_into_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut recorder = dummy_recorder(dir.path(), Arc::clone(&captured));

        recorder
            .rotate(1_700_000_010_000, SplitReason::Discontinuity)
            .unwrap();
        recorder
            .rotate(1_700_000_020_000, SplitReason::Threshold)
            .unwrap();
        recorder.close();

        let events = captured.lock().unwrap();
        assert_eq!(events.len(), 3, "两次 rotate + 一次收盘封口");
        let first = &events[0];
        assert!(first.opened.is_some(), "rotate 会同时开一片");
        assert_eq!(
            first.sealed.as_ref().unwrap().split_reason,
            SplitReason::Discontinuity
        );
        assert!(
            first.sealed.as_ref().unwrap().split_reason.is_rollover(),
            "编码变化必须切断合并组"
        );
        let second = &events[1];
        assert_eq!(
            second.sealed.as_ref().unwrap().split_reason,
            SplitReason::Threshold
        );
        assert!(
            !second.sealed.as_ref().unwrap().split_reason.is_rollover(),
            "阈值切分不切组"
        );
        assert!(events[2].opened.is_none(), "收尾封口不再开新片");
    }

    /// 一帧都没写过时 `has_current_part()` 为假——重连封口前据此跳过，避免
    /// 凭空多出一个 0 字节空片。
    #[test]
    fn has_current_part_false_before_any_write() {
        let dir = tempfile::tempdir().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = dummy_recorder(dir.path(), captured);
        assert!(!recorder.has_current_part());
    }

    /// 断线重连后必须**继续写同一个文件**：reset 只清封装状态，不封口、
    /// 不切 part；重连首帧 PTS 跳回更早也要被共享时钟接续写下去。
    #[test]
    fn reset_after_reconnect_keeps_writing_same_part() {
        let dir = tempfile::tempdir().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut recorder = dummy_recorder(dir.path(), Arc::clone(&captured));

        let key = NativeMediaFrame {
            data: vec![0xaa; 184 * 4],
            pts: 1_000,
            dts: 1_000,
            video: true,
            key: true,
            codec: 2,
            reset: false,
        };
        recorder.write(&key).unwrap();
        assert!(
            !recorder.has_current_part(),
            "首音频到达前视频只缓存，不创建无音轨文件"
        );
        let audio = NativeMediaFrame {
            data: vec![0xff, 0xf1, 0x50, 0x80, 0x01, 0x1f, 0xfc, 0x21],
            pts: 1_000,
            dts: 1_000,
            video: false,
            key: false,
            codec: 6,
            reset: false,
        };
        recorder.write(&audio).unwrap();
        assert!(recorder.has_current_part());

        recorder.reset_after_reconnect();
        assert!(!recorder.has_current_part(), "reset 后等待新的关键帧");
        // 重连后服务端时间轴可能跳回更早；共享时钟应把时间戳推后而不是报错。
        let replay = NativeMediaFrame {
            pts: 0,
            dts: 0,
            ..key.clone()
        };
        recorder.write(&replay).unwrap();

        let path = recorder.part_list[0].media_path.clone();
        recorder.close();
        assert_eq!(recorder.part_list.len(), 1, "同一文件续写，不切新分片");
        assert!(std::fs::metadata(&path).unwrap().len() > 0, "文件已落盘");
        let events = captured.lock().unwrap();
        assert_eq!(events.len(), 1, "只有收尾封口，没有 rotate");
        assert!(events[0].opened.is_none());
    }
}

#[cfg(test)]
mod opus_flag_tests {
    use super::{NativeRecorder, RecorderSpec};

    #[test]
    fn opus_flag_persists_in_recorder_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spec = RecorderSpec {
            part0: dir.path().join("t.ts"),
            started_ms: 0,
            run_id: 1,
            namer: None,
            on_part: None,
            progress: None,
            audio_only: false,
        };
        let mut rec = NativeRecorder::new_with(spec).expect("new recorder");
        assert!(!rec.opus());
        rec.set_opus(true);
        assert!(
            rec.opus(),
            "set_opus 必须持久写入 recorder 供后续 rotate 使用"
        );
        let _ = rec.close();
    }
}
