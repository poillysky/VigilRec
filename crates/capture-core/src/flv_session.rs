//! FLV 会话三件套（对齐 `docs/2-分层设计/10-L3录制核心.md` §7.10）。
//!
//! FLV 是**流式容器**，没有 HLS 那种「分片序号」可用，所以断流重连后必须自己解决
//! 三件事：
//!
//! 1. **去重**（[`FlvBoundaryDedupe`]）——重连时 CDN 常把断流前最后几百毫秒的
//!    tag 再吐一遍。原样写进去就是时间戳回退 + 重复帧，播放器会跳一下。
//! 2. **前导**（[`FlvPreambleCache`]）——FLV 的 script tag（onMetaData）与 AVC/AAC
//!    sequence header 只在流开头出现一次。续接后的新文件若不补，播放器拿不到
//!    分辨率/编码参数，整个文件黑屏。
//! 3. **切分**（[`FlvSplitRuntime`]）——只能切在关键帧上，否则新文件开头缺 I 帧，
//!    解码器要等到下一个 GOP 才有画面。
//!
//! # 顺序不能反
//!
//! 必须先 `preamble.observe(tag)` 再 `dedupe.observe(tag)`：重连后第一次收到的
//! 恰恰是重复的 sequence header，先去重会让 preamble 永远缓存不到它，续接文件
//! 就缺前导。

use std::collections::VecDeque;

use vigilrec_media::flv::{
    next_tag, parse_audio_tag, parse_video_tag, FlvError, FlvHeader, FlvTag, TagType,
};

/// 去重指纹最多保留多少个 tag。
pub const FLV_DEDUPE_MAX_TAGS: usize = 2048;
/// 去重指纹最多占多少字节（超了就丢最旧的，防止 4K 流把内存吃穿）。
pub const FLV_DEDUPE_MAX_PAYLOAD_BYTES: usize = 8 << 20;
/// 切分阈值允许超出的比例分母：超阈值 20% 后不再等关键帧。
pub const FLV_SPLIT_FORCE_MARGIN_DIVISOR: u64 = 5;

/// 一个 tag 的去重指纹。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TagFingerprint {
    /// tag 类型。
    pub tag_type: u8,
    /// 数据长度。
    pub len: u32,
    /// 载荷前 128 位的哈希（用两条独立 64 位混合，避免整段载荷进内存）。
    pub payload_hash_128: u128,
    /// 源时间戳（重连后源时间戳会回到 0 附近，所以只参与比较不参与匹配）。
    pub timestamp: u32,
}

impl TagFingerprint {
    /// 由 tag 计算指纹。
    ///
    /// 哈希只取类型 + 长度 + 载荷：**时间戳刻意不进哈希**——重连后源会把时间戳
    /// 从 0 重新计，带上时间戳就一个也匹配不上，去重直接失效。
    pub fn of(tag: &FlvTag<'_>) -> Self {
        Self {
            tag_type: tag.tag_type.as_u8(),
            len: tag.data_size(),
            payload_hash_128: hash128(tag.data),
            timestamp: tag.timestamp,
        }
    }

    /// 忽略时间戳的相等判定（去重匹配口径）。
    pub fn same_content(&self, other: &Self) -> bool {
        self.tag_type == other.tag_type
            && self.len == other.len
            && self.payload_hash_128 == other.payload_hash_128
    }
}

/// 128 位载荷哈希：两条不同种子的 FNV-1a 拼起来。
///
/// 用 FNV 不用 SHA：这里只防「同一段被重发」的误判，不是抗攻击场景，2000 条
/// 指纹在 8MB 载荷上做 SHA 是纯浪费。
fn hash128(data: &[u8]) -> u128 {
    const P1: u64 = 0x0000_0100_0000_01b3;
    const P2: u64 = 0x0000_0100_0000_01b3;
    let mut a: u64 = 0xcbf2_9ce4_8422_2325;
    let mut b: u64 = 0x9e37_79b9_7f4a_7c15;
    for (i, byte) in data.iter().enumerate() {
        a ^= u64::from(*byte);
        a = a.wrapping_mul(P1);
        b ^= u64::from(*byte).wrapping_add(i as u64);
        b = b.wrapping_mul(P2).rotate_left(7);
    }
    (u128::from(a) << 64) | u128::from(b)
}

