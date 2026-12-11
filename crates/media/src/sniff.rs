//! 容器嗅探：从文件头几个字节判断「这份录制产物到底是什么」。
//!
//! ## 为什么需要它
//!
//! 录制时我们按协议把分片字节**原样**追加进一个文件（零转码零 remux，红线 P8），
//! 但文件名后缀是启动时按 `output.container` 决定的。两者可能不一致：
//!
//! - HLS 源可能是经典 TS 分片（`0x47` 同步字节），也可能是 fMP4 分片
//!   （`ftyp`/`styp` 起头）；
//! - 同一个平台今天给 fMP4、明天换 TS，配置没法预知。
//!
//! 把 TS 字节存成 `.mp4`，归档后播放器打不开，用户会以为「录制坏了」；
//! 反过来把 fMP4 存成 `.ts` 更糟——有些工具会按 188 字节切包去解，直接乱码。
//!
//! 所以归档前先看真实字节，再决定要不要 `-c copy` 换封装（18§4.3 允许且仅允许
//! `-c copy`，失败就保留原容器并告警，宁可留可播的原始文件也不丢录像）。
//!
//! ## 判定依据（只看头部，不扫全文件）
//!
//! | 容器 | 特征 |
//! |---|---|
//! | TS | 首字节 `0x47`，且 188 / 192 字节处也是 `0x47` |
//! | fMP4 / MP4 | 第 4..8 字节是 `ftyp` / `styp` / `moov` / `moof` / `mdat` |
//! | FLV | 前 3 字节 `FLV` |
//!
//! TS 的 188 字节二次确认是必要的：`0x47` 只有一个字节，任何二进制文件都有
//! 1/256 的概率撞上；两个位置同时命中才可信。

use std::io::Read;
use std::path::Path;

/// TS 包长（复用 `ts` 模块的同一份常量，避免两处各写 188 漂移）。
pub const TS_PACKET_SIZE: usize = crate::ts::TS_PACKET_SIZE;
/// 嗅探需要读的字节数（够看到第二个 TS 包）。
pub const SNIFF_BYTES: usize = TS_PACKET_SIZE * 2;

/// 容器种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerKind {
    /// fMP4 / MP4（ISO BMFF）。
    Mp4,
    /// MPEG-TS。
    Ts,
    /// FLV。
    Flv,
    /// 认不出来（空文件、损坏、或还没写够）。
    Unknown,
}

impl ContainerKind {
    /// 落盘后缀。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Ts => "ts",
            Self::Flv => "flv",
            Self::Unknown => "bin",
        }
    }

    /// 是否可以直接归档（不需要换封装）。
    pub fn is_archive_ready(&self, want: &str) -> bool {
        let want = want.trim().to_ascii_lowercase();
        match self {
            // 认不出来时不动它：拿 `-c copy` 去「修」一个未知文件只会更糟。
            Self::Unknown => true,
            _ => self.as_str() == want,
        }
    }
}

/// 归档前决策：是否需要走 ffmpeg `-c copy` 换封装。
///
/// 决策本身是纯函数（[`ContainerKind::is_archive_ready`]），但「需要换封装」
/// 就是一次 ffmpeg 兜底事件，在这里顺手记进全局指标账本——真正的换封装由
/// 调用方（app 层收尾链）执行，本 crate 不依赖 ffmpeg。
pub fn needs_remux(kind: ContainerKind, want: &str) -> bool {
    let needed = !kind.is_archive_ready(want);
    if needed {
        vigilrec_config::metrics::global().record_ffmpeg_fallback();
    }
    needed
}

/// 从文件头判断容器。
pub fn sniff_head(head: &[u8]) -> ContainerKind {
    if head.len() >= 3 && &head[..3] == b"FLV" {
        return ContainerKind::Flv;
    }
    if head.len() >= 8 && is_iso_box_type(&head[4..8]) {
        return ContainerKind::Mp4;
    }
    // 两个 TS 包位置都要命中 `0x47`；只有第一个命中时更可能是巧合。
    if head.len() > TS_PACKET_SIZE && head[0] == 0x47 && head[TS_PACKET_SIZE] == 0x47 {
        return ContainerKind::Ts;
    }
    if head.len() >= 8 {
        // fMP4 的 init 段有时先出现一个 `free`/`skip` 填充 box，
        // 首个 box 类型不是已知四字符码就再往后看一个 box。
        if let Some(kind) = scan_first_boxes(head) {
            return kind;
        }
    }
    ContainerKind::Unknown
}

