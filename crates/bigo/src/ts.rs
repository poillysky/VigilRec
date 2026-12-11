//! BIGO Native 媒体 → MPEG-TS 封装（P1-4a）。
//!
//! 逐字节对齐参考实现：
//! - `refs/bigo-live-recorder/internal/bigo/native_ts.go`
//! - `refs/bigo-live-recorder/internal/bigo/native_video.go`
//!
//! 本模块只做「原始码流 → TS 包」，不转码、不 remux、不接 sources/capture，
//! 也不做落盘。`write_frame` 收到的负载按参考实现原样保留。

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::native::{native_video_type, NativeMediaFrame};

/// TS 包长度（对齐 native_ts.go:271）。
/// 复用 `media::ts` 的同一份常量（TS 包长 188 是同一物理事实）。
pub const NATIVE_TS_PACKET_SIZE: usize = vigilrec_media::ts::TS_PACKET_SIZE;
/// 视频 PID（对齐 native_ts.go:166）。
pub const NATIVE_TS_VIDEO_PID: u16 = 0x0100;
/// 音频 PID（对齐 native_ts.go:161）。
pub const NATIVE_TS_AUDIO_PID: u16 = 0x0101;
/// PMT PID（对齐 native_ts.go:247）。
pub const NATIVE_TS_PMT_PID: u16 = 0x1000;
/// PAT PID。
pub const NATIVE_TS_PAT_PID: u16 = 0;
/// 时钟跳变容差：10 秒（对齐 native_ts.go:217）。
const NATIVE_CLOCK_TOLERANCE: i64 = 10 * 90_000;
/// 表重复间隔：0.5 秒（对齐 native_ts.go:155）。
const NATIVE_TABLE_INTERVAL: i64 = 45_000;

/// TS 封装错误。
///
/// `Clock` 表示参考实现的 `nativeClockError`：调用方必须新建媒体连接
/// （或给 guest 换一个新的 TS 封装器），其余错误是当前输出/码流的致命错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NativeTsError {
    /// 参考 `nativeVideoType` 的未知视频 codec。
    #[error("不支持的 BIGO 原生视频 codec：{0}")]
    UnsupportedVideoCodec(u8),
    /// 未知音频 codec（mux 只接受 6/7）。
    #[error("不支持的 BIGO 原生音频 codec：{0}")]
    UnsupportedAudioCodec(u8),
    /// 同一路输出中视频编码发生变化。
    #[error("BIGO 原生视频 codec 在会话中发生变化")]
    VideoCodecChanged,
    /// 音频 PES 超过 16 位长度上限（对齐 native_ts.go:182）。
    #[error("BIGO 原生音频帧超过 65535 字节")]
    AudioTooLarge,
    /// 需要新建媒体连接的时钟错误（对齐 `nativeClockError`）。
    #[error("BIGO 原生媒体时钟异常，需要新建媒体连接：{0}")]
    Clock(String),
    /// 下游写入失败。
    #[error("BIGO 原生 TS 输出失败：{0}")]
    Io(String),
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 跨连接共享的 TS 时钟（对齐 `nativeTSClock`，native_ts.go:11-18）。
///
/// 参考实现没有 `normalize` 方法；归一化逻辑内联在 `writeFrame` 首次启动
/// 分支（native_ts.go:86-105）。这里同样把状态放进来、由 mux 驱动。
#[derive(Debug, Default)]
pub struct NativeTsClock {
    inner: Mutex<ClockInner>,
}

#[derive(Debug, Default)]
struct ClockInner {
    base: u32,
    offset: i64,
    last_pts: i64,
    last_dts: i64,
    codec: u8,
    started: bool,
    continuity: HashMap<u16, u8>,
}

impl NativeTsClock {
    /// 新建共享时钟。
    pub fn new() -> Self {
        Self::default()
    }

    /// 最近一次的媒体 PTS（90 kHz）。
    pub fn last_pts(&self) -> i64 {
        lock(&self.inner).last_pts
    }

    /// 最近一次的视频 DTS（90 kHz）。
    pub fn last_dts(&self) -> i64 {
        lock(&self.inner).last_dts
    }

    /// 已锁定的视频流类型（0x1b / 0x24）。
    pub fn codec(&self) -> u8 {
        lock(&self.inner).codec
    }

    /// 是否已经开始计时。
    pub fn started(&self) -> bool {
        lock(&self.inner).started
    }
}

/// 判断时间戳是否发生跳变（对齐 `nativeClockJump`，native_ts.go:211-219）。
pub fn native_clock_jump(
    current: i64,
    previous: i64,
    now: Instant,
    received: Option<Instant>,
) -> bool {
    let Some(received) = received else {
        return false;
    };
    let elapsed =
        i64::try_from(now.saturating_duration_since(received).as_millis()).unwrap_or(i64::MAX) * 90;
    let delta = current - previous;
    delta < -NATIVE_CLOCK_TOLERANCE || delta > elapsed + NATIVE_CLOCK_TOLERANCE
}

/// 参与者级视频参数集缓存（对齐 `nativeVideoHeaders`，native_video.go:8-66）。
///
/// 编码器不一定在每个关键帧重复 SPS/PPS；缓存后仅在关键帧缺失参数集时
/// 前置，完整关键帧保持原样不改写。
#[derive(Debug, Default, Clone)]
pub struct NativeVideoHeaders {
    codec: u8,
    sets: [Vec<u8>; 3],
}

