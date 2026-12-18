//! TS 纯 Rust 分片/关键帧探测兜底（M-4）。
//!
//! 当 ffmpeg 不可用（`remux` 失败）时，直接调用 [`vigilrec_media::ts::TsDemuxer`]
//! 解析 TS 的 PAT/PMT/PES，确认流里有视频 PID、关键帧与时间戳，从而判定这份
//! 原始 TS 是否可播、能否作为成品原样保留。这是二期「纯 Rust demux」在捕获
//! 侧的第一个生产接线点，不再停留在 `vigilrec-media` 的 re-export 上。
//!
//! 只读文件头一段（`TS_PROBE_MAX_BYTES`）：裸 TS 没有文件边界，PAT/PMT 会周期
//! 重发，头部足够拿到节目表与若干关键帧，没必要把几十 GB 的流全读进来。
//!
//! **只读不改**：这里不搬运、不转码、不写任何文件，决策交给调用方。

use std::fs::File;
use std::io::Read;
use std::path::Path;

use vigilrec_media::ts::{TsDemuxer, TsSample, TS_PACKET_SIZE, TS_SYNC_BYTE};

/// 单次读取块（188 的整数倍，避免把 TS 包切开喂给 demuxer）。
pub const TS_PROBE_READ_CHUNK: usize = TS_PACKET_SIZE * 512; // 96 KiB

/// 探测字节上限（8 MiB）：足够覆盖多个 PAT/PMT 周期与关键帧间隔。
pub const TS_PROBE_MAX_BYTES: usize = 8 << 20;

/// TS 探测失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TsProbeError {
    /// 读文件失败。
    Io(String),
    /// 头部找不到 TS 同步字节（不是 TS 容器）。
    NoSync,
}

impl std::fmt::Display for TsProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "读 TS 失败：{e}"),
            Self::NoSync => write!(f, "头部找不到 TS 同步字节 0x47"),
        }
    }
}

impl std::error::Error for TsProbeError {}

/// 一次 TS 探测的结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TsFragmentProbe {
    /// demuxer 解出的 PES 样本数（≈分片数）。
    pub samples: u64,
    /// 视频关键帧（IDR）数量。
    pub keyframes: u64,
    /// 连续性计数器断流次数（丢包 indicative）。
    pub discontinuities: u64,
    /// 是否有视频 PID。
    pub has_video: bool,
    /// 是否有音频 PID。
    pub has_audio: bool,
    /// 视频 PID。
    pub video_pid: Option<u16>,
    /// 观测到的最早时间戳（毫秒）。
    pub first_pts_ms: Option<i64>,
    /// 观测到的最晚时间戳（毫秒）。
    pub last_pts_ms: Option<i64>,
}

impl TsFragmentProbe {
    /// 是否可播：有视频 PID、有关键帧、且时间戳可用。
    ///
    /// 三个条件缺一不可——只有 PID 没有关键帧（拿不到首帧）或没有时间戳
    /// （无法定位起播点）的 TS 都不能当成品交付。
    pub fn is_playable(&self) -> bool {
        self.has_video && self.keyframes > 0 && self.first_pts_ms.is_some()
    }

    /// 观测到的时间跨度（毫秒）。
    pub fn span_ms(&self) -> Option<i64> {
        match (self.first_pts_ms, self.last_pts_ms) {
            (Some(a), Some(b)) => Some(b.saturating_sub(a).max(0)),
            _ => None,
        }
    }
}

fn observe(probe: &mut TsFragmentProbe, sample: &TsSample) {
    if sample.stream_type.is_video() && sample.keyframe {
        probe.keyframes += 1;
    }
    if let Some(pts) = sample.pts_ms.or(sample.dts_ms) {
        probe.first_pts_ms = Some(probe.first_pts_ms.map_or(pts, |v| v.min(pts)));
        probe.last_pts_ms = Some(probe.last_pts_ms.map_or(pts, |v| v.max(pts)));
    }
}

/// 用真实 `TsDemuxer` 探测一个 TS 文件（读头部 `TS_PROBE_MAX_BYTES` 字节）。
pub fn probe_ts_fragments(path: &Path) -> Result<TsFragmentProbe, TsProbeError> {
    probe_ts_fragments_limited(path, TS_PROBE_MAX_BYTES)
}

