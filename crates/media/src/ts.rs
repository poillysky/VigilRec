//! 裸 TS 解析（`11§6.4` / M-4，纯 Rust 兜底路径的解析层）。
//!
//! ## 范围
//!
//! 文档 §6.4 把 TS 分两期：首版用 ffmpeg 兜底（`-c copy`），二期纯 Rust
//! demux（PAT/PMT/PES → H264/AAC）。本模块是**二期解析层**：把 188 字节
//! 定长包切成 `PAT → PMT → PES` 三件事，产出 [`TsProgram`] 与
//! [`TsSample`]，供 `crates/media-ffmpeg` 的封装路径直接喂数据，不再需要
//! 让 ffmpeg 重新解一遍 TS。
//!
//! 只做 demux，**不做解码**——红线 3 要求零转码，我们只要知道「哪个 PID
//! 是 H264、哪个是 AAC、每个 PES 的 pts/dts 是多少」。
//!
//! ## 为什么自己写而不引 `mpeg2ts-reader`
//!
//! 那个 crate 会拖进 `log`、`byteorder`、`serde` 与一整套 `Reader` trait
//! 抽象，而我们需要的是「给定 PID 集合，把字节流切成带时间戳的 PES 负载」
//! 这三十行逻辑。TS 的格式二十年没变过，PAT/PMT 结构不到一百行。
//!
//! ## 三个容易错的地方（都有对应测试）
//!
//! 1. **`adaptation_field` 会吞掉负载**：`adaptation_field_control` 为
//!    `0b10`（仅调整字段）时这一包没有负载，`0b11` 时负载从
//!    `5 + 1 + adaptation_field_length` 开始。按固定偏移 4 读负载会把
//!    调整字段当媒体数据写进文件。
//! 2. **`continuity_counter` 断流**：同一 PID 的计数器不连续说明丢包。
//!    丢掉整包而不是拼接——把两段不相邻的 H264 字节拼起来，解码器会
//!    在拼接点输出绿屏，而丢一包只是少一帧。
//! 3. **PES 的 pts/dts 是 33 位**：跨 5 个字节、每字节最高 3 位是标记位。
//!    直接按 `u64::from_be_bytes` 读会把标记位算进时间戳，表现为
//!    「时间轴每 8 秒跳一次」。

use std::collections::BTreeMap;

/// TS 包长（固定 188）。
pub const TS_PACKET_SIZE: usize = 188;
/// 同步字节。
pub const TS_SYNC_BYTE: u8 = 0x47;
/// PID 位掩码。
pub const PID_MASK: u16 = 0x1FFF;
/// PAT 的固定 PID。
pub const PID_PAT: u16 = 0x0000;
/// 空包的 PID（填充用，必须跳过）。
pub const PID_NULL: u16 = 0x1FFF;

/// 流类型（PMT 的 `stream_type`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamType {
    /// H.264（`0x1B`）。
    H264,
    /// H.265（`0x24`）。
    H265,
    /// AAC（`0x0F` ADTS / `0x11` LATM）。
    Aac,
    /// MP3（`0x03`/`0x04`）。
    Mp3,
    /// Opus（`0x06` + registration descriptor `"Opus"`，如 BIGO 原生分轨）。
    Opus,
    /// 其它（保留原值）。
    Other(u8),
}

impl StreamType {
    /// 从 PMT 字节解析（不含 ES 描述符上下文；`0x06` 是否 Opus 由 `parse_pmt` 判定）。
    pub fn from_u8(v: u8) -> Self {
        match v {
            0x1B => Self::H264,
            0x24 => Self::H265,
            0x0F | 0x11 => Self::Aac,
            0x03 | 0x04 => Self::Mp3,
            other => Self::Other(other),
        }
    }

    /// 原始字节。
    pub fn as_u8(self) -> u8 {
        match self {
            Self::H264 => 0x1B,
            Self::H265 => 0x24,
            Self::Aac => 0x0F,
            Self::Mp3 => 0x03,
            Self::Opus => 0x06,
            Self::Other(v) => v,
        }
    }

    /// 是否视频。
    pub fn is_video(self) -> bool {
        matches!(self, Self::H264 | Self::H265)
    }

    /// 是否音频。
    pub fn is_audio(self) -> bool {
        matches!(self, Self::Aac | Self::Mp3 | Self::Opus)
    }

    /// 字符串形式。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
            Self::Aac => "aac",
            Self::Mp3 => "mp3",
            Self::Opus => "opus",
            Self::Other(_) => "other",
        }
    }
}

/// PMT 里的一个基本流。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementaryStream {
    /// 流类型。
    pub stream_type: StreamType,
    /// 承载它的 PID。
    pub pid: u16,
}

/// 一个节目（PAT 指向的 PMT PID + PMT 里的流表）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TsProgram {
    /// PMT 的 PID。
    pub pmt_pid: u16,
    /// 节目号。
    pub program_number: u16,
    /// 基本流表。
    pub streams: Vec<ElementaryStream>,
}