/// 断流边界去重器。
///
/// 用法：`begin_segment()` 标记「新文件开始」，随后 `trim(chunk)` 会把开头的
/// 重复 tag 裁掉；正常录制路径也要 `observe`，否则重连时没有历史可匹配。
#[derive(Debug, Default)]
pub struct FlvBoundaryDedupe {
    recent: VecDeque<TagFingerprint>,
    payload_bytes: usize,
    /// 本段开头的 tag 指纹（跨段 bootstrap 用）。
    bootstrap: Vec<TagFingerprint>,
    trimming: bool,
    dropped: u64,
    dropped_bytes: u64,
}

impl FlvBoundaryDedupe {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 已丢弃的重复 tag 数。
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// 已丢弃的字节。
    pub fn dropped_bytes(&self) -> u64 {
        self.dropped_bytes
    }

    /// 是否正在裁剪边界。
    pub fn is_trimming(&self) -> bool {
        self.trimming
    }

    /// 记录一段完整的 FLV 数据里的所有 tag（正常录制路径每块都喂）。
    ///
    /// 解析失败的部分忽略——去重是尽力而为，不能因为它让录制失败。
    pub fn observe_chunk(&mut self, chunk: &[u8]) {
        let Ok(header) = FlvHeader::parse(chunk) else {
            return;
        };
        let mut offset = header.data_offset as usize + 4;
        while let Ok(Some(tag)) = next_tag(chunk, offset) {
            self.push(TagFingerprint::of(&tag));
            offset += tag.total_len;
        }
    }

    /// 记录单个 tag 指纹。
    pub fn push(&mut self, fp: TagFingerprint) {
        self.payload_bytes = self.payload_bytes.saturating_add(fp.len as usize);
        self.recent.push_back(fp);
        self.trim_capacity();
    }

    fn trim_capacity(&mut self) {
        while self.recent.len() > FLV_DEDUPE_MAX_TAGS
            || (self.payload_bytes > FLV_DEDUPE_MAX_PAYLOAD_BYTES && self.recent.len() > 1)
        {
            let Some(old) = self.recent.pop_front() else {
                break;
            };
            self.payload_bytes = self.payload_bytes.saturating_sub(old.len as usize);
        }
    }

    /// 标记「新文件开始」：进入裁剪态，并记住上一段开头的指纹做 bootstrap。
    pub fn begin_segment(&mut self) {
        self.trimming = true;
        self.bootstrap = self
            .recent
            .iter()
            .rev()
            .take(16)
            .copied()
            .collect::<Vec<_>>();
        self.bootstrap.reverse();
    }

    /// 结束裁剪态（裁完一批或判断不是重复）。
    pub fn end_segment(&mut self) {
        self.trimming = false;
    }

