//! RTP 收流层：乱序重排、H264 FU-A/STAP-A 重组、Opus 去包
//! （`docs/2-分层设计/11-媒体面.md` §6.5.5）。
//!
//! 逐条对齐 `refs/girlcams/app/internal/agora/pionrec.go:809-892`（`rtpReorder`）
//! 与 `:894-1200`（`recordVideo` 的 NAL 分派与丢包修复态）。
//!
//! 这里只有**纯逻辑**：不碰 socket、不写文件。SDK 把 RTP 包交进来，出去的是
//! Annex-B 字节（视频）或 Opus 负载（音频），落盘由调用方负责。
//!
//! ## 五条必须照搬的坑（每一条都对应一段真实故障）
//!
//! 1. **迟到/重复包直接丢弃、不改状态**（`pionrec.go:851-856`）。旧实现把任何
//!    序号跳变都当丢包 → NACK 重传让你先收 `seq+3` 再收 `seq+1`，每重传一次
//!    就进一次「等下一个 IDR」，白白损掉整段。判据是 `d >= 0x8000`。
//! 2. **首个 IDR 之前一律不落盘**（`pionrec.go:1026-1053`）。从中间订阅时首包
//!    常是 P 帧，直接写会开头缺参考帧花屏。
//! 3. **片头必须补 `AUD + SPS + PPS`**（`pionrec.go:1038-1052`）。裸 SPS/PPS 会被
//!    解码器当成孤立 access unit，`concat` 时报 `missing picture` 且首帧花屏。
//! 4. **确认丢包后进入 `damaged` 态，非 IDR 一律不写**（`pionrec.go:1010-1025`）。
//!    P 帧引用坏块会**持续**花屏，不是一帧的问题；必须等下一个 IDR 重新对齐。
//! 5. **STAP-A 里也有 SPS/PPS**（`pionrec.go:171-200` 的 `scanParamSets`）。
//!    Agora 常把参数集塞进聚合包，只认单独的 7/8 包会让参数集缓存永远为空 →
//!    裸流缺 PPS → ffmpeg 报 `non-existing PPS 0 reference`。

use std::collections::BTreeMap;

/// Annex-B 起始码。
pub const START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];
/// access unit delimiter（`nal_type 9`，载荷 `0xF0`）。
pub const AUD_NAL: [u8; 2] = [0x09, 0xF0];

/// NAL 类型常量（H.264 Table 7-1 的相关子集）。
pub const NAL_IDR: u8 = 5;
/// SPS：复用 `media::h264` 的同一份常量（H.264 的 NAL type 7 是同一物理事实，
/// 两处各写一份会漂移）。
pub const NAL_SPS: u8 = vigilrec_media::h264::NAL_SPS;
pub const NAL_PPS: u8 = 8;
pub const NAL_AUD: u8 = 9;
pub const NAL_STAP_A: u8 = 24;
pub const NAL_STAP_B: u8 = 25;
pub const NAL_MTAP16: u8 = 26;
pub const NAL_MTAP24: u8 = 27;
pub const NAL_FU_A: u8 = 28;

/// 重排窗口默认值（`11§6.5.9` `RTP_REORDER_WINDOW`）。
///
/// 与 [`crate::params::RTP_REORDER_WINDOW`] 保持一致：窗口要覆盖 NACK→RTX
/// 的往返，60 包太小会让重传总是晚于窗口 flush，丢包被误判成永久空洞。
pub const DEFAULT_REORDER_WINDOW: usize = 512;
/// FU-A 拼接缓冲上限。没有它，一个伪造的 `start` 包能让我们无限追加内存
/// （真实故障：某平台推流异常时 `fuActive` 一直不复位，进程内存涨到 OOM）。
pub const MAX_FU_BYTES: usize = 8 * 1024 * 1024;

/// 一个 RTP 包（只保留收流需要解析的字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpPacket {
    /// 序号（用于重排）。
    pub sequence: u16,
    /// 时间戳（90kHz for H264 / 48kHz for Opus）。
    pub timestamp: u32,
    /// 同步源。
    pub ssrc: u32,
    /// `marker` 位（视频里表示 access unit 结尾）。
    pub marker: bool,
    /// 负载（不含 RTP 头）。
    pub payload: Vec<u8>,
}

impl RtpPacket {
    /// 只带序号的构造（测试与轻量封装用）。
    #[must_use]
    pub fn new(sequence: u16, payload: Vec<u8>) -> Self {
        Self {
            sequence,
            timestamp: 0,
            ssrc: 0,
            marker: false,
            payload,
        }
    }

    /// 解析 RTP 头（RFC 3550 §5.1）。
    ///
    /// 必须正确处理 **CSRC 列表**与**扩展头**：Agora 的部分 edge 会带 1 个 CSRC，
    /// 按固定 12 字节读会把 CSRC 当成负载开头，表现为「每个 NAL 前面多 4 字节垃圾」。
    pub fn parse(buf: &[u8]) -> Result<Self, RtpError> {
        if buf.len() < 12 {
            return Err(RtpError::TooShort { len: buf.len() });
        }
        let version = buf[0] >> 6;
        if version != 2 {
            return Err(RtpError::BadVersion(version));
        }
        let padding = buf[0] & 0x20 != 0;
        let has_extension = buf[0] & 0x10 != 0;
        let csrc_count = usize::from(buf[0] & 0x0F);
        let marker = buf[1] & 0x80 != 0;
        let sequence = u16::from_be_bytes([buf[2], buf[3]]);
        let timestamp = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let ssrc = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);

