//! 媒体面的统一数据模型（`11§6.1` / M-1）。
//!
//! ## 为什么要有这一层
//!
//! 三条录制路径（HLS 分片、FLV 长连接、Agora RTP）产出的东西形态完全不同：
//! HLS 是「init 段 + 一串 moof/mdat」，FLV 是「连续 tag」，Agora 是「一个个
//! 带时间戳的 H264/Opus 包」。如果每条路径各自写自己的落盘代码，就会出现
//! 三份 tfdt 补丁、三份时间轴换算、三份崩溃截断处理——而这三件事恰好是
//! 最容易写错、又最难测的部分。
//!
//! 统一成 [`Chunk`] 三态之后，落盘侧（`crates/capture/src/writer.rs`）只认
//! 这一种输入。`Init` 决定「时间轴按哪个 timescale 走」，`Fragment` 是
//! 「原样追加 + 补 tfdt」，`Packet` 是「先封装成 fMP4 再追加」。
//!
//! ## `Packet` 的 `dts` 为什么不能省
//!
//! B 帧的存在让 `pts != dts`。fMP4 的 `trun` 里写的是**采样时长**、
//! `tfdt` 写的是**解码时间**，两者都基于 dts。只带 pts 会在有 B 帧的流上
//! 把时间轴排成锯齿，播放器表现为「每隔几秒卡一下」。FLV 与 Agora 都
//! 可能带 B 帧，所以 `dts` 是必填字段而不是「有就用」。
//!
//! ## 零拷贝
//!
//! 文档原文写 `Bytes`（零拷贝引用计数）。本项目不引 `bytes` crate——
//! 分片本身是 `Vec<u8>`，从下载到落盘只经过一次所有权转移，多一层
//! `Bytes` 只会多一次原子计数。这里用 `Vec<u8>`，并在 `Chunk` 上提供
//! `into_bytes()` 让需要时能直接取走。

use std::fmt;

/// 轨道类型（`11§6.1` 的 `Track`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Track {
    /// 视频轨。
    Video,
    /// 音频轨。
    Audio,
}

impl Track {
    /// 字符串形式（日志/事件用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
        }
    }

    /// 全部轨道。
    pub fn all() -> [Self; 2] {
        [Self::Video, Self::Audio]
    }
}

impl fmt::Display for Track {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// demux 后的一个音视频包（`11§6.1` 的 `Packet`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    /// 轨道。
    pub track: Track,
    /// 显示时间戳（毫秒，相对会话起点）。
    pub pts: i64,
    /// 解码时间戳（毫秒，相对会话起点）。
    ///
    /// 有 B 帧时 `dts <= pts`。落盘侧按 dts 排 `trun` 采样时长、按
    /// `tfdt` 记解码起点——**只给 pts 会在有 B 帧的流上排出锯齿时间轴**。
    pub dts: i64,
    /// 是否关键帧（视频）/ 是否可独立解码（音频恒 `true`）。
    pub keyframe: bool,
    /// 负载（H264 Annex-B 或 Opus 帧）。
    pub data: Vec<u8>,
}

impl Packet {
    /// 新建。
    pub fn new(track: Track, pts: i64, dts: i64, keyframe: bool, data: Vec<u8>) -> Self {
        Self {
            track,
            pts,
            dts,
            keyframe,
            data,
        }
    }

    /// 新建一个音视频时间戳相同的包（音频、无 B 帧视频）。
    pub fn at(track: Track, ts: i64, keyframe: bool, data: Vec<u8>) -> Self {
        Self::new(track, ts, ts, keyframe, data)
    }

    /// 负载字节数。
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// 是否空包。
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// 时间戳是否有 B 帧重排（`pts != dts`）。
    pub fn is_reordered(&self) -> bool {
        self.pts != self.dts
    }

    /// 重排延迟（毫秒，`pts - dts`，恒 ≥ 0）。
    ///
    /// `pts < dts` 是坏流：返 0 而不是负数，否则下游拿它算缓冲会算出
    /// 负的等待时间。
    pub fn reorder_delay_ms(&self) -> i64 {
        (self.pts - self.dts).max(0)
    }
}

/// 媒体面统一输入（`11§6.1` 的 `Chunk`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chunk {
    /// 初始化段（fMP4 `ftyp`+`moov` / FLV sequence header）。
    ///
    /// **必须最先写**，且一个会话只写一次。它决定后续 `tfdt` 补丁用的
    /// timescale——写晚了前面的分片时间轴全错。
    Init(Vec<u8>),
    /// 分片（fMP4 `moof`+`mdat` / TS 分片）。原样追加 + 补 tfdt。
    Fragment(Vec<u8>),
    /// demux 后的包（Agora / FLV 转封装）。先封装成 fMP4 再追加。
    Packet(Packet),
}

impl Chunk {
    /// 是否是 init 段。
    pub fn is_init(&self) -> bool {
        matches!(self, Self::Init(_))
    }

    /// 是否是分片。
    pub fn is_fragment(&self) -> bool {
        matches!(self, Self::Fragment(_))
    }

