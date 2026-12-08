//! FLV tag 级解析与拼接（对齐 `docs/2-分层设计/11-媒体面.md` §6.3、
//! `docs/2-分层设计/09-L2.5收流协议适配层.md` §6.2）。
//!
//! 三条铁律：
//! 1. **只写完整 tag**——连接中断时残留的半个 tag 直接丢弃，下游永远停在 tag 边界上；
//! 2. **原样落盘**——tag 头与 data 一个字节都不改（除非是断流续接的时间戳改写），零转封装；
//! 3. **关键帧分段在下一个关键帧处才切**——检测到 SPS/PPS 变化只置标记，
//!    等下一个关键帧到来时才真切，否则会把 GOP 切碎导致播放器花屏。
//!
//! 字节布局（`refs/bililive-go/src/pkg/streamprobe/flv_parser.go:44-118`）：
//! ```text
//! [0..9)   FLV 文件头：'F''L''V' + version(1) + flags(1) + DataOffset(4)
//! [9..13)  PreviousTagSize0（通常为 0）
//! 之后重复： [11 字节 tag 头][data_size 字节 data][4 字节 PreviousTagSize]
//! tag 头 = TagType(1) + DataSize(3) + Timestamp(3) + TimestampExtended(1) + StreamID(3)
//! Timestamp = buf[0]<<16 | buf[1]<<8 | buf[2] | buf[3]<<24   （extended 是最高字节）
//! ```

/// FLV 文件头长度。
pub const FLV_HEADER_SIZE: usize = 9;
/// FLV tag 头长度（不含其后的 data 与 PreviousTagSize）。
pub const TAG_HEADER_SIZE: usize = 11;
/// 每个 tag 之后的 `PreviousTagSize` 字段长度。
pub const PREV_TAG_SIZE_LEN: usize = 4;
/// 默认最小分段间隔（毫秒）：SPS/PPS 变化后至少等这么久才允许切，防止 GOP 被切碎。
pub const DEFAULT_MIN_SEGMENT_INTERVAL_MS: u64 = 10_000;

/// FLV 解析错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FlvError {
    /// 前 3 字节不是 `FLV`。
    #[error("不是 FLV：签名不是 FLV")]
    NotFlv,
    /// `DataOffset` 小于 9。
    #[error("FLV DataOffset 非法：{0}")]
    BadDataOffset(u32),
    /// tag 数据长度超出上限（防止畸形流把内存吃满）。
    #[error("FLV tag 数据长度异常：{0}")]
    BadTagSize(u32),
}

/// 单个 tag 的数据长度上限（8 MiB）。
///
/// tag 头里 DataSize 只有 3 字节（最大 16 MiB - 1），上限必须低于它才可能真正生效；
/// 8 MiB 已远超任何真实视频 tag（4K 关键帧通常 < 1 MiB），超出即为畸形流。
pub const MAX_TAG_DATA_SIZE: u32 = 8 << 20;

/// FLV tag 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagType {
    /// 音频（8）。
    Audio,
    /// 视频（9）。
    Video,
    /// 脚本 / onMetaData（18）。
    Script,
    /// 其它未知类型。
    Other(u8),
}

impl TagType {
    /// 由原始字节构造。
    pub fn from_u8(v: u8) -> Self {
        match v {
            8 => Self::Audio,
            9 => Self::Video,
            18 => Self::Script,
            other => Self::Other(other),
        }
    }

    /// 原始字节。
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Audio => 8,
            Self::Video => 9,
            Self::Script => 18,
            Self::Other(v) => v,
        }
    }
}

/// FLV 文件头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlvHeader {
    /// 版本（线上恒为 1）。
    pub version: u8,
    /// flags：bit0 有视频、bit2 有音频。
    pub flags: u8,
    /// 头部长度（≥9）。
    pub data_offset: u32,
}

impl FlvHeader {
    /// 解析 9 字节文件头。
    pub fn parse(buf: &[u8]) -> Result<Self, FlvError> {
        if buf.len() < FLV_HEADER_SIZE || &buf[..3] != b"FLV" {
            return Err(FlvError::NotFlv);
        }
        let data_offset = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]);
        if data_offset < FLV_HEADER_SIZE as u32 {
            return Err(FlvError::BadDataOffset(data_offset));
        }
        Ok(Self {
            version: buf[3],
            flags: buf[4],
            data_offset,
        })
    }

    /// 是否声明有视频轨。
    pub fn has_video(&self) -> bool {
        self.flags & 0x01 != 0
    }

    /// 是否声明有音频轨。
    pub fn has_audio(&self) -> bool {
        self.flags & 0x04 != 0
    }

    /// 序列化回 9 字节。
    pub fn to_bytes(&self) -> [u8; FLV_HEADER_SIZE] {
        let off = self.data_offset.to_be_bytes();
        [
            b'F',
            b'L',
            b'V',
            self.version,
            self.flags,
            off[0],
            off[1],
            off[2],
            off[3],
        ]
    }
}

/// 一个完整 FLV tag（借用输入缓冲）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlvTag<'a> {
    /// tag 类型。
    pub tag_type: TagType,
    /// 时间戳（毫秒）。
    pub timestamp: u32,
    /// tag 数据（不含 tag 头，不含 PreviousTagSize）。
    pub data: &'a [u8],
    /// 该 tag 在输入缓冲中的起始偏移（指向 11 字节 tag 头）。
    pub offset: usize,
    /// 整个 tag 占用的字节数 = 11 + data.len() + 4。
    pub total_len: usize,
}

impl FlvTag<'_> {
    /// tag 数据长度。
    pub fn data_size(&self) -> u32 {
        self.data.len() as u32
    }
}

