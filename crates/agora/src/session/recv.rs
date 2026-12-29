//! 收流面：RTP 轮询、视频/音频 sink、part 统计与初始 on_add 收集。

use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};

use crate::rtp::{
    contains_idr, H264Depacketizer, OpusPacket, RtpPacket, RtpReorder, DEFAULT_REORDER_WINDOW,
    START_CODE,
};
use crate::segment::{segment_name, SegmentLimits, SegmentPlanner, SplitTrigger};
use crate::signal::StreamId;
use vigilrec_contract::{MediaEnd, SplitReason, StreamEnd};
use vigilrec_media::ogg::OggOpusWriter;
use vigilrec_media::stability::{ParamChange, ParamWatcher};
use vigilrec_media::CancelFlag;

use super::split::part_dest_from;
use super::ts::TsHub;

use super::*;

use super::signal::NextText;

/// 把一条远端轨的 RTP 包转发到主循环。
///
/// 每条轨一个任务：`poll()` 是**串行消费**的，两条轨共用一个任务会让音频被视频
/// 的 NAL 重组拖住（音频一卡就是几百毫秒的空洞，合出来的成品音画不同步）。
/// 累计收到的 RTX 重传包数（诊断：SFU 是否真的按 NACK 重传）。
static RTX_PKTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 读 RTX 累计数（诊断用）。
pub(super) fn rtx_seen() -> u64 {
    RTX_PKTS.load(std::sync::atomic::Ordering::Relaxed)
}

pub(super) fn spawn_poller(
    track: Arc<dyn TrackRemote>,
    is_video: bool,
    tx: tokio::sync::mpsc::Sender<(bool, RtpPacket)>,
    ended: tokio::sync::mpsc::Sender<(bool, u32)>,
) {
    vigilrec_task::TaskSet::process_global().spawn("agora-track-pump", async move {
        let ssrc = track.ssrcs().await.first().copied().unwrap_or(0);
        let mut logged_first = false;
        let mut seq_trace: Vec<(u16, u32)> = Vec::new();
        let mut unusual_pt: Option<u8> = None;
        let mut unusual = 0u64;
        while let Some(evt) = track.poll().await {
            let TrackRemoteEvent::OnRtpPacket(packet) = evt else {
                continue;
            };
            let pt = packet.header.payload_type;
            if !logged_first {
                logged_first = true;
                tracing::info!(is_video, ssrc, pt, "首个 RTP 包（PT 诊断）");
            }
            if seq_trace.len() < 32 {
                seq_trace.push((packet.header.sequence_number, packet.header.ssrc));
                if seq_trace.len() == 32 {
                    // 只保留 8 组摘要、降为 debug：完整 32 组会拼成长数组刷屏。
                    let sample: Vec<(u16, u32)> = seq_trace.iter().take(8).copied().collect();
                    tracing::debug!(is_video, total = seq_trace.len(), sample = ?sample, "RTP 序号样本");
                }
            }
            // 只把「主媒体」PT 喂给 H264/Opus 管线：
            //
            // - RTX（`103 rtx/90000 apt=102`）是重传包：载荷前 2 字节是**原始
            //   序号**。不解 RTX 直接喂进去，序号会被当成「迟到/重复」，载荷
            //   头 2 字节也会被当成 NAL 头——实测表现为 gaps/late 暴涨、除零星
            //   IDR 外整帧全丢（「文件只有几帧」）。这里还原原始序号后再入队，
            //   让重排窗口能把洞补上。
            // - VP8/VP9/AV1/FEC 等非协商 PT 一律丢弃，避免污染 H264 裸流。
            let (sequence, payload): (u16, Vec<u8>) = if is_video {
                let pt_video = u8::try_from(crate::sdp::PT_H264).unwrap_or(102);
                let pt_rtx = u8::try_from(crate::sdp::PT_RTX).unwrap_or(103);
                if pt == pt_video {
                    (packet.header.sequence_number, packet.payload.to_vec())
                } else if pt == pt_rtx {
                    let raw = packet.payload;
                    if raw.len() < 2 {
                        continue;
                    }
                    RTX_PKTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let osn = u16::from_be_bytes([raw[0], raw[1]]);
                    (osn, raw[2..].to_vec())
                } else {
                    unusual += 1;
                    if unusual_pt != Some(pt) {
                        unusual_pt = Some(pt);
                        tracing::warn!(pt, count = unusual, "丢弃非协商视频 PT");
                    }
                    continue;
                }
            } else {
                if pt != u8::try_from(crate::sdp::PT_OPUS).unwrap_or(111) {
                    unusual += 1;
                    if unusual_pt != Some(pt) {
                        unusual_pt = Some(pt);
                        tracing::warn!(pt, count = unusual, "丢弃非协商音频 PT");
                    }
                    continue;
                }
                (packet.header.sequence_number, packet.payload.to_vec())
            };
            let converted = RtpPacket {
                sequence,
                timestamp: packet.header.timestamp,
                ssrc: packet.header.ssrc,
                marker: packet.header.marker,
                payload,
            };
            // 队列满时让收包侧等：RTP 是实时流，堆内存比短暂背压更危险。
            if tx.send((is_video, converted)).await.is_err() {
                return;
            }
        }
        // 轨读结束了：Go 用 `videoEnded/audioEnded` 标记「这一路停了，但整场未必结束」
        // （`pionrec.go:904-916,1221-1230`），换轨判定需要这个信号。
        // 单值终止信号，满了说明已发过，直接吞 `Full`。
        let _ = ended.try_send((is_video, ssrc));
        tracing::debug!(is_video, ssrc, "远端轨已结束");
    });
}

// ─────────────────────────── 第三段：落盘与切分 ───────────────────────────

/// 单个视频分片的统计（收尾时按片封 mp4 用）。
///
/// Go 的 `segVCount/segVFirstTs/segVLastTs` 是同一目的：每个分片用自己的帧率
/// 封封装。拿全场统计去封单片刻意抬高/压低 `-r` 会让该片时长与音频错位
/// （`pionrec.go:1290-1300`）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct PartStat {
    /// 本片首帧到达时刻。
    pub(super) start: std::time::Instant,
    /// 本片末帧到达时刻。
    pub(super) end: std::time::Instant,
    pub(super) frames: u64,
    pub(super) rtp_first: u32,
    pub(super) rtp_last: u32,
    /// 本片内因换轨/重进房等暂停的墙钟秒数（同 part 续写时不计入帧率分母）。
    pub(super) paused_secs: f64,
}

impl PartStat {
    pub(super) fn wall_span_secs(&self) -> f64 {
        (self.end.duration_since(self.start).as_secs_f64() - self.paused_secs).max(0.0)
    }
}

