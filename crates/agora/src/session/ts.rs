//! Agora 实时 MPEG-TS 同片封装（H.264 Annex-B + Opus）。
//!
//! 录制过程中视频与音频直接写入同一条可见 `.ts` 文件：从首个关键帧起文件就
//! 同时含视频轨和音频轨，不再落裸 `.h264` / `.ogg`，也不再需要隐藏工作目录。
//! 封口后由归档侧按 `output.container` 零转码 remux 为 mp4。

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// TS 包长。
pub(super) const TS_PACKET_SIZE: usize = vigilrec_media::ts::TS_PACKET_SIZE;
/// 视频 PID。
pub(super) const TS_VIDEO_PID: u16 = 0x0100;
/// 音频 PID。
pub(super) const TS_AUDIO_PID: u16 = 0x0101;
/// PMT PID。
pub(super) const TS_PMT_PID: u16 = 0x1000;
/// PAT PID。
pub(super) const TS_PAT_PID: u16 = 0;
/// 表重发间隔（0.5 秒，90kHz）。
const TABLE_INTERVAL: i64 = 45_000;
const WRITE_BUF_BYTES: usize = 256 * 1024;

/// 一条正在录制的 TS 分片（内部可变，供视频/音频两个 sink 共用）。
struct TsPart {
    out: BufWriter<File>,
    continuity: HashMap<u16, u8>,
    last_tables_ms: Option<u32>,
}

impl TsPart {
    fn new(file: File) -> Self {
        Self {
            out: BufWriter::with_capacity(WRITE_BUF_BYTES, file),
            continuity: HashMap::new(),
            last_tables_ms: None,
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }

    fn finish(mut self) -> std::io::Result<()> {
        self.out.flush()?;
        self.out.get_ref().sync_all()
    }

    fn write_video(&mut self, frame: &[u8], pts_ms: u32, key: bool) -> std::io::Result<()> {
        self.ensure_tables(pts_ms, key)?;
        let pts90 = i64::from(pts_ms) * 90;
        let dts90 = pts90;
        // PES：视频流允许 packet_length=0（不定长）。
        let mut pes = vec![0, 0, 1, 0xe0, 0, 0, 0x80, 0xc0, 10];
        pes.extend_from_slice(&ts_timestamp(pts90, 3));
        pes.extend_from_slice(&ts_timestamp(dts90, 1));
        pes.extend_from_slice(frame);
        self.packets(TS_VIDEO_PID, &pes, true, key, dts90)
    }

    fn write_opus(&mut self, payload: &[u8], pts_ms: u32) -> std::io::Result<()> {
        self.ensure_tables(pts_ms, false)?;
        let pts90 = i64::from(pts_ms) * 90;
        let unit = opus_access_unit(payload);
        // 私有流（stream_id=0xBD）+ 5 字节 PTS 头。
        let mut pes = vec![0, 0, 1, 0xbd, 0, 0, 0x80, 0x80, 5];
        pes.extend_from_slice(&ts_timestamp(pts90, 2));
        pes.extend_from_slice(&unit);
        let len = pes.len() - 6;
        if len > 0xffff {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Agora Opus PES 过大：{len} 字节"),
            ));
        }
        pes[4..6].copy_from_slice(&(len as u16).to_be_bytes());
        self.packets(TS_AUDIO_PID, &pes, false, false, 0)
    }

    fn ensure_tables(&mut self, pts_ms: u32, key: bool) -> std::io::Result<()> {
        let due = match self.last_tables_ms {
            None => true,
            Some(last) => key || pts_ms.saturating_sub(last) >= (TABLE_INTERVAL / 90) as u32,
        };
        if due {
            self.write_tables()?;
            self.last_tables_ms = Some(pts_ms);
        }
        Ok(())
    }

    fn write_tables(&mut self) -> std::io::Result<()> {
        let pat = [0u8, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xf0, 0];
        self.section(TS_PAT_PID, &pat)?;
        // PCR 跟随视频 PID；视频 H264(0x1b)，音频 0x06 + Opus registration descriptor。
        let mut pmt = vec![2u8, 0xb0, 0, 0, 1, 0xc1, 0, 0, 0xe1, 0, 0xf0, 0];
        pmt.extend_from_slice(&[0x1b, 0xe1, 0, 0xf0, 0]);
        pmt.extend_from_slice(&[
            0x06, 0xe1, 1, 0xf0, 10, 0x05, 4, b'O', b'p', b'u', b's', 0x7f, 2, 0x80, 2,
        ]);
        pmt[2] = (pmt.len() + 1) as u8;
        self.section(TS_PMT_PID, &pmt)
    }

    fn section(&mut self, pid: u16, data: &[u8]) -> std::io::Result<()> {
        let crc = mpeg_crc32(data);
        let mut section = Vec::with_capacity(data.len() + 5);
        section.push(0);
        section.extend_from_slice(data);
        section.extend_from_slice(&crc.to_be_bytes());
        self.packets(pid, &section, false, false, 0)
    }

    fn packets(
        &mut self,
        pid: u16,
        data: &[u8],
        pcr: bool,
        key: bool,
        dts90: i64,
    ) -> std::io::Result<()> {
        let mut data = data;
        let mut first = true;
        while !data.is_empty() {
            let mut packet = [0xffu8; TS_PACKET_SIZE];
            packet[0] = 0x47;
            packet[1] = ((pid >> 8) as u8 & 0x1f) | if first { 0x40 } else { 0 };
            packet[2] = pid as u8;
            let counter = self.next_continuity(pid);
            packet[3] = 0x10 | (counter & 0x0f);

            let mut adapt = if first && pcr { 8 } else { 0 };
            let n = data.len().min(184 - adapt);
            adapt = 184 - n;
            let mut start = 4;
            if adapt > 0 {
                packet[3] |= 0x20;
                packet[4] = (adapt - 1) as u8;
                start += adapt;
                if adapt > 1 {
                    packet[5] = 0;
                    if first && pcr {
                        packet[5] = 0x10;
                        if key {
                            packet[5] |= 0x40;
                        }
                        let x = (dts90 as u64) & 0x1_ffff_ffff;
                        packet[6] = (x >> 25) as u8;
                        packet[7] = (x >> 17) as u8;
                        packet[8] = (x >> 9) as u8;
                        packet[9] = (x >> 1) as u8;
                        packet[10] = ((x << 7) as u8) | 0x7e;
                        packet[11] = 0;
                    }
                }
            }
            packet[start..start + n].copy_from_slice(&data[..n]);
            data = &data[n..];
            self.out.write_all(&packet)?;
            first = false;
        }
        Ok(())
    }

    fn next_continuity(&mut self, pid: u16) -> u8 {
        let value = self.continuity.get(&pid).copied().unwrap_or(0);
        self.continuity.insert(pid, value.wrapping_add(1));
        value
    }
}