impl NativeVideoHeaders {
    /// 新建空缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 准备一帧视频数据。
    ///
    /// 返回（可能已前置参数集的帧, 是否已具备可解码的关键帧）。第二个返回值
    /// 对齐参考 `headersReady`，非关键帧或参数集不全时为 false。
    pub fn prepare(&mut self, frame: &NativeMediaFrame) -> (NativeMediaFrame, bool) {
        let Ok(codec) = native_video_type(frame.codec) else {
            return (frame.clone(), false);
        };
        if codec != self.codec {
            *self = Self {
                codec,
                ..Self::default()
            };
        }

        let mut present: [Vec<u8>; 3] = Default::default();
        let mut picture = false;
        for_each_annex_b_unit(&frame.data, |unit| {
            let mut kind = unit[0] & 31;
            let mut index: Option<usize> = None;
            if codec == 0x1b {
                picture = picture || (1..=5).contains(&kind);
                if kind == 7 || kind == 8 {
                    index = Some(usize::from(kind - 7));
                }
            } else if unit.len() >= 2 {
                kind = unit[0] >> 1 & 63;
                picture = picture || kind <= 31;
                if (32..=34).contains(&kind) {
                    index = Some(usize::from(kind - 32));
                }
            }
            if let Some(index) = index {
                if unit.len() <= 64 << 10 && present[index].len() + unit.len() + 4 <= 64 << 10 {
                    present[index].extend_from_slice(&[0, 0, 0, 1]);
                    present[index].extend_from_slice(unit);
                }
            }
        });
        for (index, set) in present.iter().enumerate() {
            if !set.is_empty() {
                self.sets[index] = set.clone();
            }
        }

        let ready = !self.sets[0].is_empty()
            && !self.sets[1].is_empty()
            && (codec == 0x1b || !self.sets[2].is_empty());
        if !frame.key || !picture || !ready {
            return (frame.clone(), false);
        }

        let missing = self
            .sets
            .iter()
            .zip(present.iter())
            .any(|(set, present)| !set.is_empty() && present.is_empty());
        if !missing {
            return (frame.clone(), true);
        }
        let mut data = Vec::new();
        for set in &self.sets {
            data.extend_from_slice(set);
        }
        data.extend_from_slice(&frame.data);
        let mut prepared = frame.clone();
        prepared.data = data;
        (prepared, true)
    }
}

fn find_start_code(data: &[u8]) -> Option<usize> {
    data.windows(3).position(|window| window == [0, 0, 1])
}

/// 遍历 Annex B NAL 单元（对齐 `annexBUnits`，native_video.go:70-89）。
///
/// 3/4 字节起始码都可以；单元尾部 0 按参考 `bytes.TrimRight(..., "\x00")`
/// 去掉。连续空单元只在畸形输入里出现，跳过 1 字节避免死循环（有效码流
/// 行为与参考一致）。
fn for_each_annex_b_unit(data: &[u8], mut visit: impl FnMut(&[u8])) {
    let mut rest = data;
    loop {
        let Some(start) = find_start_code(rest) else {
            return;
        };
        rest = &rest[start + 3..];
        let end = find_start_code(rest).unwrap_or(rest.len());
        if end == 0 {
            rest = &rest[1..];
            continue;
        }
        let mut unit = &rest[..end];
        while let Some((&last, head)) = unit.split_last() {
            if last != 0 {
                break;
            }
            unit = head;
        }
        if !unit.is_empty() {
            visit(unit);
        }
        rest = &rest[end..];
    }
}

/// BIGO 原生媒体 → MPEG-TS 封装器（对齐 `nativeTSMux`，native_ts.go:35-55）。
///
/// 直接写入 `W`，不额外缓冲。默认视频 PID 0x100、音频 PID 0x101、PMT 0x1000；
/// `audio_only` 时 PCR 跟随音频，`opus` 时音频流类型/PES id 切到 Opus。
pub struct NativeTsMux<W: Write> {
    out: W,
    base: u32,
    codec: u8,
    continuity: HashMap<u16, u8>,
    started: bool,
    last_tables: i64,
    last_video_dts: i64,
    start_pts: i64,
    offset: i64,
    clock: Option<Arc<NativeTsClock>>,
    last_audio_pts: i64,
    last_video_time: Option<Instant>,
    last_audio_time: Option<Instant>,
    no_audio: bool,
    audio_only: bool,
    opus: bool,
    start_with_audio: bool,
    ordered: bool,
    video_codec: u8,
    video_headers: NativeVideoHeaders,
}

impl<W: Write> NativeTsMux<W> {
    /// 新建不共享时钟的封装器（单文件/测试）。
    pub fn new(out: W) -> Self {
        Self {
            out,
            base: 0,
            codec: 0,
            continuity: HashMap::new(),
            started: false,
            last_tables: 0,
            last_video_dts: 0,
            start_pts: 0,
            offset: 0,
            clock: None,
            last_audio_pts: 0,
            last_video_time: None,
            last_audio_time: None,
            no_audio: false,
            audio_only: false,
            opus: false,
            start_with_audio: false,
            ordered: false,
            video_codec: 0,
            video_headers: NativeVideoHeaders::new(),
        }
    }

    /// 新建共享恢复时钟的封装器（对齐 capture 重连复用 `clock`）。
    pub fn with_clock(out: W, clock: Arc<NativeTsClock>) -> Self {
        let mut mux = Self::new(out);
        mux.clock = Some(clock);
        mux
    }

    /// 纯音频输出：PCR 跟随音频 PID，PMT 不写视频流。
    pub fn set_audio_only(&mut self, value: bool) {
        self.audio_only = value;
    }

    /// Opus 音频：PMT 写 Opus 描述符，PES stream id 0xBD，负载加 access unit。
    pub fn set_opus(&mut self, value: bool) {
        self.opus = value;
    }

    /// 输出中不含音频：PMT 不写音频流（对齐 `noAudio`）。
    pub fn set_no_audio(&mut self, value: bool) {
        self.no_audio = value;
    }

    /// 首帧可以是音频（多嘉宾语音场景，对齐 `startWithAudio`）。
    pub fn set_start_with_audio(&mut self, value: bool) {
        self.start_with_audio = value;
    }

    /// 严格保序（不做乱序/跳变容忍，对齐 `ordered`）。
    pub fn set_ordered(&mut self, value: bool) {
        self.ordered = value;
    }

    /// 首帧为音频时使用的视频流类型（对齐 `videoCodec`）。
    pub fn set_video_codec(&mut self, value: u8) {
        self.video_codec = value;
    }

    /// 最近一次视频 DTS（90 kHz）；测试与切分使用。
    pub fn last_video_dts(&self) -> i64 {
        self.last_video_dts
    }

    /// 当前封装器已写入的媒体时长（毫秒）。
    ///
    /// 用媒体时间轴而不是墙钟：BIGO 原生断流/重连时，墙钟会把空洞算进分片
    /// 时长，合并校验拿到虚高期望值就会把正常成品判成 `TooShort`。
    pub fn media_duration_ms(&self) -> u64 {
        if !self.started {
            return 0;
        }
        let end = self.last_video_dts.max(self.last_audio_pts);
        u64::try_from((end - self.start_pts).max(0) / 90).unwrap_or(u64::MAX)
    }