/// 从 `offset` 处读一个完整 tag；数据不足时返回 `Ok(None)`（**绝不返回半个 tag**）。
///
/// `offset` 必须指向 11 字节 tag 头的第一个字节。
pub fn next_tag(buf: &[u8], offset: usize) -> Result<Option<FlvTag<'_>>, FlvError> {
    if buf.len() < offset + TAG_HEADER_SIZE + PREV_TAG_SIZE_LEN {
        return Ok(None);
    }
    let h = &buf[offset..offset + TAG_HEADER_SIZE];
    let data_size = u32::from_be_bytes([0, h[1], h[2], h[3]]);
    if data_size > MAX_TAG_DATA_SIZE {
        return Err(FlvError::BadTagSize(data_size));
    }
    let total_len = TAG_HEADER_SIZE + data_size as usize + PREV_TAG_SIZE_LEN;
    if buf.len() < offset + total_len {
        return Ok(None);
    }
    let timestamp = u32::from_be_bytes([h[7], h[4], h[5], h[6]]);
    Ok(Some(FlvTag {
        tag_type: TagType::from_u8(h[0]),
        timestamp,
        data: &buf[offset + TAG_HEADER_SIZE..offset + TAG_HEADER_SIZE + data_size as usize],
        offset,
        total_len,
    }))
}

/// 把 tag 重新序列化进 `out`（tag 头 + data + PreviousTagSize），可改写时间戳。
///
/// `timestamp` 与 `tag.timestamp` 相同时即**逐字节原样**输出（原样落盘路径）。
pub fn write_tag(out: &mut Vec<u8>, tag: &FlvTag<'_>, timestamp: u32) {
    let ts = timestamp.to_be_bytes(); // [b3, b2, b1, b0]
    out.push(tag.tag_type.as_u8());
    let size = tag.data_size().to_be_bytes();
    out.extend_from_slice(&size[1..]);
    out.extend_from_slice(&ts[1..]); // Timestamp 低 3 字节
    out.push(ts[0]); // TimestampExtended 最高字节
    out.extend_from_slice(&[0, 0, 0]); // StreamID
    out.extend_from_slice(tag.data);
    let prev = (TAG_HEADER_SIZE as u32 + tag.data_size()).to_be_bytes();
    out.extend_from_slice(&prev);
}

/// FLV 文件头块的长度：9 字节 `FlvHeader` + 4 字节 `PreviousTagSize0`。
///
/// 直播转推要在**元素边界**切块：晚接入的播放器拿到半个标签时，ffmpeg/ffplay
/// 能启发式重同步，PotPlayer 一类严格的解复用器探测到垃圾字节直接判流损坏。
/// 文件头块必须整块先发，否则播放器连签名都读不到。
pub const FLV_FILE_HEADER_BLOCK: usize = FLV_HEADER_SIZE + PREV_TAG_SIZE_LEN;

/// 标准 FLV 文件头块（9 字节头 + 4 字节 `PreviousTagSize0`）。
///
/// 「自己开新文件」的场景（录制首片）必须先写它：只写 tag 不写文件头，
/// ffprobe/ffmpeg 会直接判 `Invalid data found`，该片永远无法单独播放或合并。
pub fn file_header_block() -> [u8; FLV_FILE_HEADER_BLOCK] {
    let mut out = [0u8; FLV_FILE_HEADER_BLOCK];
    out[..3].copy_from_slice(b"FLV");
    out[3] = 1;
    out[4] = 0x05; // 有音频 + 视频
    out[5..9].copy_from_slice(&(FLV_HEADER_SIZE as u32).to_be_bytes());
    // out[9..13] 保持 0：PreviousTagSize0。
    out
}

/// 下一个完整 FLV 元素的长度；数据不足时返 `None`（**绝不返回半个元素**）。
///
/// `header_done == false` 表示 13 字节文件头块还没切出去，此时恒返
/// `Some(FLV_FILE_HEADER_BLOCK)`——长度与内容无关，凑够 13 字节即可切。
///
/// 与 [`next_tag`] 的差别：`next_tag` 要解析 tag 类型/时间戳，这里只算长度，
/// 用在「把任意字节流的 ffmpeg 输出重新按标签边界切块」这条热路径上。
pub fn element_len(buf: &[u8], header_done: bool) -> Option<usize> {
    if !header_done {
        return Some(FLV_FILE_HEADER_BLOCK);
    }
    if buf.len() < TAG_HEADER_SIZE {
        return None;
    }
    // 标签头第 1..4 字节是 DataSize；元素总长 = 11B 头 + 载荷 + 4B PreviousTagSize
    let data_size = u32::from_be_bytes([0, buf[1], buf[2], buf[3]]) as usize;
    Some(TAG_HEADER_SIZE + data_size + PREV_TAG_SIZE_LEN)
}