/// ffmpeg 不可用时的纯 Rust 兜底决策：这份 `media` 能否作为可播原始 TS 原样保留。
///
/// 先按文件头 sniff 确保是 TS 容器，再用 [`TsDemuxer`] 探测确认可播。两个条件
/// 都满足才返回 `true`；非 TS、探测不可播、探测失败都返回 `false` 或 `Err`，
/// 由调用方维持原失败语义（绝不落半成品、绝不丢录像）。
///
/// 这是 M-4 在捕获侧的**生产接线点**：`merge.rs` 单片非 mp4 的 ffmpeg 换封装
/// 失败分支调用它，替代原「失败即报错」。
pub fn is_keepable_raw_ts(media: &Path) -> Result<bool, TsProbeError> {
    if vigilrec_media::sniff_file(media) != vigilrec_media::ContainerKind::Ts {
        return Ok(false);
    }
    Ok(probe_ts_fragments(media)?.is_playable())
}

/// 带字节上限的探测（`probe_ts_fragments` 的实现体，便于测试用小样本）。
pub fn probe_ts_fragments_limited(
    path: &Path,
    max_bytes: usize,
) -> Result<TsFragmentProbe, TsProbeError> {
    let mut file = File::open(path).map_err(|e| TsProbeError::Io(e.to_string()))?;
    let mut demuxer = TsDemuxer::new();
    let mut buf = vec![0u8; TS_PROBE_READ_CHUNK];
    let mut probe = TsFragmentProbe::default();
    let mut remaining = max_bytes;
    let mut saw_sync = false;

    while remaining > 0 {
        let want = buf.len().min(remaining);
        let n = file
            .read(&mut buf[..want])
            .map_err(|e| TsProbeError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        let usable = (n / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        if usable == 0 {
            break;
        }
        let chunk = &buf[..usable];
        if !saw_sync {
            saw_sync = chunk
                .as_chunks::<TS_PACKET_SIZE>()
                .0
                .iter()
                .any(|p| p[0] == TS_SYNC_BYTE);
        }
        for sample in demuxer.feed(chunk) {
            observe(&mut probe, &sample);
        }
        remaining -= usable;
    }

    if !saw_sync {
        return Err(TsProbeError::NoSync);
    }

    for sample in demuxer.flush() {
        observe(&mut probe, &sample);
    }
    if let Some(program) = demuxer.program() {
        probe.video_pid = program.video_pid();
        probe.has_video = probe.video_pid.is_some();
        probe.has_audio = program.audio_pid().is_some();
    }
    probe.samples = demuxer.samples();
    probe.discontinuities = demuxer.discontinuities();
    Ok(probe)
}

/// 测试夹具：合成一段含 PAT/PMT + 首帧 IDR 的可播 TS。
///
/// `doc(hidden)`：只给本 crate 与 `vigilrec-capture-archive` 的测试用，
/// 不进公开 API 语义。
#[doc(hidden)]
pub fn fixture_playable_ts() -> Vec<u8> {
    fn pkt(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![TS_SYNC_BYTE];
        let mut b1 = ((pid >> 8) as u8) & 0x1F;
        if pusi {
            b1 |= 0x40;
        }
        p.extend_from_slice(&[b1, (pid & 0xFF) as u8]);
        let room = TS_PACKET_SIZE - 4;
        if payload.len() < room {
            let pad = room - payload.len() - 1;
            p.extend_from_slice(&[0b0011_0000 | cc, pad as u8, 0x00]);
            p.extend(std::iter::repeat_n(0xFF, pad.saturating_sub(1)));
            p.extend_from_slice(payload);
        } else {
            p.push(0b0001_0000 | cc);
            p.extend_from_slice(&payload[..room]);
        }
        p
    }
    fn pat(program: u16, pmt_pid: u16) -> Vec<u8> {
        let mut s = vec![0x00, 0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00];
        s.extend_from_slice(&program.to_be_bytes());
        s.push(0xE0 | ((pmt_pid >> 8) as u8 & 0x1F));
        s.push((pmt_pid & 0xFF) as u8);
        s.extend_from_slice(&[0, 0, 0, 0]);
        s
    }
    fn pmt(program: u16, streams: &[(u8, u16)]) -> Vec<u8> {
        let mut body = vec![0x02];
        let len = 9 + streams.len() * 5 + 4;
        body.extend_from_slice(&[0xB0 | ((len >> 8) as u8 & 0x0F), (len & 0xFF) as u8]);
        body.extend_from_slice(&program.to_be_bytes());
        body.extend_from_slice(&[0xC1, 0x00, 0x00]);
        body.push(0xE0 | ((streams[0].1 >> 8) as u8 & 0x1F));
        body.push((streams[0].1 & 0xFF) as u8);
        body.extend_from_slice(&[0xF0, 0x00]);
        for (st, pid) in streams {
            body.push(*st);
            body.push(0xE0 | ((pid >> 8) as u8 & 0x1F));
            body.push((pid & 0xFF) as u8);
            body.extend_from_slice(&[0xF0, 0x00]);
        }
        body.extend_from_slice(&[0, 0, 0, 0]);
        let mut s = vec![0x00];
        s.extend(body);
        s
    }
    fn encode(v: u64, prefix: u8) -> [u8; 5] {
        [
            (prefix << 4) | (((v >> 29) as u8) & 0x0E) | 0x01,
            ((v >> 22) & 0xFF) as u8,
            (((v >> 14) as u8) & 0xFE) | 0x01,
            ((v >> 7) & 0xFF) as u8,
            (((v << 1) as u8) & 0xFE) | 0x01,
        ]
    }
    fn pes(pts_90k: u64, body: &[u8]) -> Vec<u8> {
        let mut p = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
        p.extend_from_slice(&encode(pts_90k, 0b0011));
        p.extend_from_slice(body);
        p
    }
    fn pes_audio(pts_90k: u64, body: &[u8]) -> Vec<u8> {
        let mut p = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x80, 0x05];
        p.extend_from_slice(&encode(pts_90k, 0b0011));
        p.extend_from_slice(body);
        p
    }
    let mut s = Vec::new();
    s.extend(pkt(0, true, 0, &pat(1, 0x1000)));
    // 视频 + 音频两路：全平台要求录制产物必须含音轨，夹具也要真实带音频 PID。
    s.extend(pkt(
        0x1000,
        true,
        0,
        &pmt(1, &[(0x1B, 0x100), (0x0F, 0x101)]),
    ));
    s.extend(pkt(0x100, true, 0, &pes(0, &[0, 0, 0, 1, 0x65, 0x88])));
    s.extend(pkt(0x100, true, 1, &pes(90_000, &[0, 0, 0, 1, 0x41, 0x88])));
    // 一帧带 ADTS 头的 AAC（ffprobe 看到流类型的实包才会列出音频流）。
    s.extend(pkt(
        0x101,
        true,
        0,
        &pes_audio(0, &[0xFF, 0xF1, 0x50, 0x80, 0x01, 0x1F, 0xFC, 0x21]),
    ));
    s
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use vigilrec_media::ts::{StreamType, TS_PACKET_SIZE as PK, TS_SYNC_BYTE};

    fn packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![TS_SYNC_BYTE];
        let mut b1 = ((pid >> 8) as u8) & 0x1F;
        if pusi {
            b1 |= 0x40;
        }
        p.push(b1);
        p.push((pid & 0xFF) as u8);
        let room = PK - 4;
        if payload.len() < room {
            let pad = room - payload.len() - 1;
            p.push(0b0011_0000 | cc);
            p.push(pad as u8);
            if pad > 0 {
                p.push(0x00);
                p.extend(std::iter::repeat_n(0xFF, pad - 1));
            }
            p.extend_from_slice(payload);
        } else {
            p.push(0b0001_0000 | cc);
            p.extend_from_slice(&payload[..room]);
        }
        assert_eq!(p.len(), PK);
        p
    }

    fn pat_payload(program: u16, pmt_pid: u16) -> Vec<u8> {
        let mut s = vec![0x00, 0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00];
        s.extend_from_slice(&program.to_be_bytes());
        s.push(0xE0 | ((pmt_pid >> 8) as u8 & 0x1F));
        s.push((pmt_pid & 0xFF) as u8);
        s.extend_from_slice(&[0, 0, 0, 0]);
        s
    }

    fn pmt_payload(program: u16, streams: &[(u8, u16)]) -> Vec<u8> {
        let mut body = vec![0x02];
        let section_len = 9 + streams.len() * 5 + 4;
        body.push(0xB0 | ((section_len >> 8) as u8 & 0x0F));
        body.push((section_len & 0xFF) as u8);
        body.extend_from_slice(&program.to_be_bytes());
        body.extend_from_slice(&[0xC1, 0x00, 0x00]);
        body.push(0xE0 | ((streams[0].1 >> 8) as u8 & 0x1F));
        body.push((streams[0].1 & 0xFF) as u8);
        body.extend_from_slice(&[0xF0, 0x00]);
        for (st, pid) in streams {
            body.push(*st);
            body.push(0xE0 | ((pid >> 8) as u8 & 0x1F));
            body.push((pid & 0xFF) as u8);
            body.extend_from_slice(&[0xF0, 0x00]);
        }
        body.extend_from_slice(&[0, 0, 0, 0]);
        let mut s = vec![0x00];
        s.extend(body);
        s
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

    fn pes_payload(pts_90k: u64, body: &[u8]) -> Vec<u8> {
        let mut p = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
        p.extend_from_slice(&encode_ts(pts_90k, 0b0011));
        p.extend_from_slice(body);
        p
    }

    /// 合成一段含 PAT/PMT + 两个视频 PES（首帧 IDR、次帧非 IDR）的 TS。
    fn playable_ts() -> Vec<u8> {
        let mut s = Vec::new();
        s.extend(packet(0, true, 0, &pat_payload(1, 0x1000)));
        s.extend(packet(0x1000, true, 0, &pmt_payload(1, &[(0x1B, 0x100)])));
        s.extend(packet(
            0x100,
            true,
            0,
            &pes_payload(0, &[0, 0, 0, 1, 0x65, 0x88]),
        ));
        s.extend(packet(
            0x100,
            true,
            1,
            &pes_payload(90_000, &[0, 0, 0, 1, 0x41, 0x88]),
        ));
        s
    }

    #[test]
    fn probe_detects_playable_ts() {
        let dir = tempfile::tempdir().unwrap();
        let ts = dir.path().join("session.ts");
        std::fs::write(&ts, playable_ts()).unwrap();
        let got = probe_ts_fragments_limited(&ts, playable_ts().len()).unwrap();
        assert!(got.is_playable());
        assert!(got.has_video);
        assert!(!got.has_audio);
        assert_eq!(got.video_pid, Some(0x100));
        assert_eq!(got.keyframes, 1, "只应有首帧 IDR 一个关键帧");
        assert_eq!(got.samples, 2);
        assert_eq!(got.first_pts_ms, Some(0));
        assert_eq!(got.last_pts_ms, Some(1000));
        assert_eq!(got.span_ms(), Some(1000));
        assert_eq!(got.discontinuities, 0);
    }

    #[test]
    fn probe_rejects_non_ts_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let blob = dir.path().join("blob.bin");
        std::fs::write(&blob, b"not a transport stream").unwrap();
        let err = probe_ts_fragments_limited(&blob, 4096).unwrap_err();
        assert_eq!(err, TsProbeError::NoSync);
    }

    #[test]
    fn probe_marks_ts_without_keyframe_unplayable() {
        let dir = tempfile::tempdir().unwrap();
        let ts = dir.path().join("no_idr.ts");
        let mut s = Vec::new();
        s.extend(packet(0, true, 0, &pat_payload(1, 0x1000)));
        s.extend(packet(0x1000, true, 0, &pmt_payload(1, &[(0x1B, 0x100)])));
        s.extend(packet(
            0x100,
            true,
            0,
            &pes_payload(0, &[0, 0, 0, 1, 0x41, 0x88]),
        ));
        s.extend(packet(
            0x100,
            true,
            1,
            &pes_payload(90_000, &[0, 0, 0, 1, 0x41, 0x88]),
        ));
        std::fs::write(&ts, &s).unwrap();
        let got = probe_ts_fragments_limited(&ts, s.len()).unwrap();
        assert_eq!(got.keyframes, 0);
        assert!(!got.is_playable(), "无 IDR 的 TS 不能当成品");
    }

    #[test]
    fn is_keepable_raw_ts_gates_on_container_and_playability() {
        let dir = tempfile::tempdir().unwrap();
        let ts = dir.path().join("session.ts");
        std::fs::write(&ts, playable_ts()).unwrap();
        assert!(is_keepable_raw_ts(&ts).unwrap(), "可播 TS 应判定为可保留");

        let blob = dir.path().join("blob.bin");
        std::fs::write(&blob, b"not a transport stream at all").unwrap();
        assert!(!is_keepable_raw_ts(&blob).unwrap(), "非 TS 不兜底");
    }

    #[test]
    fn stream_type_video_semantics_match_media() {
        assert!(StreamType::H264.is_video());
        assert!(!StreamType::Aac.is_video());
    }
}