/// 读文件头判断容器。
///
/// 只读 [`SNIFF_BYTES`] 字节——录制中的文件可能有几十 GB，全读一遍等于把
/// 磁盘 IO 白送给一个只需要 376 字节的判断。
pub fn sniff_file(path: &Path) -> ContainerKind {
    let Ok(mut f) = std::fs::File::open(path) else {
        return ContainerKind::Unknown;
    };
    let mut buf = vec![0u8; SNIFF_BYTES];
    let mut filled = 0usize;
    // `read` 不保证一次读满，循环到满或 EOF。
    while filled < buf.len() {
        match f.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => break,
        }
    }
    buf.truncate(filled);
    sniff_head(&buf)
}

/// 「只有容器头」判定的读取上限。
///
/// 断流残片与平台单独下发的 `onMetaData` descriptor part 通常在几百字节到
/// 几百 KB；4 MiB 足够覆盖，又不会为一个几十 GB 的文件把整份读进内存。
const HEADER_ONLY_SCAN_MAX: u64 = 4 * 1024 * 1024;

/// 结构判定：文件是否「只有容器头/元数据，没有任何音视频负载」。
///
/// 这是合并侧可播预检的兜底：抖音等平台会在流开头单独下发一个只有 FLV 头 +
/// `onMetaData`、没有一帧媒体的分片，ffprobe 遇到它会直接非零退出
/// （`End of file`），拿不到 `MediaProbe`。若只按「探测失败就拒绝」处理，
/// 这个开录残片会把整组合并永久卡死。
///
/// 返回：
/// - `Some(true)`：确认没有任何音视频负载（可安全当空片跳过）
/// - `Some(false)`：确认有音视频负载（不能当空片）
/// - `None`：无法判定（未知容器 / 结构损坏 / 文件过大），调用方必须保守处理
pub fn is_header_only_file(path: &Path) -> Option<bool> {
    let len = std::fs::metadata(path).ok()?.len();
    if len > HEADER_ONLY_SCAN_MAX {
        return None;
    }
    let mut buf = Vec::with_capacity(len as usize);
    std::fs::File::open(path)
        .ok()?
        .take(HEADER_ONLY_SCAN_MAX)
        .read_to_end(&mut buf)
        .ok()?;
    is_header_only_bytes(&buf)
}

/// 结构判定：**内存里的一段字节**是否「只有容器头/元数据，没有任何音视频负载」。
///
/// 与 [`is_header_only_file`] 同一套语义，供录制侧在写盘前校验片首/分片使用
/// （不必先把可疑字节落盘再扫）。
pub fn is_header_only_bytes(bytes: &[u8]) -> Option<bool> {
    match sniff_head(bytes) {
        ContainerKind::Flv => flv_header_only(bytes),
        ContainerKind::Mp4 => mp4_header_only(bytes),
        ContainerKind::Ts => ts_header_only(bytes),
        // ID3 前导的 TS 首字节不是 `0x47`，`sniff_head` 认不出；这里补一次
        // 容错扫描，避免「有头无媒体」的 TS 空壳漏过合并侧兜底。
        ContainerKind::Unknown if looks_like_ts_bytes(bytes) => ts_header_only(bytes),
        _ => None,
    }
}

/// 片首校验的期望容器。只描述「这段字节应该是什么」，不绑定协议实现。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadContext {
    /// FLV 直链。
    Flv,
    /// 裸 mpegts（RTMP 拉流）。
    Ts,
    /// 已写过 init（`EXT-X-MAP`）的 ISO BMFF 媒体片。
    Fmp4,
    /// 无 init 的 HLS：经典 TS 或自初始化 MP4。
    Auto,
}

/// 片首校验结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadVerdict {
    /// 可以作为片首落盘。
    Playable,
    /// 容器正确，但只有容器头/元数据，没有任何音视频负载。
    HeaderOnly,
    /// 容器与期望不符（如 FLV 链收到 HTML 错误页、fMP4 片段收到 TS）。
    WrongContainer,
    /// 认不出容器，无法证明可播。
    Unknown,
}