/// H.264 + Opus 实时 TS 输出 hub：视频/音频 sink 共用当前片的同一个 TS 文件。
#[derive(Default)]
pub(super) struct TsHub {
    inner: Mutex<HubInner>,
}

/// 首音频到达前最多缓存的视频帧数（只保留最近一个关键帧起的一段 GOP）。
const MAX_PENDING_FRAMES: usize = 300;
/// 首音频到达前最多缓存的视频字节。
const MAX_PENDING_BYTES: usize = 16 << 20;

/// 首音频到达前的缓存帧。
struct PendingFrame {
    data: Vec<u8>,
    key: bool,
    pts_ms: u32,
}

#[derive(Default)]
struct HubInner {
    path: Option<PathBuf>,
    part: Option<TsPart>,
    clock_start: Option<Instant>,
    paused_total: Duration,
    audio_base_ms: Option<u32>,
    audio_samples: u64,
    /// 当前片是否已经收到首个音频包。未收到前不创建可见 `.ts`，避免无音轨文件。
    audio_ready: bool,
    /// 首音频前缓存的视频 GOP（从关键帧开始）。
    pending_video: VecDeque<PendingFrame>,
    pending_bytes: usize,
    waiting_key: bool,
}

impl TsHub {
    /// 新建共享 hub。
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 指定下一个分片要写入的最终 TS 路径；文件延迟到首帧写入时才创建。
    pub(super) fn begin_part(&self, path: PathBuf) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.path = Some(path);
        g.part = None;
        g.clock_start = None;
        g.paused_total = Duration::ZERO;
        g.audio_base_ms = None;
        g.audio_samples = 0;
        g.audio_ready = false;
        g.pending_video.clear();
        g.pending_bytes = 0;
        g.waiting_key = false;
    }

    /// 当前分片目标路径。
    pub(super) fn current_path(&self) -> Option<PathBuf> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .path
            .clone()
    }

    /// 把一段换轨/重连暂停从媒体时间轴里扣掉（暂停期间音视频都不写）。
    pub(super) fn add_paused(&self, d: Duration) {
        if d.is_zero() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.clock_start.is_some() {
            g.paused_total += d;
        }
    }

    fn media_ms(inner: &HubInner, now: Instant) -> u32 {
        let Some(start) = inner.clock_start else {
            return 0;
        };
        let elapsed = now
            .saturating_duration_since(start)
            .saturating_sub(inner.paused_total);
        u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX)
    }

    /// 启动分片时钟（不创建文件；文件延迟到首音频到达、音视频一起落盘时才创建）。
    pub(super) fn ensure_started(&self, now: Instant) -> std::io::Result<()> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.path.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "Agora TS 分片尚未开始",
            ));
        }
        if g.clock_start.is_none() {
            g.clock_start = Some(now);
        }
        Ok(())
    }

    fn ensure_file(inner: &mut HubInner) -> std::io::Result<()> {
        let Some(path) = inner.path.clone() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "Agora TS 分片尚未开始",
            ));
        };
        if inner.part.is_none() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = File::create(&path)?;
            inner.part = Some(TsPart::new(file));
        }
        Ok(())
    }

    /// 写入一帧视频（完整 Annex-B access unit）。
    ///
    /// 首音频到达前不会创建 `.ts`，只缓存从关键帧开始的一段 GOP；超过内存上限则丢弃
    /// 等待下一个关键帧，确保绝不产出无音轨的可见文件。
    pub(super) fn write_video(&self, frame: &[u8], key: bool, now: Instant) -> std::io::Result<()> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.path.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "Agora TS 分片尚未开始",
            ));
        }
        if g.clock_start.is_none() {
            g.clock_start = Some(now);
        }
        let pts_ms = Self::media_ms(&g, now);
        if !g.audio_ready {
            if key {
                g.pending_video.clear();
                g.pending_bytes = 0;
                g.waiting_key = false;
            }
            if g.waiting_key || (g.pending_video.is_empty() && !key) {
                return Ok(());
            }
            g.pending_bytes = g.pending_bytes.saturating_add(frame.len());
            g.pending_video.push_back(PendingFrame {
                data: frame.to_vec(),
                key,
                pts_ms,
            });
            if g.pending_video.len() > MAX_PENDING_FRAMES || g.pending_bytes > MAX_PENDING_BYTES {
                g.pending_video.clear();
                g.pending_bytes = 0;
                g.waiting_key = true;
            }
            return Ok(());
        }
        Self::ensure_file(&mut g)?;
        g.part
            .as_mut()
            .expect("part guaranteed")
            .write_video(frame, pts_ms, key)
    }

    /// 写入一个 Opus 包（采样数按 48kHz）。首个音频包到达时才创建可见 `.ts`，
    /// 并把缓存 GOP 与音频一起写入；时间轴从首个音频包起按采样累加。
    pub(super) fn write_audio(
        &self,
        payload: &[u8],
        samples_48k: u64,
        now: Instant,
    ) -> std::io::Result<()> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.path.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "Agora TS 分片尚未开始",
            ));
        }
        if g.clock_start.is_none() {
            g.clock_start = Some(now);
        }
        if !g.audio_ready {
            // 必须先确保文件创建成功再置 audio_ready：否则首次 ensure_file 失败时
            // audio_ready 已为真，后续视频走直写分支、pending_video 永远不被消费。
            Self::ensure_file(&mut g)?;
            let pending = std::mem::take(&mut g.pending_video);
            g.pending_bytes = 0;
            if let Some(part) = g.part.as_mut() {
                for f in pending {
                    part.write_video(&f.data, f.pts_ms, f.key)?;
                }
            }
            g.audio_ready = true;
        }
        Self::ensure_file(&mut g)?;
        let now_ms = Self::media_ms(&g, now);
        let base = *g.audio_base_ms.get_or_insert(now_ms);
        let pts_ms = base.saturating_add(u32::try_from(g.audio_samples / 48).unwrap_or(u32::MAX));
        g.part
            .as_mut()
            .expect("part guaranteed")
            .write_opus(payload, pts_ms)?;
        g.audio_samples = g.audio_samples.saturating_add(samples_48k);
        Ok(())
    }

    /// 刷出缓冲（进度采样）。
    pub(super) fn flush(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(part) = g.part.as_mut() {
            let _ = part.flush();
        }
    }

    /// 结束当前分片：flush + sync_all，返回 `(路径, 字节数)`；没写过内容返回 `None`。
    pub(super) fn end_part(&self) -> Option<(PathBuf, u64)> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let path = g.path.take()?;
        let part = g.part.take();
        g.clock_start = None;
        g.paused_total = Duration::ZERO;
        g.audio_base_ms = None;
        g.audio_samples = 0;
        g.audio_ready = false;
        g.pending_video.clear();
        g.pending_bytes = 0;
        g.waiting_key = false;
        let part = part?;
        if let Err(e) = part.finish() {
            tracing::warn!(path = %path.display(), error = %e, "Agora TS 分片收尾失败");
        }
        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Some((path, bytes))
    }
}

