//! 音轨存在性探测（纯 Rust、只读头部）：全平台「无音频不得产出」的统一判定内核。
//!
//! 录制/封口/收尾/合并都用这一个口径：
//! - TS：解 PAT/PMT 看音频 PID；
//! - FLV：文件头声明音频位 + 扫描 tag 是否出现 Audio tag；
//! - MP4/fMP4：`moov → trak → mdia → hdlr`，`handler_type == "soun"`。
//!
//! 返回 `Option<bool>`：`Some(true)` 有音轨、`Some(false)` 明确无音轨、`None` 无法判定
//! （容器未知、头部窗口内没解析到必要 box/表、读文件失败）。调用方只在 `Some(false)`
//! 时拒绝产出，`None` 交给 ffprobe / 后续校验兜底，避免误杀。

use std::io::Read;
use std::path::Path;

use crate::boxed::{scan_children, scan_top_level};
use crate::flv::{next_tag, FlvHeader, TagType};
use crate::sniff::{looks_like_ts_bytes, sniff_head, ContainerKind};
use crate::ts::TsDemuxer;

/// 从路径读头部做判断时最多读取的字节数。
///
/// 足够覆盖：FLV 前导与若干媒体 tag、TS 多个 PAT/PMT 周期、fMP4 init（moov）。
pub const AUDIO_PROBE_MAX_BYTES: usize = 4 << 20;
/// TS 解音频 PID 最多喂给 demuxer 的字节（PAT/PMT 周期通常 < 1s）。
const TS_AUDIO_PROBE_MAX_BYTES: usize = 1 << 20;

/// 路径版：读文件头部判断是否含音频轨（只读前 [`AUDIO_PROBE_MAX_BYTES`] 字节）。
///
/// 文件读失败 / 容器无法识别 / 头部窗口内关键表缺失时返回 `None`。
pub fn audio_track_present_file(path: &Path) -> Option<bool> {
    let (head, complete) = read_head(path, AUDIO_PROBE_MAX_BYTES)?;
    audio_track_present_in(&head, complete)
}

/// 字节版：对一段媒体头/分片字节判断是否含音频轨。
///
/// `complete == false` 表示只拿到头部窗口（文件后面可能还有内容）；FLV 等
/// 「没扫到音频 tag」的情况在非完整窗口下返回 `None`，避免误杀。
pub fn audio_track_present_in(bytes: &[u8], complete: bool) -> Option<bool> {
    let kind = sniff_head(bytes);
    if kind == ContainerKind::Ts || looks_like_ts_bytes(bytes) {
        return ts_audio(bytes);
    }
    match kind {
        ContainerKind::Flv => flv_audio(bytes, complete),
        ContainerKind::Mp4 => mp4_audio(bytes),
        _ => None,
    }
}

/// HLS/DASH 首个媒体片判定：`init` 是已写/将写的 `EXT-X-MAP` 字节（无 init 传 `None`）。
///
/// fMP4 以 init 里的 `moov` 轨道表为准；TS/自初始化 MP4 直接看媒体片字节。
pub fn audio_track_in_session(init: Option<&[u8]>, media: &[u8]) -> Option<bool> {
    if let Some(init) = init {
        if let Some(v) = mp4_audio(init) {
            return Some(v);
        }
    }
    if sniff_head(media) == ContainerKind::Ts || looks_like_ts_bytes(media) {
        return ts_audio(media);
    }
    if matches!(sniff_head(media), ContainerKind::Mp4) {
        return mp4_audio(media);
    }
    None
}

/// 协议侧（RTMP/BIGO 等）批量喂字节时用：TS 字节直接判音频 PID，未解析到 PAT/PMT 返回 `None`。
pub fn ts_audio_track_present(bytes: &[u8]) -> Option<bool> {
    ts_audio(bytes)
}

fn read_head(path: &Path, max: usize) -> Option<(Vec<u8>, bool)> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut out = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    let mut complete = false;
    while out.len() < max {
        let want = (max - out.len()).min(buf.len());
        match file.read(&mut buf[..want]) {
            Ok(0) => {
                complete = true;
                break;
            }
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(_) => return None,
        }
    }
    Some((out, complete))
}

fn ts_audio(bytes: &[u8]) -> Option<bool> {
    let limit = bytes.len().min(TS_AUDIO_PROBE_MAX_BYTES);
    let mut demuxer = TsDemuxer::new();
    for chunk in bytes[..limit].chunks(64 * 1024) {
        let _ = demuxer.feed(chunk);
        if let Some(program) = demuxer.program() {
            return Some(program.audio_pid().is_some());
        }
    }
    demuxer.program().map(|p| p.audio_pid().is_some())
}

