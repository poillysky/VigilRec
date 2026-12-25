//! BIGO 多嘉宾房分轨（`StreamPlan::NativeGuest`）。
//!
//! 参考实现：
//! - `refs/bigo-live-recorder/internal/bigo/guest_room.go`（房间级传输与恢复）
//! - `refs/bigo-live-recorder/internal/bigo/guest_transport.go`（音频 UDP / 登录 / 订阅）
//! - `refs/bigo-live-recorder/internal/bigo/guest_dispatch.go`（按 uid 分发 + 抖动缓冲）
//! - `refs/bigo-live-recorder/internal/bigo/guest_capture.go`（每路文件生命周期）
//!
//! ## 口径
//!
//! - **分轨单位是 uid**：音频包的 `owner`、视频 part 的 `owner` 就是发言人。
//! - **不混音、不转码**：每路各自封装 MPEG-TS、各自切文件、各自命名。
//! - **一路坏不连坐**：单路 60s 无帧只收这一路；音频连接连续 3 次恢复失败且
//!   整房 1 分钟无媒体才整场收尾。
//! - **票据共享**：分轨复用同一份 pJoin 票据，不额外登录账号。
//!
//! 音频走 **UDP 数据报**（`guest_transport.go:15-60`）：数据报可能是明文，也可能
//! 前 4 字节是 RC4 种子、其余是被加密的整包。录像前的解帧由
//! [`GuestAudioDemux`] 完成：按 uid 建 256 项序号窗口去重。

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio::time::Instant;
use vigilrec_contract::{MediaEnd, PartRef, Recovery, SplitReason, StreamEnd};
use vigilrec_media::CancelFlag;

use crate::crypto::Rc4State;
use crate::native::{
    decode_guest_audio, decode_native_video, read_native_packet, CancelToken, NativeMediaConn,
    NativeMediaFrame, NativePacket, NativeVideoPart, NativeVideoRouter, URI_NATIVE_AUDIO,
    URI_NATIVE_VIDEO,
};
use crate::native_driver::{
    NativeRecorder, NativeRefresh, NativeRefreshOutcome, PartHook, RecorderSpec, SharedPartHook,
};
use crate::proxy_dial::UdpTunnel;
use crate::{BigoError, MediaProxy, PJoinChannelRes};

/// 同一直播间最多同时保留的分轨数（对齐参考 64）。
pub const MAX_GUEST_TRACKS: usize = 64;
/// 单路无帧多久收尾（docs/04 §4）。
pub const GUEST_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// 分发心跳：每隔这么久强制冲刷一次抖动缓冲。
pub const GUEST_TICK: Duration = Duration::from_millis(150);
/// 单调时钟入口：统一走 tokio timer（可被 `test-util` 快进，且门禁禁止
/// 生产代码直连 `std::time::Instant`）。
fn now() -> Instant {
    tokio::time::Instant::now()
}

/// 抖动缓冲的延迟窗口（毫秒）。
const JITTER_MS: i32 = 150;
/// 抖动缓冲上限（帧数 / 字节）。
const JITTER_MAX_FRAMES: usize = 256;
const JITTER_MAX_BYTES: usize = 2 << 20;
/// 恢复尝试上限（对齐参考 `nativeRecoveryAttempts`）。
const RECOVERY_ATTEMPTS: u32 = 3;
/// 恢复间隔（对齐参考 `nativeRecoveryDelay`）。
const RECOVERY_DELAY: Duration = Duration::from_secs(5);
/// 「整房仍健康」的判定窗口：1 分钟内有媒体就只慢速重试单路。
const HEALTHY_WINDOW: Duration = Duration::from_secs(60);

/// 每路轨的文件命名回调：`(uid, part_no, started_ms) -> path`。
pub type GuestNamer = Arc<dyn Fn(u32, u32, i64) -> PathBuf + Send + Sync>;

/// 新分轨建立时的台账回调：`(uid, part0, started_ms) -> run_id`。
///
/// 每路必须有自己的 `run_id`：台账按 `(run_id, part_no)` 定位行，多路共用一个
/// run 时两个 uid 的 `part_no=0` 会互相覆盖。
pub type GuestTrackHook = Box<dyn Fn(u32, PathBuf, i64) -> u64 + Send + Sync>;
type SharedTrackHook = Arc<dyn Fn(u32, PathBuf, i64) -> u64 + Send + Sync>;

/// 一次多嘉宾分轨录制任务。
pub struct GuestJob {
    /// pJoin 票据（与单流共用）。
    pub channel: PJoinChannelRes,
    /// 主播 uid（视频登录用）。
    pub owner_uid: u32,
    /// 混合多嘉宾（需要额外开视频连接）。
    pub hybrid: bool,
    /// 每路轨的命名回调。
    pub namer: GuestNamer,
    pub max_duration_sec: i64,
    pub max_size_mb: i64,
    pub on_part: Option<PartHook>,
    /// 新分轨建台账行（返回该路的 run id）。
    pub on_track: Option<GuestTrackHook>,
    /// 断线重连前的重新解析回调（与单流同语义）。
    pub refresh: Option<NativeRefresh>,
    /// 原生媒体出口代理（空/direct = 直连）。
    pub media_proxy: Option<String>,
    pub cancel: CancelFlag,
}

/// 一路轨的录制结果。
#[derive(Debug)]
pub struct GuestTrackResult {
    pub uid: u32,
    pub parts: Vec<PartRef>,
    pub bytes: u64,
    pub frames: u64,
}

/// 分轨录制结果。
#[derive(Debug, Default)]
pub struct GuestResult {
    pub tracks: Vec<GuestTrackResult>,
}

/// 分发到轨的帧。
#[derive(Debug, Clone)]
struct GuestFrame {
    uid: u32,
    frame: NativeMediaFrame,
}

// ---------------------------------------------------------------------------
// 去重窗口
// ---------------------------------------------------------------------------

/// 音频包序号窗口（256 项）：接受迟到的乱序包，丢弃完全重复的重传。
pub struct GuestPacketWindow {
    values: [u32; 256],
    used: [bool; 256],
    next: usize,
}