/// 视频落盘器（Annex-B 裸流，会话内按需切分）。
pub(super) struct VideoSink {
    pub(super) dir: PathBuf,
    pub(super) host: String,
    pub(super) start_secs: i64,
    /// 当前分片文件名用的开录时刻（epoch 秒）。
    ///
    /// 首片是 `start_secs`，之后每开一片取该片自己的开始时间——否则 p2/p3
    /// 的热落盘文件全挂着首片时间，和收尾后的 `-P02.mp4` 对不上。
    pub(super) cur_name_secs: i64,
    pub(super) planner: SegmentPlanner,
    /// 是否允许到点切分：音频静默期间由主循环置 false，避免切出无音频分片。
    pub(super) split_allowed: bool,
    pub(super) depack: H264Depacketizer,
    pub(super) reorder: RtpReorder,
    pub(super) watcher: ParamWatcher,
    pub(super) out: Option<std::io::BufWriter<std::fs::File>>,
    pub(super) cur: Option<PathBuf>,
    pub(super) parts: Vec<PathBuf>,
    /// 当前正在写的 part 序号（与 `planner.index()` 同步）。
    pub(super) cur_part: u32,
    /// 已封口、还没交给 engine 的分片（`on_part` 模式下由主循环取走）。
    pub(super) sealed: Vec<ReadyPart>,
    /// 与 `parts` 一一对应的分片统计（下标 = 片序号 - 1）。
    pub(super) part_stats: Vec<PartStat>,
    /// 当前分片的统计（封片时推进 `part_stats`）。
    pub(super) cur_start: Option<std::time::Instant>,
    pub(super) cur_end: Option<std::time::Instant>,
    pub(super) cur_frames: u64,
    pub(super) cur_rtp_first: Option<u32>,
    pub(super) cur_rtp_last: Option<u32>,
    /// 本片暂停累计秒数（换轨/重进房同 part 续写时累计，从 fps 分母里扣除）。
    pub(super) cur_paused_secs: f64,
    /// 当前暂停起点（换轨/重连等待新 IDR 时设置，首帧恢复时结算）。
    pub(super) paused_since: Option<std::time::Instant>,
    /// 整场暂停累计秒数（收尾 SessionStat 的 fps 兜底用）。
    pub(super) session_paused_secs: f64,
    pub(super) frames: u64,
    pub(super) bytes: u64,
    pub(super) rtp_first: Option<u32>,
    pub(super) rtp_last: Option<u32>,
    pub(super) wall_first: Option<std::time::Instant>,
    pub(super) wall_last: Option<std::time::Instant>,
    pub(super) last_packet_at: Option<std::time::Instant>,
    /// 尚未随帧落盘的非 VCL NAL（AUD/SPS/PPS/SEI）。
    ///
    /// 这些 NAL 不含图像，单独写入会构成一个无图 access unit，ffmpeg 解码时
    /// 报 `missing picture in access unit`。必须挂起到下一帧 VCL 连续写入，
    /// 让 h264 parser 把它们并进同一个 AU；切片/收尾时直接丢弃（新片头会重写）。
    pub(super) pending: Vec<u8>,
    /// 当前分片是否已写入过至少一个 VCL（图像）NAL。
    ///
    /// 只有片头、没有图像的分片（换轨后新连接没等到 IDR）不能留在成品尾部。
    pub(super) cur_has_vcl: bool,
    /// 当前裸流路径的对外镜像（面板进度采样用），由 `open_current` 维护。
    pub(super) progress_path: Option<Arc<std::sync::Mutex<PathBuf>>>,
    /// 上次把缓冲刷到磁盘的时刻（面板按文件大小采样「正在录制」字节）。
    pub(super) last_flush: Option<std::time::Instant>,
    /// 直播旁路：视频 Annex-B 字节直发（Some 时跳过文件落盘）。
    pub(super) live_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    /// 直播旁路：实时帧率提示（fps × 1000）。
    pub(super) fps_hint: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    /// 直播旁路：帧率测速锚点 `(首次落盘时刻, 当时帧数)`。
    pub(super) fps_anchor: Option<(std::time::Instant, u64)>,
    /// 实时 TS 共享 hub（Some = 引擎流式录制直写单文件 `.ts`，None = 旧裸流模式）。
    pub(super) ts_hub: Option<Arc<TsHub>>,
    /// TS 模式 part0 目标路径（staging 可见分片）。
    pub(super) ts_part0: Option<PathBuf>,
    /// TS 模式当前分片开始墙钟毫秒（分片命名与 opened 边界用）。
    pub(super) cur_part_started_ms: i64,
    /// TS 模式当前帧 Annex-B 缓冲（凑齐一个 access unit 后写入 TS）。
    pub(super) cur_frame: Vec<u8>,
    /// 当前帧是否含关键帧。
    pub(super) cur_frame_key: bool,
    /// 新分片首帧是否需要补写 AUD+SPS+PPS 头。
    pub(super) cur_need_header: bool,
}

/// 引擎流式录制 TS 目标（共享 hub + part0 可见路径）。
pub(super) struct TsTarget {
    pub(super) hub: Arc<TsHub>,
    pub(super) part0: PathBuf,
}

impl VideoSink {
    pub(super) fn new(
        dir: PathBuf,
        host: String,
        start_secs: i64,
        limits: SegmentLimits,
        live_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
        fps_hint: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    ) -> Self {
        Self::build(dir, host, start_secs, limits, live_tx, fps_hint, None)
    }

    /// 引擎流式录制专用：视频/音频直写同一条可见 `.ts` 分片。
    pub(super) fn new_ts(
        dir: PathBuf,
        host: String,
        start_secs: i64,
        limits: SegmentLimits,
        live_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
        fps_hint: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
        target: TsTarget,
    ) -> Self {
        Self::build(
            dir,
            host,
            start_secs,
            limits,
            live_tx,
            fps_hint,
            Some(target),
        )
    }

    fn build(
        dir: PathBuf,
        host: String,
        start_secs: i64,
        limits: SegmentLimits,
        live_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
        fps_hint: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
        ts: Option<TsTarget>,
    ) -> Self {
        let (ts_hub, ts_part0) = match ts {
            Some(t) => (Some(t.hub), Some(t.part0)),
            None => (None, None),
        };
        let mut sink = Self {
            dir,
            host,
            start_secs,
            cur_name_secs: start_secs,
            planner: SegmentPlanner::new(limits),
            split_allowed: true,
            depack: H264Depacketizer::new(),
            reorder: RtpReorder::new(DEFAULT_REORDER_WINDOW),
            watcher: ParamWatcher::new(),
            out: None,
            cur: None,
            parts: Vec::new(),
            cur_part: 1,
            sealed: Vec::new(),
            part_stats: Vec::new(),
            cur_start: None,
            cur_end: None,
            cur_frames: 0,
            cur_rtp_first: None,
            cur_rtp_last: None,
            cur_paused_secs: 0.0,
            paused_since: None,
            session_paused_secs: 0.0,
            frames: 0,
            bytes: 0,
            rtp_first: None,
            rtp_last: None,
            wall_first: None,
            wall_last: None,
            last_packet_at: None,
            pending: Vec::new(),
            cur_has_vcl: false,
            progress_path: None,
            last_flush: None,
            live_tx,
            fps_hint,
            fps_anchor: None,
            ts_hub,
            ts_part0,
            cur_part_started_ms: start_secs.saturating_mul(1000),
            cur_frame: Vec::new(),
            cur_frame_key: false,
            cur_need_header: true,
        };
        sink.open_current();
        sink
    }

    pub(super) fn path_for(&self, index: u32, at_secs: i64) -> PathBuf {
        // 裸流/成品命名统一用本地时间：`segment_name` 内部按 UTC 格式化，
        // 直接传 epoch 会出现裸流 `20261206_164849`、成品 `20261207_004849`
        // 差 8 小时对不上。计时用的 epoch 保持不动。
        let local = at_secs.saturating_add(i64::from(vigilrec_config::obs::local_offset_secs()));
        let mut p = PathBuf::from(segment_name(&self.host, local, index));
        // 裸流是 Annex-B，不是 mp4：名字必须跟着真实字节走，否则收尾时 ffmpeg
        // 会按扩展名选解复用器，把裸流当 mp4 打开直接失败。
        p.set_extension("h264");
        self.dir.join(p)
    }

    /// 当前这一刻对应的开录侧 epoch 秒（首片即 `start_secs`）。
    pub(super) fn segment_secs(&self) -> i64 {
        let Some(first) = self.wall_first else {
            return self.start_secs;
        };
        let elapsed = i64::try_from(first.elapsed().as_secs()).unwrap_or(i64::MAX);
        self.start_secs.saturating_add(elapsed)
    }

    /// 当前正在写的分片的命名时刻（供音频跟随同一片时间）。
    pub(super) fn current_name_secs(&self) -> i64 {
        self.cur_name_secs
    }

    /// 设置是否允许到点切分（主循环按音频活跃度控制）。
    pub(super) fn set_split_allowed(&mut self, allowed: bool) {
        self.split_allowed = allowed;
    }