    /// 是否是包。
    pub fn is_packet(&self) -> bool {
        matches!(self, Self::Packet(_))
    }

    /// 字节数（`Packet` 返负载长度）。
    pub fn len(&self) -> usize {
        match self {
            Self::Init(b) | Self::Fragment(b) => b.len(),
            Self::Packet(p) => p.len(),
        }
    }

    /// 是否空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 取走字节（`Packet` 返负载）。
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Init(b) | Self::Fragment(b) => b,
            Self::Packet(p) => p.data,
        }
    }

    /// 借用字节。
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Init(b) | Self::Fragment(b) => b,
            Self::Packet(p) => &p.data,
        }
    }

    /// 类型标签（日志用）。
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Init(_) => "init",
            Self::Fragment(_) => "fragment",
            Self::Packet(_) => "packet",
        }
    }
}

/// 落盘结果（`11§6.1` 的 `Artifact`）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Artifact {
    /// 媒体文件路径（空串 = 没产出）。
    pub path: String,
    /// 字节数。
    pub bytes: u64,
    /// 写入的 chunk 数（`Init`/`Fragment`/`Packet` 各算一次）。
    pub chunks: u64,
    /// 是否因异常被截断。
    pub truncated: bool,
}

impl Artifact {
    /// 空产物。
    pub fn empty() -> Self {
        Self::default()
    }

    /// 是否有内容。
    pub fn has_content(&self) -> bool {
        self.bytes > 0 && !self.path.is_empty()
    }
}

/// 落盘接缝（`11§6.1` 的 `MediaSink`）。
///
/// ## 为什么 `finalize` 要 `Box<Self>`
///
/// 落盘实现持有文件句柄与写线程。`finalize` 之后这个 sink 就不该再用，
/// 用 `self: Box<Self>` 在类型层面禁掉「finalize 完又 write 一次」——
/// 那种顺序会让写线程收到一个已关闭通道的 chunk，表现为「最后几秒丢失」。
pub trait MediaSink: Send {
    /// 写入 init 段。
    ///
    /// 重复调用是**幂等**的：第二次起直接返回 `Ok(())`。原因是一个会话
    /// 可能有多个源（换轨 rejoin）各自带 init，但 fMP4 文件只能有一个 moov。
    fn init(&mut self, init: &[u8]) -> Result<(), SinkError>;

    /// 写入一个 chunk。
    fn write(&mut self, chunk: Chunk) -> Result<(), SinkError>;

    /// 收尾并产出结果。
    fn finalize(self: Box<Self>) -> Result<Artifact, SinkError>;
}

/// 落盘错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SinkError {
    /// init 段重复且内容不同。
    ///
    /// 内容相同的重复 init 是正常现象（多源），内容不同意味着「换了一个
    /// 编码参数完全不同的轨」——直接追加会让播放器在切换点花屏或黑屏。
    #[error("init 段冲突：已有 {existing} 字节，新来 {incoming} 字节且内容不同")]
    InitConflict {
        /// 已有 init 的字节数。
        existing: usize,
        /// 新来 init 的字节数。
        incoming: usize,
    },
    /// 还没写 init 就写分片。
    #[error("未写入 init 段就收到 {kind}")]
    MissingInit {
        /// 收到的 chunk 类型。
        kind: &'static str,
    },
    /// 已经收尾。
    #[error("sink 已收尾")]
    Closed,
    /// IO 失败。
    #[error("写入失败：{0}")]
    Io(String),
}

impl SinkError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::InitConflict { .. } => "media.init_conflict",
            Self::MissingInit { .. } => "media.missing_init",
            Self::Closed => "media.sink_closed",
            Self::Io(_) => "media.io_failed",
        }
    }
}

/// 一个只统计不落盘的 sink（测试与干跑用）。
#[derive(Debug, Default)]
pub struct CountingSink {
    init: Option<Vec<u8>>,
    chunks: u64,
    bytes: u64,
    closed: bool,
}

impl CountingSink {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 累计字节。
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// 累计 chunk 数。
    pub fn chunks(&self) -> u64 {
        self.chunks
    }

    /// 是否已收尾。
    pub fn is_closed(&self) -> bool {
        self.closed
    }
}

impl MediaSink for CountingSink {
    fn init(&mut self, init: &[u8]) -> Result<(), SinkError> {
        if self.closed {
            return Err(SinkError::Closed);
        }
        match &self.init {
            None => {
                self.init = Some(init.to_vec());
                self.chunks += 1;
                self.bytes += init.len() as u64;
                Ok(())
            }
            Some(existing) if existing == init => Ok(()),
            Some(existing) => Err(SinkError::InitConflict {
                existing: existing.len(),
                incoming: init.len(),
            }),
        }
    }

    fn write(&mut self, chunk: Chunk) -> Result<(), SinkError> {
        if self.closed {
            return Err(SinkError::Closed);
        }
        if self.init.is_none() {
            return Err(SinkError::MissingInit { kind: chunk.kind() });
        }
        self.chunks += 1;
        self.bytes += chunk.len() as u64;
        Ok(())
    }