/// 一个完整 FLV 元素是否为**视频关键帧标签**（新订阅的播放起点要对齐到它）。
///
/// `preceded_by_header == false` 表示这个元素本身就是文件头块（不是标签）。
///
/// 为什么不能只判 `frame_type == 1`：AVC 的 sequence header 也带
/// `frameType=1`，但它的载荷是 SPS/PPS 而不是画面；从它起播等于让播放器
/// 等下一个 IDR，反而更慢。
pub fn is_video_keyframe_element(elem: &[u8], preceded_by_header: bool) -> bool {
    // 视频标签类型 0x09；最短 = 11B 头 + 2B 载荷 + 4B PreviousTagSize
    if !preceded_by_header || elem.len() < TAG_HEADER_SIZE + 2 + PREV_TAG_SIZE_LEN {
        return false;
    }
    if elem[0] != TagType::Video.as_u8() {
        return false;
    }
    let data = &elem[TAG_HEADER_SIZE..];
    let b0 = data[0];
    if b0 & 0x80 != 0 {
        // Enhanced FLV：高 3 位是 frameType，低 4 位是 packetType。
        // packetType 1 = CodedFrames、2 = CodedFramesX，两者都是裸帧数据；
        // 0 = SequenceStart（序列头，不是画面）。
        let frame_type = (b0 >> 4) & 0x07;
        return frame_type == 1 && matches!(b0 & 0x0F, 1 | 2);
    }
    // 普通 FLV：高 4 位 frameType，1 = keyframe
    if b0 >> 4 != 1 {
        return false;
    }
    match b0 & 0x0F {
        // AVC=7、旧式 HEVC=12：次字节 packetType 1 = NALU 载荷，0 = 序列头
        7 | 12 => data.get(1) == Some(&1),
        // 其它编码没有可靠的 packetType 语义，按 frameType 认
        _ => true,
    }
}

/// 视频编码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    /// H.264（CodecID 7）。
    Avc,
    /// H.265（CodecID 12，非标准 FLV 扩展）。
    Hevc,
    /// Enhanced FLV 的 FourCC。
    Enhanced([u8; 4]),
    /// 其它（Sorenson/VP6 等，本项目不录）。
    Other(u8),
}

/// AVC / HEVC 的 packet type。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvcPacket {
    /// 0：sequence header（SPS/PPS 或 VPS/SPS/PPS）。
    SequenceHeader,
    /// 1：NALU。
    Nalu,
    /// 2：end of sequence。
    EndOfSequence,
    /// 其它。
    Other(u8),
}

/// 视频 tag 解析结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoTagInfo {
    /// 编码。
    pub codec: VideoCodec,
    /// 帧类型（1=关键帧、2=中间帧、3=可丢弃、4=生成的关键帧、5=视频信息/命令帧）。
    pub frame_type: u8,
    /// packet 类型（仅 AVC/HEVC）。
    pub packet: Option<AvcPacket>,
}

impl VideoTagInfo {
    /// 是否关键帧。
    ///
    /// - 普通 FLV：`frameType == 1`；
    /// - sequence header 也算「可起播点」（新分段必须以它开头）；
    /// - Enhanced FLV：`frameType == 1` 或 `frameType == 4`（生成的 keyframe）。
    pub fn is_keyframe(&self) -> bool {
        matches!(self.frame_type, 1 | 4)
    }

    /// 是否 sequence header（SPS/PPS 变化检测的输入）。
    pub fn is_sequence_header(&self) -> bool {
        matches!(self.packet, Some(AvcPacket::SequenceHeader))
    }
}

/// 解析视频 tag 的头两个字节。
///
/// 普通布局：`[frameType(4) | codecId(4)]`，AVC/HEVC 的下一字节是 packet type。
/// Enhanced 布局（`byte0 & 0x80 != 0`）：`[1 | frameType(3) | packetType(4)]`，随后 4 字节 FourCC。
pub fn parse_video_tag(data: &[u8]) -> Option<VideoTagInfo> {
    let b0 = *data.first()?;
    if b0 & 0x80 != 0 {
        // Enhanced FLV
        let frame_type = (b0 >> 4) & 0x07;
        let packet_type = b0 & 0x0F;
        let fourcc: [u8; 4] = data.get(1..5)?.try_into().ok()?;
        // packetType 0 = SequenceStart，3 = CodedFrames
        let packet = match packet_type {
            0 => Some(AvcPacket::SequenceHeader),
            3 => Some(AvcPacket::Nalu),
            other => Some(AvcPacket::Other(other)),
        };
        return Some(VideoTagInfo {
            codec: VideoCodec::Enhanced(fourcc),
            frame_type,
            packet,
        });
    }
    let frame_type = b0 >> 4;
    let codec_id = b0 & 0x0F;
    let (codec, packet) = match codec_id {
        7 => (
            VideoCodec::Avc,
            data.get(1).map(|p| match p {
                0 => AvcPacket::SequenceHeader,
                1 => AvcPacket::Nalu,
                2 => AvcPacket::EndOfSequence,
                other => AvcPacket::Other(*other),
            }),
        ),
        12 => (
            VideoCodec::Hevc,
            data.get(1).map(|p| match p {
                0 => AvcPacket::SequenceHeader,
                1 => AvcPacket::Nalu,
                2 => AvcPacket::EndOfSequence,
                other => AvcPacket::Other(*other),
            }),
        ),
        other => (VideoCodec::Other(other), None),
    };
    Some(VideoTagInfo {
        codec,
        frame_type,
        packet,
    })
}

/// 音频 tag 解析结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioTagInfo {
    /// 编码 ID（10=AAC、2=MP3、13=OPUS 扩展）。
    pub codec_id: u8,
    /// AAC packet type（0=sequence header、1=raw），非 AAC 为 `None`。
    pub aac_packet: Option<u8>,
}

impl AudioTagInfo {
    /// 是否 AAC sequence header（AudioSpecificConfig）。
    pub fn is_sequence_header(&self) -> bool {
        self.codec_id == 10 && self.aac_packet == Some(0)
    }
}

/// 解析音频 tag 的第一个字节（Enhanced 布局里 `soundFormat == 9` 时低 4 位是 packet type）。
pub fn parse_audio_tag(data: &[u8]) -> Option<AudioTagInfo> {
    let b0 = *data.first()?;
    let codec_id = b0 >> 4;
    let aac_packet = if codec_id == 10 {
        data.get(1).copied()
    } else {
        None
    };
    Some(AudioTagInfo {
        codec_id,
        aac_packet,
    })
}