    /// 裁剪一段新数据的开头重复 tag。
    ///
    /// 返回 `(保留的字节, 裁掉的 tag 数)`。非裁剪态原样返回。
    ///
    /// 只裁**最长后缀匹配**：新数据开头若与历史尾部有 N 个 tag 相同，把这 N 个
    /// 丢掉；一旦遇到不同的 tag 立刻停止裁剪，后面的数据全部保留（中间重复的
    /// 情况不去管——那是源侧自己的问题，硬裁会把正常画面切掉）。
    pub fn trim(&mut self, chunk: &[u8]) -> (Vec<u8>, u64) {
        if !self.trimming {
            return (chunk.to_vec(), 0);
        }
        let Ok(header) = FlvHeader::parse(chunk) else {
            // 不是 FLV 头（续接块的中间），保守起见不裁
            self.trimming = false;
            return (chunk.to_vec(), 0);
        };
        let body_start = header.data_offset as usize + 4;
        if body_start > chunk.len() {
            return (chunk.to_vec(), 0);
        }

        let mut offset = body_start;
        let mut cut_upto = body_start;
        let mut cut_tags = 0u64;
        let mut probes: Vec<TagFingerprint> = Vec::new();
        while let Ok(Some(tag)) = next_tag(chunk, offset) {
            let fp = TagFingerprint::of(&tag);
            let duplicate = self.recent.iter().rev().any(|old| old.same_content(&fp))
                || self.bootstrap.iter().any(|old| old.same_content(&fp));
            if !duplicate {
                break;
            }
            probes.push(fp);
            cut_tags += 1;
            offset += tag.total_len;
            cut_upto = offset;
        }

        if cut_tags == 0 {
            self.trimming = false;
            return (chunk.to_vec(), 0);
        }

        // 保留头 + 未重复的尾巴；头是必须的（续接文件也要有 FLV header）
        let mut out = Vec::with_capacity(chunk.len() - (cut_upto - body_start));
        out.extend_from_slice(&chunk[..body_start]);
        out.extend_from_slice(&chunk[cut_upto..]);

        self.dropped += cut_tags;
        let cut_bytes: usize = probes.iter().map(|p| p.len as usize).sum();
        self.dropped_bytes = self.dropped_bytes.saturating_add(cut_bytes as u64);
        for fp in probes {
            self.push(fp);
        }
        self.trimming = false;
        (out, cut_tags)
    }
}

/// FLV 前导缓存（script tag + 视频/音频 sequence header）。
///
/// 续接新文件时必须先写这三样，否则播放器没有元数据与解码参数。
#[derive(Debug, Default, Clone)]
pub struct FlvPreambleCache {
    /// 文件头（含 flags）。
    pub file_header: Option<FlvHeader>,
    /// script tag 原始字节（含 tag header 与 PreviousTagSize）。
    pub script_tag: Option<Vec<u8>>,
    /// 视频 sequence header 原始字节。
    pub video_seq_header: Option<Vec<u8>>,
    /// 音频 sequence header 原始字节。
    pub audio_seq_header: Option<Vec<u8>>,
}

impl FlvPreambleCache {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 是否已收齐（至少拿到文件头）。
    pub fn is_ready(&self) -> bool {
        self.file_header.is_some()
    }

    /// 观察一块数据，捕获前导。
    ///
    /// **必须在去重之前调用**：重连后第一次收到的就是重复的前导 tag。
    pub fn observe_chunk(&mut self, chunk: &[u8]) {
        let Ok(header) = FlvHeader::parse(chunk) else {
            return;
        };
        if self.file_header.is_none() {
            self.file_header = Some(header);
        }
        let mut offset = header.data_offset as usize + 4;
        while let Ok(Some(tag)) = next_tag(chunk, offset) {
            self.observe_tag(chunk, &tag);
            offset += tag.total_len;
        }
    }

    fn observe_tag(&mut self, chunk: &[u8], tag: &FlvTag<'_>) {
        match tag.tag_type {
            TagType::Script => {
                if self.script_tag.is_none() {
                    self.script_tag = Some(chunk[tag.offset..tag.offset + tag.total_len].to_vec());
                }
            }
            TagType::Video
                if self.video_seq_header.is_none()
                    && parse_video_tag(tag.data).is_some_and(|v| v.is_sequence_header()) =>
            {
                self.video_seq_header =
                    Some(chunk[tag.offset..tag.offset + tag.total_len].to_vec());
            }
            TagType::Audio
                if self.audio_seq_header.is_none()
                    && parse_audio_tag(tag.data).is_some_and(|a| a.is_sequence_header()) =>
            {
                self.audio_seq_header =
                    Some(chunk[tag.offset..tag.offset + tag.total_len].to_vec());
            }
            _ => {}
        }
    }