impl TsProgram {
    /// 视频 PID（取第一个视频流）。
    pub fn video_pid(&self) -> Option<u16> {
        self.streams
            .iter()
            .find(|s| s.stream_type.is_video())
            .map(|s| s.pid)
    }

    /// 音频 PID（取第一个音频流）。
    pub fn audio_pid(&self) -> Option<u16> {
        self.streams
            .iter()
            .find(|s| s.stream_type.is_audio())
            .map(|s| s.pid)
    }

    /// 某 PID 的流类型。
    pub fn stream_of(&self, pid: u16) -> Option<StreamType> {
        self.streams
            .iter()
            .find(|s| s.pid == pid)
            .map(|s| s.stream_type)
    }
}

/// 一个 PES 样本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsSample {
    /// 承载它的 PID。
    pub pid: u16,
    /// 流类型。
    pub stream_type: StreamType,
    /// 显示时间戳（毫秒，`None` = 这个 PES 没带 pts）。
    pub pts_ms: Option<i64>,
    /// 解码时间戳（毫秒，`None` = 没带 dts，按等于 pts 处理）。
    pub dts_ms: Option<i64>,
    /// 是否关键帧（H264/H265 的 IDR 检测：负载里出现 `0x00000001` 后接
    /// NAL 类型 5/19/20）。
    pub keyframe: bool,
    /// 负载（去掉 PES 头）。
    pub payload: Vec<u8>,
}

impl TsSample {
    /// 有效 dts（缺省用 pts）。
    pub fn effective_dts_ms(&self) -> Option<i64> {
        self.dts_ms.or(self.pts_ms)
    }
}

/// TS 解析错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TsError {
    /// 找不到同步字节。
    #[error("在偏移 {offset} 处找不到同步字节 0x47")]
    NoSync {
        /// 尝试的偏移。
        offset: usize,
    },
    /// 数据长度不是 188 的整数倍（尾部残包）。
    #[error("尾部残包 {rest} 字节（不足一个 188 字节包）")]
    TruncatedTail {
        /// 剩余字节数。
        rest: usize,
    },
    /// PAT/PMT 结构损坏。
    #[error("PSI 结构损坏：{0}")]
    BadPsi(String),
    /// `continuity_counter` 断流。
    #[error("PID {pid} 连续性断流（期望 {expected}，实得 {got}）")]
    Discontinuity {
        /// 出问题的 PID。
        pid: u16,
        /// 期望的计数器。
        expected: u8,
        /// 实际的计数器。
        got: u8,
    },
}

impl TsError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoSync { .. } => "media.ts_no_sync",
            Self::TruncatedTail { .. } => "media.ts_truncated",
            Self::BadPsi(_) => "media.ts_bad_psi",
            Self::Discontinuity { .. } => "media.ts_discontinuity",
        }
    }
}

/// 一个 TS 包的头部信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TsHeader {
    /// PID。
    pub pid: u16,
    /// 负载单元起始指示。
    pub payload_unit_start: bool,
    /// 传输错误指示（这一包已损坏，必须丢弃）。
    pub transport_error: bool,
    /// 调整字段控制（`0b01` 仅负载 / `0b10` 仅调整 / `0b11` 两者）。
    pub adaptation_control: u8,
    /// 连续性计数器。
    pub continuity_counter: u8,
}

impl TsHeader {
    /// 是否有负载。
    pub fn has_payload(&self) -> bool {
        self.adaptation_control & 0b01 != 0
    }

    /// 是否有调整字段。
    pub fn has_adaptation(&self) -> bool {
        self.adaptation_control & 0b10 != 0
    }
}

/// 解析一个 188 字节包的头部。
pub fn parse_header(pkt: &[u8]) -> Option<TsHeader> {
    if pkt.len() < 4 || pkt[0] != TS_SYNC_BYTE {
        return None;
    }
    Some(TsHeader {
        pid: ((u16::from(pkt[1]) & 0x1F) << 8) | u16::from(pkt[2]),
        payload_unit_start: pkt[1] & 0x40 != 0,
        transport_error: pkt[1] & 0x80 != 0,
        adaptation_control: (pkt[3] >> 4) & 0b11,
        continuity_counter: pkt[3] & 0x0F,
    })
}

/// 取一个包的负载切片。
///
/// 返回 `None` 表示这一包没有负载（仅调整字段、或有调整字段且其长度
/// 吃满了整包）。**按固定偏移 4 读负载是本模块存在的主要理由之一**：
/// 调整字段会把它前面的字节全占掉。
pub fn payload_of(pkt: &[u8]) -> Option<&[u8]> {
    let h = parse_header(pkt)?;
    if !h.has_payload() {
        return None;
    }
    let mut off = 4usize;
    if h.has_adaptation() {
        let len = usize::from(*pkt.get(off)?);
        off += 1 + len;
        if off >= pkt.len() {
            return None;
        }
    }
    pkt.get(off..)
}