// ---------------------------------------------------------------------------
// 断流续接拼接器
// ---------------------------------------------------------------------------

/// FLV 拼接器：把先后多条上游连接的 FLV 数据拼成一条连续流。
///
/// - 首条连接**逐字节原样**转发（不解析、不改写）；
/// - 之后的连接：丢弃 9 字节文件头与 `PreviousTagSize0`、丢弃 script tag（onMetaData 描述的是
///   新连接自己的时间轴，对已在录制的文件无意义），并把音视频时间戳改写为接在已写内容之后；
/// - 断流期间流逝的真实时长被保留（`offset = last_ts + wall_gap - first_ts`），
///   这样录像时间轴与按墙上时钟记录的内容仍然对得上；
/// - 只输出完整 tag，连接中断时残留字节留在 `pending` 里等待下次（或直接丢弃）。
#[derive(Debug)]
pub struct FlvSplicer {
    header_sent: bool,
    last_ts: i64,
    has_media: bool,
    pending: Vec<u8>,
    /// 是否处于续接连接（需要丢头、改写时间戳）。
    splicing: bool,
    /// 当前连接的文件头是否需要「消费但丢弃」（续接连接）。
    drop_header: bool,
    /// 本连接的偏移是否已确定（需要先看到第一个音视频 tag 的时间戳）。
    offset_known: bool,
    offset: i64,
    /// 改写后的时间戳不得早于它。
    floor: i64,
    /// 被丢弃的 script tag 数。
    dropped_script: u64,
    /// 被改写时间戳的 tag 数。
    rewritten: u64,
}

impl Default for FlvSplicer {
    fn default() -> Self {
        Self::new()
    }
}

impl FlvSplicer {
    /// 新建（首条连接）。
    pub fn new() -> Self {
        Self {
            header_sent: false,
            last_ts: 0,
            has_media: false,
            pending: Vec::new(),
            splicing: false,
            drop_header: false,
            offset_known: true,
            offset: 0,
            floor: 0,
            dropped_script: 0,
            rewritten: 0,
        }
    }

    /// 标记「接下来是一条重连后的新连接」。
    ///
    /// `wall_gap_ms` 是从最后一次写入音视频数据到现在的墙钟间隔，用于保留断流真实时长。
    pub fn begin_reconnect(&mut self, wall_gap_ms: i64) {
        self.splicing = true;
        self.offset_known = false;
        self.offset = 0;
        self.floor = self.last_ts + wall_gap_ms.max(0);
        // 新连接会重新发文件头：需要再吞一次，但这次**不转发**（否则下游看到第二个 FLV 头）
        self.pending.clear();
        self.header_sent = false;
        self.drop_header = true;
    }

    /// 已写入的最大音视频时间戳（毫秒）。
    pub fn last_ts(&self) -> i64 {
        self.last_ts
    }

    /// 是否写过音视频数据。
    pub fn has_media(&self) -> bool {
        self.has_media
    }

    /// 被丢弃的 script tag 数。
    pub fn dropped_script(&self) -> u64 {
        self.dropped_script
    }

    /// 被改写时间戳的 tag 数。
    pub fn rewritten(&self) -> u64 {
        self.rewritten
    }

    /// 当前是否处于续接状态。
    pub fn is_splicing(&self) -> bool {
        self.splicing
    }

    /// 喂入一段字节，返回可立即写盘的字节（可能为空）。
    ///
    /// 首条连接：一旦凑够 9 字节文件头就原样吐出，之后**每个完整 tag 原样吐出**，
    /// 但为了让输出严格停在 tag 边界，首条连接同样按 tag 切分（不解析内容，只按长度切）。
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<u8>, FlvError> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut pos = 0usize;

        if !self.header_sent {
            if self.pending.len() < FLV_HEADER_SIZE + PREV_TAG_SIZE_LEN {
                return Ok(out);
            }
            let header = FlvHeader::parse(&self.pending[..FLV_HEADER_SIZE])?;
            // 头部长度可能大于 9（规范允许扩展区），整段跳过
            let skip = (header.data_offset as usize) + PREV_TAG_SIZE_LEN;
            if self.pending.len() < skip {
                return Ok(out);
            }
            if !self.drop_header {
                out.extend_from_slice(&self.pending[..skip]);
            }
            self.header_sent = true;
            pos = skip;
        }

        loop {
            match next_tag(&self.pending, pos)? {
                None => break,
                Some(tag) => {
                    if self.splicing {
                        match tag.tag_type {
                            TagType::Script => {
                                // 新连接的 onMetaData：丢弃，但它若恰好是首 tag，
                                // 说明后面的第一个音视频 tag 才定偏移，这里不动 offset。
                                self.dropped_script += 1;
                            }
                            TagType::Video | TagType::Audio => {
                                if !self.offset_known {
                                    // offset = floor - first_ts，使新连接第一帧正好接在 floor 上
                                    self.offset = self.floor - tag.timestamp as i64;
                                    self.offset_known = true;
                                }
                                let mut ts = tag.timestamp as i64 + self.offset;
                                if ts < self.floor {
                                    ts = self.floor;
                                }
                                let ts = ts.clamp(0, u32::MAX as i64) as u32;
                                if ts != tag.timestamp {
                                    self.rewritten += 1;
                                }
                                write_tag(&mut out, &tag, ts);
                                self.last_ts = self.last_ts.max(ts as i64);
                                self.has_media = true;
                            }
                            TagType::Other(_) => {
                                // 未知 tag 类型原样透传（不参与时间轴）
                                write_tag(&mut out, &tag, tag.timestamp);
                            }
                        }
                    } else {
                        // 首条连接：逐字节原样（含 PreviousTagSize 链）
                        let end = tag.offset + tag.total_len;
                        out.extend_from_slice(&self.pending[tag.offset..end]);
                        if matches!(tag.tag_type, TagType::Video | TagType::Audio) {
                            self.last_ts = self.last_ts.max(tag.timestamp as i64);
                            self.has_media = true;
                        }
                    }
                    pos = tag.offset + tag.total_len;
                }
            }
        }