impl Default for GuestPacketWindow {
    fn default() -> Self {
        Self {
            values: [0; 256],
            used: [false; 256],
            next: 0,
        }
    }
}

impl GuestPacketWindow {
    /// 该序号是否应被接受（重复序号返回 `false`）。
    pub fn accept(&mut self, sequence: u32) -> bool {
        for (index, value) in self.values.iter().enumerate() {
            if self.used[index] && *value == sequence {
                return false;
            }
        }
        self.values[self.next] = sequence;
        self.used[self.next] = true;
        self.next = (self.next + 1) % self.values.len();
        true
    }
}

/// 解码后帧窗口（512 项）：UDP 乱序重放的同一帧不能再写一次。
struct FrameReplayWindow {
    keys: [Option<FrameKey>; 512],
    seen: HashSet<FrameKey>,
    next: usize,
}

impl Default for FrameReplayWindow {
    fn default() -> Self {
        Self {
            keys: [None; 512],
            seen: HashSet::new(),
            next: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FrameKey {
    pts: u32,
    dts: u32,
    checksum: u32,
    codec: u8,
    video: bool,
}

impl FrameReplayWindow {
    fn accept(&mut self, frame: &NativeMediaFrame) -> bool {
        let key = FrameKey {
            pts: frame.pts,
            dts: frame.dts,
            checksum: crc32(&frame.data),
            codec: frame.codec,
            video: frame.video,
        };
        if self.seen.contains(&key) {
            return false;
        }
        if let Some(old) = self.keys[self.next] {
            self.seen.remove(&old);
        }
        self.keys[self.next] = Some(key);
        self.seen.insert(key);
        self.next = (self.next + 1) % self.keys.len();
        true
    }
}

/// 标准 CRC-32（IEEE），只做帧去重指纹，不参与协议。
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

// ---------------------------------------------------------------------------
// 音频 demux（按 uid 分发 + 序号去重）
// ---------------------------------------------------------------------------

/// 音频包解复用器：把一条共享的音频连接拆成按 uid 的帧序列。
#[derive(Default)]
pub struct GuestAudioDemux {
    windows: HashMap<u32, GuestPacketWindow>,
    invalid: HashMap<u32, bool>,
}

/// 一次音频包的解复用结果。
#[derive(Debug, Default)]
pub struct GuestAudioChunk {
    /// 发言人 uid；0 表示该包不分轨。
    pub uid: u32,
    pub frames: Vec<NativeMediaFrame>,
}

impl GuestAudioDemux {
    /// 处理一个音频包。
    ///
    /// - 未知 `uri` 返回 `Ok(None)`，由调用方交给连接控制面；
    /// - 序号重复返回 `Ok(Some(空 chunk))`（读到即已消费）；
    /// - 坏 ADTS 只计数（对齐参考：单个坏采样不中断整条连接）。
    pub fn on_audio_packet(
        &mut self,
        packet: &NativePacket,
    ) -> Result<Option<GuestAudioChunk>, BigoError> {
        if packet.uri != URI_NATIVE_AUDIO {
            return Ok(None);
        }
        let parsed = match crate::native::parse_native_audio(&packet.data) {
            Ok(parsed) => parsed,
            // 参考把「坏 AAC 帧」当非致命：整包解析失败只丢弃这一包。
            Err(BigoError::InvalidAacFrame) => return Ok(Some(GuestAudioChunk::default())),
            Err(err) => return Err(err),
        };
        let uid = parsed.owner;
        if uid == 0 {
            return Ok(Some(GuestAudioChunk::default()));
        }
        let window = match self.windows.get_mut(&uid) {
            Some(window) => window,
            None => {
                if self.windows.len() >= MAX_GUEST_TRACKS {
                    return Err(BigoError::MediaSession(
                        "BIGO 多嘉宾音频源数量超过上限".to_string(),
                    ));
                }
                self.windows.entry(uid).or_default()
            }
        };
        if !window.accept(parsed.sequence) {
            return Ok(Some(GuestAudioChunk {
                uid,
                frames: Vec::new(),
            }));
        }
        let decoded = match decode_guest_audio(&packet.data) {
            Ok(decoded) => decoded,
            Err(BigoError::InvalidAacFrame) => {
                return Ok(Some(GuestAudioChunk {
                    uid,
                    frames: Vec::new(),
                }))
            }
            Err(err) => return Err(err),
        };
        if decoded.invalid_samples > 0 {
            self.invalid.insert(uid, true);
        } else if !decoded.frames.is_empty() {
            self.invalid.insert(uid, false);
        }
        Ok(Some(GuestAudioChunk {
            uid,
            frames: decoded.frames,
        }))
    }
}

// ---------------------------------------------------------------------------
// UDP 传输
// ---------------------------------------------------------------------------

/// 多嘉宾音频的 UDP 连接：把数据报包装成 `AsyncRead + AsyncWrite`。
///
/// 每读到一个数据报先做「原生数据报形状」校验；不像原生包时按参考
/// `nativeDatagramConn.Read` 用前 4 字节做 RC4 种子解一次再校验。两条路径都
/// 不像就丢弃该数据报（乱序/探针包很常见，报错反而会误杀整条连接）。
pub struct GuestAudioSocket {
    tunnel: UdpTunnel,
    scratch: Vec<u8>,
    pending: Vec<u8>,
    offset: usize,
}

impl GuestAudioSocket {
    /// 建立到媒体路由的 UDP 连接。
    ///
    /// `attempt` 决定从哪条路由起试（对齐参考 `routes[attempt%len]`），这样
    /// 重连时会换一条 UDP 路由，而不是一直撞同一个不可用地址。
    pub async fn dial(
        routes: &[MediaProxy],
        proxy: Option<&str>,
        attempt: usize,
    ) -> Result<Self, BigoError> {
        let mut addresses = Vec::new();
        for route in routes {
            let ip = std::net::Ipv4Addr::from(route.ip.to_le_bytes());
            for port in &route.udp {
                if *port != 0 {
                    addresses.push(format!("{ip}:{port}"));
                }
            }
        }
        if addresses.is_empty() {
            return Err(BigoError::Connect(
                "BIGO 没有下发多嘉宾音频的 UDP 路由".to_string(),
            ));
        }
        let address = &addresses[attempt % addresses.len()];
        let (host, port) = split_host_port(address);
        let tunnel = UdpTunnel::dial(proxy, &host, port).await?;
        Ok(Self {
            tunnel,
            scratch: Vec::new(),
            pending: Vec::new(),
            offset: 0,
        })
    }

    /// 取一个有效数据报放到 `pending`。
    fn refill(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        loop {
            let mut buf = ReadBuf::new(&mut self.scratch);
            match self.tunnel.poll_recv(cx, &mut buf) {
                std::task::Poll::Ready(Ok(())) => {}
                std::task::Poll::Ready(Err(err)) => return std::task::Poll::Ready(Err(err)),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            }
            let mut datagram = buf.filled().to_vec();
            if datagram.is_empty() {
                continue;
            }
            if !valid_native_datagram(&datagram) && !decrypt_datagram(&mut datagram) {
                continue;
            }
            self.pending = datagram;
            self.offset = 0;
            return std::task::Poll::Ready(Ok(()));
        }
    }
}

impl AsyncRead for GuestAudioSocket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        if self.offset >= self.pending.len() {
            self.pending.clear();
            self.scratch.resize(65536, 0);
            match self.refill(cx) {
                std::task::Poll::Ready(Ok(())) => {}
                other => return other,
            }
        }
        let remaining = self.pending.len() - self.offset;
        let n = remaining.min(buf.remaining());
        let start = self.offset;
        buf.put_slice(&self.pending[start..start + n]);
        self.offset += n;
        std::task::Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for GuestAudioSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        self.tunnel.poll_send(cx, data)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        // UDP 无缓冲：每个 write 就是一次 send_to。
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// 原生数据报形状（对齐参考 `validNativeDatagram`）。
fn valid_native_datagram(packet: &[u8]) -> bool {
    if packet.len() < 4 {
        return false;
    }
    let word = u32::from_le_bytes([packet[0], packet[1], packet[2], packet[3]]);
    if word & 0x8000_0000 != 0 {
        return usize::try_from((word >> 4) & 0x0fff).is_ok_and(|size| size == packet.len());
    }
    packet.len() >= 10 && usize::try_from(word).is_ok_and(|size| size == packet.len())
}

/// 按参考 `nativeDatagramConn.Read` 用前 4 字节做 RC4 种子解密整包。
fn decrypt_datagram(packet: &mut Vec<u8>) -> bool {
    if packet.len() <= 4 {
        return false;
    }
    let Ok(mut cipher) = Rc4State::new(&packet[..4]) else {
        return false;
    };
    let mut body = packet[4..].to_vec();
    cipher.apply(&mut body);
    if !valid_native_datagram(&body) {
        return false;
    }
    *packet = body;
    true
}

fn split_host_port(address: &str) -> (String, u16) {
    match address.rsplit_once(':') {
        Some((host, port)) => (host.to_string(), port.parse::<u16>().unwrap_or(0)),
        None => (address.to_string(), 0),
    }
}

// ---------------------------------------------------------------------------
// 单路轨
// ---------------------------------------------------------------------------

/// 轨道级常量参数（每条轨共享）。
struct TrackConfig {
    namer: GuestNamer,
    on_part: Option<SharedPartHook>,
    on_track: Option<SharedTrackHook>,
    split_interval: Duration,
    max_bytes: u64,
}

/// 一路发言人轨：抖动缓冲 + 文件生命周期。
struct GuestTrack {
    uid: u32,
    cfg: Arc<TrackConfig>,
    recorder: Option<NativeRecorder>,
    /// 当前文件是否纯音频。
    audio_only: bool,
    /// 该轨自己的开录墙钟毫秒（docs/03 §6：分轨用该轨自己的开始时间）。
    started_ms: i64,
    /// 当前文件的音频编码配置（`AudioConfig::UNKNOWN` = 尚未确定）。
    audio_cfg: AudioConfig,
    /// 是否为 Opus 音频。
    opus: bool,
    pending: Vec<NativeMediaFrame>,
    pending_bytes: usize,
    latest_ts: u32,
    last_seen: Instant,
    replay: FrameReplayWindow,
    frames: u64,
}

impl GuestTrack {
    fn new(uid: u32, cfg: Arc<TrackConfig>, now: Instant) -> Self {
        Self {
            uid,
            cfg,
            recorder: None,
            audio_only: true,
            started_ms: vigilrec_config::clock::wall_ms(),
            audio_cfg: AudioConfig::UNKNOWN,
            opus: false,
            pending: Vec::new(),
            pending_bytes: 0,
            latest_ts: 0,
            last_seen: now,
            replay: FrameReplayWindow::default(),
            frames: 0,
        }
    }

    /// 收一帧（乱序重放丢弃，按时间戳插入抖动缓冲）。
    fn push(&mut self, frame: NativeMediaFrame, now: Instant) -> Result<(), StreamEnd> {
        self.last_seen = now;
        if !self.replay.accept(&frame) {
            return Ok(());
        }
        let ts = frame_timestamp(&frame);
        if self.pending.is_empty() || (ts.wrapping_sub(self.latest_ts) as i32) > 0 {
            self.latest_ts = ts;
        }
        let index = self
            .pending
            .binary_search_by(|item| (frame_timestamp(item) as i32).cmp(&(ts as i32)))
            .unwrap_or_else(|index| index);
        self.pending_bytes = self.pending_bytes.saturating_add(frame.data.len());
        self.pending.insert(index, frame);
        self.flush(false)
    }

    /// 冲刷抖动缓冲。`force` = 该路已经 150ms 没有新帧，把剩余帧全部写盘。
    fn flush(&mut self, force: bool) -> Result<(), StreamEnd> {
        loop {
            let Some(front) = self.pending.first() else {
                return Ok(());
            };
            let ts = frame_timestamp(front);
            let ready = force
                || (self.latest_ts.wrapping_sub(ts) as i32) >= JITTER_MS
                || self.pending.len() >= JITTER_MAX_FRAMES
                || self.pending_bytes >= JITTER_MAX_BYTES;
            if !ready {
                return Ok(());
            }
            let frame = self.pending.remove(0);
            self.pending_bytes = self.pending_bytes.saturating_sub(frame.data.len());
            self.write_frame(frame)?;
        }
    }

    /// 写一帧到当前文件（必要时先切分片/切文件）。
    fn write_frame(&mut self, frame: NativeMediaFrame) -> Result<(), StreamEnd> {
        let now_ms = vigilrec_config::clock::wall_ms();
        if frame.video && !frame.key {
            // 没有关键帧的视频帧不可解码；等下一个关键帧再开视频文件。
            return Ok(());
        }
        if self.recorder.is_none() {
            let part0 = (self.cfg.namer)(self.uid, 0, self.started_ms);
            if let Some(parent) = part0.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    StreamEnd::storage(
                        MediaEnd::Fatal,
                        "io_failed",
                        format!("创建分轨目录失败 {}: {e}", parent.display()),
                    )
                    .with_recovery(Recovery::PausePermanent)
                })?;
            }
            let run_id = match &self.cfg.on_track {
                Some(hook) => hook(self.uid, part0.clone(), self.started_ms),
                None => 0,
            };
            let namer = {
                let callback = Arc::clone(&self.cfg.namer);
                let uid = self.uid;
                Arc::new(move |part_no: u32, started_ms: i64| callback(uid, part_no, started_ms))
            };
            let mut recorder = NativeRecorder::new_with(RecorderSpec {
                part0,
                started_ms: self.started_ms,
                run_id,
                namer: Some(namer),
                on_part: self.cfg.on_part.clone(),
                progress: None,
                audio_only: self.audio_only,
            })?;
            recorder.set_opus(self.opus);
            self.recorder = Some(recorder);
        }
        let Some(recorder) = self.recorder.as_mut() else {
            return Ok(());
        };

        // 视频关键帧到达时，先把纯音频文件封口，再在新文件里写音+视频
        // （对齐 `writeGuestAudio` 的 `videoBoundary`）。
        if frame.video && self.audio_only {
            if recorder.started() {
                recorder.rotate(now_ms, SplitReason::Discontinuity)?;
            }
            recorder.set_audio_only(false);
            recorder.set_opus(self.opus);
            self.audio_only = false;
        }

        // 音频编码变化单独成文件（`guest_capture.go:231-251`）：同一文件里改
        // AAC 配置会让播放器从变化点起全程静音。
        if !frame.video {
            let config = audio_config(&frame);
            if config != AudioConfig::UNKNOWN {
                if self.audio_cfg == AudioConfig::UNKNOWN {
                    self.audio_cfg = config;
                    let next_opus = config.0[0] == 7;
                    if recorder.started() && recorder.opus() != next_opus {
                        // 视频已先起写（PMT 已是 AAC），首次音频确定是 Opus：必须切新文件，
                        // 不能在同一文件中途把 AAC PMT 改成 Opus（或反之）。
                        recorder.rotate(now_ms, SplitReason::Discontinuity)?;
                        recorder.set_audio_only(self.audio_only);
                    }
                    self.opus = next_opus;
                    recorder.set_opus(self.opus);
                } else if config != self.audio_cfg {
                    recorder.rotate(now_ms, SplitReason::Discontinuity)?;
                    recorder.set_audio_only(self.audio_only);
                    self.audio_cfg = config;
                    self.opus = config.0[0] == 7;
                    recorder.set_opus(self.opus);
                }
            }
        }

        // 时长/体积到达阈值：先切，再写，保证这一帧落在新文件里。
        let due = self.cfg.split_interval > Duration::ZERO
            && recorder.split_due(&frame, self.cfg.split_interval);
        let sized = self.cfg.max_bytes > 0 && recorder.current_bytes() >= self.cfg.max_bytes;
        if (due || sized) && (!frame.video || frame.key) {
            recorder.rotate(now_ms, SplitReason::Threshold)?;
            recorder.set_audio_only(self.audio_only);
            recorder.set_opus(self.opus);
        }

        match recorder.write(&frame) {
            Ok(()) => {}
            Err(crate::NativeTsError::VideoCodecChanged) => {
                // 编码变化 = 流不连续，必须切断合并组。
                recorder.rotate(now_ms, SplitReason::Discontinuity)?;
                recorder.set_audio_only(self.audio_only);
                recorder.set_opus(self.opus);
                recorder.write(&frame).map_err(|err| {
                    StreamEnd::storage(
                        MediaEnd::Fatal,
                        "native_write",
                        format!("BIGO 分轨 TS 写入失败：{err}"),
                    )
                })?;
            }
            Err(err) => {
                return Err(StreamEnd::storage(
                    MediaEnd::Fatal,
                    "native_write",
                    format!("BIGO 分轨 TS 写入失败：{err}"),
                ));
            }
        }
        self.frames = self.frames.saturating_add(1);
        Ok(())
    }