/// 解析 PAT，返回 `(节目号, PMT PID)` 列表。
pub fn parse_pat(payload: &[u8]) -> Result<Vec<(u16, u16)>, TsError> {
    // pointer_field
    let ptr = usize::from(
        *payload
            .first()
            .ok_or_else(|| TsError::BadPsi("PAT 负载为空".to_string()))?,
    );
    let body = payload
        .get(1 + ptr..)
        .ok_or_else(|| TsError::BadPsi("PAT pointer_field 越界".to_string()))?;
    if body.len() < 8 {
        return Err(TsError::BadPsi(format!(
            "PAT 段过短（{} 字节）",
            body.len()
        )));
    }
    if body[0] != 0x00 {
        return Err(TsError::BadPsi(format!(
            "PAT table_id 不是 0x00：{:#04x}",
            body[0]
        )));
    }
    let section_len = ((usize::from(body[1]) & 0x0F) << 8) | usize::from(body[2]);
    if section_len < 9 || body.len() < 3 + section_len - 4 {
        return Err(TsError::BadPsi(format!(
            "PAT section_length 异常：{section_len}"
        )));
    }
    // 跳过 5 字节表头 + 3 字节 CRC 尾部
    let end = (3 + section_len).saturating_sub(4).min(body.len());
    let mut out = Vec::new();
    let mut i = 8usize;
    while i + 4 <= end {
        let program = (u16::from(body[i]) << 8) | u16::from(body[i + 1]);
        let pid = ((u16::from(body[i + 2]) & 0x1F) << 8) | u16::from(body[i + 3]);
        // 节目号 0 是 NIT，不是真节目。
        if program != 0 {
            out.push((program, pid));
        }
        i += 4;
    }
    Ok(out)
}

/// 解析 PMT，返回节目描述。
pub fn parse_pmt(payload: &[u8], pmt_pid: u16) -> Result<TsProgram, TsError> {
    let ptr = usize::from(
        *payload
            .first()
            .ok_or_else(|| TsError::BadPsi("PMT 负载为空".to_string()))?,
    );
    let body = payload
        .get(1 + ptr..)
        .ok_or_else(|| TsError::BadPsi("PMT pointer_field 越界".to_string()))?;
    if body.len() < 12 {
        return Err(TsError::BadPsi(format!(
            "PMT 段过短（{} 字节）",
            body.len()
        )));
    }
    if body[0] != 0x02 {
        return Err(TsError::BadPsi(format!(
            "PMT table_id 不是 0x02：{:#04x}",
            body[0]
        )));
    }
    let section_len = ((usize::from(body[1]) & 0x0F) << 8) | usize::from(body[2]);
    let end = (3 + section_len).saturating_sub(4).min(body.len());
    let program_number = (u16::from(body[3]) << 8) | u16::from(body[4]);
    let program_info_len = ((usize::from(body[10]) & 0x0F) << 8) | usize::from(body[11]);
    let mut i = 12 + program_info_len;
    let mut streams = Vec::new();
    while i + 5 <= end {
        let mut stream_type = StreamType::from_u8(body[i]);
        let pid = ((u16::from(body[i + 1]) & 0x1F) << 8) | u16::from(body[i + 2]);
        let es_info_len = ((usize::from(body[i + 3]) & 0x0F) << 8) | usize::from(body[i + 4]);
        if stream_type == StreamType::Other(0x06) {
            let desc_end = (i + 5 + es_info_len).min(body.len());
            if es_info_has_opus_registration(&body[i + 5..desc_end]) {
                stream_type = StreamType::Opus;
            }
        }
        streams.push(ElementaryStream { stream_type, pid });
        i += 5 + es_info_len;
    }
    Ok(TsProgram {
        pmt_pid,
        program_number,
        streams,
    })
}

/// ES 描述符循环里是否有标准 registration descriptor（tag 0x05、4 字节 `"Opus"`）。
fn es_info_has_opus_registration(mut info: &[u8]) -> bool {
    while info.len() >= 2 {
        let tag = info[0];
        let len = usize::from(info[1]);
        if info.len() < 2 + len {
            return false;
        }
        if tag == 0x05 && len >= 4 && &info[2..6] == b"Opus" {
            return true;
        }
        info = &info[2 + len..];
    }
    false
}