        self.pending.drain(..pos);
        Ok(out)
    }

    /// 取出并清空残留（连接结束时调用；不足一个 tag 的尾巴应丢弃）。
    pub fn take_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

// ---------------------------------------------------------------------------
// 关键帧分段
// ---------------------------------------------------------------------------

/// 分段决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDecision {
    /// 照常写入。
    Write,
    /// 先在此 tag **之前**切段，再写入。
    CutBefore,
}

/// FLV 关键帧分段器（09§6.2）。
///
/// 触发规则：检测到**视频 sequence header 内容变化**（SPS/PPS 变了，通常是主播改了分辨率/码率）
/// 时置 `pending_boundary`，但**不立刻切**——要等下一个关键帧到来才切，
/// 且距上次切段不足 [`DEFAULT_MIN_SEGMENT_INTERVAL_MS`] 时不切（防止 GOP 被切碎）。
#[derive(Debug)]
pub struct FlvSegmenter {
    last_video_seq: Option<Vec<u8>>,
    last_audio_seq: Option<Vec<u8>>,
    pending_boundary: bool,
    last_cut_ts: Option<u32>,
    min_interval_ms: u64,
    cuts: u64,
}

impl Default for FlvSegmenter {
    fn default() -> Self {
        Self::new(DEFAULT_MIN_SEGMENT_INTERVAL_MS)
    }
}

impl FlvSegmenter {
    /// 指定最小切段间隔。
    pub fn new(min_interval_ms: u64) -> Self {
        Self {
            last_video_seq: None,
            last_audio_seq: None,
            pending_boundary: false,
            last_cut_ts: None,
            min_interval_ms,
            cuts: 0,
        }
    }

    /// 已切段次数。
    pub fn cuts(&self) -> u64 {
        self.cuts
    }

    /// 是否已挂起一个待切边界。
    pub fn boundary_pending(&self) -> bool {
        self.pending_boundary
    }

    /// 观察一个 tag，返回是否需要在其之前切段。
    pub fn observe(&mut self, tag: &FlvTag<'_>) -> SplitDecision {
        match tag.tag_type {
            TagType::Video => {
                if let Some(info) = parse_video_tag(tag.data) {
                    if info.is_sequence_header() {
                        let payload = tag.data.to_vec();
                        if self
                            .last_video_seq
                            .as_ref()
                            .is_some_and(|prev| *prev != payload)
                        {
                            self.pending_boundary = true;
                        }
                        self.last_video_seq = Some(payload);
                        // sequence header 本身不能作为切点（新段必须以它开头，切在它之前会把
                        // 新 SPS/PPS 留在上一段，导致下一段缺参数集无法解码）
                        return SplitDecision::Write;
                    }
                    if info.is_keyframe()
                        && self.pending_boundary
                        && self.interval_ok(tag.timestamp)
                    {
                        self.pending_boundary = false;
                        self.last_cut_ts = Some(tag.timestamp);
                        self.cuts += 1;
                        return SplitDecision::CutBefore;
                    }
                }
                SplitDecision::Write
            }
            TagType::Audio => {
                if let Some(info) = parse_audio_tag(tag.data) {
                    if info.is_sequence_header() {
                        let payload = tag.data.to_vec();
                        if self
                            .last_audio_seq
                            .as_ref()
                            .is_some_and(|prev| *prev != payload)
                        {
                            self.pending_boundary = true;
                        }
                        self.last_audio_seq = Some(payload);
                    }
                }
                SplitDecision::Write
            }
            _ => SplitDecision::Write,
        }
    }

    /// 距上次切段是否已过最小间隔（首次切段总是允许）。
    fn interval_ok(&self, ts: u32) -> bool {
        match self.last_cut_ts {
            None => true,
            Some(last) => {
                // 时间戳可能回绕/回退，用饱和减法避免误判
                (ts.saturating_sub(last) as u64) >= self.min_interval_ms
            }
        }
    }