    pub(super) fn open_current(&mut self) {
        self.cur_part = self.planner.index();
        self.cur_has_vcl = false;
        self.cur_name_secs = self.segment_secs();
        self.cur_frame.clear();
        self.cur_frame_key = false;
        self.cur_need_header = true;
        // 直播旁路：不建文件，字节走 write_unit 的 channel。
        if self.live_tx.is_some() {
            self.out = None;
            self.cur = None;
            return;
        }
        // 实时 TS 模式：分片直接落在可见 staging 路径，首帧才创建文件。
        if let (Some(hub), Some(part0)) = (&self.ts_hub, &self.ts_part0) {
            let now = vigilrec_config::clock::mono();
            let base = self.start_secs.saturating_mul(1000);
            let elapsed = self
                .wall_first
                .map(|first| {
                    i64::try_from(now.saturating_duration_since(first).as_millis())
                        .unwrap_or(i64::MAX)
                })
                .unwrap_or(0);
            self.cur_part_started_ms = base.saturating_add(elapsed);
            let part_no = self.cur_part.saturating_sub(1);
            let path = part_dest_from(part0, part_no, self.cur_part_started_ms);
            hub.begin_part(path.clone());
            self.out = None;
            self.last_flush = Some(now);
            self.publish_progress(&path);
            self.cur = Some(path);
            return;
        }
        let path = self.path_for(self.cur_part, self.cur_name_secs);
        match std::fs::File::create(&path) {
            Ok(f) => {
                self.out = Some(std::io::BufWriter::with_capacity(256 * 1024, f));
                self.last_flush = None;
                self.publish_progress(&path);
                self.cur = Some(path);
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "创建视频分片失败");
                self.out = None;
                self.cur = None;
                self.publish_progress(Path::new(""));
            }
        }
    }

    /// 把当前裸流路径写进对外镜像（切片后进度采样要立刻跟上新文件）。
    pub(super) fn publish_progress(&self, path: &Path) {
        if let Some(pp) = &self.progress_path {
            if let Ok(mut g) = pp.lock() {
                *g = path.to_path_buf();
            }
        }
    }

    pub(super) fn close_current(&mut self, reason: SplitReason) {
        if self.live_tx.is_some() {
            self.cur_has_vcl = false;
            self.out = None;
            self.cur = None;
            self.reset_part_stat();
            return;
        }
        if let Some(hub) = self.ts_hub.clone() {
            self.cur_frame.clear();
            self.cur_frame_key = false;
            let closed = hub.end_part();
            if let Some(p) = self.cur.take() {
                let bytes = closed.as_ref().map(|(_, b)| *b).unwrap_or(0);
                if self.cur_has_vcl && bytes > 0 {
                    if let Some(stat) = self.take_part_stat() {
                        self.part_stats.push(stat);
                        let (started_ms, ended_ms) = self.wall_ms(&stat);
                        self.sealed.push(ReadyPart {
                            part_no: self.cur_part.saturating_sub(1),
                            path: p.clone(),
                            started_ms,
                            ended_ms,
                            bytes,
                            stat,
                            split_reason: reason,
                        });
                    }
                    self.parts.push(p);
                } else {
                    let _ = std::fs::remove_file(&p);
                    self.reset_part_stat();
                }
            }
            self.cur_has_vcl = false;
            return;
        }
        if let Some(mut w) = self.out.take() {
            if let Err(e) = IoWrite::flush(&mut w) {
                tracing::warn!(error = %e, "刷新视频分片失败");
            }
            if let Err(e) = w.get_ref().sync_all() {
                tracing::debug!(error = %e, "视频分片 fsync 失败");
            }
        }
        if let Some(p) = self.cur.take() {
            let bytes = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            if self.cur_has_vcl && bytes > 0 {
                if let Some(stat) = self.take_part_stat() {
                    self.part_stats.push(stat);
                    let (started_ms, ended_ms) = self.wall_ms(&stat);
                    self.sealed.push(ReadyPart {
                        // 台账里的 part_no 从 0 起；sink 的 `cur_part` 从 1 起。
                        part_no: self.cur_part.saturating_sub(1),
                        path: p.clone(),
                        started_ms,
                        ended_ms,
                        bytes,
                        stat,
                        split_reason: reason,
                    });
                }
                self.parts.push(p);
            } else {
                // 空片（切分刚发生就下播）或只有片头没有图像（换轨后没等到 IDR）
                // 留在目录里会让收尾的 concat 列表指向一个无图/零字节文件。
                let _ = std::fs::remove_file(&p);
                self.reset_part_stat();
            }
            self.cur_has_vcl = false;
        }
    }

    /// 取走当前分片统计（与 `parts` 同序）。
    pub(super) fn take_part_stat(&mut self) -> Option<PartStat> {
        let stat = match (self.cur_start, self.cur_end) {
            (Some(start), Some(end)) => Some(PartStat {
                start,
                end,
                frames: self.cur_frames,
                rtp_first: self.cur_rtp_first.unwrap_or(0),
                rtp_last: self.cur_rtp_last.unwrap_or(0),
                paused_secs: self.cur_paused_secs,
            }),
            _ => None,
        };
        self.reset_part_stat();
        stat
    }

    /// 分片统计的墙钟毫秒（以 job 的开录时刻为基准）。
    pub(super) fn wall_ms(&self, stat: &PartStat) -> (i64, i64) {
        let base = self.start_secs.saturating_mul(1000);
        let Some(first) = self.wall_first else {
            return (base, base);
        };
        let ms = |t: std::time::Instant| {
            i64::try_from(t.duration_since(first).as_millis()).unwrap_or(i64::MAX)
        };
        (
            base.saturating_add(ms(stat.start)),
            base.saturating_add(ms(stat.end)),
        )
    }

    /// 取走已封口、尚未交给 engine 的分片。
    pub(super) fn drain_sealed(&mut self) -> Vec<ReadyPart> {
        std::mem::take(&mut self.sealed)
    }

    pub(super) fn reset_part_stat(&mut self) {
        self.cur_start = None;
        self.cur_end = None;
        self.cur_frames = 0;
        self.cur_rtp_first = None;
        self.cur_rtp_last = None;
        self.cur_paused_secs = 0.0;
    }

    pub(super) fn write_unit(&mut self, unit: &[u8]) {
        if let Some(tx) = &self.live_tx {
            let _ = tx.send(unit.to_vec());
            return;
        }
        if self.ts_hub.is_some() {
            self.cur_frame.extend_from_slice(unit);
            return;
        }
        let Some(w) = self.out.as_mut() else {
            return;
        };
        if let Err(e) = w.write_all(unit) {
            tracing::warn!(error = %e, "写视频分片失败");
            self.out = None;
        }
    }

    /// TS 模式下把当前缓冲的一整帧 H.264 access unit 写入同片 TS。
    fn flush_ts_frame(&mut self, now: std::time::Instant) {
        let Some(hub) = self.ts_hub.clone() else {
            return;
        };
        if self.cur_frame.is_empty() {
            return;
        }
        let mut frame = std::mem::take(&mut self.cur_frame);
        let key = self.cur_frame_key;
        self.cur_frame_key = false;
        if self.cur_need_header && key {
            let header = self.depack.segment_header();
            if !header.is_empty() {
                let mut with_header = Vec::with_capacity(header.len() + frame.len());
                with_header.extend_from_slice(&header);
                with_header.extend_from_slice(&frame);
                frame = with_header;
            }
            self.cur_need_header = false;
        }
        if let Err(e) = hub.write_video(&frame, key, now) {
            tracing::warn!(error = %e, "写入 Agora TS 视频帧失败");
        } else {
            hub.flush();
        }
    }

    /// TS 模式当前分片路径（给 opened 边界用）。
    pub(super) fn current_ts_path(&self) -> Option<PathBuf> {
        self.ts_hub.as_ref().and_then(|h| h.current_path())
    }

    /// TS 模式当前分片开始墙钟毫秒。
    pub(super) fn current_part_started_ms(&self) -> i64 {
        self.cur_part_started_ms
    }

    /// 喂一个视频 RTP 包。返回 `Some` 表示刚刚发生了切分。
    ///
    /// 切分顺序严格对齐 `pionrec.go:1056-1117`：**先**封旧片、开新片并写
    /// `AUD+SPS+PPS`，**再**把本包的 IDR 写进新片。反过来（先写 IDR 再换文件）
    /// 会让新片以 P 帧起头，独立播放或合并都花屏，而 ffprobe 完全看不出来。
    pub(super) fn push(&mut self, pkt: RtpPacket) -> Option<SplitTrigger> {
        let now = vigilrec_config::clock::mono();
        if self.wall_first.is_none() {
            self.wall_first = Some(now);
        }
        // 换轨/重连暂停期间不计入切分时长：否则空档过阈值会在恢复首帧时立刻
        // 切出一个几乎空的新片，违背「短抖动继续原 part 到满阈值」的规则。
        let paused = self.paused_since.is_some();
        let delta_ms = if paused {
            0
        } else {
            self.wall_last
                .map(|t| u64::try_from(now.duration_since(t).as_millis()).unwrap_or(0))
                .unwrap_or(0)
        };
        self.wall_last = Some(now);
        self.last_packet_at = Some(now);
        // 切分计时按**墙钟**推进，不能只在有 ready 包时才累加：重排缓冲/丢包修复
        // 期间 `out.ready` 可能连续为空，旧逻辑把这段 delta 丢掉，导致 `elapsed_ms`
        // 长期少算、单片实际时长超过 `max_duration` 好几分钟（实测 1913s/1975s）。
        // 这里每来一个包就累计时间（不传 bytes、不触发切分），ready 循环里再按包
        // 累加字节并在 IDR 处真正落刀。
        let _ = self.planner.advance(delta_ms, 0, false);

        let out = self.reorder.push(pkt);
        if out.gap {
            // 顺序铁律：先置修复态再继续喂包，反了会把残缺 FU 帧的续包写进文件。
            self.depack.mark_loss();
        }
        let mut sealed = None;
        for p in out.ready {
            if self.rtp_first.is_none() {
                self.rtp_first = Some(p.timestamp);
            }
            self.rtp_last = Some(p.timestamp);
            // 帧计数只统计**真正落盘**的帧（在下面的 `wrote_vcl` 分支里加）。
            // 在收包处按 marker 计数会把「丢包修复态里被丢弃的帧」也算进去：
            // 包在到、文件不涨，静默看门狗和收尾 fps 都被这个虚高的计数骗过。
            let is_idr = contains_idr(&p.payload);
            // 先解包：切分时片头要带上「本包刚缓存的」最新 SPS/PPS
            // （Go 在切分判断之前调 `scanParamSets`，`pionrec.go:979`）。
            let dep = self.depack.push(&p.payload);
            let written: u64 = dep.units.iter().map(|u| u.len() as u64).sum();
            // 到点且本包是 IDR：在写入之前换文件，保证新片以本 IDR 起头。
            // 音频静默期间不接受切分（只累计字节，等音频恢复后的下一个 IDR）。
            if let Some(trigger) = self
                .planner
                .advance(0, written, is_idr && self.split_allowed)
            {
                // 切分点前若有换轨/重连暂停，先把空档记到旧片（新片不能背旧账）。
                self.settle_pause(now);
                // 挂起的非 VCL 不能带进旧片：旧片会以「SPS/PPS/SEI 无图 AU」收尾，
                // ffmpeg 解码时报 missing picture。新片头会重写 AUD+SPS+PPS，直接丢。
                self.pending.clear();
                self.close_current(trigger.split_reason());
                self.open_current();
                // 新片头必须是「AUD+SPS+PPS」，否则后续合片/独立播放缺参数集。
                // TS 模式在首帧写入时由 `cur_need_header` 统一前置，不能裸写进 TS。
                if self.ts_hub.is_none() {
                    let header = self.depack.segment_header();
                    self.write_unit(&header);
                }
                sealed = Some(trigger);
            }
            let mut wrote_vcl = false;
            let mut unit_idr = false;
            for unit in dep.units {
                let nt = unit.get(START_CODE.len()).copied().unwrap_or(0) & 0x1f;
                if (1..=5).contains(&nt) {
                    if nt == 5 {
                        unit_idr = true;
                    }
                    // 先把挂起的非 VCL 补写出去，让参数集/SEI 与本帧同属一个 AU。
                    if !self.pending.is_empty() {
                        let prefix = std::mem::take(&mut self.pending);
                        self.bytes = self.bytes.saturating_add(prefix.len() as u64);
                        self.write_unit(&prefix);
                    }
                    self.cur_has_vcl = true;
                    self.bytes = self.bytes.saturating_add(unit.len() as u64);
                    self.write_unit(&unit);
                    wrote_vcl = true;
                } else {
                    // 非 VCL（AUD/SPS/PPS/SEI）先挂起，等下一帧一起落盘。
                    self.pending.extend_from_slice(&unit);
                }
            }
            if wrote_vcl {
                // FU-A 分片 IDR 只在最后一个 RTP 包由 depack 拼出完整 NAL，此时
                // 当前包 payload 已不是 IDR 起始，必须用拼出的 NAL 类型判关键帧。
                self.cur_frame_key |= is_idr || unit_idr;
                if let Some(hub) = &self.ts_hub {
                    if let Err(e) = hub.ensure_started(now) {
                        tracing::warn!(error = %e, "创建 Agora TS 分片失败");
                    }
                }
                // 换轨/重连暂停结束：第一帧恢复时把空档从本片有效跨度里扣掉，
                // 音轨在缺口期间也没写样本，两边保持同一有效时间轴。
                self.settle_pause(now);
                // 本包真正落盘，归入当前分片的统计（首包决定 start，末包决定 end）。
                self.cur_start.get_or_insert(now);
                self.cur_end = Some(now);
                self.cur_frames = self.cur_frames.saturating_add(u64::from(p.marker));
                self.cur_rtp_first.get_or_insert(p.timestamp);
                self.cur_rtp_last = Some(p.timestamp);
                // 会话级帧数同样只算落盘帧（收尾 fps 与静默看门狗都依赖它）。
                self.frames = self.frames.saturating_add(u64::from(p.marker));
                if let Some(hint) = &self.fps_hint {
                    // 以「首个真正落盘的 VCL」为锚，避免 join/等 IDR 的长空档把
                    // 帧率算成 0.1fps（会导致 raw h264 输入时间轴整体慢放）。
                    let anchor = *self
                        .fps_anchor
                        .get_or_insert((now, self.frames.saturating_sub(1)));
                    let secs = now.duration_since(anchor.0).as_secs_f64();
                    let delta = self.frames.saturating_sub(anchor.1);
                    if secs >= 0.8 && delta > 0 {
                        let fps_milli = (delta as f64 / secs * 1000.0).round() as u64;
                        hint.store(fps_milli.max(1), std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            if is_idr {
                // 参数变化**不切分片、不重进房**：源头已锁高流（switch+fallback），
                // 这里只观测并告警。旧轨的 SPS 与新轨不兼容时，Annex-B 流里会带
                // 新的 SPS，归档侧按「同编码同画幅 → TS 归一化直拼」处理接缝。
                let (sps, _) = self.depack.param_sets();
                if !sps.is_empty() {
                    let owned = sps.to_vec();
                    if let ParamChange::Resolution { from, to } = self.watcher.observe_sps(&owned) {
                        // 源已锁高流，分辨率变化只是观测事实（不切片、不重进房），
                        // 记 INFO 不做告警噪声。
                        tracing::info!(
                            old = ?from,
                            new = ?to,
                            changes = self.watcher.changes(),
                            "视频分辨率变化：继续同片录制（源已锁高流），归档按 TS 归一化直拼"
                        );
                    }
                }
            }
            if p.marker && self.ts_hub.is_some() {
                self.flush_ts_frame(now);
            }
        }
        // 面板的「正在录制」字节数按**当前片文件大小**每秒采样一次
        // （`engine/run.rs` 的 `ProgressMedia::Current`）。256KB 的 BufWriter
        // 在低码率/静止画面时可能几分钟都攒不满，面板会一直显示 0 B——
        // 明明在正常录制。这里按秒把缓冲刷到磁盘（只 flush，不 fsync），
        // 让面板字节数与真实落盘量同步。
        if self
            .last_flush
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1))
        {
            if let Some(w) = self.out.as_mut() {
                if let Err(e) = IoWrite::flush(w) {
                    tracing::debug!(error = %e, "刷新视频分片失败（面板进度）");
                }
            }
            if let Some(hub) = &self.ts_hub {
                hub.flush();
            }
            self.last_flush = Some(now);
        }
        sealed
    }

    /// 结算一段换轨/重连暂停：把空档累计到当前片与整场统计。
    fn settle_pause(&mut self, now: std::time::Instant) {
        if let Some(t) = self.paused_since.take() {
            let dur = now.saturating_duration_since(t);
            let gap = dur.as_secs_f64();
            self.cur_paused_secs += gap;
            self.session_paused_secs += gap;
            if let Some(hub) = &self.ts_hub {
                hub.add_paused(dur);
            }
        }
    }

    pub(super) fn last_seen(&self) -> Option<std::time::Instant> {
        self.last_packet_at
    }

    /// 是否已对齐到首个关键帧（真正开始落盘）。
    ///
    /// Go 把「首帧」定义在拿到首个 IDR 之后（`pionrec.go:1027-1054`），
    /// 进 DTLS 握手成功或来了一堆 P 帧都不算开录。
    pub(super) fn is_started(&self) -> bool {
        self.depack.is_started()
    }

    /// 是否处于换轨/重连暂停期（等下一个 IDR 恢复首帧）。
    pub(super) fn is_paused(&self) -> bool {
        self.paused_since.is_some()
    }

    /// 换轨 / 重进房但**不换分片**（热备切换、同连接换 ssrc、短时静默重连共用）。
    ///
    /// 保持同一个裸流文件，只把解包器复位到「等待新连接的 IDR」，并保留已缓存
    /// 的 SPS/PPS。新连接的首个 IDR 自带参数集，同编码/画幅下仍是同一条
    /// Annex-B 流；分辨率变化按 `ParamWatcher` 告警、归档侧 TS 归一化吸收。
    /// 同时记下暂停起点，首帧恢复时把空档从 fps 分母扣除（与音频侧无样本对齐）。
    pub(super) fn reset_for_switch(&mut self) {
        if self.paused_since.is_none() {
            self.paused_since = Some(vigilrec_config::clock::mono());
        }
        self.depack.reset_for_new_stream();
        self.reorder = RtpReorder::new(DEFAULT_REORDER_WINDOW);
        self.pending.clear();
        self.cur_frame.clear();
        self.cur_frame_key = false;
        self.cur_need_header = true;
        self.last_packet_at = Some(vigilrec_config::clock::mono());
    }

    pub(super) fn wall_span(&self) -> f64 {
        match (self.wall_first, self.wall_last) {
            (Some(a), Some(b)) => {
                (b.duration_since(a).as_secs_f64() - self.session_paused_secs).max(0.0)
            }
            _ => 0.0,
        }
    }

    /// 收尾：封末片并返回全部裸流路径与逐片统计。
    pub(super) fn finish(mut self) -> FinishedVideo {
        // 末尾挂起的非 VCL 不落盘：文件必须以最后一个图像 AU 结束。
        self.pending.clear();
        // 下播时不会再有 IDR，死等会让末片永远封不掉（`segment.rs` 的
        // `force_seal` 就是为这条路径准备的）。
        if self.planner.pending().is_some() || self.bytes > 0 {
            let _ = self.planner.force_seal();
        }
        self.close_current(SplitReason::Interrupted);
        FinishedVideo {
            parts: std::mem::take(&mut self.parts),
            stats: std::mem::take(&mut self.part_stats),
            sealed: std::mem::take(&mut self.sealed),
            bytes: self.bytes,
            session: SessionStat {
                frames: self.frames,
                rtp_first: self.rtp_first,
                rtp_last: self.rtp_last,
                wall_span: self.wall_span(),
            },
        }
    }
}

/// 视频收尾结果。
pub(super) struct FinishedVideo {
    pub(super) parts: Vec<PathBuf>,
    pub(super) stats: Vec<PartStat>,
    pub(super) sealed: Vec<ReadyPart>,
    pub(super) bytes: u64,
    pub(super) session: SessionStat,
}

/// 全场统计（算回退帧率 + 校验用）。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SessionStat {
    pub(super) frames: u64,
    pub(super) rtp_first: Option<u32>,
    pub(super) rtp_last: Option<u32>,
    pub(super) wall_span: f64,
}