    fn finalize(self: Box<Self>) -> Result<Artifact, SinkError> {
        if self.closed {
            return Err(SinkError::Closed);
        }
        Ok(Artifact {
            path: String::new(),
            bytes: self.bytes,
            chunks: self.chunks,
            truncated: false,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn track_labels_are_stable() {
        assert_eq!(Track::Video.as_str(), "video");
        assert_eq!(Track::Audio.as_str(), "audio");
        assert_eq!(Track::all().len(), 2);
        assert_eq!(format!("{}", Track::Video), "video");
    }

    #[test]
    fn packet_without_b_frames_has_equal_timestamps() {
        let p = Packet::at(Track::Video, 1000, true, vec![1, 2, 3]);
        assert_eq!(p.pts, p.dts);
        assert!(!p.is_reordered());
        assert_eq!(p.reorder_delay_ms(), 0);
        assert_eq!(p.len(), 3);
    }

    #[test]
    fn packet_with_b_frames_reports_reorder_delay() {
        let p = Packet::new(Track::Video, 1040, 1000, false, vec![0; 10]);
        assert!(p.is_reordered());
        assert_eq!(p.reorder_delay_ms(), 40);
    }

    #[test]
    fn negative_reorder_is_clamped_to_zero() {
        // pts < dts 是坏流；返负数会让下游算出负的缓冲等待。
        let p = Packet::new(Track::Video, 900, 1000, false, vec![0; 4]);
        assert_eq!(p.reorder_delay_ms(), 0);
    }

    #[test]
    fn chunk_kinds_and_lengths() {
        let i = Chunk::Init(vec![0; 100]);
        let f = Chunk::Fragment(vec![0; 200]);
        let p = Chunk::Packet(Packet::at(Track::Audio, 0, true, vec![0; 50]));
        assert!(i.is_init() && !i.is_fragment() && !i.is_packet());
        assert_eq!(i.len(), 100);
        assert_eq!(f.len(), 200);
        assert_eq!(p.len(), 50);
        assert_eq!(i.kind(), "init");
        assert_eq!(f.kind(), "fragment");
        assert_eq!(p.kind(), "packet");
        assert_eq!(i.as_bytes().len(), 100);
        assert_eq!(p.into_bytes().len(), 50);
    }

    #[test]
    fn empty_chunk_is_detected() {
        assert!(Chunk::Fragment(Vec::new()).is_empty());
        assert!(!Chunk::Init(vec![0]).is_empty());
    }

    #[test]
    fn sink_rejects_fragment_before_init() {
        let mut s = CountingSink::new();
        let err = s.write(Chunk::Fragment(vec![0; 10])).unwrap_err();
        assert_eq!(err.code(), "media.missing_init");
    }

    #[test]
    fn sink_accepts_repeated_identical_init() {
        let mut s = CountingSink::new();
        s.init(&[1, 2, 3]).unwrap();
        s.init(&[1, 2, 3]).unwrap();
        assert_eq!(s.chunks(), 1, "重复的相同 init 不该重复计数");
    }

    #[test]
    fn sink_rejects_conflicting_init() {
        let mut s = CountingSink::new();
        s.init(&[1, 2, 3]).unwrap();
        let err = s.init(&[4, 5, 6, 7]).unwrap_err();
        match err {
            SinkError::InitConflict { existing, incoming } => {
                assert_eq!(existing, 3);
                assert_eq!(incoming, 4);
            }
            other => panic!("期望 InitConflict，实得 {other:?}"),
        }
        assert_eq!(err.code(), "media.init_conflict");
    }

    #[test]
    fn sink_accumulates_bytes_and_chunks() {
        let mut s = CountingSink::new();
        s.init(&[0; 100]).unwrap();
        s.write(Chunk::Fragment(vec![0; 200])).unwrap();
        s.write(Chunk::Packet(Packet::at(
            Track::Audio,
            0,
            true,
            vec![0; 50],
        )))
        .unwrap();
        assert_eq!(s.chunks(), 3);
        assert_eq!(s.bytes(), 350);
        let art = Box::new(s).finalize().unwrap();
        assert_eq!(art.bytes, 350);
        assert_eq!(art.chunks, 3);
        assert!(!art.has_content(), "没有路径不算有内容");
    }

    #[test]
    fn finalized_sink_refuses_more_writes() {
        let mut s = CountingSink::new();
        s.init(&[0; 4]).unwrap();
        // `finalize` 消费 Box，这里用 closed 标记模拟「收尾后仍被调用」。
        s.closed = true;
        assert_eq!(
            s.write(Chunk::Fragment(vec![0; 4])).unwrap_err().code(),
            "media.sink_closed"
        );
    }

    #[test]
    fn artifact_has_content_requires_path_and_bytes() {
        assert!(!Artifact::empty().has_content());
        let a = Artifact {
            path: "/tmp/a.mp4".to_string(),
            bytes: 10,
            chunks: 1,
            truncated: false,
        };
        assert!(a.has_content());
    }

    #[test]
    fn sink_error_codes_are_stable() {
        assert_eq!(SinkError::Closed.code(), "media.sink_closed");
        assert_eq!(SinkError::Io("x".into()).code(), "media.io_failed");
    }
}