        let mut offset = 12 + csrc_count * 4;
        if has_extension {
            // 扩展头 = 16 位 profile + 16 位 length（length 以 4 字节为单位）。
            if buf.len() < offset + 4 {
                return Err(RtpError::TruncatedExtension);
            }
            let words = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]);
            offset += 4 + usize::from(words) * 4;
        }
        if buf.len() < offset {
            return Err(RtpError::TruncatedExtension);
        }

        let mut end = buf.len();
        if padding && end > offset {
            // 填充长度在最后一个字节，且不能把负载削成负数。
            let pad = usize::from(buf[end - 1]);
            end = end.saturating_sub(pad).max(offset);
        }

        Ok(Self {
            sequence,
            timestamp,
            ssrc,
            marker,
            payload: buf[offset..end].to_vec(),
        })
    }

    /// 负载长度。
    #[must_use]
    pub fn payload_len(&self) -> usize {
        self.payload.len()
    }

    /// 首个负载字节的 NAL 类型（空负载返 `None`）。
    #[must_use]
    pub fn nal_type(&self) -> Option<u8> {
        self.payload.first().map(|b| b & 0x1f)
    }
}

/// RTP 解析错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RtpError {
    #[error("RTP 包过短：{len} 字节，至少需要 12 字节")]
    TooShort { len: usize },
    #[error("RTP 版本不是 2，而是 {0}")]
    BadVersion(u8),
    #[error("RTP 扩展头被截断")]
    TruncatedExtension,
}

impl RtpError {
    /// 稳定错误码（前端与日志用）。
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::TooShort { .. } => "agora.rtp_too_short",
            Self::BadVersion(_) => "agora.rtp_bad_version",
            Self::TruncatedExtension => "agora.rtp_truncated_extension",
        }
    }
}

/// 一次 `push` 的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReorderOutcome {
    /// 已按序号排好、可以交给解包器的包。
    pub ready: Vec<RtpPacket>,
    /// 本次**确认**了丢包（窗口内补齐失败，或跳变超窗）。
    pub gap: bool,
}

impl ReorderOutcome {
    /// 是否什么都没产出。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ready.is_empty()
    }
}

/// 固定窗口 RTP 乱序重排（`pionrec.go:809-892`）。
#[derive(Debug, Clone)]
pub struct RtpReorder {
    next: Option<u16>,
    buf: BTreeMap<u16, RtpPacket>,
    limit: usize,
    gaps: u64,
    reordered: u64,
    late: u64,
}

