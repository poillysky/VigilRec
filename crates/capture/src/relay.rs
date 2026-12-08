//! 转发（relay）层的纯逻辑：FLV 标签边界重切 + 订阅预缓冲环。
//!
//! 契约见 `docs/2-分层设计/16-L7接入层.md` §12.2 / §12.6b / §12.7。
//!
//! ## 为什么要把字节流重新切块
//!
//! 转推链路是「上游分片 → ffmpeg `-c copy -f flv` → 广播」。ffmpeg 往
//! `pipe:1` 写的是**字节流**，`read()` 返回的边界与 FLV 标签边界毫无关系。
//! 直接把这些字节块广播出去，晚接入的播放器第一块就是半个标签：ffmpeg/ffplay
//! 能启发式重同步，PotPlayer 一类严格的解复用器探测到垃圾字节直接判流损坏。
//! 所以这里按「一个完整 FLV 元素 = 文件头块或一个完整标签」重新切。
//!
//! ## 为什么预缓冲要拆成「头保留区 + 环」
//!
//! 环按字节上限淘汰最旧的块。若整条流都进环，运行几十秒后最早的块（FLV 签名、
//! `onMetaData`、编码 sequence header 这三样）就被挤掉了，新连接拿到的是中段
//! 字节、连签名都没有，播放器 probe 直接失败。
//!
//! 所以流开头的前 [`HEADER_TARGET_BYTES`] 字节单独留在头保留区，永不淘汰。
//!
//! ## 为什么订阅快照要从最近的关键帧起截
//!
//! FLV 标签没有同步字，从中段 GOP 切入会让严格解复用器判流损坏。头保留区之后
//! 的环尾部必须从最近一个关键帧标签开始。

use std::collections::VecDeque;
use std::sync::Arc;

use vigilrec_media::{element_len, is_video_keyframe_element};

/// 预缓冲环的字节上限（约 2–3 秒）。
pub const PREBUFFER_MAX_BYTES: usize = 512 * 1024;

/// 头保留区的目标字节数（FLV 签名 + `onMetaData` + 编码 sequence header）。
pub const HEADER_TARGET_BYTES: usize = 4096;

/// 单个元素积压超过这个字节数视为数据损坏，退化为原始透传。
///
/// 正常标签载荷远小于此值（一个 IDR 帧通常几十到几百 KB）。真出现 8MB 还凑不齐
/// 一个「元素」，说明 `DataSize` 字段被读错了，继续攒下去只会把内存吃光。
pub const PASSTHROUGH_THRESHOLD_BYTES: usize = 8 * 1024 * 1024;

/// 首块最少要这么长才能判断「是不是 FLV」。
pub const FLV_SIGNATURE_LEN: usize = 3;

/// 把任意字节流重新切成完整 FLV 元素。
///
/// 用法：每次 `read()` 到的字节喂 [`FlvChunker::push`]，拿到若干个
/// `(元素字节, 是否视频关键帧标签)`。
#[derive(Debug)]
pub struct FlvChunker {
    /// 尚未凑成一个完整元素的残留字节。
    pending: Vec<u8>,
    /// 13 字节文件头块是否已经切出去。
    header_done: bool,
    /// 输入不是 FLV（或已判定损坏），退化为原始透传。
    passthrough: bool,
}

impl Default for FlvChunker {
    fn default() -> Self {
        Self::new()
    }
}

impl FlvChunker {
    /// 新建。
    pub fn new() -> Self {
        Self {
            pending: Vec::with_capacity(64 * 1024),
            header_done: false,
            passthrough: false,
        }
    }

    /// 是否已退化为原始透传。
    pub fn is_passthrough(&self) -> bool {
        self.passthrough
    }

    /// 文件头块是否已切出。
    pub fn header_done(&self) -> bool {
        self.header_done
    }

    /// 残留字节数。
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// 喂一段字节，返回可以立刻广播的完整元素。
    ///
    /// 透传模式下原样返回整段（`is_keyframe` 恒 `false`——没有标签边界就没有
    /// 关键帧语义，硬猜会让新订阅从一个非关键帧起播）。
    pub fn push(&mut self, data: &[u8]) -> Vec<(Vec<u8>, bool)> {
        if self.passthrough {
            return vec![(data.to_vec(), false)];
        }
        self.pending.extend_from_slice(data);
        // 首块不足 3 字节时判不了签名，继续等
        if !self.header_done
            && self.pending.len() >= FLV_SIGNATURE_LEN
            && !self.pending.starts_with(b"FLV")
        {
            self.passthrough = true;
        }
        if self.pending.len() > PASSTHROUGH_THRESHOLD_BYTES {
            self.passthrough = true;
        }
        if self.passthrough {
            let rest = std::mem::take(&mut self.pending);
            return if rest.is_empty() {
                Vec::new()
            } else {
                vec![(rest, false)]
            };
        }
        let mut out = Vec::new();
        while let Some(len) = element_len(&self.pending, self.header_done) {
            if self.pending.len() < len {
                break;
            }
            let elem: Vec<u8> = self.pending.drain(..len).collect();
            let key = is_video_keyframe_element(&elem, self.header_done);
            self.header_done = true;
            out.push((elem, key));
        }
        out
    }
}