    /// 该路是否已静默超过 [`GUEST_IDLE_TIMEOUT`]。
    fn idle(&self, now: Instant) -> bool {
        now.duration_since(self.last_seen) >= GUEST_IDLE_TIMEOUT
    }

    /// 收尾并返回结果。
    fn close(&mut self) -> GuestTrackResult {
        for frame in std::mem::take(&mut self.pending) {
            let _ = self.write_frame(frame);
        }
        let (bytes, _fragments) = self
            .recorder
            .as_mut()
            .map(|recorder| recorder.close())
            .unwrap_or((0, 0));
        let parts = self
            .recorder
            .as_ref()
            .map(|recorder| recorder.parts().to_vec())
            .unwrap_or_default();
        GuestTrackResult {
            uid: self.uid,
            parts,
            bytes,
            frames: self.frames,
        }
    }
}

/// 帧的时间戳（视频用 dts，音频用 pts，对齐参考 `guestTimestamp`）。
fn frame_timestamp(frame: &NativeMediaFrame) -> u32 {
    if frame.video {
        frame.dts
    } else {
        frame.pts
    }
}

/// 音频编码配置（对齐参考 `audioConfig`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AudioConfig([u8; 3]);

impl AudioConfig {
    const UNKNOWN: Self = Self([0, 0, 0]);
}