/// 解析 PES 头，返回 `(pts_ms, dts_ms, payload)`。
///
/// `None` 表示这不是一个合法的 PES（或以 `0x0F` 结尾的私有流）。
pub fn parse_pes(data: &[u8]) -> Option<(Option<i64>, Option<i64>, &[u8])> {
    if data.len() < 9 || data[0] != 0 || data[1] != 0 || data[2] != 1 {
        return None;
    }
    let stream_id = data[3];
    // 无可选头的流（padding、private_stream_2 等）没有 pts。
    if matches!(
        stream_id,
        0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xF2 | 0xF8 | 0xFF
    ) {
        return Some((None, None, &data[6..]));
    }
    // 布局（ISO/IEC 13818-1 §2.4.3.7）：
    // 0-2 起始码、3 stream_id、4-5 PES_packet_length、
    // 6 `'10'`+scrambling+priority+…、7 PTS_DTS_flags+…、
    // 8 PES_header_data_length、9 起是可选头（PTS 在前、DTS 在后）。
    let flags = data[7];
    let header_len = usize::from(data[8]);
    let body_start = 9 + header_len;
    if data.len() < body_start {
        return None;
    }
    let mut pts = None;
    let mut dts = None;
    if flags & 0x80 != 0 && header_len >= 5 {
        pts = read_ts(&data[9..14]);
    }
    if flags & 0x40 != 0 && header_len >= 10 {
        dts = read_ts(&data[14..19]);
    }
    Some((pts, dts, &data[body_start..]))
}

/// 读 33 位时间戳（5 字节，每字节最高 3 位是标记位）。
fn read_ts(b: &[u8]) -> Option<i64> {
    if b.len() < 5 {
        return None;
    }
    let v = (u64::from(b[0] & 0x0E) << 29)
        | (u64::from(b[1]) << 22)
        | (u64::from(b[2] & 0xFE) << 14)
        | (u64::from(b[3]) << 7)
        | (u64::from(b[4]) >> 1);
    // 90 kHz → 毫秒
    Some(i64::try_from(v / 90).unwrap_or(i64::MAX))
}

/// 检测 Annex-B 负载里是否有关键帧。
///
/// 判据：`0x00000001`（或 `0x000001`）起始码之后的 NAL 头低 5 位是
/// **5（IDR）/ 19（IDR_W_RADL）/ 20（IDR_N_LP）**。H265 的 NAL 头是
/// 两字节，类型在 `(b0 >> 1) & 0x3F`。
pub fn contains_keyframe(payload: &[u8], stream_type: StreamType) -> bool {
    let mut i = 0usize;
    while i + 4 <= payload.len() {
        if payload[i] == 0 && payload[i + 1] == 0 {
            let (start, hdr) = if payload[i + 2] == 1 {
                (i + 3, i + 3)
            } else if payload[i + 2] == 0 && payload[i + 3] == 1 {
                (i + 4, i + 4)
            } else {
                i += 1;
                continue;
            };
            match stream_type {
                StreamType::H264 => {
                    if let Some(&b) = payload.get(hdr) {
                        let nal = b & 0x1F;
                        if nal == 5 {
                            return true;
                        }
                    }
                }
                StreamType::H265 => {
                    if let Some(&b) = payload.get(hdr) {
                        let nal = (b >> 1) & 0x3F;
                        if matches!(nal, 16..=21) {
                            return true;
                        }
                    }
                }
                _ => {}
            }
            i = start;
            continue;
        }
        i += 1;
    }
    false
}

/// 增量 TS 解析器：喂字节，吐样本。
///
/// ## 为什么是「增量」而不是「一次性解析整个文件」
///
/// 裸 TS 是**长连接**（`StreamProtocol::NativeTs`），没有文件边界。
/// 一个 24 小时的流不可能先收完再解析。所以这里维护
/// 「半包缓冲 + 各 PID 的 PES 累积 + 连续性计数」，每次 `feed` 返回
/// 本次能完整解出的样本。
#[derive(Debug)]
pub struct TsDemuxer {
    buf: Vec<u8>,
    program: Option<TsProgram>,
    pes: BTreeMap<u16, Vec<u8>>,
    counters: BTreeMap<u16, u8>,
    samples: u64,
    discontinuities: u64,
}