/// 一个预缓冲条目。
#[derive(Debug, Clone)]
struct Entry {
    /// 完整 FLV 元素字节。
    bytes: Arc<Vec<u8>>,
    /// 是否视频关键帧标签。
    keyframe: bool,
}

/// 单会话的预缓冲：头保留区 + 字节上限环。
#[derive(Debug, Default)]
pub struct RelayBuffer {
    /// 环（按字节上限淘汰最旧）。
    ring: VecDeque<Entry>,
    /// 环当前字节数。
    ring_bytes: usize,
    /// 头保留区。
    header: VecDeque<Arc<Vec<u8>>>,
    /// 头保留区当前字节数。
    header_bytes: usize,
}

impl RelayBuffer {
    /// 新建空缓冲。
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空（会话状态切换时调用，避免把旧内容推给新连接）。
    pub fn clear(&mut self) {
        self.ring.clear();
        self.ring_bytes = 0;
        self.header.clear();
        self.header_bytes = 0;
    }

    /// 环当前字节数。
    pub fn ring_bytes(&self) -> usize {
        self.ring_bytes
    }

    /// 头保留区当前字节数。
    pub fn header_bytes(&self) -> usize {
        self.header_bytes
    }

    /// 环内条目数。
    pub fn ring_len(&self) -> usize {
        self.ring.len()
    }

    /// 推入一个完整元素。
    ///
    /// 头保留区没攒够 [`HEADER_TARGET_BYTES`] 时**只进头保留区、不进环**——
    /// 否则同一段字节会在两处各留一份，晚接入的连接先发头再发环会出现重复标签。
    pub fn push(&mut self, bytes: Arc<Vec<u8>>, keyframe: bool) {
        if self.header_bytes < HEADER_TARGET_BYTES {
            self.header_bytes += bytes.len();
            self.header.push_back(bytes);
            return;
        }
        self.ring_bytes += bytes.len();
        self.ring.push_back(Entry { bytes, keyframe });
        while self.ring_bytes > PREBUFFER_MAX_BYTES {
            let Some(oldest) = self.ring.pop_front() else {
                break;
            };
            self.ring_bytes = self.ring_bytes.saturating_sub(oldest.bytes.len());
        }
    }

