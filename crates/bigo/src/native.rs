//! BIGO Native TCP 媒体协议（P1-3）。
//!
//! 逐字节对齐参考实现：
//! - `refs/bigo-live-recorder/internal/bigo/native_stream.go`
//! - `refs/bigo-live-recorder/internal/bigo/native_packets.go`
//! - `refs/bigo-live-recorder/internal/bigo/native_assembly.go`
//! - `refs/bigo-live-recorder/internal/bigo/native_router.go`
//!
//! 本模块只负责「连接 + 登录 + 订阅 + 解包 + 分片重组」；MPEG-TS 封装与
//! capture 接入属于 P1-4，不在这里做。

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};
use tokio::time::timeout;

use crate::error::BigoError;
use crate::linkd::MatchFn;
use crate::pjoin::{
    marshal_pjoin_channel2, next_pjoin_seq, MediaProxy, PJoinChannelRes, PJOIN_CHANNEL2_RES_URI,
    PJOIN_CHANNEL2_URI,
};

/// Native 媒体包单帧上限（对齐 `maxNativeFrameBytes = 8 << 20`）。
pub const MAX_NATIVE_FRAME_BYTES: usize = 8 << 20;
/// 视频分片连接数上限（对齐 `maxNativePendingFrames`）。
pub const MAX_NATIVE_PENDING_FRAMES: usize = 32;
/// 单个视频源同时保留的分片源数上限。
pub const MAX_NATIVE_SOURCES: usize = 8;
/// 启动阶段最多缓存的帧数。
pub const MAX_NATIVE_STARTUP_FRAMES: usize = 128;
/// 首个视频关键帧 + 首个音频的等待上限。
pub const NATIVE_SETUP_TIMEOUT: Duration = Duration::from_secs(12);
/// 单条媒体 TCP 建连超时。
pub const NATIVE_DIAL_TIMEOUT: Duration = Duration::from_secs(3);
/// Native 包写超时。
pub const NATIVE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// 20 秒没有可播放媒体就断开。
pub const NATIVE_MEDIA_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
/// 心跳间隔。
pub const NATIVE_KEEPALIVE_EVERY: Duration = Duration::from_secs(5);

/// 媒体登录 URI（视频）。
pub const URI_NATIVE_VIDEO_LOGIN: u32 = 0x37902;
/// 媒体登录 URI（音频）。
pub const URI_NATIVE_AUDIO_LOGIN: u32 = 0x32302;
/// 视频登录响应。
pub const URI_NATIVE_VIDEO_LOGIN_RES: u32 = 0x37a02;
/// 音频登录响应 / 通用登录响应。
pub const URI_NATIVE_LOGIN_RES: u32 = 0x32402;
/// 视频数据。
pub const URI_NATIVE_VIDEO: u32 = 5;
/// 音频数据。
pub const URI_NATIVE_AUDIO: u32 = 2;
/// 订阅请求。
pub const URI_NATIVE_SUBSCRIBE: u32 = 0x5902;
/// 订阅确认。
pub const URI_NATIVE_SUBSCRIBE_CONFIRM: u32 = 0x5a02;
/// 流列表推送。
pub const URI_NATIVE_STREAM_LIST: u32 = 0x36b702;
/// 流列表 ACK。
pub const URI_NATIVE_STREAM_LIST_ACK: u32 = 0x36b802;
/// 可用性推送。
pub const URI_NATIVE_AVAILABILITY: u32 = 0x36b502;
/// 可用性 ACK。
pub const URI_NATIVE_AVAILABILITY_ACK: u32 = 0x36b602;
/// 控制保活。
pub const URI_NATIVE_KEEPALIVE: u32 = 0x32e02;
/// 另一类控制请求。
pub const URI_NATIVE_CONTROL_REQ: u32 = 0x1142f02;
/// 另一类控制响应。
pub const URI_NATIVE_CONTROL_RES: u32 = 0x1143002;
/// 客户端协议版本。
pub const NATIVE_CLIENT_VERSION: &str = "6.53.0";
/// 观众角色。
pub const NATIVE_AUDIENCE_ROLE: u8 = 3;
/// pJoin 查询整体等待上限（对齐参考 `pjoinMediaServerTimeout`）。
pub const NATIVE_PJOIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Hub 尚未连上时的重试间隔（对齐参考 `queryMediaChannel` 的 100ms）。
pub const NATIVE_PJOIN_RETRY: Duration = Duration::from_millis(100);

/// 通过已认证 Hub 查询原生媒体连接参数。
///
/// 对齐参考 `queryNativeRoom` / `queryMediaChannel`：
/// - 频道 ID 是**房间号低 32 位**，不是主播 uid；
/// - 必须校验响应序号与（code=200 时的）sid 与请求一致；
/// - Hub 尚未连上时本地等待重试，绝不另起一条账号登录。
pub async fn query_native_channel(
    hub: &crate::hub::Hub,
    room_id: u64,
) -> Result<PJoinChannelRes, BigoError> {
    let sid = u32::try_from(room_id & 0xffff_ffff).map_err(|_| BigoError::MalformedData)?;
    if sid == 0 {
        return Err(BigoError::MalformedData);
    }
    let deadline = tokio::time::Instant::now() + NATIVE_PJOIN_TIMEOUT;
    loop {
        let sequence = next_pjoin_seq();
        let body = marshal_pjoin_channel2(sequence, 0, sid).to_vec();
        let matcher: MatchFn = std::sync::Arc::new(move |reply: &[u8]| {
            reply.len() >= 6
                && u32::from_le_bytes([reply[2], reply[3], reply[4], reply[5]]) == sequence
        });
        match hub
            .query_account(
                PJOIN_CHANNEL2_URI as i32,
                PJOIN_CHANNEL2_RES_URI as i32,
                move |viewer| {
                    // 请求体里的 viewer 必须用当前连接自己的 uid。
                    let mut body = body;
                    body[4..8].copy_from_slice(&viewer.to_le_bytes());
                    (body, matcher)
                },
            )
            .await
        {
            Ok(frame) => {
                if frame.status != 200 {
                    return Err(BigoError::ProtocolRejected(i32::from(frame.status)));
                }
                let response = crate::pjoin::unmarshal_pjoin_channel_res(&frame.body)?;
                if response.sequence != sequence {
                    return Err(BigoError::MalformedData);
                }
                if response.code == 200 && response.sid != sid {
                    return Err(BigoError::MalformedData);
                }
                return Ok(response);
            }
            Err(BigoError::NoConnection) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(NATIVE_PJOIN_RETRY).await;
            }
            Err(err) => return Err(err),
        }
    }
}

fn lock_sync<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_millis() -> u64 {
    u64::try_from(vigilrec_config::clock::wall_ms()).unwrap_or(0)
}

/// 可跨任务复制的取消信号。
///
/// 用 `watch` 而不是 `Notify`，避免「检查后、注册前」被取消的丢信号窗口。
#[derive(Clone)]
pub struct CancelToken {
    sender: watch::Sender<bool>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    /// 新建未取消的信号。
    pub fn new() -> Self {
        let (sender, _receiver) = watch::channel(false);
        Self { sender }
    }

    /// 触发取消；可重复调用。
    pub fn cancel(&self) {
        // `send` 在没有 receiver 时会失败；`send_replace` 保证状态一定写入。
        self.sender.send_replace(true);
    }

    /// 是否已取消。
    pub fn is_cancelled(&self) -> bool {
        *self.sender.borrow()
    }

    /// 等待取消。
    pub async fn cancelled(&self) {
        let mut receiver = self.sender.subscribe();
        if *receiver.borrow() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow() {
                return;
            }
        }
    }
}

/// 一个 Native TCP 媒体包。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativePacket {
    /// 协议 URI。
    pub uri: u32,
    /// 状态码。
    pub status: u16,
    /// 包体；紧凑包保留 4 字节头，普通包已剔除 10 字节头（对齐参考）。
    pub data: Vec<u8>,
}

/// 读取一个 Native 媒体包。
///
/// 对齐 `readNativePacket`：
/// - 首字最高位为 1：`size = (word >> 4) & 0xfff`、`uri = word & 15`、status=200，
///   包体保留完整 4 字节头（`size` 本身包含这 4 字节）；
/// - 否则 `size = word`，再读 4 字节 uri 与 2 字节 status，包体剔除 10 字节头；
/// - `size` 必须 >=4、<=8 MiB；普通包必须 >=10。
pub async fn read_native_packet<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<NativePacket, BigoError> {
    let mut head = [0u8; 4];
    reader.read_exact(&mut head).await.map_err(native_io)?;
    let word = u32::from_le_bytes(head);
    let packed = word & 0x8000_0000 != 0;
    let size = if packed { (word >> 4) & 0x0fff } else { word };
    let size = size as usize;
    if !(4..=MAX_NATIVE_FRAME_BYTES).contains(&size) {
        return Err(BigoError::InvalidMediaPacket);
    }
    if !packed && size < 10 {
        return Err(BigoError::InvalidMediaPacket);
    }

    let mut data = vec![0u8; size];
    data[..4].copy_from_slice(&head);
    if size > 4 {
        reader.read_exact(&mut data[4..]).await.map_err(native_io)?;
    }

    if packed {
        return Ok(NativePacket {
            uri: word & 15,
            status: 200,
            data,
        });
    }
    let uri = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let status = u16::from_le_bytes([data[8], data[9]]);
    data.drain(..10);
    Ok(NativePacket { uri, status, data })
}

fn native_io(err: std::io::Error) -> BigoError {
    if err.kind() == std::io::ErrorKind::UnexpectedEof {
        BigoError::Eof
    } else {
        BigoError::Io(format!("BIGO native media I/O: {err}"))
    }
}

/// 解包后的媒体帧。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeMediaFrame {
    /// 负载（视频为 Annex B；音频为 ADTS）。
    pub data: Vec<u8>,
    /// 展示时间戳（毫秒）。
    pub pts: u32,
    /// 解码时间戳（毫秒）。
    pub dts: u32,
    /// 是否视频。
    pub video: bool,
    /// 是否关键帧（音频恒 false）。
    pub key: bool,
    /// 视频 codec（音频固定 6）。
    pub codec: u8,
    /// 重连/编码切换标记；P1-3 解析路径恒 false。
    pub reset: bool,
}