    /// 生成续接文件的前导字节（文件头 + PreviousTagSize0 + script + seq headers）。
    ///
    /// 时间戳统一置 0：sequence header 不占时间轴，用源时间戳反而让新文件一开始
    /// 就有一个巨大的起始偏移。
    pub fn render(&self) -> Option<Vec<u8>> {
        let header = self.file_header?;
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(&header.to_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        for tag_bytes in [
            &self.script_tag,
            &self.video_seq_header,
            &self.audio_seq_header,
        ]
        .into_iter()
        .flatten()
        {
            push_with_zero_ts(&mut out, tag_bytes);
        }
        Some(out)
    }
}

/// 把一个完整 tag（header + data + PreviousTagSize）的时间戳改成 0 后追加。
fn push_with_zero_ts(out: &mut Vec<u8>, tag_bytes: &[u8]) {
    if tag_bytes.len() < 11 {
        return;
    }
    let start = out.len();
    out.extend_from_slice(tag_bytes);
    // tag header 在 out[start..start+11]：Timestamp 低 3 字节 + TimestampExtended
    out[start + 4] = 0;
    out[start + 5] = 0;
    out[start + 6] = 0;
    out[start + 7] = 0;
}

/// 切分决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlvRotate {
    /// 继续写当前文件。
    Keep,
    /// 在当前 tag 之前切。
    Rotate,
}

/// FLV 切分运行时。
///
/// 阈值来自 `recorder.max_duration` / `recorder.max_size_mb`；两者任一达到即
/// 想切，但**必须等关键帧**。等太久（超阈值 20%）就强制切——否则长时间无关键帧
/// 的流会一直不切，文件无限长大。
#[derive(Debug, Clone)]
pub struct FlvSplitRuntime {
    max_duration_ms: u64,
    max_bytes: u64,
    /// 本段**媒体时间戳**基准（毫秒）。必须是媒体时间轴上的值（如 0 或切分点的 tag
    /// timestamp），不能是墙钟 `now_ms()`。曾误用墙钟作基准，`saturating_sub(墙钟)`
    /// 恒为 0，永远达不到阈值、永不切分。
    started_ms: u64,
    bytes: u64,
    has_video: bool,
    pending_rotate: bool,
}

impl FlvSplitRuntime {
    /// 新建。`max_duration_ms == 0 && max_bytes == 0` 表示不切。
    pub fn new(max_duration_ms: u64, max_bytes: u64, started_ms: u64) -> Self {
        Self {
            max_duration_ms,
            max_bytes,
            started_ms,
            bytes: 0,
            has_video: false,
            pending_rotate: false,
        }
    }

    /// 已写字节。
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// 是否在等关键帧切分。
    pub fn is_pending(&self) -> bool {
        self.pending_rotate
    }

    /// 累计写入字节。
    pub fn add_bytes(&mut self, n: u64) {
        self.bytes = self.bytes.saturating_add(n);
    }

    /// 观察一个 tag，返回是否在此 tag 之前切。
    ///
    /// 音频 tag 不参与关键帧判定；纯音频流（`has_video == false`）没有关键帧概念，
    /// 达到阈值直接切。
    pub fn observe(&mut self, tag: &FlvTag<'_>) -> FlvRotate {
        let is_video = matches!(tag.tag_type, TagType::Video);
        if is_video {
            self.has_video = true;
        }
        if !self.pending_rotate && self.over_threshold(tag.timestamp) {
            self.pending_rotate = true;
        }
        if !self.pending_rotate {
            return FlvRotate::Keep;
        }
        let keyframe = is_video && parse_video_tag(tag.data).is_some_and(|v| v.is_keyframe());
        if keyframe || !self.has_video || self.way_over_threshold(tag.timestamp) {
            self.pending_rotate = false;
            return FlvRotate::Rotate;
        }
        FlvRotate::Keep
    }

    /// 新文件开始，重置计数。`started_ms` 应为新段第一个 tag 的媒体时间戳。
    pub fn restart(&mut self, started_ms: u64) {
        self.started_ms = started_ms;
        self.bytes = 0;
        self.pending_rotate = false;
    }

    fn elapsed_ms(&self, ts: u32) -> u64 {
        u64::from(ts).saturating_sub(self.started_ms)
    }