    /// 订阅时刻的快照：头保留区全部 + 环尾部（从最近一个关键帧标签起）。
    ///
    /// 环里一个关键帧都没有时**从头给**——宁可让播放器等下一个 IDR，也不能
    /// 给一段没有起播点的数据（那等于让播放器一直黑屏到超时）。
    pub fn snapshot(&self) -> Vec<Arc<Vec<u8>>> {
        let start = self.ring.iter().rposition(|e| e.keyframe).unwrap_or(0);
        self.header
            .iter()
            .cloned()
            .chain(self.ring.iter().skip(start).map(|e| Arc::clone(&e.bytes)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个 FLV 标签（`tag_type` + `data`）。
    fn tag(tag_type: u8, timestamp: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(tag_type);
        let size = (data.len() as u32).to_be_bytes();
        out.extend_from_slice(&size[1..]);
        let ts = timestamp.to_be_bytes();
        out.extend_from_slice(&ts[1..]);
        out.push(ts[0]);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(data);
        let prev = (11u32 + data.len() as u32).to_be_bytes();
        out.extend_from_slice(&prev);
        out
    }

    /// 13 字节文件头块。
    fn header_block() -> Vec<u8> {
        let mut out = vec![b'F', b'L', b'V', 1, 0x05, 0, 0, 0, 9];
        out.extend_from_slice(&[0, 0, 0, 0]);
        out
    }

    /// AVC 关键帧标签。
    fn keyframe_tag(ts: u32) -> Vec<u8> {
        tag(9, ts, &[0x17, 0x01, 0xAA, 0xBB])
    }

    /// AVC 中间帧标签。
    fn inter_tag(ts: u32) -> Vec<u8> {
        tag(9, ts, &[0x27, 0x01, 0xCC, 0xDD])
    }

    #[test]
    fn chunker_emits_the_file_header_block_first() {
        let mut c = FlvChunker::new();
        let mut stream = header_block();
        stream.extend_from_slice(&keyframe_tag(0));
        let out = c.push(&stream);
        assert_eq!(out.len(), 2, "头块 + 一个标签");
        assert_eq!(out[0].0.len(), 13);
        assert!(!out[0].1, "头块不是关键帧标签");
        assert!(out[1].1, "AVC NALU 关键帧");
        assert!(c.header_done());
    }

    #[test]
    fn chunker_never_emits_half_a_tag() {
        let mut c = FlvChunker::new();
        let mut stream = header_block();
        let kf = keyframe_tag(0);
        stream.extend_from_slice(&kf);
        // 只喂到标签中间
        let cut = 13 + kf.len() - 2;
        let out = c.push(&stream[..cut]);
        assert_eq!(out.len(), 1, "只切出头块，标签留着");
        assert_eq!(c.pending_len(), kf.len() - 2);
        // 补齐
        let out = c.push(&stream[cut..]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0.len(), kf.len());
    }

    #[test]
    fn chunker_splits_back_to_back_tags() {
        let mut c = FlvChunker::new();
        let mut stream = header_block();
        stream.extend_from_slice(&keyframe_tag(0));
        stream.extend_from_slice(&inter_tag(40));
        stream.extend_from_slice(&inter_tag(80));
        let out = c.push(&stream);
        assert_eq!(out.len(), 4);
        assert!(out[1].1 && !out[2].1 && !out[3].1);
        assert_eq!(c.pending_len(), 0);
    }

    #[test]
    fn chunker_degrades_to_passthrough_on_non_flv() {
        let mut c = FlvChunker::new();
        let out = c.push(b"not a flv stream at all");
        assert_eq!(out.len(), 1);
        assert!(c.is_passthrough());
        assert_eq!(out[0].0, b"not a flv stream at all".to_vec());
        // 后续原样透传
        let out = c.push(b"more bytes");
        assert_eq!(out[0].0, b"more bytes".to_vec());
    }

    #[test]
    fn chunker_waits_for_three_bytes_before_deciding() {
        let mut c = FlvChunker::new();
        assert!(c.push(b"FL").is_empty(), "不足 3 字节判不了签名");
        assert!(!c.is_passthrough());
        let out = c.push(b"V\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0.len(), 13);
    }

    #[test]
    fn chunker_degrades_when_one_element_overflows() {
        let mut c = FlvChunker::new();
        // 头块 + 一个声称 9MB 载荷的标签头
        let mut stream = header_block();
        let mut bogus = vec![9u8, 0x00, 0x90, 0x00, 0, 0, 0, 0, 0, 0, 0];
        stream.append(&mut bogus);
        c.push(&stream);
        // 再灌到超阈值
        c.push(&vec![0u8; PASSTHROUGH_THRESHOLD_BYTES]);
        assert!(c.is_passthrough(), "积压超阈值退化透传");
    }

    #[test]
    fn buffer_fills_the_header_region_first() {
        let mut b = RelayBuffer::new();
        b.push(Arc::new(header_block()), false);
        assert_eq!(b.header_bytes(), 13);
        assert_eq!(b.ring_len(), 0, "头保留区未满，不进环");
        // 跨过阈值的那一块**整块**进头保留区：拆开发等于把一个标签劈成两半，
        // 晚接入的连接会先收到半个标签再收到另一半
        b.push(Arc::new(vec![0u8; HEADER_TARGET_BYTES]), false);
        assert_eq!(b.header_bytes(), 13 + HEADER_TARGET_BYTES);
        assert_eq!(b.ring_len(), 0, "跨阈值的那块仍在头保留区");
        b.push(Arc::new(vec![1u8; 10]), true);
        assert_eq!(b.ring_len(), 1, "阈值达标之后才进环");
    }

    #[test]
    fn buffer_evicts_oldest_beyond_the_limit() {
        let mut b = RelayBuffer::new();
        b.push(Arc::new(vec![0u8; HEADER_TARGET_BYTES]), false);
        let chunk = PREBUFFER_MAX_BYTES / 4;
        for _ in 0..6 {
            b.push(Arc::new(vec![0u8; chunk]), false);
        }
        assert!(b.ring_bytes() <= PREBUFFER_MAX_BYTES);
        assert_eq!(b.ring_len(), 4, "6 块 128KB 只留 4 块");
    }

    #[test]
    fn snapshot_starts_at_the_latest_keyframe() {
        let mut b = RelayBuffer::new();
        b.push(Arc::new(header_block()), false);
        b.push(Arc::new(vec![0u8; HEADER_TARGET_BYTES]), false);
        b.push(Arc::new(vec![1u8; 10]), false);
        b.push(Arc::new(vec![2u8; 10]), true); // 关键帧
        b.push(Arc::new(vec![3u8; 10]), false);
        b.push(Arc::new(vec![4u8; 10]), false);
        let snap = b.snapshot();
        // 头保留区两块 + 从关键帧起三块
        assert_eq!(snap.len(), 5);
        assert_eq!(*snap[2], vec![2u8; 10]);
        assert_eq!(*snap[4], vec![4u8; 10]);
    }

    #[test]
    fn snapshot_without_any_keyframe_gives_the_whole_ring() {
        let mut b = RelayBuffer::new();
        b.push(Arc::new(vec![0u8; HEADER_TARGET_BYTES]), false);
        b.push(Arc::new(vec![7u8; 10]), false);
        b.push(Arc::new(vec![8u8; 10]), false);
        let snap = b.snapshot();
        assert_eq!(snap.len(), 3);
    }

    #[test]
    fn clear_drops_both_regions() {
        let mut b = RelayBuffer::new();
        b.push(Arc::new(vec![0u8; HEADER_TARGET_BYTES]), false);
        b.push(Arc::new(vec![1u8; 10]), true);
        b.clear();
        assert_eq!(b.header_bytes(), 0);
        assert_eq!(b.ring_bytes(), 0);
        assert!(b.snapshot().is_empty());
    }
}