/// 统一的片首判定：四条录制链共用同一份「什么算坏开头」口径。
///
/// 纯函数，只读传入字节；调用方仍各自决定「何时调用、丢弃后如何记账」。
pub fn check_head(bytes: &[u8], ctx: HeadContext) -> HeadVerdict {
    let kind = sniff_head(bytes);
    let ts_like = kind == ContainerKind::Ts || looks_like_ts_bytes(bytes);
    let accepted = match ctx {
        HeadContext::Flv => kind == ContainerKind::Flv,
        HeadContext::Ts => ts_like,
        HeadContext::Fmp4 => kind == ContainerKind::Mp4,
        HeadContext::Auto => kind == ContainerKind::Mp4 || ts_like,
    };
    if !accepted {
        return match kind {
            ContainerKind::Unknown => HeadVerdict::Unknown,
            _ => HeadVerdict::WrongContainer,
        };
    }
    match is_header_only_bytes(bytes) {
        Some(true) => HeadVerdict::HeaderOnly,
        _ => HeadVerdict::Playable,
    }
}

/// 片尾校验结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailVerdict {
    /// 最后一个包/tag 完整。
    Complete,
    /// 尾部残缺（半包/半 tag）。
    Truncated,
    /// 无法判定（MP4 / 未知容器 / 窗口不足）。
    Unknown,
}

/// 统一的片尾判定：封闭 part 前确认尾部没有半包/半 tag。
///
/// - TS：长度必须整除 188；
/// - FLV：从尾部 `PreviousTagSize` 反推最后一个 tag，核对 tag 头与长度；
/// - MP4/其它：交给 probe（`Unknown`）。
pub fn check_tail(bytes: &[u8], kind: ContainerKind) -> TailVerdict {
    match kind {
        ContainerKind::Ts => {
            if bytes.is_empty() {
                TailVerdict::Unknown
            } else if bytes.len().is_multiple_of(TS_PACKET_SIZE) {
                TailVerdict::Complete
            } else {
                TailVerdict::Truncated
            }
        }
        ContainerKind::Flv => match flv_tail_complete(bytes) {
            Some(true) => TailVerdict::Complete,
            Some(false) => TailVerdict::Truncated,
            None => TailVerdict::Unknown,
        },
        _ => TailVerdict::Unknown,
    }
}

/// 容错判 TS：前 1 KiB 内存在连续 3 个间隔 188 字节的 `0x47` 同步字节。
///
/// HLS/RTMP 的 TS 分片偶尔带 ID3 前导，`sniff_head` 要求首字节就是 `0x47`，
/// 会误判成 Unknown。这里只用于片首放行与空壳扫描，不改变归档嗅探语义。
pub fn looks_like_ts_bytes(data: &[u8]) -> bool {
    ts_sync_start(data).is_some()
}

/// 找第一个连续 3 个 `0x47`（间隔 188）的同步起点。
fn ts_sync_start(data: &[u8]) -> Option<usize> {
    let limit = data.len().min(1024);
    (0..limit).find(|&start| {
        data[start] == 0x47
            && (0..3).all(|k| {
                let pos = start + k * TS_PACKET_SIZE;
                data.get(pos) == Some(&0x47)
            })
    })
}

/// TS：逐包看 payload 首部是否有音视频 PES（stream_id `0xC0–0xEF`）。
///
/// 只有 PAT/PMT/空包时说明整段没有任何音视频负载，属于「有头无媒体」的空壳；
/// 结构不完整/不足一整包时返回 `None` 保守处理。
fn ts_header_only(bytes: &[u8]) -> Option<bool> {
    // 首字节已是同步字节时直接从 0 开始（`sniff_head` 判 Ts 只需两个同步位）；
    // 否则按 ID3 前导做容错扫描。
    let start = if bytes.first() == Some(&0x47) {
        0
    } else {
        ts_sync_start(bytes)?
    };
    let body = &bytes[start..];
    let mut off = 0usize;
    while off + TS_PACKET_SIZE <= body.len() {
        if body[off] != 0x47 {
            return None;
        }
        let afc = (body[off + 3] >> 4) & 0x03;
        let mut payload = off + 4;
        let end = off + TS_PACKET_SIZE;
        if afc & 0x02 != 0 {
            if payload >= end {
                return None;
            }
            payload += 1 + body[payload] as usize;
        }
        if afc & 0x01 != 0
            && payload + 4 <= end
            && body[payload] == 0
            && body[payload + 1] == 0
            && body[payload + 2] == 1
        {
            // 0xC0–0xDF 音频，0xE0–0xEF 视频；0xBD 私有流（ID3/KLV）不算媒体。
            if matches!(body[payload + 3], 0xC0..=0xEF) {
                return Some(false);
            }
        }
        off += TS_PACKET_SIZE;
    }
    // 尾部必须正好落在包边界；否则可能是读取窗口截断，不能断言「没有媒体」。
    if off == body.len() {
        Some(true)
    } else {
        None
    }
}

