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

/// TS 包长。
pub const TS_PACKET_SIZE: usize = 188;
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

/// ISO BMFF 的顶层 box 类型。
fn is_iso_box_type(t: &[u8]) -> bool {
    matches!(
        t,
        b"ftyp" | b"styp" | b"moov" | b"moof" | b"mdat" | b"free" | b"skip" | b"wide"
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
    }
}