/// 33-bit PTS/DTS 编码。
fn ts_timestamp(value: i64, prefix: u8) -> [u8; 5] {
    let x = (value as u64) & 0x1_ffff_ffff;
    [
        (prefix << 4) | ((x >> 29) as u8 & 14) | 1,
        (x >> 22) as u8,
        (x >> 14) as u8 & 0xfe | 1,
        (x >> 7) as u8,
        (x << 1) as u8 | 1,
    ]
}

/// MPEG-2 PSI CRC32。
fn mpeg_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in data {
        crc ^= u32::from(*byte) << 24;
        for _ in 0..8 {
            if crc & 0x8000_0000 != 0 {
                crc = crc << 1 ^ 0x04c1_1db7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Opus access unit 前缀（TS 私有流要求 `0x7f 0xe0` + 长度编码）。
fn opus_access_unit(data: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(data.len() + 3 + data.len() / 255);
    result.extend_from_slice(&[0x7f, 0xe0]);
    let mut remaining = data.len();
    loop {
        if remaining < 255 {
            result.push(remaining as u8);
            break;
        }
        result.push(255);
        remaining -= 255;
    }
    result.extend_from_slice(data);
    result
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn hub_writes_single_ts_with_both_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("room.ts");
        let hub = TsHub::new();
        hub.begin_part(path.clone());
        let now = Instant::now();
        hub.write_video(&[0, 0, 1, 0x65, 1, 2, 3], true, now)
            .unwrap();
        hub.write_audio(&[0xfc, 0xff, 0xfe], 960, now).unwrap();
        let (p, bytes) = hub.end_part().unwrap();
        assert_eq!(p, path);
        assert!(bytes > 188 * 2);
        let data = std::fs::read(&path).unwrap();
        assert_eq!(data.len() % TS_PACKET_SIZE, 0);
        // PMT 含 H264(0x1b) 与 Opus(0x06) 描述符，PAT/PMT 之外有音视频 PES。
        assert!(data.windows(4).any(|w| w == b"Opus"));
        let mut pids = std::collections::HashSet::new();
        for pkt in data.chunks(TS_PACKET_SIZE) {
            let pid = (u16::from(pkt[1] & 0x1f) << 8) | u16::from(pkt[2]);
            pids.insert(pid);
        }
        assert!(pids.contains(&TS_PAT_PID));
        assert!(pids.contains(&TS_PMT_PID));
        assert!(pids.contains(&TS_VIDEO_PID));
        assert!(pids.contains(&TS_AUDIO_PID));
        assert_eq!(
            vigilrec_media::audio::audio_track_present_file(&path),
            Some(true),
            "纯 Rust 音轨闸门必须识别 TS 里的 Opus"
        );
    }

    #[test]
    fn hub_lazy_creates_file_only_once_audio_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/room.ts");
        let hub = TsHub::new();
        hub.begin_part(path.clone());
        let now = Instant::now();
        assert!(!path.exists(), "首帧前不应创建空文件");
        hub.write_video(&[0, 0, 1, 0x65, 9], true, now).unwrap();
        assert!(!path.exists(), "无音轨前绝不能创建可见文件");
        hub.write_audio(&[0xfc, 0xff, 0xfe], 960, now).unwrap();
        assert!(path.exists());
        let (p, bytes) = hub.end_part().unwrap();
        assert_eq!(p, path);
        assert!(bytes > 0);
    }
}