    fn over_threshold(&self, ts: u32) -> bool {
        let over_time = self.max_duration_ms > 0 && self.elapsed_ms(ts) >= self.max_duration_ms;
        let over_size = self.max_bytes > 0 && self.bytes >= self.max_bytes;
        over_time || over_size
    }

    fn way_over_threshold(&self, ts: u32) -> bool {
        let margin = FLV_SPLIT_FORCE_MARGIN_DIVISOR;
        let over_time = self.max_duration_ms > 0
            && self.elapsed_ms(ts) >= self.max_duration_ms + self.max_duration_ms / margin;
        let over_size =
            self.max_bytes > 0 && self.bytes >= self.max_bytes + self.max_bytes / margin;
        over_time || over_size
    }
}

/// FLV 会话把一块数据拆成 tag 列表（供录制核逐 tag 决策）。
///
/// 返回 `(tag 切片, 剩余未成完整 tag 的尾部偏移)`。
pub fn split_tags<'a>(chunk: &'a [u8]) -> Result<(Vec<FlvTag<'a>>, usize), FlvError> {
    let header = FlvHeader::parse(chunk)?;
    let mut out = Vec::new();
    let mut offset = header.data_offset as usize + 4;
    while let Some(tag) = next_tag(chunk, offset)? {
        offset += tag.total_len;
        out.push(tag);
    }
    Ok((out, offset))
}