/// FLV 尾部完整性：用最后 4 字节的 `PreviousTagSize` 反推并核对最后一个 tag。
///
/// 返回 `None` 表示窗口太短、无法反推（调用方需扩大窗口或放弃判定）。
fn flv_tail_complete(tail: &[u8]) -> Option<bool> {
    if tail.len() < 15 {
        return None;
    }
    let n = tail.len();
    let prev = u32::from_be_bytes(tail[n - 4..].try_into().ok()?) as usize;
    if prev < 11 {
        return Some(false);
    }
    let tag_end = n - 4;
    let tag_start = tag_end.checked_sub(prev)?;
    if tag_start + 11 > tag_end {
        return Some(false);
    }
    let tag_type = tail[tag_start];
    let data_size = ((tail[tag_start + 1] as usize) << 16)
        | ((tail[tag_start + 2] as usize) << 8)
        | tail[tag_start + 3] as usize;
    Some(matches!(tag_type, 8 | 9 | 18) && data_size + 11 == prev)
}

/// 判定一段字节是不是合法的 fMP4 init 段（`EXT-X-MAP` 目标）。
///
/// init 段决定了整个 part 的解码参数，写进 part 头部后无法回退。只有首个有效
/// 顶层 box 是 `ftyp` / `moov` 才算 init；`styp` / `moof` / `mdat` 起头的是
/// 媒体片，被误当 init 写进片首会直接产生不可播的坏开头。
pub fn is_init_segment(bytes: &[u8]) -> bool {
    let mut off = 0usize;
    for _ in 0..3 {
        if off + 8 > bytes.len() {
            return false;
        }
        let size = u32::from_be_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
        match &bytes[off + 4..off + 8] {
            b"ftyp" | b"moov" => return true,
            b"styp" | b"moof" | b"mdat" => return false,
            // `free`/`skip`/`wide` 是填充，继续看下一个 box。
            b"free" | b"skip" | b"wide" if size >= 8 => off += size as usize,
            _ => return false,
        }
    }
    false
}

/// FLV：逐个 tag 走，出现音频(8)/视频(9) tag 即「有媒体」；只有脚本(18) tag
/// 或走到文件尾则「只有头」。结构截断返回 `None`（保守）。
fn flv_header_only(bytes: &[u8]) -> Option<bool> {
    const FLV_HEADER_SIZE: usize = crate::flv::FLV_HEADER_SIZE;
    if bytes.len() < FLV_HEADER_SIZE {
        return Some(true);
    }
    let header_len = u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]) as usize;
    let mut off = if header_len >= FLV_HEADER_SIZE {
        header_len
    } else {
        FLV_HEADER_SIZE
    };
    // PreviousTagSize0
    if off + 4 > bytes.len() {
        return Some(true);
    }
    off += 4;
    while off + 11 <= bytes.len() {
        let tag_type = bytes[off];
        // FLV tag 的 DataSize 是 3 字节大端（tag 头共 11 字节）。
        let data_size = ((bytes[off + 1] as usize) << 16)
            | ((bytes[off + 2] as usize) << 8)
            | bytes[off + 3] as usize;
        if matches!(tag_type, 8 | 9) {
            return Some(false);
        }
        let next = off
            .checked_add(11)?
            .checked_add(data_size)?
            .checked_add(4)?;
        if next > bytes.len() {
            return None;
        }
        off = next;
    }
    Some(true)
}