impl Default for TsDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl TsDemuxer {
    /// 新建。
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(TS_PACKET_SIZE * 8),
            program: None,
            pes: BTreeMap::new(),
            counters: BTreeMap::new(),
            samples: 0,
            discontinuities: 0,
        }
    }

    /// 已解出的节目信息（未收到 PAT/PMT 前是 `None`）。
    pub fn program(&self) -> Option<&TsProgram> {
        self.program.as_ref()
    }

    /// 累计样本数。
    pub fn samples(&self) -> u64 {
        self.samples
    }

    /// 累计连续性断流次数。
    pub fn discontinuities(&self) -> u64 {
        self.discontinuities
    }

    /// 缓冲里尚未组成整包的字节数。
    pub fn pending_bytes(&self) -> usize {
        self.buf.len()
    }

    /// 喂入字节，返回本次解出的样本。
    ///
    /// **不解出样本不等于出错**：TS 的 PES 长度可变，一个样本可能跨几十个包。
    pub fn feed(&mut self, data: &[u8]) -> Vec<TsSample> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        let mut off = 0usize;
        while off + TS_PACKET_SIZE <= self.buf.len() {
            let pkt = &self.buf[off..off + TS_PACKET_SIZE];
            if pkt[0] != TS_SYNC_BYTE {
                // 失步：向前找下一个同步字节，丢掉前面所有字节。
                match self.buf[off..].iter().position(|&b| b == TS_SYNC_BYTE) {
                    Some(pos) if pos > 0 => {
                        off += pos;
                        continue;
                    }
                    _ => break,
                }
            }
            self.handle_packet(off, &mut out);
            off += TS_PACKET_SIZE;
        }
        self.buf.drain(..off);
        out
    }

    fn handle_packet(&mut self, off: usize, out: &mut Vec<TsSample>) {
        // 先拷出这一包的头部与负载：后面要可变借用 self（累积 PES、
        // 记账断流），持有 `&self.buf` 的切片会让借用检查器拒绝。
        let pkt: Vec<u8> = self.buf[off..off + TS_PACKET_SIZE].to_vec();
        let pkt: &[u8] = &pkt;
        let Some(h) = parse_header(pkt) else {
            return;
        };
        if h.transport_error || h.pid == PID_NULL {
            return;
        }
        // 连续性检查：调整字段里的 `discontinuity_indicator` 置位时计数器
        // 允许跳变（这是编码器主动告知的「时间轴断点」，不是丢包）。
        let expected = self.counters.get(&h.pid).map(|c| (c + 1) & 0x0F);
        if let Some(exp) = expected {
            if h.continuity_counter != exp && !self.has_discontinuity_indicator(pkt) {
                self.discontinuities += 1;
                // 丢整包：把不相邻的字节拼起来会让解码器输出绿屏。
                self.pes.remove(&h.pid);
            }
        }
        self.counters.insert(h.pid, h.continuity_counter);

        let Some(payload) = payload_of(pkt) else {
            return;
        };

        if h.pid == PID_PAT {
            if let Ok(entries) = parse_pat(payload) {
                if let Some((prog, pmt_pid)) = entries.first().copied() {
                    let streams = self.program.as_ref().map(|p| p.streams.clone());
                    self.program = Some(TsProgram {
                        pmt_pid,
                        program_number: prog,
                        streams: streams.unwrap_or_default(),
                    });
                }
            }
            return;
        }

        if let Some(pmt_pid) = self.program.as_ref().map(|p| p.pmt_pid) {
            if h.pid == pmt_pid {
                if let Ok(prog) = parse_pmt(payload, pmt_pid) {
                    self.program = Some(prog);
                }
                return;
            }
        }

        let Some(stream_type) = self.program.as_ref().and_then(|p| p.stream_of(h.pid)) else {
            return;
        };

        if h.payload_unit_start {
            // 上一个 PES 到此为止，先把它交出去。
            if let Some(prev) = self.pes.remove(&h.pid) {
                if let Some(s) = self.finish_pes(h.pid, stream_type, &prev) {
                    out.push(s);
                }
            }
            self.pes.insert(h.pid, payload.to_vec());
        } else if let Some(buf) = self.pes.get_mut(&h.pid) {
            buf.extend_from_slice(payload);
        }
    }

    fn has_discontinuity_indicator(&self, pkt: &[u8]) -> bool {
        let h = match parse_header(pkt) {
            Some(h) => h,
            None => return false,
        };
        if !h.has_adaptation() || pkt.len() < 6 {
            return false;
        }
        // adaptation_field_length 为 0 时没有 flags 字节。
        if pkt[4] == 0 {
            return false;
        }
        pkt[5] & 0x80 != 0
    }

    fn finish_pes(&mut self, pid: u16, stream_type: StreamType, data: &[u8]) -> Option<TsSample> {
        let (pts, dts, payload) = parse_pes(data)?;
        self.samples += 1;
        Some(TsSample {
            pid,
            stream_type,
            pts_ms: pts,
            dts_ms: dts,
            keyframe: contains_keyframe(payload, stream_type),
            payload: payload.to_vec(),
        })
    }

    /// 冲刷缓冲里最后一个 PES（流结束时调用）。
    pub fn flush(&mut self) -> Vec<TsSample> {
        let mut out = Vec::new();
        let pending: Vec<(u16, Vec<u8>)> = self.pes.iter().map(|(k, v)| (*k, v.clone())).collect();
        for (pid, data) in pending {
            if let Some(st) = self.program.as_ref().and_then(|p| p.stream_of(pid)) {
                if let Some(s) = self.finish_pes(pid, st, &data) {
                    out.push(s);
                }
            }
        }
        self.pes.clear();
        out
    }
}