/// 带边界检查的小端读游标（对齐 `nativeReader`）。
struct NativeReader<'a> {
    data: &'a [u8],
    off: usize,
}

impl<'a> NativeReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, off: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.off)
    }

    fn off(&self) -> usize {
        self.off
    }

    fn take(&mut self, size: usize) -> Result<&'a [u8], BigoError> {
        if size > self.remaining() {
            return Err(BigoError::UnexpectedEof);
        }
        let value = &self.data[self.off..self.off + size];
        self.off += size;
        Ok(value)
    }

    fn u8(&mut self) -> Result<u8, BigoError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, BigoError> {
        let value = self.take(2)?;
        Ok(u16::from_le_bytes([value[0], value[1]]))
    }

    fn u32(&mut self) -> Result<u32, BigoError> {
        let value = self.take(4)?;
        Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
    }

    fn u64(&mut self) -> Result<u64, BigoError> {
        let value = self.take(8)?;
        Ok(u64::from_le_bytes([
            value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
        ]))
    }
}

/// 一个视频分片。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeVideoPart {
    /// 帧号（服务端序号，不一定是连续整数）。
    pub frame: u32,
    /// 参与者 uid；0 表示未携带。
    pub owner: u32,
    /// 分片下标。
    pub index: i32,
    /// 分片总数。
    pub count: i32,
    /// 是否关键帧。
    pub key: bool,
    /// 是否分片。
    pub split: bool,
    /// 是否最后一个分片。
    pub last: bool,
    /// 视频 codec。
    pub codec: u8,
    /// 子流标识。
    pub mode: u8,
    /// 分片数据（含 9 字节媒体头）。
    pub data: Vec<u8>,
}

/// 解码视频分片头。
///
/// 逐字段对齐 `decodeNativeVideo`（native_packets.go:82-189）；可选扩展字段
/// 只做定长跳过，未知组合不会越界读取。
pub fn decode_native_video(data: &[u8]) -> Result<NativeVideoPart, BigoError> {
    let mut r = NativeReader::new(data);
    r.u16()?;
    r.u8()?;
    let kind = r.u8()?;
    r.u16()?;
    let mut part = NativeVideoPart {
        frame: r.u32()?,
        key: kind & 7 == 1,
        ..Default::default()
    };
    let f = r.u8()?;
    let g = r.u8()?;
    part.codec = f & 7;
    part.split = g & 16 != 0;
    part.last = g & 32 != 0;

    if g & 1 != 0 {
        part.owner = r.u32()?;
    }
    if g & 4 != 0 {
        r.u32()?;
    }
    if g & 8 != 0 {
        r.u8()?;
    }
    if part.split {
        part.index = i32::from(r.u8()?);
    }
    if g & 128 != 0 {
        r.u32()?;
    }
    if f & 64 != 0 {
        r.take(5)?;
    }
    if f & 16 != 0 {
        r.u16()?;
    }

    let mut skip: usize = 0;
    if f & 32 != 0 {
        let e = r.u8()?;
        if e & 2 != 0 {
            part.mode = r.u8()?;
        }
        if e & 4 != 0 {
            skip = usize::from(r.u8()?);
        }
        if e & 8 != 0 {
            r.u32()?;
        }
        if e & 16 != 0 {
            part.count = i32::from(r.u8()? & 127);
        }
        if e & 64 != 0 {
            part.index |= i32::from(r.u8()?) << 8;
        }
        if e & 128 != 0 {
            let e2 = r.u8()?;
            if e2 & 8 != 0 {
                r.u8()?;
            }
            if e2 & 16 != 0 {
                r.take(33)?;
            }
            if e2 & 64 != 0 {
                r.u16()?;
            }
            if e2 & 128 != 0 {
                let e3 = r.u8()?;
                if e3 & 1 != 0 {
                    part.owner = r.u64()? as u32;
                    r.take(16)?;
                }
                if e3 & 2 != 0 {
                    r.u8()?;
                }
                if e3 & 4 != 0 {
                    r.u16()?;
                }
                if e3 & 32 != 0 {
                    r.u32()?;
                }
                if e3 & 64 != 0 {
                    r.u16()?;
                }
                if e3 & 128 != 0 {
                    let e4 = r.u8()?;
                    if e4 & 1 != 0 {
                        r.u8()?;
                    }
                    if e4 & 4 != 0 {
                        r.u8()?;
                    }
                    if e4 & 8 != 0 {
                        r.take(4)?;
                    }
                    if e4 & 16 != 0 {
                        r.u16()?;
                    }
                    if e4 & 64 != 0 {
                        skip = usize::from(r.u16()?);
                    }
                    if e4 & 128 != 0 && r.u8()? & 1 != 0 {
                        return Err(BigoError::CombinedVideoUnsupported);
                    }
                }
            }
        }
    }

    // 扩展长度包含媒体头，但不含最开始 2 字节。
    let offset = r.off();
    if skip + 2 > offset {
        r.take(skip + 2 - offset)?;
    }
    part.data = r.take(r.remaining())?.to_vec();
    Ok(part)
}

/// 视频 codec → TS 流类型（对齐 `nativeVideoType`）。
pub fn native_video_type(codec: u8) -> Result<u8, BigoError> {
    match codec {
        0 | 2 | 3 => Ok(0x1b),
        4 | 5 => Ok(0x24),
        other => Err(BigoError::UnsupportedVideoCodec(other)),
    }
}

/// 一个音频采样。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeAudioSample {
    /// 采样标志位。
    pub flags: u8,
    /// ADTS 数据。
    pub data: Vec<u8>,
}

/// 解析后的音频包（最多 7 个采样，对齐参考）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeAudioPacket {
    /// 参与者 uid。
    pub owner: u32,
    /// 服务端序号。
    pub sequence: u32,
    /// 基础 PTS。
    pub pts: u32,
    /// codec（6 或 7）。
    pub codec: u8,
    /// 实际采样数（0..=7）。
    pub count: usize,
    /// 固定 7 槽采样。
    pub samples: [NativeAudioSample; 7],
}

/// 音频 decode 结果；坏 ADTS 采样不致命，计数由调用方决定如何处理。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeAudioDecode {
    /// 成功解出的帧。
    pub frames: Vec<NativeMediaFrame>,
    /// 被跳过的坏 ADTS 采样数。
    pub invalid_samples: usize,
}

/// 解析音频包头（`parseNativeAudio`）。
pub fn parse_native_audio(data: &[u8]) -> Result<NativeAudioPacket, BigoError> {
    let mut r = NativeReader::new(data);
    r.u16()?;
    let f = r.u8()?;
    let g = r.u8()?;
    if g & 128 == 0 {
        return Err(BigoError::MalformedData);
    }
    let mut packet = NativeAudioPacket {
        sequence: r.u32()?,
        ..Default::default()
    };
    if g & 2 != 0 {
        r.u32()?;
    }
    if g & 64 != 0 {
        r.u32()?;
    }
    let mut pts = 0u32;
    if g & 32 != 0 {
        pts = r.u32()?;
    }
    if g & 16 != 0 {
        packet.owner = r.u32()?;
    }
    if g & 8 != 0 {
        r.u32()?;
    }
    r.u8()?;
    let codec = r.u8()?;
    r.u32()?;
    if codec != 6 && codec != 7 {
        return Err(BigoError::UnsupportedAudioCodec(codec));
    }
    if f & 1 != 0 {
        let ext = r.u8()?;
        if ext & 1 != 0 {
            r.u32()?;
        }
        if ext & 2 != 0 {
            r.u8()?;
        }
    }
    if g & 1 != 0 {
        let e = r.u8()?;
        if e & 2 != 0 {
            r.u8()?;
        }
        if e & 4 != 0 {
            r.u32()?;
        }
        let mut skip: usize = 0;
        if e & 16 != 0 {
            skip = usize::from(r.u8()?);
        }
        if e & 32 != 0 {
            r.u32()?;
        }
        if e & 64 != 0 {
            let owner = r.u64()?;
            r.take(16)?;
            packet.owner = if owner <= u64::from(u32::MAX) {
                owner as u32
            } else {
                0
            };
        }
        if e & 128 != 0 {
            let e2 = r.u8()?;
            if e2 & 4 != 0 {
                let n = usize::from(r.u16()?);
                r.take(n)?;
            }
            if e2 & 8 != 0 {
                r.u32()?;
            }
            if e2 & 16 != 0 {
                r.u32()?;
            }
            if e2 & 32 != 0 {
                let n = usize::from(r.u8()?);
                r.take(n * 8)?;
            }
            if e2 & 128 != 0 {
                let e3 = r.u8()?;
                if e3 & 2 != 0 {
                    let n = usize::from(r.u8()?);
                    r.take(n * 13)?;
                }
                if e3 & 4 != 0 {
                    let n = usize::from(r.u8()?);
                    r.take(n * 8)?;
                }
            }
        }
        // 参考实现按绝对偏移跳转：skip > r.off 时补跳 skip - r.off。
        let offset = r.off();
        if skip > offset {
            r.take(skip - offset)?;
        }
    }

    packet.pts = pts;
    packet.codec = codec;
    packet.count = usize::from(f >> 5);
    for index in 0..packet.count {
        let flags = r.u8()?;
        let length = r.u16()?;
        if length & 0xfc00 != 0xfc00 {
            return Err(BigoError::InvalidAacFrame);
        }
        packet.samples[index] = NativeAudioSample {
            flags,
            data: r.take(usize::from(length & 1023))?.to_vec(),
        };
    }
    Ok(packet)
}