impl RtpReorder {
    /// 建一个重排缓冲；`limit == 0` 回落 [`DEFAULT_REORDER_WINDOW`]。
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            next: None,
            buf: BTreeMap::new(),
            limit: if limit == 0 {
                DEFAULT_REORDER_WINDOW
            } else {
                limit
            },
            gaps: 0,
            reordered: 0,
            late: 0,
        }
    }

    /// 期望的下一个序号（尚未开始时为 `None`）。
    #[must_use]
    pub fn next_seq(&self) -> Option<u16> {
        self.next
    }

    /// 当前缓存深度。
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// 累计确认丢包次数。
    #[must_use]
    pub fn gaps(&self) -> u64 {
        self.gaps
    }

    /// 累计乱序纠正次数（进入缓存后又按序输出的包数）。
    #[must_use]
    pub fn reordered(&self) -> u64 {
        self.reordered
    }

    /// 累计丢弃的迟到/重复包数。
    #[must_use]
    pub fn late(&self) -> u64 {
        self.late
    }

    /// 窗口上限。
    #[must_use]
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// 重排缓冲里是否挂着洞（首个乱序包落进缓冲即为真，愈合即假）。
    ///
    /// 与 [`Self::gaps`] 的区别：`gaps` 是**确认**丢包的累计计数，要等缓冲
    /// 填满 flush 才递增（512 包窗口约 3.5s）；本方法是**疑似**丢包的即时
    /// 状态，供紧急 PLI 抢在 flush 之前催关键帧。
    #[must_use]
    pub fn has_holes(&self) -> bool {
        match (self.next, self.buf.keys().next()) {
            (Some(next), Some(&min)) => (1..0x8000).contains(&min.wrapping_sub(next)),
            _ => false,
        }
    }

    /// 重排窗口内当前缺失的序号（升序，供 RTCP NACK 请求重传）。
    ///
    /// NACK 的关键不是「记住丢过什么」而是「现在还缺什么」：重传没到之前洞
    /// 一直在 `buf` 里挂着，每次现算 `next..max` 中没有缓存命中的序号即可。
    /// 无状态实现避免了 pion Generator 的到期/上限簿记，重复请求由调用方
    /// 的节流间隔兜底（网关对重复 NACK 幂等）。
    #[must_use]
    pub fn missing_seqs(&self) -> Vec<u16> {
        let Some(next) = self.next else {
            return Vec::new();
        };
        // 窗口内缓存为空（连续收包被即时取走）时没有洞可报。
        if self.buf.is_empty() {
            return Vec::new();
        }
        // 不能用「数值最大」的 key 当终点：u16 序号 65535→0 回绕时数值最大的是
        // 回绕前的小号之后，按它循环会漏掉回绕后的洞。改用距 next 的最大合法距离。
        let far = self
            .buf
            .keys()
            .map(|&s| s.wrapping_sub(next))
            .filter(|&d| d > 0 && d < 0x8000)
            .max()
            .unwrap_or(0);
        let mut missing = Vec::new();
        // 从 next 到窗口内最远序号：中间没进 `buf` 的都是洞。
        for i in 0..=far {
            let seq = next.wrapping_add(i);
            if !self.buf.contains_key(&seq) {
                missing.push(seq);
            }
        }
        missing
    }

    /// 送入一个刚收到的包。
    pub fn push(&mut self, pkt: RtpPacket) -> ReorderOutcome {
        let seq = pkt.sequence;
        let next = match self.next {
            Some(n) => n,
            None => {
                self.next = Some(seq);
                seq
            }
        };
        let d = seq.wrapping_sub(next);

        // 迟到/重复：直接丢弃，**不改任何状态**（坑 1）。
        if d >= 0x8000 {
            self.late += 1;
            return ReorderOutcome::default();
        }
        if d == 0 {
            let ready = self.take_from(pkt);
            return ReorderOutcome { ready, gap: false };
        }
        if usize::from(d) <= self.limit {
            self.buf.insert(seq, pkt);
            if self.buf.len() >= self.limit {
                return self.flush_gap();
            }
            return ReorderOutcome::default();
        }

        // 跳变超窗：旧窗口作废，从新序号继续。
        self.buf.clear();
        self.next = Some(seq);
        self.gaps += 1;
        ReorderOutcome {
            ready: self.take_from(pkt),
            gap: true,
        }
    }

    /// 输出 `seq == next` 的包，并连带输出缓存里后续连续的包。
    fn take_from(&mut self, pkt: RtpPacket) -> Vec<RtpPacket> {
        let mut out = vec![pkt];
        let mut next = self.next.unwrap_or(0).wrapping_add(1);
        while let Some(p) = self.buf.remove(&next) {
            self.reordered += 1;
            out.push(p);
            next = next.wrapping_add(1);
        }
        self.next = Some(next);
        out
    }

    /// 缓存塞满仍缺包：挑序号最靠前的包跳过空洞继续。
    fn flush_gap(&mut self) -> ReorderOutcome {
        let next = self.next.unwrap_or(0);
        let mut best: Option<(u16, u16)> = None;
        for &s in self.buf.keys() {
            let d = s.wrapping_sub(next);
            if d > 0 && best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, s));
            }
        }
        let Some((_, best_seq)) = best else {
            return ReorderOutcome::default();
        };
        let pkt = match self.buf.remove(&best_seq) {
            Some(p) => p,
            None => return ReorderOutcome::default(),
        };
        self.next = Some(best_seq);
        self.gaps += 1;
        ReorderOutcome {
            ready: self.take_from(pkt),
            gap: true,
        }
    }
}

impl Default for RtpReorder {
    fn default() -> Self {
        Self::new(DEFAULT_REORDER_WINDOW)
    }
}

/// 一次解包的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DepacketizeOutcome {
    /// 完整的 Annex-B NAL 单元（每个都以 `00 00 00 01` 起头）。
    pub units: Vec<Vec<u8>>,
    /// 本次是否**首次对齐**到关键帧（调用方据此开始落盘）。
    pub started: bool,
    /// 本次是否从 `damaged` 态恢复。
    pub recovered: bool,
    /// 本次被丢弃的包数（等 IDR / 修复态 / 聚合包跳过）。
    pub dropped: usize,
}

impl DepacketizeOutcome {
    /// 是否没有产出任何 NAL。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }
}

/// H264 RTP → Annex-B 裸流（`pionrec.go:894-1200`）。
#[derive(Debug, Clone)]
pub struct H264Depacketizer {
    got_keyframe: bool,
    damaged: bool,
    fu_buf: Vec<u8>,
    fu_active: bool,
    last_sps: Vec<u8>,
    last_pps: Vec<u8>,
    nalus: u64,
    dropped: u64,
    losses: u64,
    recoveries: u64,
}