/// 同 [`split_tags`]，但**容忍缺省文件头**：拼接器（[`crate`] 之外
/// `vigilrec_media::flv::FlvSplicer`）在续接连接上会丢头、只输出裸 tag 流，
/// 此时头 9 字节不是 `FLV` 签名。此函数先探测是否存在文件头：
/// - 以 `FLV` 开头 → 按 `FlvHeader` 跳过 `data_offset + 4`；
/// - 否则视为从 tag 边界开始（首条之后每批都是这样）。
///
/// 逐 tag 切分，遇到不完整尾 tag 即停（不报错）。这是录制热路径真正该用的切分：
/// 拼接器已保证字节对齐，重复要求文件头只会让第二批起全部误判「签名不是 FLV」。
pub fn split_tags_any_header<'a>(chunk: &'a [u8]) -> Result<(Vec<FlvTag<'a>>, usize), FlvError> {
    let mut out = Vec::new();
    let mut offset = if chunk.len() >= 9 && &chunk[..3] == b"FLV" {
        FlvHeader::parse(&chunk[..9])?.data_offset as usize + 4
    } else {
        0
    };
    while let Some(tag) = next_tag(chunk, offset)? {
        offset += tag.total_len;
        out.push(tag);
    }
    Ok((out, offset))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn flv_header_bytes() -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(
            &FlvHeader {
                version: 1,
                flags: 0x05,
                data_offset: 9,
            }
            .to_bytes(),
        );
        v.extend_from_slice(&0u32.to_be_bytes());
        v
    }

    /// 构造一个 tag：tag header(11) + data + PreviousTagSize(4)。
    ///
    /// 不含前置 PreviousTagSize——FLV 布局是
    /// `header(9) + PrevSize0(4) + [tag header(11) + data + PrevSize]...`，
    /// tag header 紧跟在上一段的 PrevSize 之后。
    fn tag_bytes(tag_type: u8, ts: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let total = 11 + data.len();
        out.push(tag_type);
        out.extend_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(&ts.to_be_bytes()[1..]);
        out.push((ts >> 24) as u8);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(data);
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out
    }

    fn video_seq() -> Vec<u8> {
        // frameType=1(key) codecId=7(AVC), packet=0(seq header)
        tag_bytes(9, 0, &[0x17, 0x00, 0, 0, 0, 0xAA, 0xBB])
    }

    fn video_key(ts: u32, marker: u8) -> Vec<u8> {
        tag_bytes(9, ts, &[0x17, 0x01, 0, 0, 0, marker])
    }

    fn video_inter(ts: u32, marker: u8) -> Vec<u8> {
        tag_bytes(9, ts, &[0x27, 0x01, 0, 0, 0, marker])
    }

    fn audio_seq() -> Vec<u8> {
        // codecId=10(AAC) aacPacketType=0
        tag_bytes(8, 0, &[0xAF, 0x00, 0x12, 0x10])
    }

    fn script() -> Vec<u8> {
        tag_bytes(18, 0, b"onMetaData")
    }

    fn concat(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for p in parts {
            out.extend_from_slice(p);
        }
        out
    }

    #[test]
    fn fingerprint_ignores_timestamp() {
        let buf_a = concat(&[flv_header_bytes(), video_key(0, 1)]);
        let buf_b = concat(&[flv_header_bytes(), video_key(9999, 1)]);
        let (ta, _) = split_tags(&buf_a).unwrap();
        let (tb, _) = split_tags(&buf_b).unwrap();
        let fa = TagFingerprint::of(&ta[0]);
        let fb = TagFingerprint::of(&tb[0]);
        assert!(fa.same_content(&fb), "时间戳不参与去重匹配");
        assert_ne!(fa.timestamp, fb.timestamp);
    }

    #[test]
    fn fingerprint_distinguishes_payload() {
        let buf_a = concat(&[flv_header_bytes(), video_key(0, 1)]);
        let buf_b = concat(&[flv_header_bytes(), video_key(0, 2)]);
        let (ta, _) = split_tags(&buf_a).unwrap();
        let (tb, _) = split_tags(&buf_b).unwrap();
        assert!(!TagFingerprint::of(&ta[0]).same_content(&TagFingerprint::of(&tb[0])));
    }

    #[test]
    fn dedupe_trims_repeated_boundary_tags() {
        let mut d = FlvBoundaryDedupe::new();
        let head = flv_header_bytes();
        d.observe_chunk(&concat(&[head.clone(), video_seq(), video_key(0, 1)]));

        // 重连后源把 seq header 与最后一个关键帧又吐了一遍
        let replay = concat(&[head.clone(), video_seq(), video_key(0, 1), video_key(40, 2)]);
        d.begin_segment();
        let (kept, cut) = d.trim(&replay);
        assert_eq!(cut, 2, "两个重复 tag 被裁掉");
        assert_eq!(d.dropped(), 2);
        // 保留部分必须以 FLV 头开始，且只剩新的关键帧
        assert_eq!(&kept[..3], b"FLV");
        let (tags, _) = split_tags(&kept).unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].timestamp, 40);
    }

    #[test]
    fn dedupe_stops_at_first_non_duplicate() {
        let mut d = FlvBoundaryDedupe::new();
        d.observe_chunk(&concat(&[flv_header_bytes(), video_key(0, 1)]));
        // 新数据第一条就不重复
        let fresh = concat(&[flv_header_bytes(), video_key(40, 9)]);
        d.begin_segment();
        let (kept, cut) = d.trim(&fresh);
        assert_eq!(cut, 0);
        assert_eq!(kept.len(), fresh.len());
        assert!(!d.is_trimming(), "没裁到东西就退出裁剪态");
    }

    #[test]
    fn split_tags_any_header_accepts_headerless_stream() {
        // 续接连接上拼接器丢头、只吐裸 tag 流：不带 FLV 头也必须能切。
        let tags_bytes = concat(&[video_seq(), video_key(0, 1), video_key(40, 2)]);
        assert_ne!(&tags_bytes[..3], b"FLV", "构造的是无头裸 tag 流");
        let (tags, _) = split_tags_any_header(&tags_bytes).expect("无头流应能切分");
        assert_eq!(tags.len(), 3, "三个 tag 全部切出");
        assert_eq!(tags[2].timestamp, 40);
    }

    #[test]
    fn split_tags_any_header_skips_present_header() {
        // 带头时与 split_tags 等价：跳过 header 后切 tag。
        let buf = concat(&[flv_header_bytes(), video_key(0, 1), video_key(40, 2)]);
        let (tags, _) = split_tags_any_header(&buf).unwrap();
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0].timestamp, 0);
        assert_eq!(tags[1].timestamp, 40);
    }

    #[test]
    fn dedupe_capacity_is_bounded() {
        let mut d = FlvBoundaryDedupe::new();
        let mut buf = flv_header_bytes();
        for i in 0..(FLV_DEDUPE_MAX_TAGS + 100) {
            buf.extend_from_slice(&video_inter(i as u32, (i % 251) as u8));
        }
        d.observe_chunk(&buf);
        assert!(d.recent.len() <= FLV_DEDUPE_MAX_TAGS);
        assert!(d.payload_bytes <= FLV_DEDUPE_MAX_PAYLOAD_BYTES);
    }

    #[test]
    fn dedupe_passthrough_when_not_trimming() {
        let mut d = FlvBoundaryDedupe::new();
        let data = concat(&[flv_header_bytes(), video_key(0, 1)]);
        let (kept, cut) = d.trim(&data);
        assert_eq!(cut, 0);
        assert_eq!(kept, data);
    }

    #[test]
    fn preamble_captures_header_script_and_seq_headers() {
        let mut p = FlvPreambleCache::new();
        let chunk = concat(&[
            flv_header_bytes(),
            script(),
            video_seq(),
            audio_seq(),
            video_key(0, 1),
        ]);
        p.observe_chunk(&chunk);
        assert!(p.is_ready());
        assert!(p.script_tag.is_some());
        assert!(p.video_seq_header.is_some());
        assert!(p.audio_seq_header.is_some());
        let rendered = p.render().unwrap();
        assert_eq!(&rendered[..3], b"FLV");
        let (tags, _) = split_tags(&rendered).unwrap();
        assert_eq!(tags.len(), 3, "script + 视频 seq + 音频 seq");
        assert!(tags.iter().all(|t| t.timestamp == 0), "前导时间戳归零");
    }

    #[test]
    fn preamble_keeps_first_occurrence() {
        let mut p = FlvPreambleCache::new();
        p.observe_chunk(&concat(&[flv_header_bytes(), video_seq()]));
        let first = p.video_seq_header.clone().unwrap();
        p.observe_chunk(&concat(&[
            flv_header_bytes(),
            tag_bytes(9, 0, &[0x17, 0, 1, 2, 3]),
        ]));
        assert_eq!(p.video_seq_header.unwrap(), first, "不覆盖已有前导");
    }

    #[test]
    fn preamble_without_header_cannot_render() {
        let p = FlvPreambleCache::new();
        assert!(!p.is_ready());
        assert!(p.render().is_none());
    }

    #[test]
    fn preamble_before_dedupe_keeps_seq_header() {
        // 回归：先 observe 再 trim，seq header 才能被缓存
        let head = flv_header_bytes();
        let mut p = FlvPreambleCache::new();
        let mut d = FlvBoundaryDedupe::new();
        let first = concat(&[head.clone(), video_seq(), video_key(0, 1)]);
        p.observe_chunk(&first);
        d.observe_chunk(&first);

        let replay = concat(&[head.clone(), video_seq(), video_key(0, 1), video_key(40, 2)]);
        d.begin_segment();
        p.observe_chunk(&replay);
        let (kept, cut) = d.trim(&replay);
        assert_eq!(cut, 2);
        assert!(p.video_seq_header.is_some());
        assert!(p.render().is_some());
        let (tags, _) = split_tags(&kept).unwrap();
        assert_eq!(tags.len(), 1);
    }

    #[test]
    fn split_runtime_waits_for_keyframe() {
        let mut r = FlvSplitRuntime::new(1000, 0, 0);
        let buf = concat(&[
            flv_header_bytes(),
            video_key(0, 1),
            video_inter(500, 2),
            video_inter(1100, 3),
            video_inter(1200, 4),
        ]);
        let (tags, _) = split_tags(&buf).unwrap();
        assert_eq!(r.observe(&tags[0]), FlvRotate::Keep);
        assert_eq!(r.observe(&tags[1]), FlvRotate::Keep);
        // 超阈值但非关键帧 → 继续等
        assert_eq!(r.observe(&tags[2]), FlvRotate::Keep);
        assert!(r.is_pending());
        // 超阈值 20%（1200ms）仍非关键帧 → 强制切
        assert_eq!(r.observe(&tags[3]), FlvRotate::Rotate);
    }

    #[test]
    fn split_baseline_aligns_to_first_media_timestamp() {
        // FLV 直播时间戳是绝对流时长（这里 3.34 小时）。基准取 0 时，
        // 第一个关键帧就「超阈值」——正是首片只有 onMetaData 的根因。
        let buf = concat(&[flv_header_bytes(), video_key(12_018_000, 1)]);
        let (tags, _) = split_tags(&buf).unwrap();
        let mut zero = FlvSplitRuntime::new(11_000, 0, 0);
        assert_eq!(
            zero.observe(&tags[0]),
            FlvRotate::Rotate,
            "基准 0 会立即轮转（旧行为）"
        );
        // 基准对齐到首个媒体 tag 后，同一关键帧必须 Keep。
        let mut aligned = FlvSplitRuntime::new(11_000, 0, 0);
        aligned.restart(12_018_000);
        assert_eq!(aligned.observe(&tags[0]), FlvRotate::Keep);
    }

    #[test]
    fn split_runtime_rotates_at_keyframe_past_threshold() {
        let mut r = FlvSplitRuntime::new(1000, 0, 0);
        let buf = concat(&[flv_header_bytes(), video_inter(500, 1), video_key(1100, 2)]);
        let (tags, _) = split_tags(&buf).unwrap();
        r.observe(&tags[0]);
        assert_eq!(r.observe(&tags[1]), FlvRotate::Rotate);
    }

    #[test]
    fn split_runtime_size_threshold() {
        let mut r = FlvSplitRuntime::new(0, 100, 0);
        let buf = concat(&[flv_header_bytes(), video_key(10, 1)]);
        let (tags, _) = split_tags(&buf).unwrap();
        r.add_bytes(200);
        assert_eq!(
            r.observe(&tags[0]),
            FlvRotate::Rotate,
            "超字节阈值且是关键帧"
        );
    }

    #[test]
    fn split_runtime_disabled_never_rotates() {
        let mut r = FlvSplitRuntime::new(0, 0, 0);
        let buf = concat(&[flv_header_bytes(), video_key(999_999, 1)]);
        let (tags, _) = split_tags(&buf).unwrap();
        r.add_bytes(1 << 30);
        assert_eq!(r.observe(&tags[0]), FlvRotate::Keep);
    }

    #[test]
    fn audio_only_rotates_without_keyframe() {
        let mut r = FlvSplitRuntime::new(500, 0, 0);
        let seq_buf = concat(&[flv_header_bytes(), audio_seq()]);
        let (seq_tags, _) = split_tags(&seq_buf).unwrap();
        r.observe(&seq_tags[0]);
        // 纯音频：没有关键帧概念，超阈值直接切
        let audio_buf = concat(&[flv_header_bytes(), tag_bytes(8, 900, &[0xAF, 1, 2])]);
        let (audio_tags, _) = split_tags(&audio_buf).unwrap();
        assert_eq!(r.observe(&audio_tags[0]), FlvRotate::Rotate);
    }

    #[test]
    fn split_runtime_restart_clears_state() {
        let mut r = FlvSplitRuntime::new(1000, 0, 0);
        // 1100ms 刚过阈值但未到强制切余量（1200ms）→ 进入等关键帧态
        let buf = concat(&[flv_header_bytes(), video_inter(1100, 1)]);
        let (tags, _) = split_tags(&buf).unwrap();
        r.observe(&tags[0]);
        assert!(r.is_pending());
        r.restart(2000);
        assert!(!r.is_pending());
        assert_eq!(r.bytes(), 0);
    }

    #[test]
    fn hash128_is_stable_and_sensitive() {
        assert_eq!(hash128(b"abc"), hash128(b"abc"));
        assert_ne!(hash128(b"abc"), hash128(b"abd"));
        assert_ne!(hash128(b""), hash128(b"\0"));
    }
}