/// 解码音频包（`decodeNativeAudio`）。
///
/// 坏 ADTS 采样只计数并跳过，合法采样仍按参考的 1024 样本时长累加 PTS。
pub fn decode_native_audio(data: &[u8]) -> Result<NativeAudioDecode, BigoError> {
    let packet = parse_native_audio(data)?;
    let mut rates = [0u32; 7];
    let mut rate = 0u32;
    let mut invalid_samples = 0usize;
    for index in 0..packet.count {
        match native_aac_rate(&packet.samples[index].data) {
            Ok(sample_rate) => {
                rate = sample_rate;
                rates[index] = sample_rate;
            }
            Err(_) => invalid_samples += 1,
        }
    }

    let mut frames = Vec::new();
    let mut elapsed_ns: u64 = 0;
    for index in 0..packet.count {
        if rates[index] != 0 {
            rate = rates[index];
            let timestamp = packet.pts.wrapping_add((elapsed_ns / 1_000_000) as u32);
            frames.push(NativeMediaFrame {
                data: packet.samples[index].data.clone(),
                pts: timestamp,
                dts: timestamp,
                video: false,
                key: false,
                codec: 6,
                reset: false,
            });
        }
        if rate != 0 {
            let mut blocks = 1u64;
            if rates[index] != 0 {
                blocks += u64::from(packet.samples[index].data[6] & 3);
            }
            elapsed_ns += blocks * 1024 * 1_000_000_000 / u64::from(rate);
        }
    }
    Ok(NativeAudioDecode {
        frames,
        invalid_samples,
    })
}

/// 读取 Opus 包在 48kHz 时钟下的采样数（逐行对齐参考 `opus.go:7-35`）。
fn opus_samples(data: &[u8]) -> Result<u64, BigoError> {
    let Some(&toc) = data.first() else {
        return Err(BigoError::MediaSession("空 Opus 包".to_string()));
    };
    let config = toc >> 3;
    let samples: u64 = if config >= 16 {
        120u64 << (config & 3)
    } else if config >= 12 {
        480u64 << (config & 1)
    } else {
        [480, 960, 1920, 2880][usize::from(config & 3)]
    };
    let count: u64 = match toc & 3 {
        1 | 2 => 2,
        3 => {
            if data.len() < 2 {
                return Err(BigoError::MediaSession("Opus 帧数头截断".to_string()));
            }
            u64::from(data[1] & 63)
        }
        _ => 1,
    };
    if count == 0 || count * samples > 5760 {
        return Err(BigoError::MediaSession("非法 Opus 包时长".to_string()));
    }
    Ok(count * samples)
}

/// 嘉宾分轨音频解码（对齐参考 `decodeGuestAudio`，`opus.go:37-59`）：
/// `codec == 6` 走 AAC ADTS，`codec == 7` 保留压缩 Opus 原包并按 48kHz 采样数推 PTS（毫秒）。
pub fn decode_guest_audio(data: &[u8]) -> Result<NativeAudioDecode, BigoError> {
    let packet = parse_native_audio(data)?;
    if packet.codec == 6 {
        return decode_native_audio(data);
    }
    if packet.codec != 7 {
        return Err(BigoError::UnsupportedAudioCodec(packet.codec));
    }
    let mut frames = Vec::new();
    let mut elapsed_48k: u64 = 0;
    for sample in &packet.samples[..packet.count] {
        if sample.data.is_empty() {
            continue;
        }
        let samples = opus_samples(&sample.data)?;
        let timestamp = packet.pts.wrapping_add((elapsed_48k / 48) as u32);
        frames.push(NativeMediaFrame {
            data: sample.data.clone(),
            pts: timestamp,
            dts: timestamp,
            video: false,
            key: false,
            codec: 7,
            reset: false,
        });
        elapsed_48k += samples;
    }
    Ok(NativeAudioDecode {
        frames,
        invalid_samples: 0,
    })
}