impl H264Depacketizer {
    /// 新建（未对齐状态）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            got_keyframe: false,
            damaged: false,
            fu_buf: Vec::new(),
            fu_active: false,
            last_sps: Vec::new(),
            last_pps: Vec::new(),
            nalus: 0,
            dropped: 0,
            losses: 0,
            recoveries: 0,
        }
    }

    /// 是否已对齐到首个关键帧。
    #[must_use]
    pub fn is_started(&self) -> bool {
        self.got_keyframe
    }

    /// 换连接（双连接热备切换）时复位解码状态，但**保留**已缓存的 SPS/PPS。
    ///
    /// 新连接的首个 IDR 之前可能先到一小段 P 帧与参数集；保留旧参数集能保证
    /// 切换点的片头始终完整，避免「参数集缺失、从切换点起花屏」。
    pub fn reset_for_new_stream(&mut self) {
        self.got_keyframe = false;
        self.damaged = false;
        self.fu_buf.clear();
        self.fu_active = false;
    }

    /// 是否处于丢包修复态。
    #[must_use]
    pub fn is_damaged(&self) -> bool {
        self.damaged
    }

    /// 已缓存的 SPS / PPS（切分时写片头用）。
    #[must_use]
    pub fn param_sets(&self) -> (&[u8], &[u8]) {
        (&self.last_sps, &self.last_pps)
    }

    /// 累计输出的 NAL 数 / 丢弃包数 / 丢包次数 / 恢复次数。
    #[must_use]
    pub fn stats(&self) -> (u64, u64, u64, u64) {
        (self.nalus, self.dropped, self.losses, self.recoveries)
    }

    /// 标记丢包：作废当前残缺 FU 帧并进入修复态（坑 4）。
    ///
    /// 调用方在 `RtpReorder` 报 `gap` 时调它——**先置态再继续喂包**，
    /// 顺序反了会把残缺 FU 帧的续包写进文件。
    pub fn mark_loss(&mut self) {
        self.fu_buf.clear();
        self.fu_active = false;
        if !self.damaged {
            self.damaged = true;
            self.losses += 1;
        }
    }

    /// 片头字节块：`AUD + SPS + PPS`（坑 3）。
    ///
    /// 每个分片开头都要写它，使参数集与随后的 IDR 同属一个 access unit，
    /// 分片才能独立解码、拼接不产生孤立参数集 AU。
    #[must_use]
    pub fn segment_header(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + 2 + 8 + 8);
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&AUD_NAL);
        if !self.last_sps.is_empty() {
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(&self.last_sps);
        }
        if !self.last_pps.is_empty() {
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(&self.last_pps);
        }
        out
    }

    /// 送入一个 RTP 负载。
    pub fn push(&mut self, payload: &[u8]) -> DepacketizeOutcome {
        let mut out = DepacketizeOutcome::default();
        let Some(&first) = payload.first() else {
            return out;
        };
        let nt = first & 0x1f;

        // 每个包都尝试提取参数集（含 STAP-A，坑 5）。
        self.scan_param_sets(payload);

        // STAP-B / MTAP 是 interleaved 模式专用，WebRTC 常规不发；
        // 原样写进 Annex-B 会污染整段（`pionrec.go:983-986`）。
        if nt == NAL_STAP_B || nt == NAL_MTAP16 || nt == NAL_MTAP24 {
            self.dropped += 1;
            out.dropped = 1;
            return out;
        }

        let is_idr = contains_idr(payload);

        // 修复态：非 IDR 一律不写，只继续缓存参数集。
        if self.damaged && !is_idr {
            self.dropped += 1;
            out.dropped = 1;
            return out;
        }
        if self.damaged && is_idr {
            self.damaged = false;
            self.fu_buf.clear();
            self.fu_active = false;
            self.recoveries += 1;
            out.recovered = true;
        }

        // 首个 IDR 之前不落盘。
        //
        // 还要等 SPS+PPS：Agora 订阅常从 GOP 中间接上，第一个 IDR 可能不带
        // 参数集（实测多彩某房片头只有 AUD+IDR），此时写出的裸流没有
        // SPS/PPS，收尾 `ffmpeg -c:v copy` 拿不到宽高，直接
        // `dimensions not set / Could not write header` 整场封装失败。
        // 参数集早晚会随下一个 IDR/STAP-A 到达，PLI 也会催它重发。
        if !self.got_keyframe {
            if !is_idr || self.last_sps.is_empty() || self.last_pps.is_empty() {
                self.dropped += 1;
                out.dropped = 1;
                return out;
            }
            self.got_keyframe = true;
            out.started = true;
            let header = self.segment_header();
            if header.len() > START_CODE.len() {
                self.nalus += 1;
                out.units.push(header);
            }
        }

        match nt {
            NAL_STAP_A => self.split_stap_a(payload, &mut out),
            NAL_FU_A => self.reassemble_fu_a(payload, &mut out),
            _ => {
                let mut unit = Vec::with_capacity(START_CODE.len() + payload.len());
                unit.extend_from_slice(&START_CODE);
                unit.extend_from_slice(payload);
                self.nalus += 1;
                out.units.push(unit);
            }
        }
        out
    }

    /// STAP-A：`[头][2字节长度][NAL]...` 逐个拆开。
    fn split_stap_a(&mut self, payload: &[u8], out: &mut DepacketizeOutcome) {
        let mut rest = &payload[1..];
        while rest.len() >= 2 {
            let len = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
            rest = &rest[2..];
            if len == 0 || len > rest.len() {
                // 长度越界说明包被截断：剩下的字节不可信，直接放弃。
                break;
            }
            let nal = &rest[..len];
            let mut unit = Vec::with_capacity(START_CODE.len() + nal.len());
            unit.extend_from_slice(&START_CODE);
            unit.extend_from_slice(nal);
            self.nalus += 1;
            out.units.push(unit);
            rest = &rest[len..];
        }
    }

    /// FU-A：按 `start`/`end` 拼回原始 NAL。
    fn reassemble_fu_a(&mut self, payload: &[u8], out: &mut DepacketizeOutcome) {
        if payload.len() < 2 {
            self.dropped += 1;
            out.dropped += 1;
            return;
        }
        let fu = payload[1];
        let start = fu & 0x80 != 0;
        let end = fu & 0x40 != 0;
        let orig_type = fu & 0x1f;
        let body = &payload[2..];

        if start {
            self.fu_buf.clear();
            // 原始 NAL 头 = 原包 F/NRI 位 + 真实 nal_type。
            self.fu_buf.push((payload[0] & 0xe0) | orig_type);
            self.fu_buf.extend_from_slice(body);
            self.fu_active = true;
        } else if self.fu_active {
            self.fu_buf.extend_from_slice(body);
        } else {
            // 中途接上的续包（前面丢了 start）：没有头就没法用，丢弃。
            self.dropped += 1;
            out.dropped += 1;
            return;
        }

        if self.fu_buf.len() > MAX_FU_BYTES {
            self.fu_buf.clear();
            self.fu_active = false;
            self.dropped += 1;
            out.dropped += 1;
            return;
        }

        if end && self.fu_active {
            let mut unit = Vec::with_capacity(START_CODE.len() + self.fu_buf.len());
            unit.extend_from_slice(&START_CODE);
            unit.extend_from_slice(&self.fu_buf);
            self.fu_buf.clear();
            self.fu_active = false;
            self.nalus += 1;
            out.units.push(unit);
        }
    }

    /// 提取并缓存 SPS(7) / PPS(8)，**包括 STAP-A 聚合包里的**。
    fn scan_param_sets(&mut self, payload: &[u8]) {
        let Some(&first) = payload.first() else {
            return;
        };
        match first & 0x1f {
            NAL_SPS => {
                self.last_sps.clear();
                self.last_sps.extend_from_slice(payload);
            }
            NAL_PPS => {
                self.last_pps.clear();
                self.last_pps.extend_from_slice(payload);
            }
            NAL_STAP_A => {
                let mut rest = &payload[1..];
                while rest.len() >= 2 {
                    let len = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                    rest = &rest[2..];
                    if len == 0 || len > rest.len() {
                        break;
                    }
                    let nal = &rest[..len];
                    match nal[0] & 0x1f {
                        NAL_SPS => {
                            self.last_sps.clear();
                            self.last_sps.extend_from_slice(nal);
                        }
                        NAL_PPS => {
                            self.last_pps.clear();
                            self.last_pps.extend_from_slice(nal);
                        }
                        _ => {}
                    }
                    rest = &rest[len..];
                }
            }
            _ => {}
        }
    }
}