fn audio_config(frame: &NativeMediaFrame) -> AudioConfig {
    if frame.codec == 7 {
        return AudioConfig([7, 2, 0]);
    }
    if frame.data.len() < 7 {
        return AudioConfig::UNKNOWN;
    }
    AudioConfig([
        frame.data[1] & 8,
        frame.data[2] & 0xfc,
        (frame.data[2] & 1) << 2 | frame.data[3] >> 6,
    ])
}

// ---------------------------------------------------------------------------
// 房间级共享状态
// ---------------------------------------------------------------------------

/// 两条传输（音频 / 视频）共享的运行时。
struct GuestShared {
    cancel: CancelToken,
    /// 最近一次收到媒体的时刻（判「整房是否还有媒体」）。
    last_media: std::sync::Mutex<Instant>,
    proxy: Option<String>,
    /// 主播 uid（视频登录用）。
    owner_uid: u32,
    /// 断线重解析。
    refresh: Option<NativeRefresh>,
    /// 两条连接不要同时重解析（对齐参考 `refreshMu`）。
    refresh_lock: tokio::sync::Mutex<()>,
}

impl GuestShared {
    fn touch(&self) {
        if let Ok(mut last) = self.last_media.lock() {
            *last = now();
        }
    }

    fn quiet_for(&self) -> Duration {
        self.last_media
            .lock()
            .map(|last| last.elapsed())
            .unwrap_or_default()
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// 重解析结果。
enum ChannelRefresh {
    Channel(PJoinChannelRes),
    Ended,
    Failed(String),
}

// ---------------------------------------------------------------------------
// 传输
// ---------------------------------------------------------------------------

/// 一条共享媒体连接的恢复循环（音频或视频）。
///
/// 返回 `None` 表示整场正常结束（下播/换房/被取消）；返回 `Some` 表示整场
/// 需要按该错误收尾。参考 `guest_room.go:176-224`。
async fn transport_loop(
    shared: Arc<GuestShared>,
    mut channel: PJoinChannelRes,
    video: bool,
    tx: mpsc::Sender<GuestFrame>,
) -> Option<StreamEnd> {
    let track = if video { "video" } else { "audio" };
    let mut attempt: i64 = 0;
    let mut last_error = String::new();
    let outcome = loop {
        if shared.is_cancelled() {
            break None;
        }
        if attempt >= i64::from(RECOVERY_ATTEMPTS) {
            // 另一路仍有媒体时不能连坐：慢速重试这一路。
            if shared.quiet_for() < HEALTHY_WINDOW {
                if sleep_or_cancel(&shared, Duration::from_secs(30)).await {
                    break None;
                }
                attempt = 1;
            } else {
                break Some(StreamEnd::protocol(
                    MediaEnd::StreamEnded,
                    "native_guest_dead",
                    format!(
                        "连续 {RECOVERY_ATTEMPTS} 次无法恢复房间共享的 {track} 连接：{last_error}"
                    ),
                ));
            }
        }
        if attempt > 0 {
            if sleep_or_cancel(&shared, RECOVERY_DELAY).await {
                break None;
            }
            match refresh_channel(&shared).await {
                ChannelRefresh::Channel(fresh) => channel = fresh,
                ChannelRefresh::Ended => break None,
                ChannelRefresh::Failed(msg) => {
                    last_error = msg;
                    attempt += 1;
                    continue;
                }
            }
        }
        let started = now();
        let result = if video {
            receive_video(&shared, &channel, &tx).await
        } else {
            receive_audio(&shared, &channel, &tx, attempt).await
        };
        if shared.is_cancelled() {
            break None;
        }
        match result {
            Ok(()) => last_error = "连接被服务端关闭".to_string(),
            Err(BigoError::Cancelled) => break None,
            Err(err) => last_error = err.to_string(),
        }
        tracing::warn!(
            track,
            attempt,
            error = %last_error,
            "BIGO 多嘉宾共享连接中断，准备重连"
        );
        // 长连接之后的重连从第 0 次重新计（对齐参考 `attempt = -1`）。
        attempt = if started.elapsed() > HEALTHY_WINDOW {
            0
        } else {
            attempt + 1
        };
    };
    // 整场收尾：让另一条连接与分发循环一起退出。
    shared.cancel.cancel();
    outcome
}

async fn refresh_channel(shared: &GuestShared) -> ChannelRefresh {
    let Some(refresh) = &shared.refresh else {
        return ChannelRefresh::Failed("没有重解析回调".to_string());
    };
    let _guard = shared.refresh_lock.lock().await;
    match tokio::time::timeout(Duration::from_secs(25), refresh()).await {
        Ok(NativeRefreshOutcome::Channel(channel)) => ChannelRefresh::Channel(channel),
        Ok(NativeRefreshOutcome::Ended) => ChannelRefresh::Ended,
        Ok(NativeRefreshOutcome::Failed(msg)) => ChannelRefresh::Failed(msg),
        Err(_) => ChannelRefresh::Failed("BIGO 分轨重解析超时".to_string()),
    }
}

/// 等到 `delay` 或取消；返回 `true` 表示被取消。
async fn sleep_or_cancel(shared: &GuestShared, delay: Duration) -> bool {
    tokio::select! {
        _ = shared.cancel.cancelled() => true,
        _ = tokio::time::sleep(delay) => false,
    }
}

/// 建立一条音频连接并读到断开。
async fn receive_audio(
    shared: &Arc<GuestShared>,
    channel: &PJoinChannelRes,
    tx: &mpsc::Sender<GuestFrame>,
    attempt: i64,
) -> Result<(), BigoError> {
    let socket = GuestAudioSocket::dial(
        &channel.media,
        shared.proxy.as_deref(),
        usize::try_from(attempt.max(0)).unwrap_or(0),
    )
    .await?;
    let mut conn = NativeMediaConn::from_io(socket, channel.source, channel.sid, false);
    conn.set_guest(true);
    conn.login_guest_audio(channel).await?;
    conn.subscribe_guest_audio().await?;
    let conn = Arc::new(conn);
    let keepalive = spawn_keepalive(Arc::clone(&conn), channel.clone());
    let result = read_audio(&conn, shared, tx).await;
    keepalive.abort();
    conn.close();
    result
}

/// 音频读循环：`uri=2` 的包按 uid 分发，其余交给连接控制面。
async fn read_audio(
    conn: &Arc<NativeMediaConn<GuestAudioSocket>>,
    shared: &Arc<GuestShared>,
    tx: &mpsc::Sender<GuestFrame>,
) -> Result<(), BigoError> {
    let Some(mut reader) = conn.take_reader().await else {
        return Err(BigoError::NoConnection);
    };
    let mut demux = GuestAudioDemux::default();
    loop {
        if conn.is_closed() {
            return Err(BigoError::NoConnection);
        }
        let packet = next_packet(&mut reader, shared).await?;
        if packet.status != 200 {
            return Err(BigoError::ProtocolRejected(i32::from(packet.status)));
        }
        if !conn.confirmed() {
            conn.control(packet).await?;
            continue;
        }
        let Some(chunk) = demux.on_audio_packet(&packet)? else {
            conn.control(packet).await?;
            continue;
        };
        let GuestAudioChunk { uid, frames } = chunk;
        for frame in frames {
            shared.touch();
            if tx.send(GuestFrame { uid, frame }).await.is_err() {
                return Ok(());
            }
        }
    }
}

/// 建立一条视频连接并读到断开（混合多嘉宾）。
async fn receive_video(
    shared: &Arc<GuestShared>,
    channel: &PJoinChannelRes,
    tx: &mpsc::Sender<GuestFrame>,
) -> Result<(), BigoError> {
    if channel.video.is_empty() {
        return Err(BigoError::Connect(
            "BIGO 多嘉宾房间没有视频代理路由".to_string(),
        ));
    }
    let mut dial = |address: String| {
        let proxy = shared.proxy.clone();
        async move {
            let (host, port) = split_host_port(&address);
            crate::proxy_dial::dial_tunnel(proxy.as_deref(), &host, port).await
        }
    };
    let conn =
        NativeMediaConn::connect_with(&channel.video, channel.source, channel.sid, true, &mut dial)
            .await?;
    conn.login(channel, shared.owner_uid).await?;
    let conn = Arc::new(conn);
    let keepalive = spawn_keepalive(Arc::clone(&conn), channel.clone());
    let result = read_video(&conn, shared, tx).await;
    keepalive.abort();
    conn.close();
    result
}

/// 视频读循环：`uri=5` 的包按 `owner` 重组，每个 uid 一套 router。
async fn read_video(
    conn: &Arc<NativeMediaConn<tokio::net::TcpStream>>,
    shared: &Arc<GuestShared>,
    tx: &mpsc::Sender<GuestFrame>,
) -> Result<(), BigoError> {
    let Some(mut reader) = conn.take_reader().await else {
        return Err(BigoError::NoConnection);
    };
    let mut routers: HashMap<u32, NativeVideoRouter> = HashMap::new();
    loop {
        if conn.is_closed() {
            return Err(BigoError::NoConnection);
        }
        let packet = next_packet(&mut reader, shared).await?;
        if packet.status != 200 {
            return Err(BigoError::ProtocolRejected(i32::from(packet.status)));
        }
        if packet.uri != URI_NATIVE_VIDEO || !conn.confirmed() {
            conn.control(packet).await?;
            continue;
        }
        let part: NativeVideoPart = decode_native_video(&packet.data)?;
        let uid = part.owner;
        if uid == 0 {
            continue;
        }
        if !routers.contains_key(&uid) && routers.len() >= MAX_GUEST_TRACKS {
            return Err(BigoError::MediaSession(
                "BIGO 多嘉宾视频源数量超过上限".to_string(),
            ));
        }
        let router = routers
            .entry(uid)
            .or_insert_with(|| NativeVideoRouter::new(uid));
        for frame in router.add(part)? {
            shared.touch();
            if tx.send(GuestFrame { uid, frame }).await.is_err() {
                return Ok(());
            }
        }
    }
}

/// 读一个原生包：20 秒无包按超时处理，取消立即退出。
async fn next_packet<T>(reader: &mut T, shared: &GuestShared) -> Result<NativePacket, BigoError>
where
    T: AsyncRead + Unpin,
{
    tokio::select! {
        _ = shared.cancel.cancelled() => Err(BigoError::Cancelled),
        result = tokio::time::timeout(
            crate::native::NATIVE_MEDIA_IDLE_TIMEOUT,
            read_native_packet(reader),
        ) => match result {
            Ok(Ok(packet)) => Ok(packet),
            Ok(Err(err)) => Err(err),
            Err(_) => Err(BigoError::MediaSession(
                "20 秒没有新的原生媒体包".to_string(),
            )),
        },
    }
}

/// 后台保活：每 5 秒一个 `0x32e02`（与单流同一 body）。
fn spawn_keepalive<T>(
    conn: Arc<NativeMediaConn<T>>,
    channel: PJoinChannelRes,
) -> tokio::task::JoinHandle<()>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    vigilrec_task::TaskSet::process_global().spawn("bigo-guest-keepalive", async move {
        conn.keepalive(&channel).await;
    })
}

// ---------------------------------------------------------------------------
// 编排
// ---------------------------------------------------------------------------

/// 跑一场多嘉宾分轨录制。
///
/// 帧按 uid 落到各自文件；单路 60s 无帧只收该路，共享连接连续恢复失败才
/// 整场收尾（docs/04 §4 口径 4）。
pub async fn record_native_guest(mut job: GuestJob) -> Result<GuestResult, StreamEnd> {
    let split_interval = if job.max_duration_sec > 0 {
        Duration::from_millis(
            u64::try_from(job.max_duration_sec)
                .unwrap_or(0)
                .saturating_mul(1000),
        )
    } else {
        Duration::ZERO
    };
    let cfg = Arc::new(TrackConfig {
        namer: job.namer.clone(),
        on_part: job
            .on_part
            .take()
            .map(|hook| Arc::from(hook) as SharedPartHook),
        on_track: job
            .on_track
            .take()
            .map(|hook| Arc::from(hook) as SharedTrackHook),
        split_interval,
        max_bytes: vigilrec_config::units::mb_to_bytes_i64(job.max_size_mb),
    });
    let shared = Arc::new(GuestShared {
        cancel: CancelToken::new(),
        last_media: std::sync::Mutex::new(now()),
        proxy: job.media_proxy.clone(),
        owner_uid: job.owner_uid,
        refresh: job.refresh.clone(),
        refresh_lock: tokio::sync::Mutex::new(()),
    });
    // 外部取消 → 本场取消令牌（两条连接与分发循环一起退出）。
    let bridge = {
        let cancel = job.cancel.clone();
        let token = shared.cancel.clone();
        vigilrec_task::TaskSet::process_global().spawn("bigo-guest-cancel", async move {
            cancel.cancelled().await;
            token.cancel();
        })
    };

    let (tx, mut rx) = mpsc::channel::<GuestFrame>(256);
    let audio = vigilrec_task::TaskSet::process_global().spawn(
        "bigo-guest-audio",
        transport_loop(Arc::clone(&shared), job.channel.clone(), false, tx.clone()),
    );
    let video = if job.hybrid && !job.channel.video.is_empty() {
        Some(vigilrec_task::TaskSet::process_global().spawn(
            "bigo-guest-video",
            transport_loop(Arc::clone(&shared), job.channel.clone(), true, tx.clone()),
        ))
    } else {
        None
    };
    drop(tx);

    let mut tracks: HashMap<u32, GuestTrack> = HashMap::new();
    let mut closed: Vec<GuestTrackResult> = Vec::new();
    let mut ticker = tokio::time::interval(GUEST_TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut fatal: Option<StreamEnd> = None;
    loop {
        tokio::select! {
            _ = shared.cancel.cancelled() => break,
            incoming = rx.recv() => {
                let Some(incoming) = incoming else {
                    // 两条传输都已退出（正常下播/被取消/失败）。
                    break;
                };
                if let Err(err) = dispatch_frame(&mut tracks, &cfg, incoming) {
                    fatal = Some(err);
                    shared.cancel.cancel();
                    break;
                }
            }
            _ = ticker.tick() => {
                let now = now();
                if let Err(err) = tick(&mut tracks, &mut closed, now) {
                    fatal = Some(err);
                    shared.cancel.cancel();
                    break;
                }
            }
        }
    }

    // 让两条传输收尾，并取回它们的结束类别。
    shared.cancel.cancel();
    let audio_end = audio.await.ok().flatten();
    let video_end = match video {
        Some(handle) => handle.await.ok().flatten(),
        None => None,
    };
    bridge.abort();

    let mut results: Vec<GuestTrackResult> = std::mem::take(&mut closed);
    for (_, mut track) in tracks.drain() {
        let _ = track.flush(true);
        results.push(track.close());
    }
    results.sort_by_key(|track| track.uid);

    if let Some(err) = fatal.or(audio_end).or(video_end) {
        return Err(err);
    }
    Ok(GuestResult { tracks: results })
}

/// 一帧进对应轨（新 uid 即时建档）。
fn dispatch_frame(
    tracks: &mut HashMap<u32, GuestTrack>,
    cfg: &Arc<TrackConfig>,
    incoming: GuestFrame,
) -> Result<(), StreamEnd> {
    let now = now();
    let track = match tracks.get_mut(&incoming.uid) {
        Some(track) => track,
        None => {
            if tracks.len() >= MAX_GUEST_TRACKS {
                tracing::warn!(
                    uid = incoming.uid,
                    "BIGO 多嘉宾同时发言人数超过上限，忽略该路"
                );
                return Ok(());
            }
            tracing::info!(uid = incoming.uid, "BIGO 多嘉宾新分轨");
            tracks
                .entry(incoming.uid)
                .or_insert_with(|| GuestTrack::new(incoming.uid, Arc::clone(cfg), now))
        }
    };
    track.push(incoming.frame, now)
}

/// 心跳：冲刷抖动缓冲 + 收掉静默超时的轨。
fn tick(
    tracks: &mut HashMap<u32, GuestTrack>,
    closed: &mut Vec<GuestTrackResult>,
    now: Instant,
) -> Result<(), StreamEnd> {
    let mut expired = Vec::new();
    for (uid, track) in tracks.iter_mut() {
        track.flush(true)?;
        if track.idle(now) {
            expired.push(*uid);
        }
    }
    for uid in expired {
        if let Some(mut track) = tracks.remove(&uid) {
            tracing::info!(uid, "BIGO 多嘉宾分轨静默超时，收尾这一路");
            closed.push(track.close());
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn adts_frame(len: usize, rate_byte: u8) -> Vec<u8> {
        let mut frame = vec![0xff, 0xf1, rate_byte, 0x80, 0x01, 0x1f, 0xfc, 0x21];
        frame.resize(len.max(8), 0);
        let length = frame.len();
        frame[3] = (frame[3] & 0xfc) | (((length >> 11) & 3) as u8);
        frame[4] = ((length >> 3) & 0xff) as u8;
        frame[5] = (frame[5] & 0x1f) | (((length & 7) << 5) as u8);
        frame
    }

    fn audio_frame(pts: u32, rate_byte: u8) -> NativeMediaFrame {
        NativeMediaFrame {
            data: adts_frame(64, rate_byte),
            pts,
            dts: pts,
            video: false,
            key: false,
            codec: 6,
            reset: false,
        }
    }

    fn audio_packet(owner: u32, sequence: u32, pts: u32, sample: &[u8]) -> NativePacket {
        let f = 1u8 << 5;
        // 0x80 = 必有字段, 0x20 = 带 pts, 0x10 = 带 owner。
        let g = 0xb0u8;
        let mut data = vec![2, 0, f, g];
        data.extend_from_slice(&sequence.to_le_bytes());
        data.extend_from_slice(&pts.to_le_bytes());
        data.extend_from_slice(&owner.to_le_bytes());
        data.push(0);
        data.push(6);
        data.extend_from_slice(&0u32.to_le_bytes());
        data.push(0);
        let length = 0xfc00u16 | (sample.len() as u16 & 1023);
        data.extend_from_slice(&length.to_le_bytes());
        data.extend_from_slice(sample);
        NativePacket {
            uri: URI_NATIVE_AUDIO,
            status: 200,
            data,
        }
    }

    fn track_config(dir: &std::path::Path) -> Arc<TrackConfig> {
        let base = dir.to_path_buf();
        Arc::new(TrackConfig {
            namer: Arc::new(move |uid: u32, part_no: u32, _started_ms: i64| {
                base.join(format!("u{uid}-P{:02}.ts", part_no + 1))
            }),
            on_part: None,
            on_track: None,
            split_interval: Duration::ZERO,
            max_bytes: 0,
        })
    }

    /// 256 项序号窗口：迟到包接受、完全重复拒绝。
    #[test]
    fn packet_window_accepts_late_and_rejects_duplicates() {
        let mut window = GuestPacketWindow::default();
        assert!(window.accept(10));
        assert!(!window.accept(10), "重复序号必须丢弃");
        assert!(window.accept(12));
        assert!(window.accept(11), "迟到但未出现过的序号要接受");
    }

    /// 两 uid 交替帧各自成序列，重复序号的包不产生帧。
    #[test]
    fn audio_demux_keeps_uids_separate_and_drops_replays() {
        let sample = adts_frame(64, 0x50);
        let mut demux = GuestAudioDemux::default();
        let a1 = demux
            .on_audio_packet(&audio_packet(7, 1, 1_000, &sample))
            .unwrap()
            .unwrap();
        assert_eq!(a1.uid, 7);
        assert_eq!(a1.frames.len(), 1);

        let b1 = demux
            .on_audio_packet(&audio_packet(9, 1, 2_000, &sample))
            .unwrap()
            .unwrap();
        assert_eq!(b1.uid, 9, "另一个发言人必须走自己的轨");

        let replay = demux
            .on_audio_packet(&audio_packet(7, 1, 1_000, &sample))
            .unwrap()
            .unwrap();
        assert!(replay.frames.is_empty(), "重复序号不能再产出帧");

        let a2 = demux
            .on_audio_packet(&audio_packet(7, 2, 1_023, &sample))
            .unwrap()
            .unwrap();
        assert_eq!(a2.frames.len(), 1);
        assert!(
            a2.frames[0].pts > a1.frames[0].pts,
            "同一 uid 的时间戳必须单调递增"
        );
    }

    /// 音频编码配置变化 → 切新文件（同一文件里改 AAC 配置会让播放器静音）。
    #[test]
    fn audio_config_change_rotates_to_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = track_config(dir.path());
        let now = now();
        let mut track = GuestTrack::new(7, cfg, now);
        track.push(audio_frame(0, 0x50), now).unwrap();
        track.push(audio_frame(23, 0x50), now).unwrap();
        track.flush(true).unwrap();
        assert_eq!(track.recorder.as_ref().unwrap().parts().len(), 1);
        track.push(audio_frame(46, 0x48), now).unwrap();
        track.flush(true).unwrap();
        assert_eq!(
            track.recorder.as_ref().unwrap().parts().len(),
            2,
            "编码配置变化必须切新文件"
        );
        let result = track.close();
        assert_eq!(result.parts.len(), 2);
        for part in &result.parts {
            let size = std::fs::metadata(&part.media_path).unwrap().len();
            assert!(size > 0, "分片 {} 不能是空文件", part.media_path.display());
        }
    }

    /// 单路 60s 无帧只收这一路：文件正常封口，不产生错误。
    #[test]
    fn idle_track_seals_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = track_config(dir.path());
        let now = now();
        let mut track = GuestTrack::new(9, cfg, now);
        track.push(audio_frame(0, 0x50), now).unwrap();
        assert!(!track.idle(now));
        assert!(track.idle(now + GUEST_IDLE_TIMEOUT + Duration::from_secs(1)));
        let result = track.close();
        assert_eq!(result.parts.len(), 1);
        assert!(
            std::fs::metadata(&result.parts[0].media_path)
                .unwrap()
                .len()
                > 0
        );
    }

    /// 抖动缓冲按时间戳排序：乱序到达的帧写盘顺序仍单调。
    #[test]
    fn jitter_buffer_reorders_by_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = track_config(dir.path());
        let now = now();
        let mut track = GuestTrack::new(7, cfg, now);
        // 先到 46，再到 23、0：150ms 窗口内应重排成 0/23/46 后再写。
        track.push(audio_frame(46, 0x50), now).unwrap();
        assert!(track.recorder.is_none(), "窗口未满不应落盘");
        track.push(audio_frame(23, 0x50), now).unwrap();
        track.push(audio_frame(0, 0x50), now).unwrap();
        track.flush(true).unwrap();
        assert!(track.recorder.is_some());
        assert_eq!(track.frames, 3);
        track.close();
    }

    /// 重复帧（同 pts/dts/负载）只写一次。
    #[test]
    fn replay_window_drops_identical_frames() {
        let mut window = FrameReplayWindow::default();
        let frame = audio_frame(100, 0x50);
        assert!(window.accept(&frame));
        assert!(!window.accept(&frame));
        let mut other = frame.clone();
        other.pts = 123;
        other.dts = 123;
        assert!(window.accept(&other));
    }
}