    /// 重置（新录制任务）。
    pub fn reset(&mut self) {
        *self = Self::new(self.min_interval_ms);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// 造一个 FLV tag 字节序列。
    fn tag_bytes(tag_type: u8, ts: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let tsb = ts.to_be_bytes();
        out.push(tag_type);
        out.extend_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(&tsb[1..]);
        out.push(tsb[0]);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(data);
        out.extend_from_slice(&((TAG_HEADER_SIZE + data.len()) as u32).to_be_bytes());
        out
    }

    fn flv_header() -> Vec<u8> {
        let mut h = b"FLV".to_vec();
        h.push(1);
        h.push(0x05); // 有音视频
        h.extend_from_slice(&9u32.to_be_bytes());
        h.extend_from_slice(&0u32.to_be_bytes()); // PreviousTagSize0
        h
    }

    fn avc_seq(sps: &[u8]) -> Vec<u8> {
        let mut d = vec![0x17, 0x00, 0x00, 0x00, 0x00];
        d.extend_from_slice(sps);
        d
    }

    fn avc_keyframe(payload: &[u8]) -> Vec<u8> {
        let mut d = vec![0x17, 0x01, 0x00, 0x00, 0x00];
        d.extend_from_slice(payload);
        d
    }

    fn avc_inter(payload: &[u8]) -> Vec<u8> {
        let mut d = vec![0x27, 0x01, 0x00, 0x00, 0x00];
        d.extend_from_slice(payload);
        d
    }

    #[test]
    fn header_parse_and_roundtrip() {
        let h = FlvHeader::parse(&flv_header()[..9]).unwrap();
        assert_eq!(h.version, 1);
        assert!(h.has_video());
        assert!(h.has_audio());
        assert_eq!(h.data_offset, 9);
        assert_eq!(&h.to_bytes()[..], &flv_header()[..9]);
        assert_eq!(FlvHeader::parse(b"NOPE12345"), Err(FlvError::NotFlv));
        let mut bad = flv_header()[..9].to_vec();
        bad[8] = 4; // DataOffset < 9
        assert_eq!(FlvHeader::parse(&bad), Err(FlvError::BadDataOffset(4)));
    }

    #[test]
    fn file_header_block_is_a_valid_playable_header() {
        let b = file_header_block();
        assert_eq!(b.len(), FLV_FILE_HEADER_BLOCK);
        assert_eq!(&b[..3], b"FLV");
        let h = FlvHeader::parse(&b[..9]).unwrap();
        assert!(h.has_video() && h.has_audio(), "标准块声明音视频");
        assert_eq!(h.data_offset, 9);
        assert_eq!(&b[9..], &[0, 0, 0, 0], "PreviousTagSize0 必须为 0");
    }

    #[test]
    fn next_tag_reads_complete_tag_only() {
        let t = tag_bytes(9, 1234, b"payload");
        // 完整
        let got = next_tag(&t, 0).unwrap().unwrap();
        assert_eq!(got.tag_type, TagType::Video);
        assert_eq!(got.timestamp, 1234);
        assert_eq!(got.data, b"payload");
        assert_eq!(got.total_len, t.len());
        // 少 1 字节 → 不完整
        assert!(next_tag(&t[..t.len() - 1], 0).unwrap().is_none());
        // 连头都不够
        assert!(next_tag(&t[..5], 0).unwrap().is_none());
    }

    #[test]
    fn timestamp_uses_extended_high_byte() {
        // ts = 0x01_0203_04 → extended=0x01
        let t = tag_bytes(9, 0x0102_0304, b"x");
        let got = next_tag(&t, 0).unwrap().unwrap();
        assert_eq!(got.timestamp, 0x0102_0304);
    }

    #[test]
    fn oversized_tag_is_rejected() {
        let mut t = tag_bytes(9, 0, b"x");
        // DataSize 是 3 字节，最大 0xFFFFFF；把上限之上的值写进去
        let oversized = MAX_TAG_DATA_SIZE + 1;
        assert!(oversized <= 0xFF_FFFF, "上限必须落在 3 字节可表示范围内");
        let b = oversized.to_be_bytes();
        t[1..4].copy_from_slice(&b[1..]);
        assert_eq!(next_tag(&t, 0), Err(FlvError::BadTagSize(oversized)));
    }

    #[test]
    fn video_tag_classification() {
        let seq = parse_video_tag(&avc_seq(b"avcC")).unwrap();
        assert_eq!(seq.codec, VideoCodec::Avc);
        assert_eq!(seq.frame_type, 1);
        assert!(seq.is_sequence_header());
        assert!(seq.is_keyframe(), "seq header 也算可起播点");

        let key = parse_video_tag(&avc_keyframe(b"nalu")).unwrap();
        assert!(key.is_keyframe());
        assert!(!key.is_sequence_header());

        let inter = parse_video_tag(&avc_inter(b"nalu")).unwrap();
        assert_eq!(inter.frame_type, 2);
        assert!(!inter.is_keyframe());

        // HEVC
        let mut hevc = vec![0x1C, 0x00];
        hevc.extend_from_slice(b"hvcC");
        let info = parse_video_tag(&hevc).unwrap();
        assert_eq!(info.codec, VideoCodec::Hevc);
        assert!(info.is_sequence_header());

        assert!(parse_video_tag(&[]).is_none());
    }

    #[test]
    fn enhanced_flv_fourcc_is_read() {
        // 0x80 | frameType=1 << 4 | packetType=3(CodedFrames)
        let mut d = vec![0x80 | (1 << 4) | 3];
        d.extend_from_slice(b"av01");
        d.extend_from_slice(b"x");
        let info = parse_video_tag(&d).unwrap();
        assert_eq!(info.codec, VideoCodec::Enhanced(*b"av01"));
        assert_eq!(info.frame_type, 1);
        assert!(info.is_keyframe());
    }

    #[test]
    fn audio_tag_sequence_header() {
        let aac_seq = parse_audio_tag(&[0xAF, 0x00, 0x12, 0x10]).unwrap();
        assert_eq!(aac_seq.codec_id, 10);
        assert!(aac_seq.is_sequence_header());
        let aac_raw = parse_audio_tag(&[0xAF, 0x01, 0x21]).unwrap();
        assert!(!aac_raw.is_sequence_header());
        let mp3 = parse_audio_tag(&[0x2F, 0x00]).unwrap();
        assert_eq!(mp3.codec_id, 2);
        assert!(!mp3.is_sequence_header());
    }

    #[test]
    fn splicer_first_connection_is_byte_exact() {
        let mut s = FlvSplicer::new();
        let mut stream = flv_header();
        stream.extend_from_slice(&tag_bytes(9, 100, &avc_seq(b"avcC")));
        stream.extend_from_slice(&tag_bytes(9, 140, &avc_keyframe(b"k1")));
        stream.extend_from_slice(&tag_bytes(8, 145, &[0xAF, 0x01, 0x11]));
        // 分片喂入
        let mut out = Vec::new();
        for chunk in stream.chunks(7) {
            out.extend_from_slice(&s.feed(chunk).unwrap());
        }
        assert_eq!(out, stream, "首条连接必须逐字节一致");
        assert_eq!(s.last_ts(), 145);
        assert!(s.has_media());
        assert!(!s.is_splicing());
    }

    #[test]
    fn splicer_partial_tag_is_held_back() {
        let mut s = FlvSplicer::new();
        let mut stream = flv_header();
        stream.extend_from_slice(&tag_bytes(9, 100, b"abcdef"));
        let split = stream.len() - 3; // 切在 tag 尾部
        let a = s.feed(&stream[..split]).unwrap();
        // 只吐出了文件头（13 字节），半个 tag 必须留在 pending 里
        assert_eq!(a.len(), FLV_HEADER_SIZE + PREV_TAG_SIZE_LEN);
        assert_eq!(a, stream[..a.len()].to_vec());
        let b = s.feed(&stream[split..]).unwrap();
        assert_eq!([a, b].concat(), stream, "补全后必须与输入逐字节一致");
    }

    #[test]
    fn splicer_drops_header_and_script_on_reconnect() {
        let mut s = FlvSplicer::new();
        let mut first = flv_header();
        first.extend_from_slice(&tag_bytes(9, 0, &avc_seq(b"avcC")));
        first.extend_from_slice(&tag_bytes(9, 1000, &avc_keyframe(b"k1")));
        s.feed(&first).unwrap();
        assert_eq!(s.last_ts(), 1000);

        // 断流 500ms 后重连
        s.begin_reconnect(500);
        let mut second = flv_header();
        second.extend_from_slice(&tag_bytes(18, 0, b"onMetaData-new"));
        second.extend_from_slice(&tag_bytes(9, 0, &avc_seq(b"avcC")));
        second.extend_from_slice(&tag_bytes(9, 40, &avc_keyframe(b"k2")));
        let out = s.feed(&second).unwrap();

        // 输出里不得再有文件头
        assert_ne!(&out[..3], b"FLV");
        assert_eq!(s.dropped_script(), 1);
        // 第一个音视频 tag 的 ts=0 应被抬到 floor=1000+500=1500
        let t0 = next_tag(&out, 0).unwrap().unwrap();
        assert_eq!(t0.timestamp, 1500);
        let t1 = next_tag(&out, t0.total_len).unwrap().unwrap();
        assert_eq!(t1.timestamp, 1540, "偏移对后续 tag 一致");
        assert_eq!(s.last_ts(), 1540);
        assert_eq!(s.rewritten(), 2);
    }

    #[test]
    fn splicer_clamps_regressing_timestamps() {
        let mut s = FlvSplicer::new();
        let mut first = flv_header();
        first.extend_from_slice(&tag_bytes(9, 5000, &avc_keyframe(b"k")));
        s.feed(&first).unwrap();
        s.begin_reconnect(0); // floor = 5000
        let mut second = flv_header();
        second.extend_from_slice(&tag_bytes(9, 100, &avc_keyframe(b"k2")));
        second.extend_from_slice(&tag_bytes(9, 50, &avc_inter(b"i"))); // 回退时间戳
        let out = s.feed(&second).unwrap();
        let t0 = next_tag(&out, 0).unwrap().unwrap();
        assert_eq!(t0.timestamp, 5000);
        let t1 = next_tag(&out, t0.total_len).unwrap().unwrap();
        assert_eq!(t1.timestamp, 5000, "回退时间戳被夹到 floor");
    }

    #[test]
    fn splicer_rejects_non_flv() {
        let mut s = FlvSplicer::new();
        assert_eq!(
            s.feed(b"<html>not flv</html>").unwrap_err(),
            FlvError::NotFlv
        );
    }

    #[test]
    fn segmenter_cuts_only_at_keyframe_after_seq_change() {
        let mut seg = FlvSegmenter::new(0); // 间隔 0，便于测切点位置
        let seq1 = tag_bytes(9, 0, &avc_seq(b"avcC-1"));
        let key1 = tag_bytes(9, 0, &avc_keyframe(b"k1"));
        let inter = tag_bytes(9, 40, &avc_inter(b"i1"));
        let seq2 = tag_bytes(9, 80, &avc_seq(b"avcC-2"));
        let inter2 = tag_bytes(9, 120, &avc_inter(b"i2"));
        let key2 = tag_bytes(9, 160, &avc_keyframe(b"k2"));

        let walk = |seg: &mut FlvSegmenter, bytes: &[u8]| {
            let t = next_tag(bytes, 0).unwrap().unwrap();
            seg.observe(&t)
        };

        assert_eq!(
            walk(&mut seg, &seq1),
            SplitDecision::Write,
            "首个 seq header 不切"
        );
        assert_eq!(
            walk(&mut seg, &key1),
            SplitDecision::Write,
            "无挂起边界不切"
        );
        assert_eq!(walk(&mut seg, &inter), SplitDecision::Write);
        assert_eq!(
            walk(&mut seg, &seq2),
            SplitDecision::Write,
            "seq header 本身不能当切点"
        );
        assert!(seg.boundary_pending());
        assert_eq!(
            walk(&mut seg, &inter2),
            SplitDecision::Write,
            "中间帧不能切"
        );
        assert_eq!(
            walk(&mut seg, &key2),
            SplitDecision::CutBefore,
            "关键帧处才切"
        );
        assert!(!seg.boundary_pending());
        assert_eq!(seg.cuts(), 1);
    }

    #[test]
    fn segmenter_respects_min_interval() {
        let mut seg = FlvSegmenter::new(10_000);
        let seq_a = tag_bytes(9, 0, &avc_seq(b"a"));
        let seq_b = tag_bytes(9, 100, &avc_seq(b"b"));
        let seq_c = tag_bytes(9, 200, &avc_seq(b"c"));
        let key_at_0 = tag_bytes(9, 0, &avc_keyframe(b"k0"));
        let key_at_1040 = tag_bytes(9, 1_040, &avc_keyframe(b"k1"));
        let key_at_12s = tag_bytes(9, 12_000, &avc_keyframe(b"k2"));

        let ob = |seg: &mut FlvSegmenter, bytes: &[u8]| {
            let t = next_tag(bytes, 0).unwrap().unwrap();
            seg.observe(&t)
        };

        // 第一次切段（无历史，间隔检查放行）
        ob(&mut seg, &seq_a);
        ob(&mut seg, &key_at_0);
        ob(&mut seg, &seq_b);
        assert_eq!(ob(&mut seg, &key_at_1040), SplitDecision::CutBefore);

        // 第二次：距上次切段仅 1s，小于 10s → 不切，边界挂起
        ob(&mut seg, &seq_c);
        assert_eq!(
            ob(&mut seg, &key_at_1040),
            SplitDecision::Write,
            "间隔不足不切"
        );
        assert!(seg.boundary_pending(), "边界仍挂起");

        // 12s 处已过最小间隔 → 切
        assert_eq!(ob(&mut seg, &key_at_12s), SplitDecision::CutBefore);
    }

    #[test]
    fn segmenter_audio_seq_change_also_triggers() {
        let mut seg = FlvSegmenter::new(0);
        let a1 = tag_bytes(8, 0, &[0xAF, 0x00, 0x12, 0x10]);
        let a2 = tag_bytes(8, 0, &[0xAF, 0x00, 0x12, 0x20]);
        let key = tag_bytes(9, 100, &avc_keyframe(b"k"));
        let t = next_tag(&a1, 0).unwrap().unwrap();
        seg.observe(&t);
        assert!(!seg.boundary_pending());
        let t = next_tag(&a2, 0).unwrap().unwrap();
        seg.observe(&t);
        assert!(seg.boundary_pending(), "AAC sequence header 变化也挂起边界");
        let t = next_tag(&key, 0).unwrap().unwrap();
        assert_eq!(seg.observe(&t), SplitDecision::CutBefore);
    }

    #[test]
    fn segmenter_identical_seq_header_does_not_trigger() {
        let mut seg = FlvSegmenter::new(0);
        let s = tag_bytes(9, 0, &avc_seq(b"same"));
        let t = next_tag(&s, 0).unwrap().unwrap();
        seg.observe(&t);
        let s2 = tag_bytes(9, 40, &avc_seq(b"same"));
        let t2 = next_tag(&s2, 0).unwrap().unwrap();
        seg.observe(&t2);
        assert!(!seg.boundary_pending(), "内容相同不挂边界");
    }

    #[test]
    fn element_len_starts_with_the_file_header_block() {
        assert_eq!(element_len(&[], false), Some(FLV_FILE_HEADER_BLOCK));
        assert_eq!(element_len(b"FLV", false), Some(13));
    }

    #[test]
    fn element_len_needs_a_whole_tag_header() {
        assert_eq!(element_len(&[0u8; 10], true), None, "不足 11 字节头部");
        let mut buf = vec![0u8; TAG_HEADER_SIZE];
        buf[0] = 9;
        buf[3] = 5; // DataSize = 5
        assert_eq!(element_len(&buf, true), Some(11 + 5 + 4));
    }

    #[test]
    fn keyframe_element_rejects_sequence_header() {
        // AVC sequence header：frameType=1、codecId=7、packetType=0
        let mut seq = vec![0u8; 11 + 2 + 4];
        seq[0] = 9;
        seq[11] = 0x17;
        seq[12] = 0x00;
        assert!(!is_video_keyframe_element(&seq, true));

        // AVC NALU 关键帧：packetType=1
        let mut key = seq.clone();
        key[12] = 0x01;
        assert!(is_video_keyframe_element(&key, true));
    }

    #[test]
    fn keyframe_element_needs_the_header_to_be_done() {
        let mut key = vec![0u8; 11 + 2 + 4];
        key[0] = 9;
        key[11] = 0x17;
        key[12] = 0x01;
        assert!(!is_video_keyframe_element(&key, false), "文件头块不是标签");
    }

    #[test]
    fn keyframe_element_ignores_audio_and_inter_frames() {
        let mut audio = vec![0u8; 11 + 2 + 4];
        audio[0] = 8;
        assert!(!is_video_keyframe_element(&audio, true));

        let mut inter = vec![0u8; 11 + 2 + 4];
        inter[0] = 9;
        inter[11] = 0x27; // frameType=2
        inter[12] = 0x01;
        assert!(!is_video_keyframe_element(&inter, true));
    }

    #[test]
    fn keyframe_element_handles_enhanced_flv() {
        let mut coded = vec![0u8; 11 + 6 + 4];
        coded[0] = 9;
        coded[11] = 0x91; // 高位置 1、frameType=1、packetType=1
        assert!(is_video_keyframe_element(&coded, true));

        let mut seq_start = coded.clone();
        seq_start[11] = 0x90; // packetType=0 = SequenceStart
        assert!(!is_video_keyframe_element(&seq_start, true));
    }
}