/// 把一个包列表按 PID 分组（诊断用）。
pub fn group_by_pid(samples: &[TsSample]) -> BTreeMap<u16, usize> {
    let mut out = BTreeMap::new();
    for s in samples {
        *out.entry(s.pid).or_insert(0) += 1;
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// 造一个 TS 包（带可选调整字段填充）。
    fn packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![TS_SYNC_BYTE];
        let mut b1 = ((pid >> 8) as u8) & 0x1F;
        if pusi {
            b1 |= 0x40;
        }
        p.push(b1);
        p.push((pid & 0xFF) as u8);
        let room = TS_PACKET_SIZE - 4;
        if payload.len() < room {
            // 需要调整字段填充
            let pad = room - payload.len() - 1;
            p.push(0b0011_0000 | cc);
            p.push(pad as u8);
            if pad > 0 {
                p.push(0x00); // flags
                p.extend(std::iter::repeat_n(0xFF, pad - 1));
            }
            p.extend_from_slice(payload);
        } else {
            p.push(0b0001_0000 | cc);
            p.extend_from_slice(&payload[..room]);
        }
        assert_eq!(p.len(), TS_PACKET_SIZE);
        p
    }

    fn pat_payload(program: u16, pmt_pid: u16) -> Vec<u8> {
        let mut s = vec![0x00]; // pointer_field
        s.push(0x00); // table_id
        s.push(0xB0);
        s.push(0x0D); // section_length = 13
        s.extend_from_slice(&[0x00, 0x01]); // transport_stream_id
        s.push(0xC1); // version/current
        s.push(0x00); // section_number
        s.push(0x00); // last_section_number
        s.extend_from_slice(&program.to_be_bytes());
        s.push(0xE0 | ((pmt_pid >> 8) as u8 & 0x1F));
        s.push((pmt_pid & 0xFF) as u8);
        s.extend_from_slice(&[0, 0, 0, 0]); // CRC32
        s
    }

    fn pmt_payload(program: u16, streams: &[(u8, u16)]) -> Vec<u8> {
        let mut body = vec![0x02]; // table_id
        let section_len = 9 + streams.len() * 5 + 4;
        body.push(0xB0 | ((section_len >> 8) as u8 & 0x0F));
        body.push((section_len & 0xFF) as u8);
        body.extend_from_slice(&program.to_be_bytes());
        body.push(0xC1);
        body.push(0x00);
        body.push(0x00);
        body.push(0xE0 | ((streams[0].1 >> 8) as u8 & 0x1F));
        body.push((streams[0].1 & 0xFF) as u8);
        body.push(0xF0);
        body.push(0x00); // program_info_length = 0
        for (st, pid) in streams {
            body.push(*st);
            body.push(0xE0 | ((pid >> 8) as u8 & 0x1F));
            body.push((pid & 0xFF) as u8);
            body.push(0xF0);
            body.push(0x00);
        }
        body.extend_from_slice(&[0, 0, 0, 0]);
        let mut s = vec![0x00];
        s.extend(body);
        s
    }

    fn pes_payload(pts_90k: u64, dts_90k: Option<u64>, body: &[u8]) -> Vec<u8> {
        let mut p = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00];
        // index 6：`'10'` + scrambling/priority/… 全 0
        p.push(0x80);
        // index 7：PTS_DTS_flags
        let has_dts = dts_90k.is_some();
        p.push(if has_dts { 0xC0 } else { 0x80 });
        // index 8：PES_header_data_length
        p.push(if has_dts { 10 } else { 5 });
        p.extend_from_slice(&encode_ts(pts_90k, 0b0011));
        if let Some(d) = dts_90k {
            p.extend_from_slice(&encode_ts(d, 0b0001));
        }
        p.extend_from_slice(body);
        p
    }

    fn encode_ts(v: u64, prefix: u8) -> [u8; 5] {
        [
            (prefix << 4) | (((v >> 29) as u8) & 0x0E) | 0x01,
            ((v >> 22) & 0xFF) as u8,
            (((v >> 14) as u8) & 0xFE) | 0x01,
            ((v >> 7) & 0xFF) as u8,
            (((v << 1) as u8) & 0xFE) | 0x01,
        ]
    }

    #[test]
    fn header_fields_are_extracted() {
        let p = packet(0x0100, true, 5, &[0; 10]);
        let h = parse_header(&p).unwrap();
        assert_eq!(h.pid, 0x0100);
        assert!(h.payload_unit_start);
        assert!(!h.transport_error);
        assert_eq!(h.continuity_counter, 5);
        assert!(h.has_payload());
    }

    #[test]
    fn bad_sync_byte_is_rejected() {
        let mut p = packet(0x100, false, 0, &[0; 10]);
        p[0] = 0x00;
        assert!(parse_header(&p).is_none());
    }

    #[test]
    fn payload_offset_skips_adaptation_field() {
        // 带 20 字节调整字段填充的包，负载必须从正确偏移开始。
        let body = b"HELLO";
        let p = packet(0x100, true, 0, body);
        let got = payload_of(&p).unwrap();
        assert!(got.starts_with(body), "负载起点错了：{got:?}");
    }

    #[test]
    fn adaptation_only_packet_has_no_payload() {
        let mut p = vec![TS_SYNC_BYTE, 0x01, 0x00];
        p.push(0b0010_0000); // 仅调整字段
        p.push((TS_PACKET_SIZE - 5) as u8);
        p.extend(std::iter::repeat_n(0xFF, TS_PACKET_SIZE - 5));
        assert!(payload_of(&p).is_none());
    }

    #[test]
    fn pat_parsing_skips_nit() {
        let mut s = vec![0x00, 0x00, 0xB0, 0x11];
        s.extend_from_slice(&[0x00, 0x01, 0xC1, 0x00, 0x00]);
        // 节目 0 = NIT
        s.extend_from_slice(&[0x00, 0x00, 0xE0, 0x10]);
        // 节目 1 → PMT PID 0x1000
        s.extend_from_slice(&[0x00, 0x01, 0xE0 | 0x10, 0x00]);
        s.extend_from_slice(&[0, 0, 0, 0]);
        let got = parse_pat(&s).unwrap();
        assert_eq!(got, vec![(1, 0x1000)]);
    }

    #[test]
    fn pmt_parsing_lists_streams() {
        let s = pmt_payload(1, &[(0x1B, 0x100), (0x0F, 0x101)]);
        let prog = parse_pmt(&s, 0x1000).unwrap();
        assert_eq!(prog.program_number, 1);
        assert_eq!(prog.video_pid(), Some(0x100));
        assert_eq!(prog.audio_pid(), Some(0x101));
        assert_eq!(prog.stream_of(0x100), Some(StreamType::H264));
    }

    #[test]
    fn pes_timestamps_are_33_bit() {
        // 90000 * 2 = 2 秒
        let p = pes_payload(180_000, None, b"abc");
        let (pts, dts, body) = parse_pes(&p).unwrap();
        assert_eq!(pts, Some(2000));
        assert!(dts.is_none());
        assert_eq!(body, b"abc");
    }

    #[test]
    fn pes_with_dts_reports_both() {
        let p = pes_payload(180_000, Some(174_000), b"xyz");
        let (pts, dts, _) = parse_pes(&p).unwrap();
        assert_eq!(pts, Some(2000));
        assert_eq!(dts, Some(174_000 / 90));
    }

    #[test]
    fn idr_detection_finds_h264_keyframe() {
        let mut body = vec![0, 0, 0, 1, 0x65]; // NAL 5 = IDR
        body.extend_from_slice(&[0x88; 10]);
        assert!(contains_keyframe(&body, StreamType::H264));
        let mut non_idr = vec![0, 0, 0, 1, 0x41]; // NAL 1 = 非 IDR
        non_idr.extend_from_slice(&[0x88; 10]);
        assert!(!contains_keyframe(&non_idr, StreamType::H264));
    }

    #[test]
    fn idr_detection_handles_three_byte_start_code() {
        let body = [0u8, 0, 1, 0x65, 0x88];
        assert!(contains_keyframe(&body, StreamType::H264));
    }

    #[test]
    fn demuxer_builds_program_then_samples() {
        let mut d = TsDemuxer::new();
        let mut stream = Vec::new();
        stream.extend(packet(PID_PAT, true, 0, &pat_payload(1, 0x1000)));
        stream.extend(packet(0x1000, true, 0, &pmt_payload(1, &[(0x1B, 0x100)])));
        stream.extend(packet(0x100, true, 0, &pes_payload(0, None, b"first")));
        stream.extend(packet(
            0x100,
            true,
            1,
            &pes_payload(90_000, None, b"second"),
        ));
        let got = d.feed(&stream);
        // 第一个 PES 要等第二个的 PUSI 到来才交出。
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].pts_ms, Some(0));
        assert_eq!(got[0].payload, b"first");
        let rest = d.flush();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].pts_ms, Some(1000));
        assert_eq!(d.samples(), 2);
        assert_eq!(d.discontinuities(), 0);
    }

    #[test]
    fn partial_packet_stays_buffered() {
        let mut d = TsDemuxer::new();
        let p = packet(0x100, true, 0, &[0; 10]);
        let got = d.feed(&p[..100]);
        assert!(got.is_empty());
        assert_eq!(d.pending_bytes(), 100);
        d.feed(&p[100..]);
        assert_eq!(d.pending_bytes(), 0);
    }

    #[test]
    fn continuity_gap_is_counted_and_buffer_dropped() {
        let mut d = TsDemuxer::new();
        let mut stream = Vec::new();
        stream.extend(packet(PID_PAT, true, 0, &pat_payload(1, 0x1000)));
        stream.extend(packet(0x1000, true, 0, &pmt_payload(1, &[(0x1B, 0x100)])));
        stream.extend(packet(0x100, true, 0, &pes_payload(0, None, b"aa")));
        // 故意跳过 cc=1，直接给 cc=2。
        stream.extend(packet(0x100, false, 2, &pes_payload(90_000, None, b"bb")));
        let _ = d.feed(&stream);
        assert_eq!(d.discontinuities(), 1, "断流必须被记账");
    }

    #[test]
    fn null_packets_are_ignored() {
        let mut d = TsDemuxer::new();
        let got = d.feed(&packet(PID_NULL, false, 0, &[0xFF; 20]));
        assert!(got.is_empty());
        assert_eq!(d.discontinuities(), 0);
    }

    #[test]
    fn stream_types_map_both_ways() {
        for st in [
            StreamType::H264,
            StreamType::H265,
            StreamType::Aac,
            StreamType::Mp3,
        ] {
            assert_eq!(StreamType::from_u8(st.as_u8()), st);
        }
        assert!(StreamType::H264.is_video());
        assert!(StreamType::Aac.is_audio());
        assert!(!StreamType::Mp3.is_video());
        assert_eq!(StreamType::Other(0x99).as_str(), "other");
    }

    #[test]
    fn opus_pmt_recognized_as_audio_only_with_registration_descriptor() {
        let es_opus = [
            0x06, 0xe1, 0x01, 0xf0, 10, 0x05, 4, b'O', b'p', b'u', b's', 0x7f, 2, 0x80, 2,
        ];
        let mut sec = vec![0x02, 0, 0, 0x01, 0, 0xc1, 0, 0, 0xe1, 0x01, 0xf0, 0];
        sec.extend_from_slice(&es_opus);
        let sec_len = (sec.len() + 1 - 3) as u16; // section_len 含 CRC 4B
        sec[1] = 0xB0 | ((sec_len >> 8) as u8 & 0x0F);
        sec[2] = sec_len as u8;
        sec.extend_from_slice(&[0, 0, 0, 0]); // CRC 由封装层填，parse_pmt 不验
        let mut body = vec![0u8]; // pointer_field = 0
        body.extend_from_slice(&sec);
        let prog = parse_pmt(&body, 0x1000).expect("parse opus pmt");
        assert_eq!(
            prog.audio_pid(),
            Some(0x101),
            "带 Opus 描述符的 0x06 必须是音轨"
        );
        assert_eq!(prog.stream_of(0x101), Some(StreamType::Opus));

        let mut sec2 = vec![0x02, 0, 0, 0x01, 0, 0xc1, 0, 0, 0xe1, 0x01, 0xf0, 0];
        sec2.extend_from_slice(&[0x06, 0xe1, 0x01, 0xf0, 0]);
        let sec_len2 = (sec2.len() + 1 - 3) as u16;
        sec2[1] = 0xB0 | ((sec_len2 >> 8) as u8 & 0x0F);
        sec2[2] = sec_len2 as u8;
        sec2.extend_from_slice(&[0, 0, 0, 0]);
        let mut plain6 = vec![0u8];
        plain6.extend_from_slice(&sec2);
        let p2 = parse_pmt(&plain6, 0x1000).expect("parse plain 0x06 pmt");
        assert_eq!(p2.audio_pid(), None, "无 Opus 描述符的纯 0x06 不能当音频");
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(TsError::NoSync { offset: 1 }.code(), "media.ts_no_sync");
        assert_eq!(
            TsError::TruncatedTail { rest: 5 }.code(),
            "media.ts_truncated"
        );
        assert_eq!(
            TsError::Discontinuity {
                pid: 1,
                expected: 2,
                got: 3
            }
            .code(),
            "media.ts_discontinuity"
        );
    }

    #[test]
    fn group_by_pid_counts_samples() {
        let s = vec![
            TsSample {
                pid: 1,
                stream_type: StreamType::H264,
                pts_ms: Some(0),
                dts_ms: None,
                keyframe: true,
                payload: vec![],
            },
            TsSample {
                pid: 1,
                stream_type: StreamType::H264,
                pts_ms: Some(40),
                dts_ms: None,
                keyframe: false,
                payload: vec![],
            },
            TsSample {
                pid: 2,
                stream_type: StreamType::Aac,
                pts_ms: Some(0),
                dts_ms: None,
                keyframe: true,
                payload: vec![],
            },
        ];
        let g = group_by_pid(&s);
        assert_eq!(g.get(&1), Some(&2));
        assert_eq!(g.get(&2), Some(&1));
    }

    #[test]
    fn effective_dts_falls_back_to_pts() {
        let s = TsSample {
            pid: 1,
            stream_type: StreamType::H264,
            pts_ms: Some(500),
            dts_ms: None,
            keyframe: false,
            payload: vec![],
        };
        assert_eq!(s.effective_dts_ms(), Some(500));
    }
}