    /// 是否已接收首个可播放帧。
    pub fn started(&self) -> bool {
        self.started
    }

    /// 处理重连/编码切换标记（对齐 `native_capture.go:463-470` 的 mux 重建）。
    ///
    /// 保留共享时钟（时间轴连续），清空本次连接的起始点、节目表、连续计数器与
    /// 参数集缓存；下一帧重新走「首个关键帧」逻辑。参考在 capture 侧消费
    /// `reset` 帧，这里内聚到 mux，`write_frame` 收到 `reset` 时不写媒体。
    pub fn reset(&mut self) {
        self.started = false;
        self.base = 0;
        self.offset = 0;
        self.codec = 0;
        self.continuity.clear();
        self.last_tables = 0;
        self.last_video_dts = 0;
        self.start_pts = 0;
        self.last_audio_pts = 0;
        self.last_video_time = None;
        self.last_audio_time = None;
        self.video_headers = NativeVideoHeaders::new();
    }

    /// 取回下游 writer。
    pub fn into_inner(self) -> W {
        self.out
    }

    /// 下游 writer 的只读引用（进度/字节统计用）。
    pub fn inner(&self) -> &W {
        &self.out
    }

    /// 下游 writer 的可变引用（显式 flush 用）。
    pub fn inner_mut(&mut self) -> &mut W {
        &mut self.out
    }

    /// 是否应按时间间隔切分（对齐 `splitDue`，native_ts.go:57-63）。
    pub fn split_due(&self, frame: &NativeMediaFrame, interval: Duration) -> bool {
        if !self.started || interval.is_zero() {
            return false;
        }
        let stamp = i64::from(frame.pts.wrapping_sub(self.base) as i32) * 90 + self.offset;
        let threshold = i64::try_from(interval.as_millis()).unwrap_or(i64::MAX) * 90;
        stamp >= threshold
    }
}

impl<W: Write> NativeTsMux<W> {
    /// 写入一帧（对齐 `writeFrame`，native_ts.go:65-205）。
    ///
    /// 返回 [`NativeTsError::Clock`] 时调用方应新建媒体连接；视频 codec 变化、
    /// 音频帧过大、未知 codec 与写入错误都属于当前输出的致命错误。
    pub fn write_frame(&mut self, frame: &NativeMediaFrame) -> Result<(), NativeTsError> {
        // 参考在 capture 侧消费 reset 标记（native_capture.go:463-470）。
        if frame.reset {
            self.reset();
            return Ok(());
        }
        // 参考在 capture 里对每帧调用 `videoHeaders.prepare`；这里内聚进 mux，
        // 对完整关键帧不改写，行为与参考流水线一致。
        let prepared = if frame.video {
            Some(self.video_headers.prepare(frame).0)
        } else {
            None
        };
        let frame = prepared.as_ref().unwrap_or(frame);

        let mut codec = 0u8;
        if frame.video {
            codec = native_video_type(frame.codec)
                .map_err(|_| NativeTsError::UnsupportedVideoCodec(frame.codec))?;
        } else if !matches!(frame.codec, 0 | 6 | 7) {
            return Err(NativeTsError::UnsupportedAudioCodec(frame.codec));
        }

        if !self.started {
            if !self.audio_only && !self.start_with_audio && (!frame.video || !frame.key) {
                return Ok(());
            }
            if !frame.video && !self.audio_only {
                codec = self.video_codec;
            }
            self.started = true;
            self.base = frame.pts;
            self.codec = codec;
            self.continuity = HashMap::new();
            self.last_tables = -90_000;
            if let Some(clock) = &self.clock {
                let (base, offset, last_dts) = {
                    let mut inner = lock(&clock.inner);
                    if inner.started && inner.codec != codec {
                        return Err(NativeTsError::VideoCodecChanged);
                    }
                    if !inner.started {
                        inner.started = true;
                        inner.base = frame.pts;
                        inner.codec = codec;
                    } else {
                        let next = i64::from(frame.pts.wrapping_sub(inner.base) as i32) * 90
                            + inner.offset;
                        if next <= inner.last_pts {
                            inner.offset += inner.last_pts + 90 - next;
                        }
                    }
                    (inner.base, inner.offset, inner.last_dts)
                };
                self.base = base;
                self.offset = offset;
                self.last_video_dts = last_dts;
            }
            self.start_pts = i64::from(frame.pts.wrapping_sub(self.base) as i32) * 90 + self.offset;
            if self.start_with_audio {
                self.start_pts = 0;
            }
        }

        let mut pts = i64::from(frame.pts.wrapping_sub(self.base) as i32) * 90 + self.offset;
        // 媒体 socket 重连时服务端可能重放缓存样本；以本次连接首个视频关键帧
        // 为起点，即使共享时钟从更早的 socket 开始（native_ts.go:110-119）。
        if pts < 0 || (!frame.video && pts < self.start_pts) {
            if !self.ordered
                && ((frame.video && pts < self.start_pts - 10 * 90_000)
                    || (!frame.video
                        && self.last_audio_time.is_some()
                        && pts < self.last_audio_pts - 10 * 90_000))
            {
                return Err(NativeTsError::Clock(
                    "BIGO native media clock moved backward; a new media connection is required"
                        .to_string(),
                ));
            }
            return Ok(());
        }

        let mut dts = pts;
        let now = vigilrec_config::clock::mono();
        if frame.video {
            if codec != self.codec {
                return Err(NativeTsError::VideoCodecChanged);
            }
            dts = i64::from(frame.dts.wrapping_sub(self.base) as i32) * 90 + self.offset;
            if !self.ordered
                && native_clock_jump(dts, self.last_video_dts, now, self.last_video_time)
            {
                return Err(NativeTsError::Clock(
                    "BIGO native video timestamp jumped; a new media connection is required"
                        .to_string(),
                ));
            }
            if !self.ordered
                && native_clock_jump(dts, self.last_audio_pts, now, self.last_audio_time)
            {
                return Err(NativeTsError::Clock(
                    "BIGO native video and audio clocks diverged; a new media connection is required"
                        .to_string(),
                ));
            }
            if dts > pts {
                dts = pts;
            }
            if dts < 0 {
                dts = 0;
            }
            if dts < self.last_video_dts {
                dts = self.last_video_dts;
            }
            if pts < dts {
                pts = dts;
            }
        } else if !self.ordered {
            if native_clock_jump(pts, self.last_audio_pts, now, self.last_audio_time) {
                return Err(NativeTsError::Clock(
                    "BIGO native audio timestamp jumped; a new media connection is required"
                        .to_string(),
                ));
            }
            if native_clock_jump(pts, self.last_video_dts, now, self.last_video_time) {
                return Err(NativeTsError::Clock(
                    "BIGO native audio and video clocks diverged; a new media connection is required"
                        .to_string(),
                ));
            }
        } else if self.last_audio_time.is_some() && pts <= self.last_audio_pts {
            return Ok(());
        }

        if pts - self.last_tables >= NATIVE_TABLE_INTERVAL || frame.key {
            self.tables()?;
            self.last_tables = pts;
        }

        let (pid, id) = if frame.video {
            (NATIVE_TS_VIDEO_PID, 0xe0)
        } else if self.opus {
            (NATIVE_TS_AUDIO_PID, 0xbd)
        } else {
            (NATIVE_TS_AUDIO_PID, 0xc0)
        };
        let mut pes = vec![0, 0, 1, id, 0, 0, 0x80, 0x80, 5];
        if frame.video {
            pes[7] = 0xc0;
            pes[8] = 10;
            pes.extend_from_slice(&ts_timestamp(pts, 3));
            pes.extend_from_slice(&ts_timestamp(dts, 1));
        } else {
            pes.extend_from_slice(&ts_timestamp(pts, 2));
        }
        let opus_unit = if !frame.video && self.opus {
            Some(opus_access_unit(&frame.data))
        } else {
            None
        };
        pes.extend_from_slice(opus_unit.as_deref().unwrap_or(&frame.data));
        if !frame.video {
            if pes.len() - 6 > 0xffff {
                return Err(NativeTsError::AudioTooLarge);
            }
            let length = (pes.len() - 6) as u16;
            pes[4..6].copy_from_slice(&length.to_be_bytes());
        }
        self.packets(pid, &pes, frame.video || self.audio_only, frame.key, dts)?;

        if frame.video {
            self.last_video_dts = dts;
            self.last_video_time = Some(now);
        } else {
            self.last_audio_pts = pts;
            self.last_audio_time = Some(now);
        }
        if let Some(clock) = &self.clock {
            let mut inner = lock(&clock.inner);
            inner.last_pts = inner.last_pts.max(pts);
            if frame.video {
                inner.last_dts = dts;
            }
        }
        Ok(())
    }