/// 音频落盘器（Ogg Opus），分片序号跟随视频。
pub(super) struct AudioSink {
    pub(super) dir: PathBuf,
    pub(super) host: String,
    pub(super) index: u32,
    pub(super) writer: Option<OggOpusWriter>,
    pub(super) cur: Option<PathBuf>,
    /// `(片序号, 路径)`：序号必须保留，收尾要按序号和视频片一一配对，
    /// 中途某个空片被删掉后列表下标就对不上了。
    /// `(片序号, 路径, 已写采样数)`：只按真实写入样本判断分片是否有效，不看文件字节数。
    pub(super) parts: Vec<(u32, PathBuf, u64)>,
    pub(super) bytes: u64,
    /// 下一条音频 RTP 的预期时间戳（48kHz）；跨连接/换 ssrc 时重置，避免基准跳变误补洞。
    pub(super) next_rtp_ts: Option<u32>,
    /// 写盘/建文件失败后的重试节流时刻，避免 ENOSPC 时每个 20ms 包都刷错误。
    pub(super) retry_after: Option<std::time::Instant>,
    /// 最后一个音频包到达时刻（换轨判定「旧音频轨已停」用，`pionrec.go:729-735`）。
    pub(super) last_packet_at: Option<std::time::Instant>,
    /// 当前分片已写入的采样数（48kHz），用于热备切换时对齐音画时间轴。
    pub(super) written_samples: u64,
    /// 当前分片首个音频包的写入时刻（对齐基准）。
    pub(super) anchor: Option<std::time::Instant>,
    /// 最后一个成功写入的 Opus 负载（热备切换时按负载精确接续）。
    pub(super) last_payload: Option<Vec<u8>>,
    /// 最后一个成功写入包的采样数。
    pub(super) last_samples: u64,
    /// 当前片的开录侧 epoch 秒（懒开时用：首个音频包写之前不建文件，避免空壳）。
    pub(super) cur_name_secs: i64,
    /// 是否已为该 index 建好文件（懒开标记）。
    pub(super) opened: bool,
    /// 直播旁路：Ogg 字节直发（Some 时跳过文件落盘）。
    pub(super) live_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    /// 实时 TS 共享 hub（Some = 音频写入视频同一 `.ts` 文件，不再落 `.ogg`）。
    pub(super) ts_hub: Option<Arc<TsHub>>,
}