fn flv_audio(bytes: &[u8], complete: bool) -> Option<bool> {
    let header = FlvHeader::parse(bytes).ok()?;
    // 文件头（9B）+ PreviousTagSize0（4B）后紧接第一个 tag。
    let mut off = (header.data_offset as usize).saturating_add(4);
    let mut saw_video = false;
    while off + 11 + 4 <= bytes.len() {
        match next_tag(bytes, off) {
            Ok(Some(tag)) => {
                if matches!(tag.tag_type, TagType::Audio) {
                    return Some(true);
                }
                if matches!(tag.tag_type, TagType::Video) {
                    saw_video = true;
                }
                off = tag.offset.saturating_add(tag.total_len);
            }
            // 数据不足（窗口被截断）或结构损坏：结束扫描。
            Ok(None) | Err(_) => break,
        }
    }
    if !header.has_audio() {
        return Some(false);
    }
    if complete {
        // 整个文件都在窗口内且没有任何 Audio tag：明确无音轨。
        return Some(false);
    }
    // 头部窗口内只见过视频 tag（或什么都没有）：音频可能稍后到达，交给后续
    // 封口/收尾校验兜底，这里不误杀。
    let _ = saw_video;
    None
}

fn mp4_audio(bytes: &[u8]) -> Option<bool> {
    let moov = scan_top_level(bytes).into_iter().find(|b| b.is(b"moov"))?;
    let mut saw_trak = false;
    for trak in scan_children(bytes, &moov) {
        if !trak.is(b"trak") {
            continue;
        }
        saw_trak = true;
        for child in scan_children(bytes, &trak) {
            if !child.is(b"mdia") {
                continue;
            }
            for m in scan_children(bytes, &child) {
                if !m.is(b"hdlr") {
                    continue;
                }
                // hdlr: version+flags(4) + pre_defined(4) + handler_type(4)
                let body = m.body_offset();
                if body + 12 <= bytes.len() && &bytes[body + 8..body + 12] == b"soun" {
                    return Some(true);
                }
            }
        }
    }
    if saw_trak {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::boxed::scan_top_level;
    use crate::flv::{write_tag, FlvTag, FLV_HEADER_SIZE};
    use crate::ts::{parse_pmt, TS_PACKET_SIZE, TS_SYNC_BYTE};

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut body = vec![0u8; 8];
        body.extend_from_slice(handler);
        body.extend_from_slice(&[0u8; 12]);
        boxed(b"hdlr", &body)
    }

    fn mp4_with_tracks(handlers: &[&[u8; 4]]) -> Vec<u8> {
        let mut moov_body = Vec::new();
        for h in handlers {
            let mut trak_body = Vec::new();
            let mut mdia_body = hdlr(h);
            mdia_body.extend_from_slice(&boxed(b"minf", &[]));
            trak_body.extend_from_slice(&boxed(b"mdia", &mdia_body));
            moov_body.extend_from_slice(&boxed(b"trak", &trak_body));
        }
        let mut out = boxed(b"ftyp", b"isom\0\0\0\0isom");
        out.extend_from_slice(&boxed(b"moov", &moov_body));
        out
    }

    fn ts_packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![TS_SYNC_BYTE];
        let mut b1 = ((pid >> 8) as u8) & 0x1f;
        if pusi {
            b1 |= 0x40;
        }
        p.push(b1);
        p.push((pid & 0xff) as u8);
        let room = TS_PACKET_SIZE - 4;
        if payload.len() < room {
            let pad = room - payload.len() - 1;
            p.push(0b0011_0000 | (cc & 0x0f));
            p.push(pad as u8);
            if pad > 0 {
                p.push(0x00);
                p.extend(std::iter::repeat_n(0xff, pad - 1));
            }
            p.extend_from_slice(payload);
        } else {
            p.push(0b0001_0000 | (cc & 0x0f));
            p.extend_from_slice(&payload[..room]);
        }
        p
    }

    fn ts_with_pmt(streams: &[(u8, u16)]) -> Vec<u8> {
        let mut pat = vec![
            0u8, 0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xf0, 0x00,
        ];
        pat.extend_from_slice(&[0, 0, 0, 0]);
        let mut pmt = vec![0x00, 0x02];
        let section_len = 9 + streams.len() * 5 + 4;
        pmt.push(0xb0 | ((section_len >> 8) as u8 & 0x0f));
        pmt.push((section_len & 0xff) as u8);
        pmt.extend_from_slice(&[0x00, 0x01, 0xc1, 0x00, 0x00]);
        pmt.push(0xe0 | ((streams[0].1 >> 8) as u8 & 0x1f));
        pmt.push((streams[0].1 & 0xff) as u8);
        pmt.extend_from_slice(&[0xf0, 0x00]);
        for (st, pid) in streams {
            pmt.push(*st);
            pmt.push(0xe0 | ((pid >> 8) as u8 & 0x1f));
            pmt.push((pid & 0xff) as u8);
            pmt.extend_from_slice(&[0xf0, 0x00]);
        }
        pmt.extend_from_slice(&[0, 0, 0, 0]);
        let mut out = Vec::new();
        out.extend(ts_packet(0, true, 0, &pat));
        out.extend(ts_packet(0x1000, true, 0, &pmt));
        out
    }

    #[test]
    fn mp4_audio_detection_by_hdlr() {
        let both = mp4_with_tracks(&[b"vide", b"soun"]);
        assert_eq!(mp4_audio(&both), Some(true));
        let video_only = mp4_with_tracks(&[b"vide"]);
        assert_eq!(mp4_audio(&video_only), Some(false));
        assert_eq!(mp4_audio(&boxed(b"ftyp", b"isom")), None);
    }

    #[test]
    fn ts_audio_detection_by_pmt() {
        let both = ts_with_pmt(&[(0x1B, 0x100), (0x0F, 0x101)]);
        assert_eq!(ts_audio(&both), Some(true));
        let video_only = ts_with_pmt(&[(0x1B, 0x100)]);
        assert_eq!(ts_audio(&video_only), Some(false));
        assert_eq!(ts_audio(&[0u8; 16]), None);
    }

    #[test]
    fn flv_audio_detection_scans_tags() {
        let header = FlvHeader {
            version: 1,
            flags: 0x05,
            data_offset: FLV_HEADER_SIZE as u32,
        };
        let mut data = header.to_bytes().to_vec();
        // PreviousTagSize0
        data.extend_from_slice(&[0, 0, 0, 0]);
        // 一个视频 tag（不补 sequence header，仅用于扫描）
        let vtag = FlvTag {
            tag_type: TagType::Video,
            timestamp: 0,
            data: &[0x17, 0, 0, 0, 0],
            offset: 0,
            total_len: 0,
        };
        write_tag(&mut data, &vtag, 0);
        assert_eq!(
            flv_audio(&data, true),
            Some(false),
            "只有视频 tag 应判无音轨"
        );
        let atag = FlvTag {
            tag_type: TagType::Audio,
            timestamp: 10,
            data: &[0xAF, 0],
            offset: 0,
            total_len: 0,
        };
        write_tag(&mut data, &atag, 10);
        assert_eq!(flv_audio(&data, false), Some(true));
        // 头部声明无音频且窗口未完整：直接判定无音轨
        let mut no_audio_header = header;
        no_audio_header.flags = 0x01;
        let mut bytes = no_audio_header.to_bytes().to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(flv_audio(&bytes, false), Some(false));
    }

    #[test]
    fn session_init_with_audio_track() {
        let init = mp4_with_tracks(&[b"vide", b"soun"]);
        let media = boxed(b"moof", &[]);
        assert_eq!(audio_track_in_session(Some(&init), &media), Some(true));
        let init_no_audio = mp4_with_tracks(&[b"vide"]);
        assert_eq!(
            audio_track_in_session(Some(&init_no_audio), &media),
            Some(false)
        );
        // 无 init 的 TS 分片按 PMT 判断
        let ts = ts_with_pmt(&[(0x1B, 0x100)]);
        assert_eq!(audio_track_in_session(None, &ts), Some(false));
    }

    #[test]
    fn parse_pmt_sanity_matches_our_fixture() {
        let ts = ts_with_pmt(&[(0x1B, 0x100), (0x0F, 0x101)]);
        let payload = crate::ts::payload_of(&ts[TS_PACKET_SIZE..]).unwrap();
        let prog = parse_pmt(payload, 0x1000).unwrap();
        assert_eq!(prog.audio_pid(), Some(0x101));
        let _ = scan_top_level(&[]);
    }
}