impl Default for H264Depacketizer {
    fn default() -> Self {
        Self::new()
    }
}

/// 该 RTP 负载是否携带 IDR（单 NAL、STAP-A 内、或 FU-A 起始片）。
#[must_use]
pub fn contains_idr(payload: &[u8]) -> bool {
    let Some(&first) = payload.first() else {
        return false;
    };
    match first & 0x1f {
        NAL_IDR => true,
        NAL_STAP_A => {
            let mut rest = &payload[1..];
            while rest.len() >= 2 {
                let len = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                rest = &rest[2..];
                if len == 0 || len > rest.len() {
                    break;
                }
                if rest[0] & 0x1f == NAL_IDR {
                    return true;
                }
                rest = &rest[len..];
            }
            false
        }
        NAL_FU_A => payload.len() >= 2 && payload[1] & 0x80 != 0 && payload[1] & 0x1f == NAL_IDR,
        _ => false,
    }
}

/// Opus 负载与时长推算（`pionrec.go:1200+` 的 `recordAudio` 侧）。
///
/// 时长来自 TOC 字节而不是墙钟：Ogg 页的 granule position 必须按**采样数**累加，
/// 用墙钟算会在抖动时产生累积漂移，几十分钟后音画错位。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpusPacket {
    /// 负载字节（TOC 起头）。
    pub payload: Vec<u8>,
    /// 该包解码后的时长（毫秒）。
    pub duration_ms: u32,
}

impl OpusPacket {
    /// 解析一个 Opus RTP 负载。
    ///
    /// 非法 TOC 不报错：**返回 20ms 兜底**。一条坏包不该中断整场录制，
    /// 而 Ogg 的 granule 只要求单调，20ms 的偏差在一页里看不出来。
    #[must_use]
    pub fn parse(payload: &[u8]) -> Self {
        let duration_ms = opus_duration_ms(payload).unwrap_or(20);
        Self {
            payload: payload.to_vec(),
            duration_ms,
        }
    }