/// 把 `std::io::Write` 接到 tokio 无界 channel（直播旁路用）。
struct ChannelWriter {
    tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
}

impl std::io::Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.tx
            .send(buf.to_vec())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "relay closed"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl AudioSink {
    pub(super) fn new(
        dir: PathBuf,
        host: String,
        start_secs: i64,
        live_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    ) -> Self {
        let sink = Self {
            dir,
            host,
            index: 1,
            writer: None,
            cur: None,
            parts: Vec::new(),
            bytes: 0,
            next_rtp_ts: None,
            retry_after: None,
            last_packet_at: None,
            written_samples: 0,
            anchor: None,
            last_payload: None,
            last_samples: 0,
            cur_name_secs: start_secs,
            opened: false,
            live_tx,
            ts_hub: None,
        };
        // 不在 new 里立刻 open：会话开始时视频首帧 IDR 还没到、音频一帧不能写，
        // 此时建文件必产一只只有 Ogg 头的空壳（rejoin 频繁时越堆越多）。
        // 改懒开：第一个音频包真正要写时才 open（见 push）。
        sink
    }

    /// 引擎流式录制专用：音频写入共享 TS hub 的当前分片。
    pub(super) fn new_ts(
        dir: PathBuf,
        host: String,
        start_secs: i64,
        live_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
        hub: Arc<TsHub>,
    ) -> Self {
        let mut sink = Self::new(dir, host, start_secs, live_tx);
        sink.ts_hub = Some(hub);
        sink
    }

    pub(super) fn path_for(&self, index: u32, at_secs: i64) -> PathBuf {
        // 与视频裸流同一规则：命名用本地时间，计时保持 epoch。
        let local = at_secs.saturating_add(i64::from(vigilrec_config::obs::local_offset_secs()));
        let mut p = PathBuf::from(segment_name(&self.host, local, index));
        p.set_extension("ogg");
        self.dir.join(p)
    }

    pub(super) fn open(&mut self, index: u32, at_secs: i64) {
        self.index = index;
        self.cur_name_secs = at_secs;
        self.opened = false; // 真正建文件推迟到首包（懒开，见 push）
                             // 每个分片独立计时：mp4 封装时音轨从 0 开始，漂移不能跨片累计。
        self.written_samples = 0;
        self.anchor = None;
        self.last_payload = None;
        self.last_samples = 0;
        self.next_rtp_ts = None;
        self.retry_after = None;
        self.writer = None;
        self.cur = None;
    }

    /// 换轨/重进房/暂停恢复时重定 RTP 时间戳基线（RTP 基准随机时不能跨段相减）。
    ///
    /// 只清 RTP 时间戳基线，不能把漂移锚点清成 `None`：`written_samples` 不跨段清零
    /// （同片累计时长与「有无音轨」判定要用），锚点必须同步重定到「当前墙钟 - 已写
    /// 音频时长」，否则漂移校正要么恒 0 失效、要么下次 push 把锚点设成 now 造成
    /// 巨大正漂移而误丢包。
    pub(super) fn reset_rtp_clock(&mut self) {
        self.next_rtp_ts = None;
        let now = vigilrec_config::clock::mono();
        let written = Duration::from_micros(self.written_samples.saturating_mul(1_000_000) / 48);
        self.anchor = now.checked_sub(written);
    }

    /// 真正落盘建文件（首个音频包到达时调用）。
    pub(super) fn materialize(&mut self) {
        if self.opened {
            return;
        }
        self.opened = true;
        if self.ts_hub.is_some() {
            // TS 模式：音频直接写入视频同片 TS，不需要独立文件/Ogg 头。
            self.writer = None;
            self.cur = None;
            return;
        }
        let path = self.path_for(self.index, self.cur_name_secs);
        // serial 每个分片不同：Ogg 解复用器靠 serial 区分逻辑流，复用同一个值
        // 会让「切分后拼起来」被当成同一条流的重叠页。
        let serial = 0x5647_0000u32.wrapping_add(self.index);
        if let Some(tx) = &self.live_tx {
            match OggOpusWriter::from_writer(
                Box::new(ChannelWriter { tx: tx.clone() }),
                2,
                48_000,
                serial,
            ) {
                Ok(w) => {
                    self.writer = Some(w);
                    self.cur = None;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "创建直播 Ogg 写器失败");
                    self.writer = None;
                    self.cur = None;
                }
            }
            return;
        }
        match OggOpusWriter::new(&path, 2, 48_000, serial) {
            Ok(w) => {
                self.writer = Some(w);
                self.cur = Some(path);
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "创建音频分片失败");
                self.writer = None;
                self.cur = None;
            }
        }
    }

    // current 片若懒开但未 materialize，则 writer=None；close() 里 take writer 为空什么也不做，
    // 无需处理。这里把 opened 复位，保证下一次 materialize 正常。
    pub(super) fn close(&mut self) {
        if self.ts_hub.is_some() {
            // TS 模式没有独立音频文件；分片文件由视频侧统一收尾。
            self.opened = false;
            self.writer = None;
            self.cur = None;
            return;
        }
        if let Some(mut w) = self.writer.take() {
            // 判据用「本片是否真写过音频样本」，而不是文件字节数：
            // OggOpusWriter::new() 一建就会写 OpusHead/OpusTags/空页（~126B），
            // 即便一帧音频都没采到，metadata().len() 也 >0，用它判会把空壳当成品留下，
            // staging 里堆一堆 126B 的 `_pN.ogg`。written_samples 每片 open() 清零、
            // 每写一包累加，正好反映「这片有没有真实音频」。
            let had_audio = self.written_samples > 0;
            match w.finish() {
                Ok(_) => {
                    if self.live_tx.is_some() {
                        // 直播旁路没有分片文件，不登记 parts。
                    } else if let Some(p) = self.cur.take() {
                        if had_audio && std::fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false)
                        {
                            self.parts.push((self.index, p, self.written_samples));
                        } else {
                            let _ = std::fs::remove_file(&p);
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "关闭音频分片失败");
                    if let Some(p) = self.cur.take() {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
        } else if let Some(p) = self.cur.take() {
            // writer 因写错误被置空：半残未收尾 Ogg 不能留下或误进 parts。
            let _ = std::fs::remove_file(&p);
        }
        self.cur = None;
        self.opened = false;
    }

    /// 跟随视频切分（`pionrec.go:1211-1260`）。
    ///
    /// 音频不自己判切分点：音视频分片边界不一致会让每片的音轨都跨到下一片，
    /// 合并后音画逐片累积偏移。
    pub(super) fn follow(&mut self, video_index: u32, at_secs: i64) {
        if video_index == self.index {
            return;
        }
        self.close();
        self.open(video_index, at_secs);
    }

    pub(super) fn push(&mut self, pkt: &RtpPacket) {
        const SILENCE_20MS: &[u8] = &[0xfc, 0xff, 0xfe];
        const SILENCE_SAMPLES: u64 = 960;
        const MAX_FILL_SAMPLES: i64 = 480_000; // 单次最多补 10s，基准跳变不补假静音

        let now = vigilrec_config::clock::mono();
        if self.retry_after.is_some_and(|t| now < t) {
            return;
        }
        // 懒开：第一个真正要写的音频包到达时才建文件，避免"开了文件却一帧没写"的空壳。
        if !self.opened {
            self.materialize();
        }
        if self.ts_hub.is_none() && self.writer.is_none() {
            // 建文件失败：不更新 last_packet_at（让看门狗看到真无声），节流重试。
            self.opened = false;
            self.retry_after = Some(now + Duration::from_secs(5));
            return;
        }
        let samples = OpusPacket::parse(&pkt.payload).samples_48k();
        let mut pad_frames = 0u32;
        if let Some(exp) = self.next_rtp_ts {
            let diff = pkt.timestamp.wrapping_sub(exp) as i32;
            // 同一音频轨内 RTP 时钟随真实采集时间前进：丢包或主播静音都会留下 ts 洞，
            // 这里补 Opus 静音把洞写实，避免后续声音整体提前造成永久音画错位。
            // diff 是「下一包应有起点」到「本包起点」之间的空档本身（不含本包采样）。
            if diff > 0 && i64::from(diff) <= MAX_FILL_SAMPLES {
                let gap_samples = u64::try_from(diff).unwrap_or(0);
                pad_frames = u32::try_from((gap_samples / SILENCE_SAMPLES).min(500)).unwrap_or(0);
            }
        }
        let mut ok = true;
        if let Some(hub) = self.ts_hub.clone() {
            for _ in 0..pad_frames {
                if let Err(e) = hub.write_audio(SILENCE_20MS, SILENCE_SAMPLES, now) {
                    tracing::warn!(error = %e, "写音频静音补洞失败（TS）");
                    ok = false;
                    break;
                }
            }
            if ok {
                if let Err(e) = hub.write_audio(&pkt.payload, samples, now) {
                    tracing::warn!(error = %e, "写音频分片失败（TS）");
                    ok = false;
                }
            }
        } else {
            if pad_frames > 0 {
                if let Some(w) = self.writer.as_mut() {
                    for _ in 0..pad_frames {
                        if let Err(e) = w.write_packet(SILENCE_20MS, SILENCE_SAMPLES) {
                            tracing::warn!(error = %e, "写音频静音补洞失败");
                            ok = false;
                            break;
                        }
                    }
                } else {
                    ok = false;
                }
            }
            if ok {
                if let Some(w) = self.writer.as_mut() {
                    if let Err(e) = w.write_packet(&pkt.payload, samples) {
                        tracing::warn!(error = %e, "写音频分片失败");
                        ok = false;
                    }
                } else {
                    ok = false;
                }
            }
        }
        if !ok {
            self.writer = None;
            if let Some(p) = self.cur.take() {
                let _ = std::fs::remove_file(&p);
            }
            self.opened = false;
            if self.ts_hub.is_none() {
                // Ogg 独立文件已删重建，累计归零。
                self.written_samples = 0;
                self.anchor = None;
                self.last_payload = None;
            }
            // TS 模式：已写入共享 TS 片的音频仍在，不能清零 written_samples，
            // 否则 5s 重试窗口内恰好封片会被判「无音频」而把整片（含视频）删掉。
            self.next_rtp_ts = None;
            self.retry_after = Some(now + Duration::from_secs(5));
            return;
        }
        self.retry_after = None;
        // 只有真写成功才刷新「有音频」时刻，写失败不会伪造 last_seen。
        self.last_packet_at = Some(now);
        self.written_samples = self
            .written_samples
            .saturating_add(u64::from(pad_frames) * SILENCE_SAMPLES + samples);
        self.bytes = self
            .bytes
            .saturating_add(pkt.payload.len() as u64 + u64::from(pad_frames) * 3);
        self.anchor.get_or_insert(now);
        self.last_payload = Some(pkt.payload.clone());
        self.last_samples = samples;
        // 小幅迟到/重复包不倒退预期时钟；大跨度跳变（重推流）直接换基线。
        if let Some(exp) = self.next_rtp_ts {
            let diff = pkt.timestamp.wrapping_sub(exp) as i32;
            if diff >= 0 || diff.abs() > 96_000 {
                self.next_rtp_ts = Some(pkt.timestamp.wrapping_add(samples as u32));
            }
        } else {
            self.next_rtp_ts = Some(pkt.timestamp.wrapping_add(samples as u32));
        }
    }

    /// 当前分片音轨相对墙钟的偏差（毫秒，正=音频超前，负=落后）。
    pub(super) fn drift_ms(&self, now: std::time::Instant) -> f64 {
        let Some(anchor) = self.anchor else {
            return 0.0;
        };
        let written_ms = self.written_samples as f64 / 48.0;
        let wall_ms = now.saturating_duration_since(anchor).as_secs_f64() * 1000.0;
        written_ms - wall_ms
    }

    /// 最后一个包的采样数（0 表示还没写过）。
    pub(super) fn packet_samples(&self) -> u64 {
        self.last_samples
    }

    /// 重复最后一个包，把落后于墙钟的音频时间轴补回来（≤20ms，内容连续）。
    pub(super) fn pad_last(&mut self) {
        let Some(payload) = self.last_payload.clone() else {
            return;
        };
        let samples = self.last_samples;
        if let Some(hub) = self.ts_hub.clone() {
            let now = vigilrec_config::clock::mono();
            if hub.write_audio(&payload, samples, now).is_ok() {
                self.written_samples = self.written_samples.saturating_add(samples);
                self.bytes = self.bytes.saturating_add(payload.len() as u64);
            }
            return;
        }
        let Some(w) = self.writer.as_mut() else {
            return;
        };
        if w.write_packet(&payload, samples).is_ok() {
            self.written_samples = self.written_samples.saturating_add(samples);
            self.bytes = self.bytes.saturating_add(payload.len() as u64);
        } else {
            self.writer = None;
        }
    }

    /// 当前分片是否已经真正写入过音频样本（流式 TS 音轨闸门用）。
    pub(super) fn current_has_audio(&self) -> bool {
        self.written_samples > 0
    }

    /// 最后一个音频包到达时刻。
    pub(super) fn last_seen(&self) -> Option<std::time::Instant> {
        self.last_packet_at
    }

    /// 是否已有某片的有效音频 Ogg（采样数 > 0），只读检查供整批预检用。
    pub(super) fn has_audio_part(&self, part_no: u32) -> bool {
        self.parts
            .iter()
            .any(|(n, p, samples)| *n == part_no && *samples > 0 && p.is_file())
    }

    /// 取走某片的 Ogg 路径（边封边 mux 模式用）。
    pub(super) fn take_path_for(&mut self, part_no: u32) -> Option<PathBuf> {
        let idx = self
            .parts
            .iter()
            .position(|(n, _, samples)| *n == part_no && *samples > 0)?;
        Some(self.parts.remove(idx).1)
    }

    /// 收尾：返回全部 Ogg 分片（换轨/rejoin 会产生多片，必须按序全部进封装）。
    pub(super) fn finish(mut self) -> (Vec<(u32, PathBuf)>, u64) {
        self.close();
        let parts = std::mem::take(&mut self.parts)
            .into_iter()
            .filter(|(_, _, samples)| *samples > 0)
            .map(|(n, p, _)| (n, p))
            .collect();
        (parts, self.bytes)
    }
}

/// 按墙钟把音频时间轴夹回 ±30ms。
///
/// 双连接是两条独立 Agora 会话（RTP 基准随机、包边界不对齐），零转码下无法
/// 做到样本级拼缝；这里用「重复最后一个包」补落后、用「跳过后续包」压超前。
/// 死区取 ±30ms：既容忍 SFU 抖动缓冲造成的瞬时相位噪声，又把长场次累积
/// 限制在听感阈值内（修正一次最多 2 个包 = 40ms）。
pub(super) fn clamp_audio_drift(audio: &mut AudioSink, now: std::time::Instant, skip: &mut u32) {
    let drift = audio.drift_ms(now);
    let pkt_ms = (audio.packet_samples() as f64 / 48.0).max(1.0);
    if drift < -30.0 {
        let need = (((-drift - 30.0) / pkt_ms).ceil() as u32).min(2);
        for _ in 0..need {
            audio.pad_last();
        }
    } else if drift > 30.0 {
        *skip = (((drift - 30.0) / pkt_ms).ceil() as u32).min(2);
    }
}

// ─────────────────────────── 第四段：主循环 ───────────────────────────

/// 跑一次完整的 Agora 录制。
///
/// 返回的 [`AgoraResult`] 里 `parts` 是裸流分片、`output` 是封装好的成品。
///
/// # Errors
///
/// 返回 `(code, message)`，`code` 与其它录制路径同形（`agora.*` 前缀）。
#[allow(clippy::too_many_lines)]
/// 首轮 `on_add_*` 收集结果（真实 SSRC 只在网关下行报文里）。
#[derive(Debug, Default)]
pub(super) struct InitialAdds {
    pub(super) audio: Option<(StreamId, u32)>,
    pub(super) video: Option<(StreamId, u32)>,
    pub(super) cname: Option<String>,
    /// 首轮窗口内收到过主播 `mute_video`（尚未 unmute）：缺视频 on_add 属正常。
    pub(super) video_muted: bool,
    /// 首轮窗口内收到过主播 `mute_audio`（尚未 unmute）：缺音频 on_add 属正常。
    pub(super) audio_muted: bool,
}

/// join 成功后、应用 answer 前，先等网关下发 `on_add_*` 拿到真实 SSRC。
///
/// webrtc-rs（rtc 0.21）只按 SDP 的 `a=ssrc` 把入站 RTP 绑定到 receiver
/// track（`endpoint.rs::find_track_id`），没有浏览器那套 MID 分发；而 SSRC
/// 只有 `on_add_*` 里才有。answer 不带 `a=ssrc` 时 RTP 全部被
/// `drop rtp packet ssrc = N` 丢掉，表现为「传输层有字节、零轨、零报错」。
pub(super) async fn collect_initial_adds<W>(
    ws: &mut W,
    host_uid: Option<u64>,
    cancel: &CancelFlag,
) -> Result<InitialAdds, DriveError>
where
    W: NextText + Unpin + Send,
{
    let mut adds = InitialAdds::default();
    // 频道名推不出主播 uid、或主播换 uid 时，严格过滤会一路都收不到。
    // 这里保留第一路候选，首轮结束时若主播匹配为空就回落（对齐 Go 的
    // `hostUID == 0` 分支：频道名非数字时只收第一路音视频）。
    let mut first_video: Option<(StreamId, u32)> = None;
    let mut first_audio: Option<(StreamId, u32)> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut grace: Option<tokio::time::Instant> = None;
    loop {
        if cancel.is_cancelled() {
            return Ok(finish_initial_adds(
                adds,
                first_video,
                first_audio,
                host_uid,
            ));
        }
        let now = tokio::time::Instant::now();
        if now >= grace.unwrap_or(deadline) {
            return Ok(finish_initial_adds(
                adds,
                first_video,
                first_audio,
                host_uid,
            ));
        }
        let text = match tokio::time::timeout_at(deadline, ws.next_text()).await {
            Err(_) => {
                return Ok(finish_initial_adds(
                    adds,
                    first_video,
                    first_audio,
                    host_uid,
                ));
            }
            Ok(Err(e)) => {
                return Err(StreamEnd::infra(
                    MediaEnd::Transient,
                    "agora.ws",
                    format!("WS 读失败：{e}"),
                ));
            }
            Ok(Ok(None)) => {
                return Err(StreamEnd::infra(
                    MediaEnd::Transient,
                    "agora.ws",
                    "edge 主动关闭连接".to_string(),
                ));
            }
            Ok(Ok(Some(text))) => text,
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        // 逐条入站报文只在 debug 留类型摘要（每次 join 会收 5~10 条，INFO 刷屏）。
        tracing::debug!(
            ty = %v.get("_type").and_then(|t| t.as_str()).unwrap_or("?"),
            uid = ?v.get("_message").and_then(|m| m.get("uid")),
            ssrc = ?v.get("_message").and_then(|m| m.get("ssrcId")),
            "首轮入站报文"
        );
        if adds.cname.is_none() {
            adds.cname = v
                .get("_message")
                .and_then(|m| m.get("cname"))
                .and_then(|c| c.as_str())
                .map(str::to_string);
        }
        let num = |v: Option<&serde_json::Value>| -> Option<u64> {
            let v = v?;
            // 网关可能把整数序列化成 123.0（serde 记为 f64），as_u64 会返回
            // None，导致 uid/stream_id 变 0。Go 用 float64 断言不受影响。
            v.as_u64()
                .or_else(|| {
                    v.as_f64()
                        .filter(|f| *f >= 0.0 && f.fract() == 0.0)
                        .map(|f| f as u64)
                })
                .or_else(|| v.as_str()?.trim().parse().ok())
        };
        // Swag 的 `uid` 是字符串，数字身份在 `uint_id`；订阅必须用数字 id，
        // 否则网关收到 stream_id=0 不会推流。
        let uid_v = num(v.get("_message").and_then(|m| m.get("uid")))
            .or_else(|| num(v.get("_message").and_then(|m| m.get("uint_id"))))
            .unwrap_or(0);
        let is_host = host_uid.is_none_or(|want| uid_v == want);
        let ssrc = num(v.get("_message").and_then(|m| m.get("ssrcId")))
            .or_else(|| num(v.get("_message").and_then(|m| m.get("ssrc_id"))))
            .unwrap_or(0) as u32;
        // 订阅 id 的优先级与 `parse_signal` 一致：
        // `stream_id`（显式） → `uid` 字符串（Swag 的 UUID） → `uid` 数字
        // （密语 474 原生端：网关直接给 `uid:661151866`） → 0（udp 空串兜底）。
        let stream_id = num(v.get("_message").and_then(|m| m.get("stream_id")))
            .map(StreamId::Num)
            .or_else(|| {
                v.get("_message")
                    .and_then(|m| m.get("uid"))
                    .and_then(|u| u.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(StreamId::from_raw)
            })
            .or_else(|| num(v.get("_message").and_then(|m| m.get("uid"))).map(StreamId::Num))
            .unwrap_or(StreamId::Num(0));
        let ty = v.get("_type").and_then(|t| t.as_str());
        // 首轮就可能收到主播静音态（网关只发 mute_*，不发该路 on_add）；记住它，
        // 让「缺 on_add」的收尾日志区分「正常静音态」与「网关异常」。
        if is_host {
            match ty {
                Some("mute_video") => adds.video_muted = true,
                Some("unmute_video") => adds.video_muted = false,
                Some("mute_audio") => adds.audio_muted = true,
                Some("unmute_audio") => adds.audio_muted = false,
                _ => {}
            }
        }
        if ty == Some("on_rtp_capability_change") {
            tracing::info!(
                raw = %text.chars().take(800).collect::<String>(),
                "RTP 能力变化报文（首轮）"
            );
        }
        // 不再要求 ssrc != 0：Go 在 on_add 不带 ssrcId 时照样订阅（ssrcId 写 null），
        // SFU 会按 stream_id 绑定；丢掉这类 on_add 正是「有直播流却一直没视频」。
        if ty == Some("on_add_video_stream") {
            tracing::info!(
                uid = uid_v,
                ?stream_id,
                ssrc,
                raw = %text.chars().take(300).collect::<String>(),
                "首轮视频 on_add"
            ); // 只认第一路（Go 的 videoOwned，`pionrec.go:672-710`）：
               // 大小流会连发多个 on_add，后到的是重复轨，不能覆盖首路。
            if is_host {
                adds.video.get_or_insert((stream_id, ssrc));
                grace = Some(tokio::time::Instant::now() + Duration::from_millis(300));
            } else {
                first_video.get_or_insert((stream_id, ssrc));
            }
        } else if ty == Some("on_add_audio_stream") {
            tracing::info!(uid = uid_v, ?stream_id, ssrc, "首轮音频 on_add");
            crate::signal::remember_audio_ssrc(ssrc);
            if is_host {
                adds.audio.get_or_insert((stream_id, ssrc));
            } else {
                first_audio.get_or_insert((stream_id, ssrc));
            }
        }
        if adds.video.is_some() && adds.audio.is_some() {
            return Ok(adds);
        }
    }
}

/// 首轮结束：主播 uid 一路都没匹配上时回落第一路候选。
///
/// 449 半糖的频道号通常等于主播 Agora uid，但主播重推流后 uid 可能变化；
/// 若仍按频道号过滤，`on_add` 会被全部丢弃，表现就是「进房成功但 15 秒
/// 没有视频帧」、staging 里 h264/ogg 都是 0/几十字节。
pub(super) fn finish_initial_adds(
    mut adds: InitialAdds,
    first_video: Option<(StreamId, u32)>,
    first_audio: Option<(StreamId, u32)>,
    host_uid: Option<u64>,
) -> InitialAdds {
    if adds.video.is_none() {
        if let Some((stream_id, ssrc)) = first_video {
            tracing::warn!(
                host_uid = ?host_uid,
                ?stream_id,
                ssrc,
                "首轮未匹配主播 uid，回落第一路视频"
            );
            adds.video = Some((stream_id, ssrc));
        } else if adds.video_muted {
            tracing::info!(host_uid = ?host_uid, "首轮没有收到视频 on_add（主播视频静音中）");
        } else {
            tracing::warn!(host_uid = ?host_uid, "首轮没有收到任何视频 on_add");
        }
    }
    if adds.audio.is_none() {
        if let Some((stream_id, ssrc)) = first_audio {
            tracing::warn!(
                host_uid = ?host_uid,
                ?stream_id,
                ssrc,
                "首轮未匹配主播 uid，回落第一路音频"
            );
            adds.audio = Some((stream_id, ssrc));
        }
    }
    adds
}