    /// 写 PAT + PMT（对齐 `tables`，native_ts.go:226-248）。
    fn tables(&mut self) -> Result<(), NativeTsError> {
        let pat = [0u8, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xf0, 0];
        self.section(NATIVE_TS_PAT_PID, &pat)?;

        let pcr = u8::from(self.audio_only);
        let mut pmt = vec![2u8, 0xb0, 0, 0, 1, 0xc1, 0, 0, 0xe1, pcr, 0xf0, 0];
        if !self.audio_only {
            pmt.extend_from_slice(&[self.codec, 0xe1, 0, 0xf0, 0]);
        }
        if !self.no_audio {
            if self.opus {
                pmt.extend_from_slice(&[
                    0x06, 0xe1, 1, 0xf0, 10, 0x05, 4, b'O', b'p', b'u', b's', 0x7f, 2, 0x80, 2,
                ]);
            } else {
                pmt.extend_from_slice(&[0x0f, 0xe1, 1, 0xf0, 0]);
            }
        }
        // Section length 包含自身 4 字节 CRC。
        pmt[2] = (pmt.len() + 1) as u8;
        self.section(NATIVE_TS_PMT_PID, &pmt)
    }

    /// 写一个 PSI section（对齐 `section`，native_ts.go:250-266）。
    fn section(&mut self, pid: u16, data: &[u8]) -> Result<(), NativeTsError> {
        let crc = mpeg_crc32(data);
        let mut section = Vec::with_capacity(data.len() + 5);
        section.push(0);
        section.extend_from_slice(data);
        section.extend_from_slice(&crc.to_be_bytes());
        self.packets(pid, &section, false, false, 0)
    }

    /// 把一个 PES/section 切成 188 字节 TS 包（对齐 `packets`，native_ts.go:268-313）。
    fn packets(
        &mut self,
        pid: u16,
        data: &[u8],
        pcr: bool,
        key: bool,
        dts: i64,
    ) -> Result<(), NativeTsError> {
        let mut data = data;
        let mut first = true;
        while !data.is_empty() {
            let mut packet = [0xffu8; NATIVE_TS_PACKET_SIZE];
            packet[0] = 0x47;
            packet[1] = (pid >> 8) as u8 & 31;
            packet[2] = pid as u8;
            if first {
                packet[1] |= 0x40;
            }
            let counter = self.next_continuity(pid);
            packet[3] = 0x10 | (counter & 15);

            let mut adapt = if first && pcr { 8 } else { 0 };
            let n = data.len().min(184 - adapt);
            adapt = 184 - n;
            let mut start = 4;
            if adapt > 0 {
                packet[3] |= 0x20;
                packet[4] = (adapt - 1) as u8;
                start += adapt;
                if adapt > 1 {
                    packet[5] = 0;
                    if first && pcr {
                        packet[5] = 0x10;
                        if key {
                            packet[5] |= 0x40;
                        }
                        let x = (dts as u64) & 0x1_ffff_ffff;
                        packet[6] = (x >> 25) as u8;
                        packet[7] = (x >> 17) as u8;
                        packet[8] = (x >> 9) as u8;
                        packet[9] = (x >> 1) as u8;
                        packet[10] = ((x << 7) as u8) | 0x7e;
                        packet[11] = 0;
                    }
                }
            }
            packet[start..start + n].copy_from_slice(&data[..n]);
            data = &data[n..];
            self.out
                .write_all(&packet)
                .map_err(|err| NativeTsError::Io(format!("BIGO native TS 写入失败: {err}")))?;
            first = false;
        }
        Ok(())
    }