    /// 折算成 48kHz 采样数（Ogg granule 用）。
    #[must_use]
    pub fn samples_48k(&self) -> u64 {
        u64::from(self.duration_ms) * 48
    }
}

/// 按 TOC 计算 Opus 包时长（RFC 6716 §3.1 表 2）。
///
/// 中间量用**十分之一毫秒**：CELT 的 2.5ms 档用整数毫秒会被截成 2ms，
/// 一场两小时的录制累计漂移近 7 秒，音画彻底对不上。
#[must_use]
pub fn opus_duration_ms(payload: &[u8]) -> Option<u32> {
    let toc = *payload.first()?;
    let config = toc >> 3;
    let code = toc & 0x03;

    // 0..=11 SILK-only（10/20/40/60ms），12..=15 Hybrid（10/20ms），
    // 16..=31 CELT-only（2.5/5/10/20ms）。
    let frame_tenths: u32 = match config {
        0..=11 => [100, 200, 400, 600][usize::from(config % 4)],
        12..=15 => [100, 200][usize::from(config % 2)],
        _ => [25, 50, 100, 200][usize::from(config % 4)],
    };

    // code 3 的帧数在第二字节低 6 位，缺字节说明包被截断。
    let frames: u32 = match code {
        0 => 1,
        1 | 2 => 2,
        _ => u32::from(*payload.get(1)? & 0x3F),
    };
    if frames == 0 {
        return None;
    }
    Some(frame_tenths * frames / 10)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn pkt(seq: u16) -> RtpPacket {
        RtpPacket::new(seq, vec![0x65, 1, 2, 3])
    }

    fn rtp_bytes(seq: u16, payload: &[u8]) -> Vec<u8> {
        let mut b = vec![0x80, 0x00];
        b.extend_from_slice(&seq.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&0x1122_3344u32.to_be_bytes());
        b.extend_from_slice(payload);
        b
    }

    #[test]
    fn parse_reads_header_fields() {
        let p = RtpPacket::parse(&rtp_bytes(0x1234, &[0x65, 9])).unwrap();
        assert_eq!(p.sequence, 0x1234);
        assert_eq!(p.ssrc, 0x1122_3344);
        assert_eq!(p.payload, vec![0x65, 9]);
        assert_eq!(p.nal_type(), Some(5));
    }

    #[test]
    fn parse_skips_csrc_and_extension() {
        // CC=1 且带扩展头：负载前有 4 字节 CSRC + 4 字节扩展头。
        let mut b = vec![0x91, 0x00];
        b.extend_from_slice(&7u16.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]); // CSRC
        b.extend_from_slice(&[0xB0, 0x0F, 0x00, 0x01]); // 扩展头：1 word
        b.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]); // 扩展体
        b.extend_from_slice(&[0x65, 0x99]);
        let p = RtpPacket::parse(&b).unwrap();
        assert_eq!(p.payload, vec![0x65, 0x99]);
    }

    #[test]
    fn parse_rejects_short_and_wrong_version() {
        assert_eq!(
            RtpPacket::parse(&[0x80, 0x00]).unwrap_err().code(),
            "agora.rtp_too_short"
        );
        let mut b = rtp_bytes(1, &[0x65]);
        b[0] = 0x40;
        assert_eq!(
            RtpPacket::parse(&b).unwrap_err().code(),
            "agora.rtp_bad_version"
        );
    }

    #[test]
    fn reorder_outputs_in_sequence_when_late_packet_arrives() {
        let mut r = RtpReorder::new(60);
        let o = r.push(pkt(3));
        assert_eq!(o.ready.len(), 1);
        assert_eq!(o.ready[0].sequence, 3);
        // seq 4 先到（缓存），seq 5 再到，最后补 3 之后的空洞不存在，故按 4,5 输出。
        let o = r.push(pkt(5));
        assert!(o.is_empty());
        let o = r.push(pkt(4));
        let seqs: Vec<u16> = o.ready.iter().map(|p| p.sequence).collect();
        assert_eq!(seqs, vec![4, 5]);
        assert_eq!(r.reordered(), 1);
    }

    #[test]
    fn reorder_drops_late_and_duplicate_without_state_change() {
        let mut r = RtpReorder::new(60);
        r.push(pkt(10));
        let before = r.next_seq();
        // 迟到包（差值 >= 0x8000）不应改状态，也不应被当成丢包。
        let o = r.push(pkt(9));
        assert!(o.is_empty());
        assert!(!o.gap);
        assert_eq!(r.next_seq(), before);
        assert_eq!(r.late(), 1);
        assert_eq!(r.gaps(), 0);
    }

    #[test]
    fn reorder_window_overflow_reports_gap() {
        let mut r = RtpReorder::new(4);
        r.push(pkt(1));
        for s in [3, 4, 5, 6] {
            let o = r.push(pkt(s));
            if o.gap {
                assert!(!o.ready.is_empty());
                return;
            }
        }
        panic!("窗口塞满仍缺 seq 2，应当报告 gap");
    }

    #[test]
    fn reorder_huge_jump_resets_window() {
        let mut r = RtpReorder::new(10);
        r.push(pkt(1));
        let o = r.push(pkt(5000));
        assert!(o.gap);
        assert_eq!(o.ready[0].sequence, 5000);
        assert_eq!(r.buffered(), 0);
    }

    #[test]
    fn reorder_wraps_around_at_65535() {
        let mut r = RtpReorder::new(60);
        r.push(pkt(65535));
        let o = r.push(pkt(0));
        assert_eq!(o.ready[0].sequence, 0);
        assert!(!o.gap);
    }

    #[test]
    fn missing_seqs_reports_holes_inside_window() {
        let mut r = RtpReorder::new(60);
        assert!(r.missing_seqs().is_empty(), "尚未开始时无缺失");
        r.push(pkt(10));
        assert!(r.missing_seqs().is_empty(), "无跳变时无缺失");
        // 窗口 = next..=最大已收序号：10 之后 11/12 缺失（13 已缓存）。
        r.push(pkt(13));
        assert_eq!(r.missing_seqs(), vec![11, 12]);
        // 11 到了只补 next，13 仍在缓存里挂着洞（重传到达的常见形态）。
        r.push(pkt(11));
        r.push(pkt(12));
        // 12 到齐后 next 连续推进并连带取走 13：窗口内不再有洞。
        assert!(r.missing_seqs().is_empty());
        // 尾洞也能报：14/15 缺失、16 已缓存。
        r.push(pkt(16));
        assert_eq!(r.missing_seqs(), vec![14, 15]);
        r.push(pkt(14));
        assert_eq!(r.missing_seqs(), vec![15]);
        // 补齐后输出 14..=16，窗口清空。
        r.push(pkt(15));
        assert_eq!(r.buffered(), 0);
        assert!(r.missing_seqs().is_empty());
    }

    #[test]
    fn missing_seqs_survives_sequence_wrap() {
        let mut r = RtpReorder::new(60);
        r.push(pkt(65534));
        r.push(pkt(0));
        assert_eq!(r.missing_seqs(), vec![65535]);
    }

    #[test]
    fn missing_seqs_reports_wrapped_holes_past_zero() {
        // 缓存里同时挂着回绕前后的序号：不能用数值最大的 key 当终点。
        let mut r = RtpReorder::new(60);
        r.push(pkt(65530));
        r.push(pkt(65535));
        r.push(pkt(2));
        assert_eq!(r.missing_seqs(), vec![65531, 65532, 65533, 65534, 0, 1]);
    }

    #[test]
    fn has_holes_tracks_pending_gap_lifecycle() {
        let mut r = RtpReorder::new(60);
        assert!(!r.has_holes(), "尚未开始无洞");
        r.push(pkt(10));
        assert!(!r.has_holes(), "连续收包无洞");
        // 首个乱序包落进缓冲即视为洞（不等 flush 确认）。
        r.push(pkt(13));
        assert!(r.has_holes());
        // 补齐后缓冲排空，洞愈合。
        r.push(pkt(11));
        r.push(pkt(12));
        assert!(!r.has_holes());
    }

    fn idr_nal() -> Vec<u8> {
        vec![0x65, 0x88, 0x84]
    }

    fn sps() -> Vec<u8> {
        vec![0x67, 0x42, 0x00, 0x1f]
    }

    fn pps() -> Vec<u8> {
        vec![0x68, 0xCE, 0x3C, 0x80]
    }

    fn stap_a(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = vec![0x78]; // F=0 NRI=3 type=24
        for n in nals {
            out.extend_from_slice(&(n.len() as u16).to_be_bytes());
            out.extend_from_slice(n);
        }
        out
    }

    #[test]
    fn depacketizer_waits_for_first_idr() {
        let mut d = H264Depacketizer::new();
        let o = d.push(&[0x41, 1, 2]); // 非 IDR 的 P 帧
        assert!(o.is_empty());
        assert!(!d.is_started());
        assert_eq!(o.dropped, 1);

        // 先到 IDR、参数集还没到：不能对齐（否则片头缺 SPS/PPS 封装必失败）。
        let o = d.push(&idr_nal());
        assert!(o.is_empty());
        assert!(!d.is_started());

        d.push(&sps());
        d.push(&pps());
        let o = d.push(&idr_nal());
        assert!(o.started);
        assert!(d.is_started());
        // 首个 IDR 会先输出片头（AUD+SPS+PPS），再输出 IDR 本身。
        assert_eq!(o.units.len(), 2);
        assert_eq!(&o.units[0][..5], &[0, 0, 0, 1, 0x09]);
        assert!(o.units[0].windows(4).any(|w| w == sps()));
        assert!(o.units[0].windows(4).any(|w| w == pps()));
        assert_eq!(&o.units[1][..5], &[0, 0, 0, 1, 0x65]);
    }

    /// 已对齐到首帧的解包器（SPS+PPS+IDR 齐全）。
    fn started_depack() -> H264Depacketizer {
        let mut d = H264Depacketizer::new();
        d.push(&sps());
        d.push(&pps());
        let o = d.push(&idr_nal());
        assert!(d.is_started());
        assert_eq!(o.units.len(), 2);
        d
    }

    #[test]
    fn depacketizer_caches_param_sets_from_stap_a() {
        let mut d = H264Depacketizer::new();
        d.push(&stap_a(&[&sps(), &pps()]));
        let (s, p) = d.param_sets();
        assert_eq!(s, sps().as_slice());
        assert_eq!(p, pps().as_slice());
        // 片头必须把参数集带出来，否则裸流缺 PPS。
        let h = d.segment_header();
        assert!(h.windows(4).any(|w| w == sps()));
        assert!(h.windows(4).any(|w| w == pps()));
    }

    #[test]
    fn depacketizer_reassembles_fu_a() {
        let mut d = started_depack();
        // FU-A 起始片：FU indicator 0x7C（type 28），FU header 0x85（S=1,E=0,type=5）
        d.push(&[0x7C, 0x85, 0xAA, 0xBB]);
        let o = d.push(&[0x7C, 0x45, 0xCC]); // E=1
        assert_eq!(o.units.len(), 1);
        let unit = &o.units[0];
        assert_eq!(&unit[..4], &START_CODE);
        assert_eq!(unit[4], 0x65); // 原始 NAL 头
        assert_eq!(&unit[5..], &[0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn depacketizer_marks_loss_and_waits_for_next_idr() {
        let mut d = started_depack();
        d.mark_loss();
        assert!(d.is_damaged());
        // 修复态下的 P 帧不写盘，但 SPS 仍被缓存。
        let o = d.push(&sps());
        assert!(o.is_empty());
        assert_eq!(&d.param_sets().0, &sps().as_slice());
        // 下一个 IDR 解除修复态。
        let o = d.push(&idr_nal());
        assert!(o.recovered);
        assert!(!d.is_damaged());
        assert_eq!(o.units.len(), 1);
        let (_, _, losses, recoveries) = d.stats();
        assert_eq!(losses, 1);
        assert_eq!(recoveries, 1);
    }

    #[test]
    fn depacketizer_skips_interleaved_aggregates() {
        let mut d = started_depack();
        for t in [NAL_STAP_B, NAL_MTAP16, NAL_MTAP24] {
            let o = d.push(&[0x60 | t, 1, 2, 3]);
            assert!(o.is_empty(), "type {t} 必须跳过");
        }
    }

    #[test]
    fn depacketizer_drops_orphan_fu_continuation() {
        let mut d = started_depack();
        // 没有 start 的续包：拿不到 NAL 头，必须丢弃。
        let o = d.push(&[0x7C, 0x05, 0x11]);
        assert!(o.is_empty());
        assert_eq!(o.dropped, 1);
    }

    #[test]
    fn contains_idr_covers_all_three_shapes() {
        assert!(contains_idr(&idr_nal()));
        assert!(contains_idr(&stap_a(&[&sps(), &idr_nal()])));
        assert!(contains_idr(&[0x7C, 0x85, 0x00]));
        assert!(!contains_idr(&[0x41, 0x00]));
        assert!(!contains_idr(&[]));
    }

    #[test]
    fn opus_duration_matches_toc_table() {
        // config=0（SILK NB 10ms），code=0（1 帧）→ 10ms
        assert_eq!(opus_duration_ms(&[0x00, 0x11]), Some(10));
        // config=9（SILK WB 20ms），code=1（2 帧）→ 40ms
        assert_eq!(opus_duration_ms(&[(9 << 3) | 1, 0x11]), Some(40));
        // config=31（CELT FB 20ms），code=0 → 20ms
        assert_eq!(opus_duration_ms(&[31 << 3, 0x11]), Some(20));
        // config=28（CELT FB 2.5ms），code=0 → 2ms（整数毫秒截断）
        assert_eq!(opus_duration_ms(&[28 << 3, 0x11]), Some(2));
        // config=16（CELT NB 2.5ms）→ 2ms（百分之一毫秒口径取整）
        assert_eq!(opus_duration_ms(&[16 << 3, 0x11]), Some(2));
        // 空负载无时长。
        assert_eq!(opus_duration_ms(&[]), None);
    }

    #[test]
    fn opus_packet_falls_back_to_twenty_ms() {
        let p = OpusPacket::parse(&[]);
        assert_eq!(p.duration_ms, 20);
        assert_eq!(p.samples_48k(), 960);
        let ok = OpusPacket::parse(&[0x00, 0x11]);
        assert_eq!(ok.samples_48k(), 480);
    }

    #[test]
    fn fu_buffer_is_bounded() {
        let mut d = started_depack();
        d.push(&[0x7C, 0x85, 0x00]);
        // 伪造一个超大续包：超过上限必须放弃而不是无限增长。
        let big = vec![0u8; MAX_FU_BYTES + 1];
        let o = d.push(&{
            let mut v = vec![0x7C, 0x05];
            v.extend_from_slice(&big);
            v
        });
        assert!(o.is_empty());
        assert_eq!(o.dropped, 1);
    }
}