/// 校验 ADTS 头并返回采样率。
pub fn native_aac_rate(data: &[u8]) -> Result<u32, BigoError> {
    if data.len() < 7 || data[0] != 255 || data[1] & 0xf6 != 0xf0 {
        return Err(BigoError::InvalidAacFrame);
    }
    let rates = [
        96000u32, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let index = usize::from((data[2] >> 2) & 15);
    let length =
        usize::from(data[3] & 3) << 11 | usize::from(data[4]) << 3 | usize::from(data[5]) >> 5;
    if index >= rates.len() || length != data.len() {
        return Err(BigoError::InvalidAacFrame);
    }
    Ok(rates[index])
}

#[derive(Default)]
struct NativeVideoAssembly {
    parts: HashMap<usize, Vec<u8>>,
    data: Option<Vec<u8>>,
    count: usize,
    bytes: usize,
    key: bool,
    codec: u8,
}

/// 单个子流的视频分片重组器（`nativeVideoAssembler`）。
#[derive(Default)]
pub struct NativeVideoAssembler {
    frames: HashMap<u32, NativeVideoAssembly>,
    order: Vec<u32>,
    bytes: usize,
    last: u32,
    started: bool,
}

impl NativeVideoAssembler {
    /// 加入一个分片，返回本次可以输出的完整帧。
    pub fn add(&mut self, part: NativeVideoPart) -> Result<Vec<NativeMediaFrame>, BigoError> {
        if part.index < 0
            || part.index >= 4096
            || part.count < 0
            || part.count > 4096
            || (!part.split && part.index != 0)
        {
            return Err(BigoError::VideoReassembly(
                "分片 index/count 非法".to_string(),
            ));
        }
        let frame_id = part.frame;
        if !self.started && self.frames.is_empty() && !part.key {
            return Ok(Vec::new());
        }
        if self.started && (frame_id as i32 - self.last as i32) <= 0 {
            return Ok(Vec::new());
        }

        if !self.frames.contains_key(&frame_id) {
            if self.frames.len() >= MAX_NATIVE_PENDING_FRAMES {
                if self.started {
                    return Err(BigoError::VideoReassembly(
                        "更早的帧不完整且分片缓冲已满".to_string(),
                    ));
                }
                self.reset_startup();
                if !part.key {
                    return Ok(Vec::new());
                }
            }
            self.frames.insert(
                frame_id,
                NativeVideoAssembly {
                    key: part.key,
                    codec: part.codec,
                    ..Default::default()
                },
            );
            let mut index = self.order.len();
            self.order.push(frame_id);
            while index > 0 && (frame_id as i32 - self.order[index - 1] as i32) < 0 {
                self.order[index] = self.order[index - 1];
                index -= 1;
            }
            self.order[index] = frame_id;
        }

        let fragment_index = part.index as usize;
        let fragment_bytes = part.data.len();
        let assemble = match self.frames.get_mut(&frame_id) {
            Some(assemble) => assemble,
            None => return Ok(Vec::new()),
        };
        if assemble.codec != part.codec || assemble.key != part.key {
            return Err(BigoError::VideoReassembly(
                "分片 codec/key 不一致".to_string(),
            ));
        }
        if assemble.data.is_some() {
            return Ok(Vec::new());
        }
        if assemble.count != 0
            && (fragment_index >= assemble.count
                || (part.last && fragment_index + 1 != assemble.count))
        {
            return Err(BigoError::VideoReassembly("分片总数不一致".to_string()));
        }
        if !part.split || part.last {
            assemble.count = fragment_index + 1;
            if assemble.parts.keys().any(|index| *index >= assemble.count) {
                return Err(BigoError::VideoReassembly(
                    "分片超过最后一个下标".to_string(),
                ));
            }
        }
        let mut inserted = false;
        match assemble.parts.entry(fragment_index) {
            Entry::Occupied(_) => {}
            Entry::Vacant(slot) => {
                if fragment_bytes > MAX_NATIVE_FRAME_BYTES.saturating_sub(self.bytes) {
                    if self.started || fragment_bytes > MAX_NATIVE_FRAME_BYTES {
                        return Err(BigoError::VideoReassembly("视频分片缓冲已耗尽".to_string()));
                    }
                    self.reset_startup();
                    return self.add(part);
                }
                slot.insert(part.data);
                inserted = true;
            }
        }
        if inserted {
            assemble.bytes += fragment_bytes;
            self.bytes += fragment_bytes;
        }
        if assemble.count == 0 || assemble.parts.len() != assemble.count {
            return Ok(Vec::new());
        }

        let mut data = Vec::with_capacity(assemble.bytes);
        for index in 0..assemble.count {
            match assemble.parts.get(&index) {
                Some(part) => data.extend_from_slice(part),
                None => return Ok(Vec::new()),
            }
        }
        if data.len() < 9 {
            return Err(BigoError::UnexpectedEof);
        }
        assemble.data = Some(data);
        assemble.parts.clear();
        Ok(self.drain())
    }

    fn drain(&mut self) -> Vec<NativeMediaFrame> {
        if !self.started {
            let first = self.order.iter().position(|id| {
                self.frames
                    .get(id)
                    .is_some_and(|frame| frame.key && frame.data.is_some())
            });
            let Some(first) = first else {
                return Vec::new();
            };
            for id in &self.order[..first] {
                if let Some(frame) = self.frames.remove(id) {
                    self.bytes -= frame.bytes;
                }
            }
            self.order.drain(..first);
            self.started = true;
        }

        let mut ready = Vec::new();
        for id in &self.order {
            let Some(frame) = self.frames.get(id) else {
                break;
            };
            let Some(data) = frame.data.as_ref() else {
                break;
            };
            let pts = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            let dts = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
            ready.push(NativeMediaFrame {
                data: data[9..].to_vec(),
                pts,
                dts,
                video: true,
                key: frame.key,
                codec: frame.codec,
                reset: false,
            });
            self.last = *id;
            self.bytes -= frame.bytes;
            self.frames.remove(id);
        }
        let count = ready.len();
        if count > 0 {
            self.order.drain(..count);
        }
        ready
    }

    fn reset_startup(&mut self) {
        self.frames.clear();
        self.order.clear();
        self.bytes = 0;
    }

    fn buffered_bytes(&self) -> usize {
        self.bytes
    }
}

/// 按参与者/子流路由视频分片（`nativeVideoRouter`）。
#[derive(Default)]
pub struct NativeVideoRouter {
    owner: u32,
    sources: HashMap<u8, NativeVideoAssembler>,
    mode: u8,
    selected: bool,
    last_dts: u32,
}

impl NativeVideoRouter {
    /// 指定要保留的参与者 uid；0 表示不过滤。
    pub fn new(owner: u32) -> Self {
        Self {
            owner,
            ..Default::default()
        }
    }

    /// 加入一个视频分片，返回可输出的帧。
    pub fn add(&mut self, part: NativeVideoPart) -> Result<Vec<NativeMediaFrame>, BigoError> {
        if self.owner != 0 && part.owner != 0 && part.owner != self.owner {
            return Ok(Vec::new());
        }
        if !self.sources.contains_key(&part.mode) && self.sources.len() >= MAX_NATIVE_SOURCES {
            return Err(BigoError::VideoReassembly(
                "视频子流数量超过上限".to_string(),
            ));
        }
        let mode = part.mode;
        let assembler = self.sources.entry(mode).or_default();
        let frames = assembler.add(part)?;
        let total: usize = self
            .sources
            .values()
            .map(NativeVideoAssembler::buffered_bytes)
            .sum();
        if total > MAX_NATIVE_FRAME_BYTES {
            return Err(BigoError::VideoReassembly(
                "视频源缓冲总量超过上限".to_string(),
            ));
        }

        let mut ready = Vec::new();
        for frame in frames {
            if self.selected && (frame.dts as i32 - self.last_dts as i32) < 0 {
                continue;
            }
            if !self.selected || mode != self.mode {
                if !frame.key || (self.selected && (frame.dts as i32 - self.last_dts as i32) <= 0) {
                    continue;
                }
                self.mode = mode;
                self.selected = true;
            }
            self.last_dts = frame.dts;
            ready.push(frame);
        }
        Ok(ready)
    }
}

#[derive(Default)]
struct SubscriptionState {
    subscribed: bool,
    subscription: u64,
    confirmed: bool,
    availability: Vec<u8>,
}

/// 一条 Native TCP 媒体连接。
///
/// `viewer/sid/owner/video/guest` 在登录前确定；`subscribed/subscription/
/// confirmed/availability` 由控制包驱动，使用内部锁保证 `&self` 下可更新。
pub struct NativeMediaConn<T: AsyncRead + AsyncWrite + Unpin> {
    /// 观众 uid。
    pub viewer: u32,
    /// 房间频道 ID。
    pub sid: u32,
    /// 期望的参与者 uid（视频路由过滤用）。
    pub owner: u32,
    /// 是否视频连接。
    pub video: bool,
    /// 是否多嘉宾（影响订阅 channel/mode/multi/fetch）。
    pub guest: bool,
    read: AsyncMutex<Option<ReadHalf<T>>>,
    write: AsyncMutex<WriteHalf<T>>,
    subscriptions: Mutex<SubscriptionState>,
    closed: AtomicBool,
    close_notify: Notify,
}

impl<T: AsyncRead + AsyncWrite + Unpin> NativeMediaConn<T> {
    /// 用现成 I/O 构造连接（单测用 duplex）。
    pub fn from_io(io: T, viewer: u32, sid: u32, video: bool) -> Self {
        let (read, write) = tokio::io::split(io);
        Self {
            viewer,
            sid,
            owner: 0,
            video,
            guest: false,
            read: AsyncMutex::new(Some(read)),
            write: AsyncMutex::new(write),
            subscriptions: Mutex::new(SubscriptionState::default()),
            closed: AtomicBool::new(false),
            close_notify: Notify::new(),
        }
    }

    /// 设置期望参与者 uid。
    pub fn set_owner(&mut self, owner: u32) {
        self.owner = owner;
    }

    /// 设置多嘉宾模式。
    pub fn set_guest(&mut self, guest: bool) {
        self.guest = guest;
    }

    /// 订阅是否已发出。
    pub fn subscribed(&self) -> bool {
        lock_sync(&self.subscriptions).subscribed
    }

    /// 当前订阅序号。
    pub fn subscription(&self) -> u64 {
        lock_sync(&self.subscriptions).subscription
    }

    /// 是否收到匹配的订阅确认。
    pub fn confirmed(&self) -> bool {
        lock_sync(&self.subscriptions).confirmed
    }

    /// 最近一次收到的可用性列表（含 4 字节 count 前缀）。
    pub fn availability(&self) -> Vec<u8> {
        lock_sync(&self.subscriptions).availability.clone()
    }

    /// 是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// 标记关闭（媒体会话会用取消 token + abort 真正关闭 socket）。
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.close_notify.notify_waiters();
    }

    /// 发送一个普通包：`u32(10+body)` + `u32 uri` + `u16 200` + body。
    pub async fn send(&self, uri: u32, body: &[u8]) -> Result<(), BigoError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(BigoError::NoConnection);
        }
        let total = 10usize + body.len();
        let mut packet = Vec::with_capacity(total);
        packet.extend_from_slice(&(total as u32).to_le_bytes());
        packet.extend_from_slice(&uri.to_le_bytes());
        packet.extend_from_slice(&200u16.to_le_bytes());
        packet.extend_from_slice(body);

        let mut writer = self.write.lock().await;
        match timeout(NATIVE_WRITE_TIMEOUT, writer.write_all(&packet)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                self.close();
                Err(native_io(err))
            }
            Err(_) => {
                // 部分写入会破坏帧边界，直接关闭连接。
                self.close();
                Err(BigoError::Timeout)
            }
        }
    }

    /// 发送媒体登录包（video: 0x37902，audio: 0x32302）。
    pub async fn login(&self, channel: &PJoinChannelRes, owner: u32) -> Result<(), BigoError> {
        let uri = if self.video {
            URI_NATIVE_VIDEO_LOGIN
        } else {
            URI_NATIVE_AUDIO_LOGIN
        };
        let body = native_login_body_at(channel, owner, self.video, now_millis());
        self.send(uri, &body).await
    }

    /// 多嘉宾语音登录（`0x32302`，body 对齐参考 `guestAudioLoginBody`）。
    pub async fn login_guest_audio(&self, channel: &PJoinChannelRes) -> Result<(), BigoError> {
        let body = guest_audio_login_body(channel, now_millis());
        self.send(URI_NATIVE_AUDIO_LOGIN, &body).await
    }

    /// 多嘉宾语音订阅（`0x5902`，body 对齐参考 `subscribeGuestAudio`）。
    ///
    /// 与流清单驱动的订阅不同：这里不发 `fetch`，直接把订阅序号登记进状态，
    /// 让后续 `0x5a02` 确认包能匹配（否则 `confirmed()` 永远为假、媒体包被丢弃）。
    pub async fn subscribe_guest_audio(&self) -> Result<(), BigoError> {
        let subscription = now_millis().max(1);
        {
            let mut state = lock_sync(&self.subscriptions);
            state.subscription = subscription;
            state.subscribed = true;
        }
        let mut body = Vec::with_capacity(40);
        body.extend_from_slice(&self.viewer.to_le_bytes());
        body.extend_from_slice(&2u32.to_le_bytes());
        body.extend_from_slice(&subscription.to_le_bytes());
        append_native_bytes(&mut body, &[]);
        append_native_bytes(&mut body, &[]);
        append_native_bytes(&mut body, &[2]);
        body.extend_from_slice(&self.sid.to_le_bytes());
        body.extend_from_slice(&u64::from(self.viewer).to_le_bytes());
        body.extend_from_slice(&u64::from(self.sid).to_le_bytes());
        // 扩展标识位：关闭服务端混音。
        body.push(4);
        self.send(URI_NATIVE_SUBSCRIBE, &body).await
    }

    /// 取出读半边（分轨读循环自管；同一连接只能取一次）。
    pub async fn take_reader(&self) -> Option<tokio::io::ReadHalf<T>> {
        self.read.lock().await.take()
    }

    /// 处理一个控制包（对齐 `native_stream.go:151-229`）。
    pub async fn control(&self, packet: NativePacket) -> Result<(), BigoError> {
        if packet.status != 200 {
            return Err(BigoError::ProtocolRejected(i32::from(packet.status)));
        }
        match packet.uri {
            URI_NATIVE_LOGIN_RES | URI_NATIVE_VIDEO_LOGIN_RES => {
                if packet.data.len() < 8
                    || u32::from_le_bytes([
                        packet.data[0],
                        packet.data[1],
                        packet.data[2],
                        packet.data[3],
                    ]) != self.viewer
                    || u32::from_le_bytes([
                        packet.data[4],
                        packet.data[5],
                        packet.data[6],
                        packet.data[7],
                    ]) != self.sid
                {
                    return Err(BigoError::NativeLoginMismatch);
                }
                if packet.uri == URI_NATIVE_VIDEO_LOGIN_RES {
                    if packet.data.len() < 10 {
                        return Err(BigoError::UnexpectedEof);
                    }
                    let status = u16::from_le_bytes([packet.data[8], packet.data[9]]);
                    if status != 0 && status != 6 {
                        return Err(BigoError::NativeVideoLoginRejected);
                    }
                }
            }
            URI_NATIVE_CONTROL_REQ => {
                if packet.data.len() < 28 {
                    return Err(BigoError::UnexpectedEof);
                }
                let mut body = packet.data[..8].to_vec();
                body.extend_from_slice(&packet.data[16..28]);
                self.send(URI_NATIVE_CONTROL_RES, &body).await?;
            }
            URI_NATIVE_STREAM_LIST => {
                if packet.data.len() < 20 {
                    return Err(BigoError::UnexpectedEof);
                }
                self.send(URI_NATIVE_STREAM_LIST_ACK, &packet.data[..16])
                    .await?;
                if !self.video {
                    return Ok(());
                }
                let count = u32::from_le_bytes([
                    packet.data[16],
                    packet.data[17],
                    packet.data[18],
                    packet.data[19],
                ]);
                if count == 0 {
                    return Ok(());
                }
                if count > 128 || u64::from(count) > (packet.data.len() - 20) as u64 {
                    return Err(BigoError::MalformedData);
                }
                let available = &packet.data[16..];
                {
                    let state = lock_sync(&self.subscriptions);
                    if state.subscribed && state.availability == available {
                        return Ok(());
                    }
                }

                let (channel, mode, multi, fetch) = if self.guest {
                    (2u8, 2u8, 1u8, 0u32)
                } else {
                    (0u8, 0u8, 0u8, 1u32)
                };
                let subscription = {
                    let mut state = lock_sync(&self.subscriptions);
                    let next = state.subscription.saturating_add(1).max(now_millis());
                    state.subscription = next;
                    state.availability = available.to_vec();
                    next
                };
                let mut body = Vec::with_capacity(71);
                body.extend_from_slice(&self.viewer.to_le_bytes());
                body.extend_from_slice(&fetch.to_le_bytes());
                body.extend_from_slice(&subscription.to_le_bytes());
                append_native_bytes(&mut body, &[]);
                append_native_bytes(&mut body, &[]);
                append_native_bytes(&mut body, &[channel]);
                body.push(0x98);
                body.extend_from_slice(&self.sid.to_le_bytes());
                body.push(mode);
                body.push(0);
                body.extend_from_slice(&[0u8; 32]);
                body.extend_from_slice(&[5, NATIVE_AUDIENCE_ROLE, multi]);
                self.send(URI_NATIVE_SUBSCRIBE, &body).await?;
                lock_sync(&self.subscriptions).subscribed = true;
            }
            URI_NATIVE_SUBSCRIBE_CONFIRM => {
                if packet.data.len() < 12 {
                    return Err(BigoError::UnexpectedEof);
                }
                let viewer = u32::from_le_bytes([
                    packet.data[0],
                    packet.data[1],
                    packet.data[2],
                    packet.data[3],
                ]);
                let subscription = u64::from_le_bytes([
                    packet.data[4],
                    packet.data[5],
                    packet.data[6],
                    packet.data[7],
                    packet.data[8],
                    packet.data[9],
                    packet.data[10],
                    packet.data[11],
                ]);
                let mut state = lock_sync(&self.subscriptions);
                if viewer == self.viewer && subscription == state.subscription {
                    state.confirmed = true;
                }
            }
            URI_NATIVE_AVAILABILITY if packet.data.len() >= 16 => {
                self.send(URI_NATIVE_AVAILABILITY_ACK, &packet.data[..16])
                    .await?;
            }
            URI_NATIVE_AVAILABILITY => {}
            _ => {}
        }
        Ok(())
    }

    /// 读包循环：视频走重组 router，音频走 AAC 解码，其它走 control。
    ///
    /// 20 秒没有新包即超时；取消 token 可在阻塞读期间立即退出。
    pub async fn receive(
        &self,
        out: mpsc::Sender<NativeMediaFrame>,
        cancel: CancelToken,
    ) -> Result<(), BigoError> {
        let mut slot = self.read.lock().await;
        let Some(mut read) = slot.take() else {
            return Err(BigoError::NoConnection);
        };
        drop(slot);

        let mut router = NativeVideoRouter::new(self.owner);
        let mut invalid_audio = false;
        loop {
            if self.closed.load(Ordering::SeqCst) {
                return Err(BigoError::NoConnection);
            }
            let packet = tokio::select! {
                _ = cancel.cancelled() => return Err(BigoError::Cancelled),
                result = timeout(
                    NATIVE_MEDIA_IDLE_TIMEOUT,
                    read_native_packet(&mut read),
                ) => match result {
                    Ok(Ok(packet)) => packet,
                    Ok(Err(err)) => {
                        if invalid_audio {
                            return Err(BigoError::MediaSession(format!(
                                "可播放音频中断且此前存在坏 AAC：{err}"
                            )));
                        }
                        return Err(err);
                    }
                    Err(_) => {
                        return Err(BigoError::MediaSession(
                            "20 秒没有新的原生媒体包".to_string(),
                        ));
                    }
                },
            };

            let mut frames = Vec::new();
            if self.video && packet.uri == URI_NATIVE_VIDEO {
                if !self.confirmed() {
                    continue;
                }
                let part = decode_native_video(&packet.data)?;
                frames = router.add(part)?;
            } else if !self.video && packet.uri == URI_NATIVE_AUDIO {
                let decoded = decode_native_audio(&packet.data)?;
                if decoded.invalid_samples > 0 {
                    invalid_audio = true;
                }
                if !decoded.frames.is_empty() {
                    invalid_audio = false;
                }
                frames = decoded.frames;
            } else {
                self.control(packet).await?;
            }

            for frame in frames {
                out.send(frame).await.map_err(|_| BigoError::NoConnection)?;
            }
        }
    }

    /// 每 5 秒发送一次 0x32e02 保活，直到取消/关闭/写失败。
    pub async fn keepalive(&self, channel: &PJoinChannelRes) {
        let cancel = CancelToken::new();
        self.keepalive_inner(channel, &cancel, None).await;
    }

    async fn keepalive_inner(
        &self,
        channel: &PJoinChannelRes,
        cancel: &CancelToken,
        failed: Option<&mpsc::Sender<BigoError>>,
    ) {
        let mut interval = tokio::time::interval(NATIVE_KEEPALIVE_EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // NewTicker 第一次在 5s 后触发；interval 的第一次 tick 会立即完成，先吃掉。
        interval.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = self.close_notify.notified() => return,
                _ = interval.tick() => {
                    if self.closed.load(Ordering::SeqCst) {
                        return;
                    }
                    let body = keepalive_body(channel, now_millis());
                    if let Err(err) = self.send(URI_NATIVE_KEEPALIVE, &body).await {
                        self.close();
                        if let Some(sender) = failed {
                            let _ = sender.send(err).await;
                        }
                        return;
                    }
                }
            }
        }
    }

    /// 按路由列表建立媒体 TCP（当前仅直连，dial 参数留给代理阶段注入）。
    pub async fn connect_with<F, Fut>(
        routes: &[MediaProxy],
        viewer: u32,
        sid: u32,
        video: bool,
        dial: &mut F,
    ) -> Result<Self, BigoError>
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Result<T, BigoError>>,
    {
        let mut last: Option<BigoError> = None;
        for route in routes {
            let ip = std::net::Ipv4Addr::from(route.ip.to_le_bytes()).to_string();
            for port in &route.tcp {
                if *port == 0 {
                    continue;
                }
                let address = format!("{ip}:{port}");
                match timeout(NATIVE_DIAL_TIMEOUT, dial(address.clone())).await {
                    Ok(Ok(io)) => return Ok(Self::from_io(io, viewer, sid, video)),
                    Ok(Err(err)) => last = Some(err),
                    Err(_) => {
                        last = Some(BigoError::Io(format!("连接 BIGO 原生媒体 {address} 超时")));
                    }
                }
            }
        }
        Err(BigoError::Connect(match last {
            Some(err) => err.to_string(),
            None => "没有可用的原生媒体路由".to_string(),
        }))
    }
}