/// MP4/fMP4：顶层 box 出现 `moof`/`mdat` 即「有媒体」；只有
/// `ftyp`/`styp`/`moov`/`free` 等头/元数据 box 则「只有头」。
fn mp4_header_only(bytes: &[u8]) -> Option<bool> {
    let mut off = 0usize;
    while off + 8 <= bytes.len() {
        let size =
            u32::from_be_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]) as u64;
        let ty = &bytes[off + 4..off + 8];
        if matches!(ty, b"moof" | b"mdat") {
            return Some(false);
        }
        if !is_iso_box_type(ty) {
            return None;
        }
        let box_len = match size {
            0 => u64::try_from(bytes.len() - off).ok()?,
            1 => {
                if off + 16 > bytes.len() {
                    return None;
                }
                u64::from_be_bytes(bytes[off + 8..off + 16].try_into().ok()?)
            }
            n if n >= 8 => n,
            _ => return None,
        };
        let box_len = usize::try_from(box_len).ok()?;
        if box_len == 0 || off.checked_add(box_len)? > bytes.len() {
            return None;
        }
        off += box_len;
    }
    Some(true)
}

/// ISO BMFF 的顶层 box 类型。
///
/// `sidx` / `emsg` 常出现在 CMAF/DASH 媒体片开头（`styp` 之后、`moof` 之前），
/// 不算它们会把合法分片误判成未知容器。
fn is_iso_box_type(t: &[u8]) -> bool {
    matches!(
        t,
        b"ftyp"
            | b"styp"
            | b"moov"
            | b"moof"
            | b"mdat"
            | b"free"
            | b"skip"
            | b"wide"
            | b"sidx"
            | b"emsg"
    )
}