    /// 连续计数器按 PID 独立自增（对齐 `nextContinuity`，native_ts.go:315-331）。
    fn next_continuity(&mut self, pid: u16) -> u8 {
        if let Some(clock) = &self.clock {
            let mut inner = lock(&clock.inner);
            let value = inner.continuity.get(&pid).copied().unwrap_or(0);
            inner.continuity.insert(pid, value.wrapping_add(1));
            return value;
        }
        let value = self.continuity.get(&pid).copied().unwrap_or(0);
        self.continuity.insert(pid, value.wrapping_add(1));
        value
    }
}

/// 33-bit PTS/DTS 编码（对齐 `tsTimestamp`，native_ts.go:221-224）。
fn ts_timestamp(value: i64, prefix: u8) -> [u8; 5] {
    let x = (value as u64) & 0x1_ffff_ffff;
    [
        (prefix << 4) | ((x >> 29) as u8 & 14) | 1,
        (x >> 22) as u8,
        (x >> 14) as u8 & 0xfe | 1,
        (x >> 7) as u8,
        (x << 1) as u8 | 1,
    ]
}

/// MPEG-2 PSI CRC32（对齐 `section` 内部实现，native_ts.go:251-261）。
fn mpeg_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in data {
        crc ^= u32::from(*byte) << 24;
        for _ in 0..8 {
            if crc & 0x8000_0000 != 0 {
                crc = crc << 1 ^ 0x04c1_1db7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Opus access unit 前缀（对齐 `opusAccessUnit`，opus.go:62-73）。
fn opus_access_unit(data: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(data.len() + 3 + data.len() / 255);
    result.extend_from_slice(&[0x7f, 0xe0]);
    let mut remaining = data.len();
    loop {
        if remaining < 255 {
            result.push(remaining as u8);
            break;
        }
        result.push(255);
        remaining -= 255;
    }
    result.extend_from_slice(data);
    result
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn video_frame(pts: u32, dts: u32, key: bool, codec: u8, data: &[u8]) -> NativeMediaFrame {
        NativeMediaFrame {
            data: data.to_vec(),
            pts,
            dts,
            video: true,
            key,
            codec,
            reset: false,
        }
    }

    fn audio_frame(pts: u32, codec: u8, data: &[u8]) -> NativeMediaFrame {
        NativeMediaFrame {
            data: data.to_vec(),
            pts,
            dts: pts,
            video: false,
            key: false,
            codec,
            reset: false,
        }
    }

    fn packets(buffer: &[u8]) -> Vec<&[u8]> {
        assert_eq!(buffer.len() % NATIVE_TS_PACKET_SIZE, 0, "partial TS packet");
        buffer.chunks(NATIVE_TS_PACKET_SIZE).collect()
    }

    fn packet_pid(packet: &[u8]) -> u16 {
        (u16::from(packet[1] & 31) << 8) | u16::from(packet[2])
    }

    fn payload_start(packet: &[u8]) -> usize {
        let mut start = 4;
        if packet[3] & 0x20 != 0 {
            start += 1 + usize::from(packet[4]);
        }
        start
    }

    fn elementary(pid: u16, buffer: &[u8]) -> Vec<u8> {
        let mut result = Vec::new();
        for packet in packets(buffer) {
            if packet_pid(packet) != pid {
                continue;
            }
            let start = payload_start(packet);
            let mut data = &packet[start..];
            if packet[1] & 0x40 != 0 {
                data = &data[9 + usize::from(data[8])..];
            }
            result.extend_from_slice(data);
        }
        result
    }

    #[test]
    fn ts_packets_are_188_bytes_and_continuity_wraps_per_pid() {
        let mut mux = NativeTsMux::new(Vec::new());
        mux.write_frame(&video_frame(1000, 1000, true, 2, &[0xaa; 184 * 20]))
            .unwrap();
        mux.write_frame(&audio_frame(1000, 6, &[0xbb; 16])).unwrap();
        let data = mux.into_inner();
        let packets = packets(&data);
        assert!(packets.len() > 20, "not enough packets to wrap");

        let mut previous: HashMap<u16, u8> = HashMap::new();
        let mut pids = HashMap::new();
        for packet in &packets {
            assert_eq!(packet[0], 0x47, "invalid sync byte");
            let pid = packet_pid(packet);
            let counter = packet[3] & 15;
            if let Some(last) = previous.get(&pid) {
                assert_eq!(counter, (last + 1) & 15, "continuity broke for PID {pid}");
            }
            previous.insert(pid, counter);
            *pids.entry(pid).or_insert(0usize) += 1;
        }
        assert!(pids.contains_key(&NATIVE_TS_PAT_PID));
        assert!(pids.contains_key(&NATIVE_TS_PMT_PID));
        assert!(pids.contains_key(&NATIVE_TS_VIDEO_PID));
        assert!(pids.contains_key(&NATIVE_TS_AUDIO_PID));
        assert!(
            previous[&NATIVE_TS_VIDEO_PID] < 16 || packets.len() > 16,
            "video counter did not wrap"
        );
    }

    #[test]
    fn pat_and_pmt_match_reference_fixed_vectors() {
        let mut mux = NativeTsMux::new(Vec::new());
        mux.write_frame(&video_frame(1000, 1000, true, 2, &[0, 0, 1, 0x65, 1]))
            .unwrap();
        mux.write_frame(&audio_frame(
            1000,
            6,
            &[0xff, 0xf1, 0x50, 0x80, 0x01, 0x1f, 0xfc, 0x21],
        ))
        .unwrap();
        let data = mux.into_inner();

        let pat = packets(&data)
            .into_iter()
            .find(|packet| packet_pid(packet) == NATIVE_TS_PAT_PID)
            .unwrap();
        let pat_payload = &pat[payload_start(pat)..];
        let expected_pat = [
            0x00, 0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xf0, 0x00, 0x2a,
            0xb1, 0x04, 0xb2,
        ];
        assert_eq!(&pat_payload[..expected_pat.len()], &expected_pat);

        let pmt = packets(&data)
            .into_iter()
            .find(|packet| packet_pid(packet) == NATIVE_TS_PMT_PID)
            .unwrap();
        let pmt_payload = &pmt[payload_start(pmt)..];
        let expected_pmt = [
            0x00, 0x02, 0xb0, 0x17, 0x00, 0x01, 0xc1, 0x00, 0x00, 0xe1, 0x00, 0xf0, 0x00, 0x1b,
            0xe1, 0x00, 0xf0, 0x00, 0x0f, 0xe1, 0x01, 0xf0, 0x00, 0x2f, 0x44, 0xb9, 0x9b,
        ];
        assert_eq!(&pmt_payload[..expected_pmt.len()], &expected_pmt);
    }

    #[test]
    fn hevc_and_opus_pmt_use_reference_stream_types() {
        let mut mux = NativeTsMux::new(Vec::new());
        mux.set_opus(true);
        mux.write_frame(&video_frame(1000, 1000, true, 5, &[0, 0, 1, 0x26, 1, 1]))
            .unwrap();
        mux.write_frame(&audio_frame(1000, 7, &[0xfc])).unwrap();
        let data = mux.into_inner();
        let pmt = packets(&data)
            .into_iter()
            .find(|packet| packet_pid(packet) == NATIVE_TS_PMT_PID)
            .unwrap();
        let payload = &pmt[payload_start(pmt)..];
        let expected = [
            0x00, 0x02, 0xb0, 0x21, 0x00, 0x01, 0xc1, 0x00, 0x00, 0xe1, 0x00, 0xf0, 0x00, 0x24,
            0xe1, 0x00, 0xf0, 0x00, 0x06, 0xe1, 0x01, 0xf0, 0x0a, 0x05, 0x04, b'O', b'p', b'u',
            b's', 0x7f, 0x02, 0x80, 0x02, 0x51, 0xcd, 0xc3, 0x03,
        ];
        assert_eq!(&payload[..expected.len()], &expected);
    }

    #[test]
    fn pes_header_encodes_pts_and_dts_as_33_bits() {
        assert_eq!(ts_timestamp(0, 3), [0x31, 0x00, 0x01, 0x00, 0x01]);
        assert_eq!(ts_timestamp(0, 2), [0x21, 0x00, 0x01, 0x00, 0x01]);
        assert_eq!(ts_timestamp(90_000, 3), [0x31, 0x00, 0x05, 0xbf, 0x21]);
        assert_eq!(ts_timestamp(90_000, 1), [0x11, 0x00, 0x05, 0xbf, 0x21]);
        assert_eq!(
            ts_timestamp(0x1_2345_6789, 3),
            [0x39, 0x8d, 0x15, 0xcf, 0x13]
        );
        assert_eq!(
            ts_timestamp(0x1_ffff_ffff, 2),
            [0x2f, 0xff, 0xff, 0xff, 0xff]
        );

        let mut mux = NativeTsMux::new(Vec::new());
        mux.write_frame(&video_frame(0, 0, true, 2, &[0, 0, 1, 0x65, 1]))
            .unwrap();
        let data = mux.into_inner();
        let packet = packets(&data)
            .into_iter()
            .find(|packet| packet_pid(packet) == NATIVE_TS_VIDEO_PID)
            .unwrap();
        let pes = &packet[payload_start(packet)..];
        assert_eq!(&pes[..4], &[0, 0, 1, 0xe0]);
        assert_eq!(
            (pes[4], pes[5]),
            (0, 0),
            "video PES length must stay unbounded"
        );
        assert_eq!(pes[7], 0xc0);
        assert_eq!(pes[8], 10);
        assert_eq!(&pes[9..14], &ts_timestamp(0, 3));
        assert_eq!(&pes[14..19], &ts_timestamp(0, 1));
    }

    #[test]
    fn split_due_compares_pts_against_interval() {
        let mut mux = NativeTsMux::new(Vec::new());
        let interval = Duration::from_secs(1);
        assert!(!mux.split_due(&video_frame(4000, 4000, true, 2, &[]), interval));
        mux.write_frame(&video_frame(1000, 1000, true, 2, &[]))
            .unwrap();
        assert!(!mux.split_due(&video_frame(1500, 1500, true, 2, &[]), interval));
        assert!(mux.split_due(&video_frame(4000, 4000, true, 2, &[]), interval));
        assert!(!mux.split_due(&video_frame(4000, 4000, true, 2, &[]), Duration::ZERO));
    }

    #[test]
    fn h264_keyframe_headers_are_cached_and_only_prepended_when_missing() {
        let mut headers = NativeVideoHeaders::new();
        let full = video_frame(
            0,
            0,
            true,
            2,
            &[
                0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 1, 0, 0, 0, 1, 0x65, 2,
            ],
        );
        let (prepared, ready) = headers.prepare(&full);
        assert!(ready);
        assert_eq!(prepared.data, full.data, "完整关键帧不得被改写");

        let bare = video_frame(0, 0, true, 2, &[0, 0, 0, 1, 0x65, 9]);
        let (prepared, ready) = headers.prepare(&bare);
        assert!(ready);
        assert_eq!(
            prepared.data,
            [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 1, 0, 0, 0, 1, 0x65, 9]
        );

        let (again, ready) = headers.prepare(&full);
        assert!(ready);
        assert_eq!(again.data, full.data, "重复参数集不得重复插入");
    }

    #[test]
    fn hevc_keyframe_prefixes_vps_sps_pps_in_order() {
        let mut headers = NativeVideoHeaders::new();
        let full = video_frame(
            0,
            0,
            true,
            5,
            &[
                0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 1, 0, 0, 0, 1, 0x44, 1, 0, 0, 0, 1, 0x26, 1,
            ],
        );
        let (prepared, ready) = headers.prepare(&full);
        assert!(ready);
        assert_eq!(prepared.data, full.data);

        let bare = video_frame(0, 0, true, 5, &[0, 0, 0, 1, 0x26, 9]);
        let (prepared, ready) = headers.prepare(&bare);
        assert!(ready);
        assert_eq!(
            prepared.data,
            [0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 1, 0, 0, 0, 1, 0x44, 1, 0, 0, 0, 1, 0x26, 9]
        );
    }

    #[test]
    fn write_frame_prepends_parameter_sets_for_bare_keyframe() {
        let mut mux = NativeTsMux::new(Vec::new());
        mux.write_frame(&video_frame(
            1000,
            1000,
            true,
            2,
            &[
                0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 1, 0, 0, 0, 1, 0x65, 1,
            ],
        ))
        .unwrap();
        mux.write_frame(&video_frame(1040, 1040, true, 2, &[0, 0, 1, 0x65, 9]))
            .unwrap();
        let data = mux.into_inner();
        let elementary = elementary(NATIVE_TS_VIDEO_PID, &data);
        let first_len = 18;
        let second = &elementary[first_len..];
        assert!(
            second.starts_with(&[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 9]),
            "第二个关键帧没有前置缓存参数集"
        );
    }

    #[test]
    fn oversized_audio_and_unknown_codecs_are_rejected() {
        let mut audio_only = NativeTsMux::new(Vec::new());
        audio_only.set_audio_only(true);
        let error = audio_only
            .write_frame(&audio_frame(1000, 6, &vec![0u8; 65_528]))
            .unwrap_err();
        assert_eq!(error, NativeTsError::AudioTooLarge);

        let mut boundary = NativeTsMux::new(Vec::new());
        boundary.set_audio_only(true);
        boundary
            .write_frame(&audio_frame(1000, 6, &vec![0u8; 65_527]))
            .unwrap();

        assert_eq!(
            NativeTsMux::new(Vec::new())
                .write_frame(&video_frame(0, 0, true, 9, &[]))
                .unwrap_err(),
            NativeTsError::UnsupportedVideoCodec(9)
        );
        assert_eq!(
            NativeTsMux::new(Vec::new())
                .write_frame(&audio_frame(0, 9, &[]))
                .unwrap_err(),
            NativeTsError::UnsupportedAudioCodec(9)
        );
    }

    #[test]
    fn opus_audio_uses_bd_stream_id_and_access_unit_prefix() {
        let mut mux = NativeTsMux::new(Vec::new());
        mux.set_audio_only(true);
        mux.set_opus(true);
        let payload = [0xfc, 0xff, 0xfe];
        mux.write_frame(&audio_frame(1000, 7, &payload)).unwrap();
        let data = mux.into_inner();
        let packet = packets(&data)
            .into_iter()
            .find(|packet| packet_pid(packet) == NATIVE_TS_AUDIO_PID && packet[1] & 0x40 != 0)
            .unwrap();
        let pes = &packet[payload_start(packet)..];
        assert_eq!(&pes[..4], &[0, 0, 1, 0xbd]);
        assert_eq!(pes[8], 5);
        assert_eq!(&pes[14..17], &[0x7f, 0xe0, payload.len() as u8]);
        assert_eq!(&pes[17..], &payload);
    }

    #[test]
    fn opus_access_unit_length_boundaries() {
        for size in [1usize, 254, 255, 256, 510, 511, 1275] {
            let data = vec![0xa5u8; size];
            let unit = opus_access_unit(&data);
            assert_eq!(&unit[..2], &[0x7f, 0xe0]);
            let mut count = 0usize;
            let mut offset = 2usize;
            loop {
                let value = unit[offset];
                offset += 1;
                count += usize::from(value);
                if value != 255 {
                    break;
                }
            }
            assert_eq!(count, size);
            assert_eq!(&unit[offset..], &data);
        }
    }

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl SharedBuf {
        fn len(&self) -> usize {
            lock(&self.0).len()
        }

        fn is_empty(&self) -> bool {
            self.len() == 0
        }
    }

    #[test]
    fn timestamp_wrap_produces_expected_dts_and_preserves_payload() {
        let mut mux = NativeTsMux::new(Vec::new());
        let video = [0, 0, 0, 1, 0x65, 0x88, 0x99];
        mux.write_frame(&video_frame(0xffff_fff0, 0xffff_fff0, true, 2, &video))
            .unwrap();
        mux.write_frame(&video_frame(20, 20, false, 2, &video))
            .unwrap();
        assert_eq!(mux.last_video_dts(), 36 * 90);

        let data = mux.into_inner();
        assert_eq!(
            elementary(NATIVE_TS_VIDEO_PID, &data),
            [&video[..], &video[..]].concat()
        );
        for packet in packets(&data) {
            let pid = packet_pid(packet);
            if pid != NATIVE_TS_PAT_PID && pid != NATIVE_TS_PMT_PID {
                continue;
            }
            let start = payload_start(packet);
            let section = &packet[start + 1..];
            let size = 3 + (usize::from(section[1] & 15) << 8) + usize::from(section[2]);
            assert_eq!(mpeg_crc32(&section[..size]), 0, "invalid program CRC");
        }
    }

    #[test]
    fn video_codec_change_is_rejected() {
        let mut mux = NativeTsMux::new(Vec::new());
        mux.write_frame(&video_frame(0, 0, true, 2, &[0, 0, 1, 0x65, 1]))
            .unwrap();
        assert_eq!(
            mux.write_frame(&video_frame(1000, 1000, true, 5, &[]))
                .unwrap_err(),
            NativeTsError::VideoCodecChanged
        );
    }

    #[test]
    fn clock_jump_detection_matches_reference_cases() {
        let now = Instant::now();
        for (current, previous, age, jump) in [
            (21_000 * 90, 1_000 * 90, Duration::from_secs(20), false),
            (6_000 * 90, 1_000 * 90, Duration::from_millis(1), false),
            (1_000 * 90, 1_100 * 90, Duration::from_millis(1), false),
            (21_000 * 90, 1_000 * 90, Duration::from_millis(1), true),
            (1_000 * 90, 21_000 * 90, Duration::from_millis(1), true),
        ] {
            assert_eq!(
                native_clock_jump(current, previous, now, Some(now - age)),
                jump
            );
        }
        assert!(!native_clock_jump(0, 0, now, None));
    }

    #[test]
    fn timestamp_jump_does_not_poison_shared_clock() {
        for video in [true, false] {
            let clock = Arc::new(NativeTsClock::new());
            let output = SharedBuf::default();
            assert!(output.is_empty());
            let mut mux = NativeTsMux::with_clock(output.clone(), clock.clone());
            mux.write_frame(&video_frame(4000, 4000, true, 2, &[0, 0, 1, 0x65, 1]))
                .unwrap();
            mux.write_frame(&NativeMediaFrame {
                pts: 4014,
                dts: 4014,
                codec: 0,
                ..Default::default()
            })
            .unwrap();

            let size = output.len();
            let pts = clock.last_pts();
            let dts = clock.last_dts();
            let jump = if video {
                video_frame(24_000, 24_000, false, 2, &[])
            } else {
                audio_frame(24_000, 0, &[])
            };
            assert!(matches!(
                mux.write_frame(&jump).unwrap_err(),
                NativeTsError::Clock(_)
            ));
            assert_eq!(output.len(), size, "拒绝的时间戳写入了输出");
            assert_eq!(clock.last_pts(), pts);
            assert_eq!(clock.last_dts(), dts);

            let valid = if video {
                video_frame(4040, 4040, false, 2, &[])
            } else {
                audio_frame(4040, 0, &[])
            };
            mux.write_frame(&valid).expect("拒绝跳变后合法媒体仍应写入");
        }
    }

    #[test]
    fn first_audio_cannot_use_unrelated_clock() {
        let output = SharedBuf::default();
        let mut mux = NativeTsMux::new(output.clone());
        mux.write_frame(&video_frame(4000, 4000, true, 2, &[]))
            .unwrap();
        let size = output.len();
        assert!(matches!(
            mux.write_frame(&audio_frame(24_000, 0, &[])).unwrap_err(),
            NativeTsError::Clock(_)
        ));
        assert_eq!(output.len(), size);
    }

    #[test]
    fn clock_reset_cannot_silently_discard_audio() {
        let mut mux = NativeTsMux::new(Vec::new());
        mux.write_frame(&video_frame(50_000, 50_000, true, 2, &[]))
            .unwrap();
        mux.write_frame(&audio_frame(50_014, 0, &[])).unwrap();
        for video in [false, true] {
            let reset = if video {
                video_frame(1, 1, false, 2, &[])
            } else {
                audio_frame(1, 0, &[])
            };
            assert!(matches!(
                mux.write_frame(&reset).unwrap_err(),
                NativeTsError::Clock(_)
            ));
        }
    }

    #[test]
    fn recovery_clock_keeps_timestamps_and_codec() {
        let clock = Arc::new(NativeTsClock::new());
        let mut first = NativeTsMux::with_clock(std::io::sink(), clock.clone());
        for pts in [4000u32, 4100] {
            first
                .write_frame(&video_frame(pts, pts, true, 5, &[0, 0, 0, 1, 0x40]))
                .unwrap();
        }

        let mut reconnected = NativeTsMux::with_clock(std::io::sink(), clock.clone());
        reconnected
            .write_frame(&video_frame(4300, 4300, true, 4, &[0, 0, 0, 1, 0x40]))
            .unwrap();
        assert_eq!(clock.last_pts(), 300 * 90);

        let mut restarted = NativeTsMux::with_clock(std::io::sink(), clock.clone());
        restarted
            .write_frame(&video_frame(0, 0, true, 5, &[0, 0, 0, 1, 0x40]))
            .unwrap();
        assert_eq!(clock.last_pts(), 301 * 90);

        let mut other = NativeTsMux::with_clock(std::io::sink(), clock.clone());
        assert_eq!(
            other
                .write_frame(&video_frame(0, 0, true, 2, &[]))
                .unwrap_err(),
            NativeTsError::VideoCodecChanged
        );
    }

    #[test]
    fn recovery_keeps_transport_continuity() {
        let output = SharedBuf::default();
        let clock = Arc::new(NativeTsClock::new());
        for pts in [1000u32, 1100] {
            let mut mux = NativeTsMux::with_clock(output.clone(), clock.clone());
            mux.write_frame(&video_frame(pts, pts, true, 5, &vec![0u8; 500]))
                .unwrap();
            mux.write_frame(&audio_frame(pts, 0, &[0xff, 0xf1]))
                .unwrap();
        }

        let data = lock(&output.0).clone();
        let mut previous: HashMap<u16, u8> = HashMap::new();
        for packet in packets(&data) {
            let pid = packet_pid(packet);
            let counter = packet[3] & 15;
            if let Some(last) = previous.get(&pid) {
                assert_eq!(
                    counter,
                    (last + 1) & 15,
                    "recovery reset continuity for PID {pid}"
                );
            }
            previous.insert(pid, counter);
        }
        assert_eq!(previous.len(), 4, "缺少音频、视频或节目表");
    }

    #[test]
    fn recovery_skips_cached_audio_before_new_keyframe() {
        let clock = Arc::new(NativeTsClock::new());
        let mut first = NativeTsMux::with_clock(std::io::sink(), clock.clone());
        first
            .write_frame(&video_frame(1000, 1000, true, 5, &[]))
            .unwrap();
        first.write_frame(&audio_frame(2000, 0, &[])).unwrap();

        let output = SharedBuf::default();
        let mut reconnected = NativeTsMux::with_clock(output.clone(), clock.clone());
        reconnected
            .write_frame(&video_frame(1500, 1500, true, 5, &[]))
            .unwrap();
        let size = output.len();
        reconnected
            .write_frame(&audio_frame(1400, 0, &[1]))
            .unwrap();
        assert_eq!(output.len(), size, "重放音频不得回退时钟");
        reconnected
            .write_frame(&audio_frame(1600, 0, &[2]))
            .unwrap();
        assert!(output.len() > size);
    }

    #[test]
    fn reset_rebuilds_connection_state_but_keeps_shared_clock() {
        let output = SharedBuf::default();
        let clock = Arc::new(NativeTsClock::new());
        let mut mux = NativeTsMux::with_clock(output.clone(), clock.clone());
        mux.write_frame(&video_frame(1000, 1000, true, 5, &[0, 0, 0, 1, 0x40]))
            .unwrap();
        mux.write_frame(&audio_frame(1000, 0, &[0xff, 0xf1]))
            .unwrap();

        let before = output.len();
        mux.write_frame(&NativeMediaFrame {
            reset: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(output.len(), before, "reset 标记不应写媒体");
        assert!(!mux.started());

        mux.write_frame(&video_frame(2000, 2000, true, 5, &[0, 0, 0, 1, 0x40]))
            .unwrap();
        assert_eq!(clock.last_pts(), 1000 * 90);

        let data = lock(&output.0).clone();
        let mut previous: HashMap<u16, u8> = HashMap::new();
        for packet in packets(&data) {
            let pid = packet_pid(packet);
            let counter = packet[3] & 15;
            if let Some(last) = previous.get(&pid) {
                assert_eq!(counter, (last + 1) & 15);
            }
            previous.insert(pid, counter);
        }
    }
}