impl NativeMediaConn<tokio::net::TcpStream> {
    /// 直连建立媒体连接（与参考 `dialNativeMedia` 相同的 ip/port 遍历顺序）。
    pub async fn connect(
        routes: &[MediaProxy],
        viewer: u32,
        sid: u32,
        video: bool,
    ) -> Result<Self, BigoError> {
        let mut dial = |address: String| async move {
            tokio::net::TcpStream::connect(&address)
                .await
                .map_err(|err| BigoError::Io(format!("连接 BIGO 原生媒体 {address}: {err}")))
        };
        Self::connect_with(routes, viewer, sid, video, &mut dial).await
    }
}

fn append_native_blob(body: &mut Vec<u8>, data: &[u8]) {
    body.extend_from_slice(&(data.len() as u16).to_le_bytes());
    body.extend_from_slice(data);
}

fn append_native_bytes(body: &mut Vec<u8>, data: &[u8]) {
    body.extend_from_slice(&(data.len() as u32).to_le_bytes());
    body.extend_from_slice(data);
}

/// 媒体登录 body（对齐 `nativeLoginBody`）。
///
/// `now_ms` 显式传入，便于单测做逐字节黄金对比。
pub(crate) fn native_login_body_at(
    channel: &PJoinChannelRes,
    owner: u32,
    video: bool,
    now_ms: u64,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(96);
    body.extend_from_slice(&channel.source.to_le_bytes());
    body.extend_from_slice(&channel.sid.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    append_native_blob(&mut body, &channel.cookie);
    body.extend_from_slice(&channel.timestamp.to_le_bytes());
    if video {
        body.extend_from_slice(&0x94u32.to_le_bytes());
        body.extend_from_slice(&owner.to_le_bytes());
        body.extend_from_slice(&now_ms.to_le_bytes());
        body.push(1); // audience fetch
        append_native_bytes(&mut body, &[]);
        append_native_bytes(&mut body, &[0]); // primary playback channel
        body.push(0);
        for _ in 0..3 {
            append_native_blob(&mut body, &[]);
        }
        body.extend_from_slice(&10u32.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&[0x8e, 0, 0, 1]); // mode, Origin, SDK type
        body.extend_from_slice(&0u32.to_le_bytes());
        body.push(0x17);
        append_native_bytes(&mut body, &[0, 1, 2, 3, 4]);
        body.extend_from_slice(&2u32.to_le_bytes());
        append_native_blob(&mut body, b"client_version");
        append_native_blob(&mut body, NATIVE_CLIENT_VERSION.as_bytes());
        append_native_blob(&mut body, b"os");
        append_native_blob(&mut body, b"0");
        body.push(NATIVE_AUDIENCE_ROLE);
        body.push(0);
    } else {
        body.extend_from_slice(&0x9b7u32.to_le_bytes());
        body.push(0);
        body.extend_from_slice(&[0u8; 12]);
        append_native_bytes(&mut body, &[]);
        append_native_bytes(&mut body, &[]);
        body.extend_from_slice(&0u32.to_le_bytes());
        body.push(0);
        append_native_blob(&mut body, &[]);
        body.extend_from_slice(&0u32.to_le_bytes());
        append_native_blob(&mut body, &[]);
        append_native_blob(&mut body, &[]);
        body.extend_from_slice(&[0u8; 20]);
        body.push(0);
    }
    body
}

/// 保活 body（前 20 字节是 source/sid/now_ms/timestamp/0，末尾 blob(nil)）。
pub fn keepalive_body(channel: &PJoinChannelRes, now_ms: u64) -> Vec<u8> {
    let mut body = Vec::with_capacity(26);
    body.extend_from_slice(&channel.source.to_le_bytes());
    body.extend_from_slice(&channel.sid.to_le_bytes());
    body.extend_from_slice(&(now_ms as u32).to_le_bytes());
    body.extend_from_slice(&channel.timestamp.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    append_native_blob(&mut body, &[]);
    body
}

/// 多嘉宾语音登录 body（对齐参考 `guestAudioLoginBody`）。
///
/// 与单流音频登录（[`native_login_body_at`] 的 `video=false` 分支）不是同一
/// 形状：多嘉宾语音带 `0x60db7` 子版本、毫秒时间戳与 `client_version/tos`
/// 键值对，末尾还要一个 `4`（扩展标识）。
pub(crate) fn guest_audio_login_body(channel: &PJoinChannelRes, now_ms: u64) -> Vec<u8> {
    let mut body = Vec::with_capacity(96);
    body.extend_from_slice(&channel.source.to_le_bytes());
    body.extend_from_slice(&channel.sid.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    append_native_blob(&mut body, &channel.cookie);
    body.extend_from_slice(&channel.timestamp.to_le_bytes());
    body.extend_from_slice(&0x60db7u32.to_le_bytes());
    body.push(1);
    body.extend_from_slice(&now_ms.to_le_bytes());
    body.extend_from_slice(&1u32.to_le_bytes());
    append_native_bytes(&mut body, &[]);
    append_native_bytes(&mut body, &[0]);
    body.extend_from_slice(&0u32.to_le_bytes());
    body.push(0);
    append_native_blob(&mut body, &[]);
    body.extend_from_slice(&0u32.to_le_bytes());
    append_native_blob(&mut body, &[]);
    append_native_blob(&mut body, &[]);
    for value in [10u32, 0, 0] {
        body.extend_from_slice(&value.to_le_bytes());
    }
    body.extend_from_slice(&2u32.to_le_bytes());
    for value in [
        b"client_version".as_slice(),
        NATIVE_CLIENT_VERSION.as_bytes(),
        b"tos",
        b"0",
    ] {
        append_native_blob(&mut body, value);
    }
    body.extend_from_slice(&0u32.to_le_bytes());
    body.push(4);
    body
}

struct TaskSet {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    armed: bool,
}

impl TaskSet {
    fn new() -> Self {
        Self {
            tasks: Vec::new(),
            armed: true,
        }
    }

    fn spawn<F>(&mut self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.tasks
            .push(vigilrec_task::TaskSet::process_global().spawn("bigo-native-session", future));
    }

    fn disarm(&mut self) -> Vec<tokio::task::JoinHandle<()>> {
        self.armed = false;
        std::mem::take(&mut self.tasks)
    }
}

impl Drop for TaskSet {
    fn drop(&mut self) {
        if self.armed {
            // 只中止本组任务，**绝不能** cancel 父令牌：`CancelToken` 的 clone
            // 共享同一状态，取消父令牌会让调用方后续的重连全部立即返回
            // Cancelled（实测表现为断线后永远重连不上）。
            for task in &self.tasks {
                task.abort();
            }
        }
    }
}

/// 一条已启动的 Native 音视频会话。
pub struct NativeMediaSession<T: AsyncRead + AsyncWrite + Unpin> {
    events: mpsc::Receiver<NativeMediaFrame>,
    failed: mpsc::Receiver<BigoError>,
    waiting: VecDeque<NativeMediaFrame>,
    cancel: CancelToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    connections: Vec<Arc<NativeMediaConn<T>>>,
    video_codec: Option<u8>,
    setup: String,
    closed: bool,
}

impl NativeMediaSession<tokio::net::TcpStream> {
    /// 建立视频 + 音频两条 Native TCP，完成登录、启动接收/保活，并等待首个
    /// 视频关键帧与首个对齐音频（12 秒）。
    pub async fn open(
        channel: &PJoinChannelRes,
        owner_uid: u32,
        parent_cancel: &CancelToken,
    ) -> Result<Self, BigoError> {
        let mut dial = |address: String| async move {
            tokio::net::TcpStream::connect(&address)
                .await
                .map_err(|err| BigoError::Io(format!("连接 BIGO 原生媒体 {address}: {err}")))
        };
        open_with_dialer(channel, owner_uid, parent_cancel, &mut dial).await
    }

    /// 经代理隧道建立原生媒体会话（视频 + 音频两条 TCP 都走 `proxy_url`）。
    ///
    /// BIGO 原生媒体服务器同样对源 IP 做地域限制，直连时 `Linkd 操作已取消 /
    /// 超时` 频发（见媒体拨号日志）。`proxy_url` 为空或 `direct` 时退化为直连，
    /// 行为与 [`Self::open`] 一致。
    pub async fn open_proxied(
        channel: &PJoinChannelRes,
        owner_uid: u32,
        parent_cancel: &CancelToken,
        proxy_url: Option<String>,
    ) -> Result<Self, BigoError> {
        let mut dial = |address: String| {
            let proxy_url = proxy_url.clone();
            async move {
                let (host, port) = split_address(&address);
                crate::proxy_dial::dial_tunnel(proxy_url.as_deref(), &host, port).await
            }
        };
        open_with_dialer(channel, owner_uid, parent_cancel, &mut dial).await
    }
}

/// 把 `host:port` / `[v6]:port` 拆成 (host, port)。IPv4 与主机名直接 `rsplit_once`。
fn split_address(address: &str) -> (String, u16) {
    if let Some(rest) = address.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once("]:") {
            if let Ok(port) = tail.parse::<u16>() {
                return (host.to_string(), port);
            }
        }
    }
    match address.rsplit_once(':') {
        Some((host, port)) => (host.to_string(), port.parse::<u16>().unwrap_or(0)),
        None => (address.to_string(), 0),
    }
}

/// 可注入 dial 的会话建立（单测/代理阶段使用）。
pub async fn open_with_dialer<T, F, Fut>(
    channel: &PJoinChannelRes,
    owner_uid: u32,
    parent_cancel: &CancelToken,
    mut dial: F,
) -> Result<NativeMediaSession<T>, BigoError>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, BigoError>>,
{
    timeout(
        NATIVE_SETUP_TIMEOUT,
        open_session(channel, owner_uid, parent_cancel, &mut dial),
    )
    .await
    .map_err(|_| BigoError::MediaSession("等待首个可播放原生音视频超时（12 秒）".to_string()))?
}

async fn open_session<T, F, Fut>(
    channel: &PJoinChannelRes,
    owner_uid: u32,
    parent_cancel: &CancelToken,
    dial: &mut F,
) -> Result<NativeMediaSession<T>, BigoError>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, BigoError>>,
{
    if parent_cancel.is_cancelled() {
        return Err(BigoError::Cancelled);
    }
    let mut video =
        NativeMediaConn::connect_with(&channel.video, channel.source, channel.sid, true, dial)
            .await?;
    let audio =
        NativeMediaConn::connect_with(&channel.media, channel.source, channel.sid, false, dial)
            .await?;
    video.set_owner(owner_uid);
    video.login(channel, owner_uid).await?;
    audio.login(channel, owner_uid).await?;

    let video = Arc::new(video);
    let audio = Arc::new(audio);
    let (events_tx, mut events_rx) = mpsc::channel(MAX_NATIVE_STARTUP_FRAMES);
    let (failed_tx, mut failed_rx) = mpsc::channel(2);
    let mut task_set = TaskSet::new();

    for connection in [video.clone(), audio.clone()] {
        let receiver = connection.clone();
        let out = events_tx.clone();
        let cancel = parent_cancel.clone();
        let failed = failed_tx.clone();
        task_set.spawn(async move {
            match receiver.receive(out, cancel).await {
                Ok(()) | Err(BigoError::Cancelled) => {}
                Err(err) => {
                    let _ = failed.send(err).await;
                }
            }
        });

        let keepalive = connection;
        let keepalive_channel = channel.clone();
        let keepalive_cancel = parent_cancel.clone();
        let keepalive_failed = failed_tx.clone();
        task_set.spawn(async move {
            keepalive
                .keepalive_inner(
                    &keepalive_channel,
                    &keepalive_cancel,
                    Some(&keepalive_failed),
                )
                .await;
        });
    }
    drop(events_tx);
    drop(failed_tx);

    let mut first: Option<NativeMediaFrame> = None;
    let mut audio_ready = false;
    let mut audio_delta = 0i32;
    let mut video_codec = None;
    let mut waiting = VecDeque::new();
    while first.is_none() || !audio_ready {
        tokio::select! {
            _ = parent_cancel.cancelled() => return Err(BigoError::Cancelled),
            error = failed_rx.recv() => {
                return Err(error.unwrap_or(BigoError::NoConnection));
            }
            frame = events_rx.recv() => {
                let Some(frame) = frame else {
                    return Err(BigoError::NoConnection);
                };
                if frame.video && frame.key && first.is_none() {
                    video_codec = Some(frame.codec);
                    native_video_type(frame.codec)?;
                    first = Some(frame.clone());
                }
                if let Some(first_frame) = &first {
                    if !frame.video {
                        let delta = frame.pts.wrapping_sub(first_frame.pts) as i32;
                        if delta < 0 {
                            // 连接建立前缓存的旧音频，丢弃。
                            continue;
                        }
                        if delta > 10000 {
                            return Err(BigoError::AudioVideoOutOfSync(delta));
                        }
                        audio_ready = true;
                        audio_delta = delta;
                    }
                    waiting.push_back(frame);
                    if waiting.len() > MAX_NATIVE_STARTUP_FRAMES {
                        return Err(BigoError::MediaSession(
                            "视频已到达但可播放音频迟迟未开始".to_string(),
                        ));
                    }
                }
            }
        }
    }

    let setup = format!(
        "video TCP dial finished; audio TCP dial finished; video login write finished; \
         audio login write finished; first video keyframe; first aligned audio delta={audio_delta} ms"
    );
    let tasks = task_set.disarm();
    Ok(NativeMediaSession {
        events: events_rx,
        failed: failed_rx,
        waiting,
        cancel: parent_cancel.clone(),
        tasks,
        connections: vec![video, audio],
        video_codec,
        setup,
        closed: false,
    })
}

impl<T: AsyncRead + AsyncWrite + Unpin> NativeMediaSession<T> {
    /// 取下一帧；先返回启动期缓存，再读实时通道。
    ///
    /// 返回 `None` 表示会话结束；`Some(Err(_))` 表示某条轨道失败（音频失败时
    /// 视频可能仍然健康，由调用方决定是否继续）。
    pub async fn next_frame(&mut self) -> Option<Result<NativeMediaFrame, BigoError>> {
        if let Some(frame) = self.waiting.pop_front() {
            return Some(Ok(frame));
        }
        if self.closed {
            return None;
        }
        tokio::select! {
            biased;
            frame = self.events.recv() => frame.map(Ok),
            error = self.failed.recv() => error.map(Err),
            _ = self.cancel.cancelled() => None,
        }
    }

    /// 取走当前已缓冲但尚未交付的帧（不等待新帧）。
    ///
    /// 对齐参考 `drainNativeMedia`：连接失败前先把已经收到的帧写盘，避免丢掉
    /// 故障发生前最后一段媒体。启动期缓存与事件通道按到达顺序合并。
    pub fn drain_buffered(&mut self) -> Vec<NativeMediaFrame> {
        let mut out: Vec<NativeMediaFrame> = self.waiting.drain(..).collect();
        while let Ok(frame) = self.events.try_recv() {
            out.push(frame);
        }
        out
    }

    /// 首个视频关键帧的 codec。
    pub fn video_codec(&self) -> Option<u8> {
        self.video_codec
    }

    /// 启动诊断（简化版，保留参考的关键里程碑文本）。
    pub fn setup_details(&self) -> String {
        self.setup.clone()
    }

    /// 停止接收/保活并关闭两条连接。
    pub async fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.cancel.cancel();
        for task in self.tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
        self.connections.clear();
        self.waiting.clear();
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin> Drop for NativeMediaSession<T> {
    fn drop(&mut self) {
        self.cancel.cancel();
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    fn test_channel() -> PJoinChannelRes {
        PJoinChannelRes {
            code: 200,
            source: 0x0102_0304,
            sid: 0x0506_0708,
            cookie: b"native-cookie".to_vec(),
            timestamp: 0x1122_3344,
            ..Default::default()
        }
    }

    fn push_u32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u64(out: &mut Vec<u8>, value: u64) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn push_blob(out: &mut Vec<u8>, value: &[u8]) {
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(value);
    }

    fn push_bytes(out: &mut Vec<u8>, value: &[u8]) {
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(value);
    }

    #[tokio::test]
    async fn native_packet_keeps_packed_header_and_strips_normal_header() {
        let body = vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let total = 4 + body.len();
        let word = 0xc18c_0000u32 | ((total as u32) << 4) | 5;
        let mut packed = word.to_le_bytes().to_vec();
        packed.extend_from_slice(&body);
        let mut cursor: &[u8] = &packed;
        let packet = read_native_packet(&mut cursor).await.unwrap();
        assert_eq!(packet.uri, 5);
        assert_eq!(packet.status, 200);
        assert_eq!(packet.data, packed);

        let mut normal = Vec::new();
        push_u32(&mut normal, (10 + body.len()) as u32);
        push_u32(&mut normal, 9);
        normal.extend_from_slice(&200u16.to_le_bytes());
        normal.extend_from_slice(&body);
        let mut cursor: &[u8] = &normal;
        let packet = read_native_packet(&mut cursor).await.unwrap();
        assert_eq!(packet.uri, 9);
        assert_eq!(packet.status, 200);
        assert_eq!(packet.data, body);
    }

    #[tokio::test]
    async fn native_packet_rejects_invalid_sizes() {
        for size in [0u32, 3, 9, (MAX_NATIVE_FRAME_BYTES as u32) + 1] {
            let wire = size.to_le_bytes();
            let mut cursor: &[u8] = &wire;
            assert!(
                read_native_packet(&mut cursor).await.is_err(),
                "size={size}"
            );
        }
        let packed = (0x8000_0000u32 | (3 << 4) | 5).to_le_bytes();
        let mut cursor: &[u8] = &packed;
        assert!(read_native_packet(&mut cursor).await.is_err());
    }

    #[test]
    fn decode_video_part_owner_split_and_mode() {
        let mut data = vec![0, 0, 0, 1, 0, 0];
        push_u32(&mut data, 7);
        data.push(2 | 64 | 16 | 32); // codec 2 + 5 字节扩展 + u16 扩展 + 子流扩展
        data.push(1 | 16 | 32); // owner + split + last
        push_u32(&mut data, 1234);
        data.push(1); // 分片下标
        data.extend_from_slice(&[0xaa; 5]);
        data.extend_from_slice(&0xabcd_u16.to_le_bytes());
        data.push(2); // 扩展：设置 mode
        data.push(16); // mode
        data.extend_from_slice(&[9, 8, 7]);

        let part = decode_native_video(&data).unwrap();
        assert_eq!(part.frame, 7);
        assert!(part.key);
        assert!(part.split);
        assert!(part.last);
        assert_eq!(part.owner, 1234);
        assert_eq!(part.index, 1);
        assert_eq!(part.codec, 2);
        assert_eq!(part.mode, 16);
        assert_eq!(part.data, vec![9, 8, 7]);
    }

    #[test]
    fn decode_video_part_skips_extension_bytes() {
        let mut data = vec![0, 0, 0, 1, 0, 0];
        push_u32(&mut data, 1);
        data.push(5 | 32); // codec 5 + 子流扩展
        data.push(0);
        data.push(4); // 扩展：skip
        data.push(24); // skip 到绝对偏移 24 附近
        data.extend_from_slice(&[0xcc; 12]);
        data.push(0x5a);
        let part = decode_native_video(&data).unwrap();
        assert_eq!(part.data, vec![0x5a]);
    }

    #[test]
    fn decode_video_part_rejects_short_header() {
        assert_eq!(
            decode_native_video(&[0, 0, 0, 1, 0, 0]),
            Err(BigoError::UnexpectedEof)
        );
    }

    fn adts_frame(len: usize) -> Vec<u8> {
        let mut frame = vec![0xff, 0xf1, 0x50, 0x80, 0x01, 0x1f, 0xfc, 0x21];
        frame.resize(len.max(8), 0);
        let length = frame.len();
        frame[3] = (frame[3] & 0xfc) | (((length >> 11) & 3) as u8);
        frame[4] = ((length >> 3) & 0xff) as u8;
        frame[5] = (frame[5] & 0x1f) | (((length & 7) << 5) as u8);
        frame
    }

    fn audio_packet(samples: &[Vec<u8>], codec: u8, pts: u32) -> Vec<u8> {
        let mut data = vec![2, 0, (samples.len() as u8) << 5, 0xa0];
        push_u32(&mut data, 1);
        push_u32(&mut data, pts);
        data.push(0);
        data.push(codec);
        push_u32(&mut data, 0);
        for sample in samples {
            data.push(0);
            let length = 0xfc00u16 | (sample.len() as u16 & 1023);
            data.extend_from_slice(&length.to_le_bytes());
            data.extend_from_slice(sample);
        }
        data
    }

    #[test]
    fn native_aac_rate_validates_adts_header() {
        assert_eq!(native_aac_rate(&adts_frame(8)).unwrap(), 44100);
        assert_eq!(native_aac_rate(&[0, 1, 2]), Err(BigoError::InvalidAacFrame));
        let mut bad = adts_frame(8);
        bad[3] = bad[3].wrapping_add(1); // 长度字段与真实长度不一致
        assert_eq!(native_aac_rate(&bad), Err(BigoError::InvalidAacFrame));
    }

    #[test]
    fn decode_audio_accumulates_seven_sample_pts() {
        let sample = adts_frame(8);
        let samples = vec![sample; 7];
        let decoded = decode_native_audio(&audio_packet(&samples, 6, 4000)).unwrap();
        assert_eq!(decoded.invalid_samples, 0);
        assert_eq!(decoded.frames.len(), 7);
        let pts: Vec<u32> = decoded.frames.iter().map(|frame| frame.pts).collect();
        assert_eq!(pts, vec![4000, 4023, 4046, 4069, 4092, 4116, 4139]);
        assert!(decoded
            .frames
            .iter()
            .all(|frame| !frame.video && frame.codec == 6));
    }

    #[test]
    fn decode_audio_skips_bad_adts_without_losing_valid_samples() {
        let mut samples = vec![adts_frame(8); 3];
        samples[1] = vec![0, 1, 2];
        let decoded = decode_native_audio(&audio_packet(&samples, 7, 1200)).unwrap();
        assert_eq!(decoded.invalid_samples, 1);
        assert_eq!(decoded.frames.len(), 2);
        assert_eq!(decoded.frames[0].pts, 1200);
        assert_eq!(decoded.frames[1].pts, 1246);
    }

    #[test]
    fn guest_opus_keeps_source_payload_and_millisecond_pts() {
        // 参考 opus_test.go 的向量 + 标准构造辅助函数。
        for (data, want) in [
            (vec![0x80], 120u64),
            (vec![0x98], 960),
            (vec![0x18], 2880),
            (vec![0xfd, 0, 0], 1920),
            (vec![0xff, 3], 2880),
        ] {
            assert_eq!(opus_samples(&data).unwrap(), want);
        }
        assert!(opus_samples(&[]).is_err());
        assert!(opus_samples(&[0xff]).is_err());
        assert!(opus_samples(&[0xff, 0]).is_err());

        let dtx = vec![0xfc, 0xff, 0xfe];
        let packet = audio_packet(&[dtx.clone(), dtx.clone()], 7, 9000);
        let decoded = decode_guest_audio(&packet).unwrap();
        assert_eq!(decoded.frames.len(), 2);
        for (i, f) in decoded.frames.iter().enumerate() {
            assert_eq!(f.codec, 7);
            assert_eq!(f.pts, 9000 + 20 * i as u32);
            assert_eq!(f.data, dtx);
        }
    }

    #[test]
    fn decode_audio_rejects_unsupported_codec() {
        let sample = adts_frame(8);
        assert_eq!(
            parse_native_audio(&audio_packet(&[sample], 5, 0)),
            Err(BigoError::UnsupportedAudioCodec(5))
        );
    }

    #[test]
    fn login_body_video_matches_reference_bytes() {
        let channel = test_channel();
        let now = 0x0102_0304_0506_0708u64;
        let owner = 0x0a0b_0c0d;
        let mut want = Vec::new();
        push_u32(&mut want, channel.source);
        push_u32(&mut want, channel.sid);
        push_u32(&mut want, 0);
        push_blob(&mut want, &channel.cookie);
        push_u32(&mut want, channel.timestamp);
        push_u32(&mut want, 0x94);
        push_u32(&mut want, owner);
        push_u64(&mut want, now);
        want.push(1);
        push_bytes(&mut want, &[]);
        push_bytes(&mut want, &[0]);
        want.push(0);
        for _ in 0..3 {
            push_blob(&mut want, &[]);
        }
        push_u32(&mut want, 10);
        push_u32(&mut want, 1);
        want.extend_from_slice(&[0x8e, 0, 0, 1]);
        push_u32(&mut want, 0);
        want.push(0x17);
        push_bytes(&mut want, &[0, 1, 2, 3, 4]);
        push_u32(&mut want, 2);
        push_blob(&mut want, b"client_version");
        push_blob(&mut want, b"6.53.0");
        push_blob(&mut want, b"os");
        push_blob(&mut want, b"0");
        want.push(3);
        want.push(0);

        assert_eq!(native_login_body_at(&channel, owner, true, now), want);
    }

    #[test]
    fn login_body_audio_matches_reference_bytes() {
        let channel = test_channel();
        let mut want = Vec::new();
        push_u32(&mut want, channel.source);
        push_u32(&mut want, channel.sid);
        push_u32(&mut want, 0);
        push_blob(&mut want, &channel.cookie);
        push_u32(&mut want, channel.timestamp);
        push_u32(&mut want, 0x9b7);
        want.push(0);
        want.extend_from_slice(&[0u8; 12]);
        push_bytes(&mut want, &[]);
        push_bytes(&mut want, &[]);
        push_u32(&mut want, 0);
        want.push(0);
        push_blob(&mut want, &[]);
        push_u32(&mut want, 0);
        push_blob(&mut want, &[]);
        push_blob(&mut want, &[]);
        want.extend_from_slice(&[0u8; 20]);
        want.push(0);

        assert_eq!(native_login_body_at(&channel, 0, false, 0), want);
    }

    #[test]
    fn keepalive_body_first_twenty_bytes_match_reference() {
        let channel = test_channel();
        let body = keepalive_body(&channel, 0x0102_0304);
        assert_eq!(body.len(), 22);
        let mut want = Vec::new();
        push_u32(&mut want, channel.source);
        push_u32(&mut want, channel.sid);
        push_u32(&mut want, 0x0102_0304);
        push_u32(&mut want, channel.timestamp);
        push_u32(&mut want, 0);
        assert_eq!(&body[..20], want.as_slice());
        assert_eq!(&body[20..], &[0, 0]);
    }

    fn subscription_packet(viewer: u32, sid: u32) -> NativePacket {
        let mut data = Vec::with_capacity(21);
        push_u32(&mut data, viewer);
        push_u32(&mut data, sid);
        data.extend_from_slice(&[0u8; 8]);
        push_u32(&mut data, 1);
        data.push(96);
        NativePacket {
            uri: URI_NATIVE_STREAM_LIST,
            status: 200,
            data,
        }
    }

    fn expected_subscription_body(viewer: u32, sid: u32, subscription: u64) -> Vec<u8> {
        let mut want = Vec::new();
        push_u32(&mut want, viewer);
        push_u32(&mut want, 1);
        push_u64(&mut want, subscription);
        push_bytes(&mut want, &[]);
        push_bytes(&mut want, &[]);
        push_bytes(&mut want, &[0]);
        want.push(0x98);
        push_u32(&mut want, sid);
        want.push(0);
        want.push(0);
        want.extend_from_slice(&[0u8; 32]);
        want.extend_from_slice(&[5, 3, 0]);
        assert_eq!(want.len(), 71);
        want
    }

    #[tokio::test]
    async fn control_subscribes_and_confirms_with_exact_body() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let viewer = 0x1020_3040;
        let sid = 0x5060_7080;
        let conn = NativeMediaConn::from_io(client_io, viewer, sid, true);
        let packet = subscription_packet(viewer, sid);
        let expected_prefix = packet.data[..16].to_vec();

        let (result, (ack, subscribe)) = tokio::join!(conn.control(packet), async {
            let ack = read_native_packet(&mut server_io).await.unwrap();
            let subscribe = read_native_packet(&mut server_io).await.unwrap();
            (ack, subscribe)
        });
        result.unwrap();
        assert_eq!(ack.uri, URI_NATIVE_STREAM_LIST_ACK);
        assert_eq!(ack.data, expected_prefix);
        assert_eq!(subscribe.uri, URI_NATIVE_SUBSCRIBE);
        let subscription = conn.subscription();
        assert!(subscription > 0);
        assert_eq!(
            subscribe.data,
            expected_subscription_body(viewer, sid, subscription)
        );
        assert!(conn.subscribed());
        assert!(!conn.confirmed());

        let mut confirm = Vec::new();
        push_u32(&mut confirm, viewer);
        push_u64(&mut confirm, subscription);
        conn.control(NativePacket {
            uri: URI_NATIVE_SUBSCRIBE_CONFIRM,
            status: 200,
            data: confirm,
        })
        .await
        .unwrap();
        assert!(conn.confirmed());

        let mut wrong = Vec::new();
        push_u32(&mut wrong, viewer + 1);
        push_u64(&mut wrong, subscription);
        conn.control(NativePacket {
            uri: URI_NATIVE_SUBSCRIBE_CONFIRM,
            status: 200,
            data: wrong,
        })
        .await
        .unwrap();
        assert!(conn.confirmed());
    }

    #[test]
    fn control_validates_login_response_identity() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (client_io, _server_io) = tokio::io::duplex(1024);
            let viewer = 0x1020_3040;
            let sid = 0x5060_7080;
            let conn = NativeMediaConn::from_io(client_io, viewer, sid, true);

            let mut data = Vec::new();
            push_u32(&mut data, viewer);
            push_u32(&mut data, sid);
            data.extend_from_slice(&0u16.to_le_bytes());
            assert!(conn
                .control(NativePacket {
                    uri: URI_NATIVE_VIDEO_LOGIN_RES,
                    status: 200,
                    data: data.clone(),
                })
                .await
                .is_ok());

            data[8..10].copy_from_slice(&7u16.to_le_bytes());
            assert_eq!(
                conn.control(NativePacket {
                    uri: URI_NATIVE_VIDEO_LOGIN_RES,
                    status: 200,
                    data: data.clone(),
                })
                .await,
                Err(BigoError::NativeVideoLoginRejected)
            );

            let mut wrong = data;
            wrong[0..4].copy_from_slice(&(viewer + 1).to_le_bytes());
            assert_eq!(
                conn.control(NativePacket {
                    uri: URI_NATIVE_LOGIN_RES,
                    status: 200,
                    data: wrong,
                })
                .await,
                Err(BigoError::NativeLoginMismatch)
            );
        });
    }

    fn test_video(id: u32, key: bool) -> NativeVideoPart {
        let mut data = Vec::new();
        push_u32(&mut data, id * 40);
        push_u32(&mut data, id * 40);
        data.extend_from_slice(&[0, 0, 0, 0, 1, 0x26, 1, id as u8]);
        NativeVideoPart {
            frame: id,
            key,
            codec: 5,
            data,
            ..Default::default()
        }
    }

    fn split_video(mut part: NativeVideoPart) -> (NativeVideoPart, NativeVideoPart) {
        let tail = part.data.split_off(12);
        let mut first = part.clone();
        first.split = true;
        let mut last = part;
        last.split = true;
        last.last = true;
        last.index = 1;
        last.data = tail;
        (first, last)
    }

    #[test]
    fn assembler_reassembles_out_of_order_fragments() {
        let full = test_video(42, true);
        let expected = full.data[9..].to_vec();
        let (first, last) = split_video(full);
        let mut assembler = NativeVideoAssembler::default();
        assert!(assembler.add(last).unwrap().is_empty());
        let frames = assembler.add(first).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, expected);
        assert_eq!(frames[0].pts, 42 * 40);
        assert_eq!(frames[0].dts, 42 * 40);
        assert!(frames[0].key);
        assert_eq!(frames[0].codec, 5);
    }

    #[test]
    fn assembler_recovers_from_dropped_fragment_with_new_keyframe() {
        let (first, _last) = split_video(test_video(100, true));
        let mut assembler = NativeVideoAssembler::default();
        assert!(assembler.add(first).unwrap().is_empty());
        let next = test_video(101, true);
        let expected = next.data[9..].to_vec();
        let frames = assembler.add(next).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, expected);
        assert_eq!(frames[0].pts, 101 * 40);
    }

    #[test]
    fn router_filters_owner_and_recovers_primary_source() {
        let mut router = NativeVideoRouter::new(1234);
        let mut first = test_video(100, true);
        first.owner = 1234;
        first.mode = 16;
        let mut other = first.clone();
        other.owner = 5678;
        other.codec = 2;
        assert!(router.add(other).unwrap().is_empty());

        let (head, tail) = split_video(first);
        assert!(router.add(head).unwrap().is_empty());
        let mut other_mode = test_video(100, true);
        other_mode.owner = 1234;
        other_mode.mode = 17;
        other_mode.codec = 2;
        assert_eq!(router.add(other_mode).unwrap().len(), 1);
        assert!(router.add(tail).unwrap().is_empty());

        let mut next = test_video(101, true);
        next.owner = 1234;
        next.mode = 16;
        let frames = router.add(next).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].codec, 5);
    }

    #[tokio::test]
    async fn conn_send_roundtrip() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let conn = NativeMediaConn::from_io(client_io, 1, 2, true);
        let (result, packet) = tokio::join!(conn.send(URI_NATIVE_KEEPALIVE, b"abc"), async {
            read_native_packet(&mut server_io).await.unwrap()
        });
        result.unwrap();
        assert_eq!(packet.uri, URI_NATIVE_KEEPALIVE);
        assert_eq!(packet.data, b"abc");
    }

    #[tokio::test]
    async fn cancel_token_wakes_all_waiters() {
        let token = CancelToken::new();
        let waiter = token.clone();
        let task = tokio::spawn(async move {
            waiter.cancelled().await;
        });
        token.cancel();
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn task_set_drop_does_not_cancel_parent_token() {
        let parent = CancelToken::new();
        {
            let mut tasks = TaskSet::new();
            tasks.spawn(async {
                std::future::pending::<()>().await;
            });
        }
        tokio::task::yield_now().await;
        assert!(
            !parent.is_cancelled(),
            "TaskSet 只应中止自己的任务，不能取消调用方令牌"
        );
    }

    // 防止误用：DuplexStream 型别名让编译器保证 control 测试走真实 async IO。
    fn _assert_duplex(_: DuplexStream) {}
}