/// 顺着 box 链往后找第一个「有内容含义」的 box 类型。
///
/// 只走前三个 box：`free`/`skip` 填充一般不会连着一长串，走太多只会让
/// 一个随机二进制文件更容易被误判成 mp4。
fn scan_first_boxes(head: &[u8]) -> Option<ContainerKind> {
    let mut off = 0usize;
    for _ in 0..3 {
        if off + 8 > head.len() {
            return None;
        }
        let size = u32::from_be_bytes([head[off], head[off + 1], head[off + 2], head[off + 3]]);
        let ty = &head[off + 4..off + 8];
        if !is_iso_box_type(ty) {
            return None;
        }
        if matches!(ty, b"ftyp" | b"styp" | b"moov" | b"moof" | b"mdat") {
            return Some(ContainerKind::Mp4);
        }
        // `size == 1` 表示 64 位 largesize（后面还有 8 字节），`size == 0`
        // 表示「一直到文件尾」。两种都没法继续顺推。
        if size < 8 {
            return None;
        }
        off += size as usize;
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;

    fn ts_head(packets: usize) -> Vec<u8> {
        let mut v = vec![0u8; TS_PACKET_SIZE * packets];
        for i in 0..packets {
            v[i * TS_PACKET_SIZE] = 0x47;
        }
        v
    }

    #[test]
    fn ts_is_detected_by_two_sync_bytes() {
        assert_eq!(sniff_head(&ts_head(2)), ContainerKind::Ts);
        assert_eq!(sniff_head(&ts_head(3)), ContainerKind::Ts);
    }

    #[test]
    fn single_sync_byte_is_not_enough() {
        // 只有一个 0x47 的二进制文件不该被判成 TS。
        let mut v = vec![0u8; TS_PACKET_SIZE * 2];
        v[0] = 0x47;
        assert_eq!(sniff_head(&v), ContainerKind::Unknown);
    }

    #[test]
    fn fmp4_is_detected_by_ftyp() {
        let mut v = Vec::new();
        v.extend_from_slice(&24u32.to_be_bytes());
        v.extend_from_slice(b"ftyp");
        v.extend_from_slice(b"isom");
        v.extend_from_slice(&[0u8; 12]);
        assert_eq!(sniff_head(&v), ContainerKind::Mp4);
    }

    #[test]
    fn fmp4_after_padding_box_is_still_detected() {
        let mut v = Vec::new();
        // 先一个 8 字节的 `free` 空 box，再跟 `styp`。
        v.extend_from_slice(&8u32.to_be_bytes());
        v.extend_from_slice(b"free");
        v.extend_from_slice(&16u32.to_be_bytes());
        v.extend_from_slice(b"styp");
        v.extend_from_slice(&[0u8; 8]);
        assert_eq!(sniff_head(&v), ContainerKind::Mp4);
    }

    #[test]
    fn flv_is_detected() {
        let mut v = b"FLV".to_vec();
        v.extend_from_slice(&[1, 5, 0, 0, 0, 9]);
        v.extend_from_slice(&[0u8; 8]);
        assert_eq!(sniff_head(&v), ContainerKind::Flv);
    }

    #[test]
    fn empty_and_short_inputs_are_unknown() {
        assert_eq!(sniff_head(&[]), ContainerKind::Unknown);
        assert_eq!(sniff_head(&[0x47]), ContainerKind::Unknown);
        assert_eq!(sniff_head(&[0x00; 4]), ContainerKind::Unknown);
    }

    #[test]
    fn archive_readiness_follows_target_container() {
        assert!(ContainerKind::Ts.is_archive_ready("ts"));
        assert!(!ContainerKind::Ts.is_archive_ready("mp4"));
        assert!(ContainerKind::Mp4.is_archive_ready("mp4"));
        assert!(!ContainerKind::Mp4.is_archive_ready("ts"));
        // 认不出来时不动它——拿 `-c copy` 去「修」未知文件只会更糟。
        assert!(ContainerKind::Unknown.is_archive_ready("mp4"));
    }

    /// `media` 没有 `tempfile` 依赖（它只做解析，不碰目录），
    /// 所以测试用系统临时目录 + 进程号 + 名字保证互不干扰。
    fn tmp_path(name: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("vigilrec-sniff-{}-{name}", std::process::id()));
        p
    }

    #[test]
    fn sniff_file_reads_only_the_head() {
        let p = tmp_path("a.bin");
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(&ts_head(4)).unwrap();
        f.flush().unwrap();
        drop(f);
        assert_eq!(sniff_file(&p), ContainerKind::Ts);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn missing_file_is_unknown() {
        assert_eq!(
            sniff_file(&tmp_path("definitely-not-there.mp4")),
            ContainerKind::Unknown
        );
        assert_eq!(
            is_header_only_file(&tmp_path("definitely-not-there.mp4")),
            None
        );
    }

    /// 平台在流开头单独下发的 descriptor part：FLV 头 + 一个 script tag
    /// （onMetaData），没有音视频 tag。ffprobe 会直接 `End of file`。
    fn flv_with_tag(tag_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = b"FLV".to_vec();
        v.extend_from_slice(&[1, 5, 0, 0, 0, 9]);
        v.extend_from_slice(&[0u8; 4]); // PreviousTagSize0
        v.push(tag_type);
        v.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]); // 3 字节 dataSize
        v.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0]); // timestamp + streamId
        v.extend_from_slice(payload);
        v.extend_from_slice(&[0u8; 4]); // PreviousTagSize
        v
    }

    #[test]
    fn flv_metadata_only_is_header_only() {
        let p = tmp_path("meta-only.flv");
        std::fs::write(&p, flv_with_tag(18, b"\x02\x00\x0aonMetaData")).unwrap();
        assert_eq!(is_header_only_file(&p), Some(true));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn flv_with_media_tag_is_not_header_only() {
        let p = tmp_path("media.flv");
        std::fs::write(&p, flv_with_tag(9, b"\x17\x00\x00\x00\x00")).unwrap();
        assert_eq!(is_header_only_file(&p), Some(false));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn mp4_init_only_is_header_only() {
        let mut v = Vec::new();
        // ftyp: 4 字节 size + 4 字节 type + 4 字节 major_brand = 12
        v.extend_from_slice(&12u32.to_be_bytes());
        v.extend_from_slice(b"ftyp");
        v.extend_from_slice(b"isom");
        v.extend_from_slice(&8u32.to_be_bytes());
        v.extend_from_slice(b"moov");
        let p = tmp_path("init-only.mp4");
        std::fs::write(&p, &v).unwrap();
        assert_eq!(is_header_only_file(&p), Some(true));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn mp4_with_mdat_is_not_header_only() {
        let mut v = Vec::new();
        v.extend_from_slice(&12u32.to_be_bytes());
        v.extend_from_slice(b"ftyp");
        v.extend_from_slice(b"isom");
        v.extend_from_slice(&8u32.to_be_bytes());
        v.extend_from_slice(b"mdat");
        let p = tmp_path("media.mp4");
        std::fs::write(&p, &v).unwrap();
        assert_eq!(is_header_only_file(&p), Some(false));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn header_only_bytes_matches_file_verdict() {
        let init = {
            let mut v = Vec::new();
            v.extend_from_slice(&12u32.to_be_bytes());
            v.extend_from_slice(b"ftyp");
            v.extend_from_slice(b"isom");
            v.extend_from_slice(&8u32.to_be_bytes());
            v.extend_from_slice(b"moov");
            v
        };
        assert_eq!(is_header_only_bytes(&init), Some(true));
        assert_eq!(
            is_header_only_bytes(&flv_with_tag(18, b"\x02\x00\x0aonMetaData")),
            Some(true)
        );
        assert_eq!(
            is_header_only_bytes(&flv_with_tag(9, b"\x17\x00\x00\x00\x00")),
            Some(false)
        );
        // 只有同步字节、没有任何 PES 的 TS 是空壳（有头无媒体）。
        assert_eq!(is_header_only_bytes(&ts_head(2)), Some(true));
    }

    #[test]
    fn init_segment_requires_ftyp_or_moov_head() {
        let box_bytes = |ty: &[u8; 4], payload: &[u8]| {
            let mut v = Vec::new();
            v.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            v.extend_from_slice(ty);
            v.extend_from_slice(payload);
            v
        };
        assert!(is_init_segment(&box_bytes(b"ftyp", b"isom")));
        assert!(is_init_segment(&box_bytes(b"moov", &[0u8; 16])));
        // 前面允许 free 填充。
        let mut padded = {
            let mut v = Vec::new();
            v.extend_from_slice(&8u32.to_be_bytes());
            v.extend_from_slice(b"free");
            v
        };
        padded.extend_from_slice(&box_bytes(b"ftyp", b"isom"));
        assert!(is_init_segment(&padded));
        // 媒体片不是 init。
        assert!(!is_init_segment(&box_bytes(b"styp", b"isom")));
        assert!(!is_init_segment(&box_bytes(b"moof", &[0u8; 16])));
        assert!(!is_init_segment(&box_bytes(b"mdat", &[0u8; 16])));
        // 非 ISO BMFF 一律拒绝。
        assert!(!is_init_segment(&ts_head(2)));
        assert!(!is_init_segment(b"<html>502 bad gateway</html>"));
        assert!(!is_init_segment(&[]));
    }

    /// 构造一个 188 字节 TS 包：`pid` 决定流，`stream_id = Some` 时 payload
    /// 首部放 PES 起始码（`00 00 01 sid`），否则整包填 `0xFF`（无媒体负载）。
    fn ts_packet(pid: u16, stream_id: Option<u8>) -> [u8; TS_PACKET_SIZE] {
        let mut p = [0xFFu8; TS_PACKET_SIZE];
        p[0] = 0x47;
        p[1] = (pid >> 8) as u8 & 0x1F;
        p[2] = (pid & 0xFF) as u8;
        p[3] = 0x10; // adaptation_field_control = 仅 payload
        if let Some(sid) = stream_id {
            p[4..8].copy_from_slice(&[0, 0, 1, sid]);
        }
        p
    }

    fn ts_stream(pid: u16, stream_id: Option<u8>, packets: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(TS_PACKET_SIZE * packets);
        for _ in 0..packets {
            v.extend_from_slice(&ts_packet(pid, stream_id));
        }
        v
    }

    /// 带正确 `PreviousTagSize` 的 FLV（供片尾完整性判定用）。
    fn flv_with_prev(tag_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = b"FLV".to_vec();
        v.extend_from_slice(&[1, 5, 0, 0, 0, 9]);
        v.extend_from_slice(&[0u8; 4]); // PreviousTagSize0
        v.push(tag_type);
        v.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        v.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0]); // timestamp + streamId
        v.extend_from_slice(payload);
        v.extend_from_slice(&((payload.len() + 11) as u32).to_be_bytes());
        v
    }

    #[test]
    fn ts_header_only_detects_media_free_stream() {
        // 只有 PAT/空包（没有 PES 起始码）= 有头无媒体。
        assert_eq!(is_header_only_bytes(&ts_stream(0, None, 3)), Some(true));
        // 视频/音频 PES 都算媒体。
        assert_eq!(
            is_header_only_bytes(&ts_stream(0x100, Some(0xE0), 3)),
            Some(false)
        );
        assert_eq!(
            is_header_only_bytes(&ts_stream(0x101, Some(0xC0), 3)),
            Some(false)
        );
        // 私有流 ID（0xBD，ID3/KLV）不算媒体。
        assert_eq!(
            is_header_only_bytes(&ts_stream(0x102, Some(0xBD), 3)),
            Some(true)
        );
    }

    #[test]
    fn check_head_applies_container_and_media_rules() {
        let video_ts = ts_stream(0x100, Some(0xE0), 3);
        let pat_ts = ts_stream(0, None, 3);

        assert_eq!(
            check_head(&video_ts, HeadContext::Ts),
            HeadVerdict::Playable
        );
        assert_eq!(
            check_head(&pat_ts, HeadContext::Ts),
            HeadVerdict::HeaderOnly
        );
        // Auto（无 init HLS）放行 TS。
        assert_eq!(
            check_head(&video_ts, HeadContext::Auto),
            HeadVerdict::Playable
        );
        // 期望 FLV 却收到 TS = 错容器。
        assert_eq!(
            check_head(&video_ts, HeadContext::Flv),
            HeadVerdict::WrongContainer
        );
        // HTML 错误页认不出容器。
        assert_eq!(
            check_head(b"<html>502 bad gateway</html>", HeadContext::Ts),
            HeadVerdict::Unknown
        );
    }

    #[test]
    fn check_head_requires_matching_container_for_fmp4() {
        let mut ftyp_mdat = Vec::new();
        ftyp_mdat.extend_from_slice(&12u32.to_be_bytes());
        ftyp_mdat.extend_from_slice(b"ftyp");
        ftyp_mdat.extend_from_slice(b"isom");
        ftyp_mdat.extend_from_slice(&8u32.to_be_bytes());
        ftyp_mdat.extend_from_slice(b"mdat");
        assert_eq!(
            check_head(&ftyp_mdat, HeadContext::Fmp4),
            HeadVerdict::Playable
        );
        assert_eq!(
            check_head(&ts_stream(0x100, Some(0xE0), 3), HeadContext::Fmp4),
            HeadVerdict::WrongContainer
        );
    }

    #[test]
    fn flv_check_head_separates_metadata_and_media() {
        assert_eq!(
            check_head(
                &flv_with_prev(18, b"\x02\x00\x0aonMetaData"),
                HeadContext::Flv
            ),
            HeadVerdict::HeaderOnly
        );
        assert_eq!(
            check_head(&flv_with_prev(9, b"\x17\x00\x00\x00\x00"), HeadContext::Flv),
            HeadVerdict::Playable
        );
    }

    #[test]
    fn check_tail_ts_requires_packet_alignment() {
        assert_eq!(
            check_tail(&ts_stream(0x100, Some(0xE0), 3), ContainerKind::Ts),
            TailVerdict::Complete
        );
        let mut ragged = ts_stream(0x100, Some(0xE0), 3);
        ragged.push(0x47);
        assert_eq!(
            check_tail(&ragged, ContainerKind::Ts),
            TailVerdict::Truncated
        );
        assert_eq!(check_tail(&[], ContainerKind::Ts), TailVerdict::Unknown);
    }

    #[test]
    fn check_tail_flv_verifies_last_tag() {
        let full = flv_with_prev(9, b"\x17\x00\x00\x00\x00");
        assert_eq!(check_tail(&full, ContainerKind::Flv), TailVerdict::Complete);
        // 削掉尾部一字节即视为残缺（不能判成完整）。
        let cut = &full[..full.len() - 1];
        assert_ne!(check_tail(cut, ContainerKind::Flv), TailVerdict::Complete);
        assert_eq!(check_tail(&[], ContainerKind::Flv), TailVerdict::Unknown);
    }

    #[test]
    fn looks_like_ts_accepts_id3_lead_in() {
        let mut v = vec![0u8; 10]; // 模拟 ID3 前导
        v.extend_from_slice(&ts_stream(0x100, Some(0xE0), 3));
        assert!(looks_like_ts_bytes(&v));
        // 容错后 `check_head` 仍能还原出 TS 媒体。
        assert_eq!(check_head(&v, HeadContext::Ts), HeadVerdict::Playable);
        // 纯随机字节不该被当成 TS。
        assert!(!looks_like_ts_bytes(b"<html>502 bad gateway</html>"));
    }
}
