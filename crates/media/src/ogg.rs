//! Ogg Opus 封装（`11§6.5.5` 音频轨落盘）。
//!
//! Agora 的音频轨是 Opus RTP，裸 Opus 没有容器就没法交给 ffmpeg 封装
//! （ffmpeg 没有 raw opus demuxer，`-f opus` 不存在）。参考实现用
//! `github.com/pion/webrtc/v4/pkg/media/oggwriter` 把 Opus 包写进 Ogg，
//! 这里按 RFC 3533（Ogg 封装）+ RFC 7845（Opus in Ogg）自实现同样的东西。
//!
//! ## 为什么必须自己写而不是等 ffmpeg
//!
//! 录制路径要**实时**把 RTP 包写进文件（红线 P8 零转码、录制路径不调 ffmpeg）。
//! 让 ffmpeg 从管道读 raw opus 再封装，等于在录制主路径上起外部进程，
//! 进程一崩整段音频就没了。
//!
//! ## 三个容易写错的地方
//!
//! 1. **CRC 是 Ogg 自己的变体**：多项式 `0x04c11db7`、初值 0、不反射、不做
//!    最终异或。用 `crc32fast` 或 zlib 的 CRC-32 算出来的值完全不同，写进去
//!    ffmpeg 直接报 `Ogg page checksum mismatch` 并丢掉整个文件。
//! 2. **`granule_position` 是累计采样数而不是本页采样数**：写成本页的会让
//!    播放器在第 2 页之后时间轴归零，表现为「每秒从头开始播」。
//! 3. **`pre_skip` 只能是编码器真实的 lookahead**：Agora 不下发这个值，
//!    按 Opus 规范的 6.5ms（48kHz 下 312 采样）填。填 0 会让整条音轨比视频
//!    早 6.5ms，长录制累积不显著；填 3840（某些 muxer 的习惯值）会让音频
//!    整体晚 80ms，口型对不上。
//!
//! ## 与参考实现的差别
//!
//! Pion 的 oggwriter 每收到一个 RTP 包就写一页（一页一包）。这里**攒页**：
//! 攒够 1 秒或 255 个 segment 再写一页。原因是一页一包会让 3 小时的录制产生
//! 二十多万个 Ogg 页，每页 27 字节头 + CRC 计算，纯属浪费；而 Ogg 的页边界
//! 与播放无关，只在 seek 时影响定位粒度（1 秒粒度完全够用）。

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

/// Ogg 页捕获模式（`OggS`）。
pub const OGG_CAPTURE: [u8; 4] = *b"OggS";
/// 头部包魔数。
pub const OPUS_HEAD_MAGIC: [u8; 8] = *b"OpusHead";
/// 注释包魔数。
pub const OPUS_TAGS_MAGIC: [u8; 8] = *b"OpusTags";
/// 一页最多 255 个 segment。
pub const MAX_PAGE_SEGMENTS: usize = 255;
/// 单个 lacing 值最大 255 字节。
pub const LACING_MAX: usize = 255;
/// 默认攒页时长（毫秒）。
pub const DEFAULT_PAGE_DURATION_MS: u64 = 1_000;
/// Opus 编码器 lookahead（48kHz 下 6.5ms）。
pub const DEFAULT_PRE_SKIP: u16 = 312;
/// 页头固定长度（capture 4 + version 1 + flags 1 + granule 8 + serial 4 + seq 4 + crc 4 + segments 1）。
pub const PAGE_HEADER_LEN: usize = 27;
/// 头部包固定长度（`OpusHead` 8 + version 1 + channels 1 + pre_skip 2 + rate 4 + gain 2 + family 1）。
pub const OPUS_HEAD_LEN: usize = 19;
/// 注释包固定前缀（`OpusTags` 8 + vendor_len 4 + count 4）。
pub const OPUS_TAGS_PREFIX_LEN: usize = 16;
/// 页头标志：本页是逻辑流的第一个页。
pub const FLAG_BOS: u8 = 0x02;
/// 页头标志：本页是逻辑流的最后一个页。
pub const FLAG_EOS: u8 = 0x04;

/// Ogg 的 CRC-32（多项式 `0x04c11db7`，初值 0，不反射，无最终异或）。
///
/// 逐位实现而不建表：一页最多几十 KB、每秒只算一次，建 1KB 表换来的加速
/// 在整条录制链路上测不出来，而逐位版本一眼能对上 RFC 3533 附录的伪代码。
#[must_use]
pub fn ogg_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04c1_1db7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// 计算一个包占用的 lacing 数。
///
/// 长度恰为 255 整数倍时要多一个 0 值 lacing 作为结束标记（RFC 3533 §6），
/// 少了它下一个包会被当成同一个包的续段拼在一起。
#[must_use]
pub fn lacing_count(len: usize) -> usize {
    (len / LACING_MAX) + 1
}

/// 把包长度展开成 lacing 表。
pub fn push_lacing(out: &mut Vec<u8>, len: usize) {
    let mut remaining = len;
    loop {
        let seg = remaining.min(LACING_MAX);
        // seg <= 255，强转安全。
        out.push(seg as u8);
        remaining -= seg;
        if seg < LACING_MAX {
            break;
        }
    }
}

/// Ogg Opus 写器。
pub struct OggOpusWriter {
    out: Box<dyn Write + Send>,
    serial: u32,
    page_seq: u32,
    /// 已写出页面的累计采样数。
    granule: u64,
    /// 待写包的 `(payload, samples_48k)`。
    pending: Vec<(Vec<u8>, u64)>,
    /// 待写包占用的 lacing 数。
    pending_segments: usize,
    /// 待写包的累计采样数。
    pending_samples: u64,
    /// 攒页时长上限。
    page_duration_ms: u64,
    /// 已写字节数（含头两页）。
    bytes: u64,
    /// 已写页数。
    pages: u32,
    /// 是否已收尾（收尾后再写返回错误而不是静默丢弃）。
    closed: bool,
}

impl OggOpusWriter {
    /// 新建并写出 `OpusHead` / `OpusTags` 两个头页。
    ///
    /// `serial` 是逻辑流的序列号；同一场录制内的所有页必须一致，不同录制
    /// 之间必须不同——两段录制拼进同一个文件时序列号相同的页会被当成同一
    /// 逻辑流交错播放。
    pub fn new(
        path: impl AsRef<Path>,
        channels: u8,
        sample_rate: u32,
        serial: u32,
    ) -> io::Result<Self> {
        let file = File::create(path)?;
        Self::from_writer(Box::new(file), channels, sample_rate, serial)
    }

    /// 由任意字节写端构造（直播旁路用，不落文件）。
    pub fn from_writer(
        out: Box<dyn Write + Send>,
        channels: u8,
        sample_rate: u32,
        serial: u32,
    ) -> io::Result<Self> {
        let mut me = Self {
            out,
            serial,
            page_seq: 0,
            granule: 0,
            pending: Vec::new(),
            pending_segments: 0,
            pending_samples: 0,
            page_duration_ms: DEFAULT_PAGE_DURATION_MS,
            bytes: 0,
            pages: 0,
            closed: false,
        };
        me.write_headers(channels.max(1), sample_rate)?;
        Ok(me)
    }

    /// 设置攒页时长（毫秒）。`0` 表示「每包一页」。
    #[must_use]
    pub fn with_page_duration_ms(mut self, ms: u64) -> Self {
        self.page_duration_ms = ms;
        self
    }

    /// 已写字节数。
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// 已写页数。
    #[must_use]
    pub fn pages(&self) -> u32 {
        self.pages
    }

    /// 已写出的累计采样数（不含待写包）。
    #[must_use]
    pub fn granule(&self) -> u64 {
        self.granule
    }

    /// 是否已收尾。
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// 写一个 Opus 包。
    ///
    /// `samples_48k` 是该包在 48kHz 下的采样数（`OpusPacket::samples_48k()`）。
    /// 传 0 的包会写进去但不推进 granule——那种包只可能是坏包，写进去至少
    /// 不会让时间轴倒退。
    pub fn write_packet(&mut self, payload: &[u8], samples_48k: u64) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "Ogg 写器已收尾"));
        }
        if payload.is_empty() {
            return Ok(());
        }
        let need = lacing_count(payload.len());
        if need > MAX_PAGE_SEGMENTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Opus 包过大：{} 字节超过单页上限", payload.len()),
            ));
        }
        // 本页装不下了就先落一页；单包超过整页上限已在上面挡掉。
        if self.pending_segments + need > MAX_PAGE_SEGMENTS {
            self.flush_page(false)?;
        }
        self.pending.push((payload.to_vec(), samples_48k));
        self.pending_segments += need;
        self.pending_samples += samples_48k;
        if self.pending_samples * 1000 / 48_000 >= self.page_duration_ms {
            self.flush_page(false)?;
        }
        Ok(())
    }

    /// 落掉待写包并写结束页。
    ///
    /// 返回累计采样数。结束页即使没有待写包也要写：Ogg 解复用器靠 `EOS`
    /// 标志判断流已完整，缺了它 ffmpeg 会把文件当成「录制中途截断」。
    pub fn finish(&mut self) -> io::Result<u64> {
        if self.closed {
            return Ok(self.granule);
        }
        self.flush_page(true)?;
        self.closed = true;
        self.out.flush()?;
        Ok(self.granule)
    }

    /// 落一页（`eos` 为真时打结束标志）。
    fn flush_page(&mut self, eos: bool) -> io::Result<()> {
        if self.pending.is_empty() && !eos {
            return Ok(());
        }
        let mut lacing: Vec<u8> = Vec::with_capacity(self.pending_segments);
        for (payload, _) in &self.pending {
            push_lacing(&mut lacing, payload.len());
        }
        let body_len: usize = self.pending.iter().map(|(p, _)| p.len()).sum();
        let mut page = Vec::with_capacity(PAGE_HEADER_LEN + lacing.len() + body_len);
        page.extend_from_slice(&OGG_CAPTURE);
        page.push(0); // version
        page.push(if eos { FLAG_EOS } else { 0 });
        // granule 是本页结束时的累计采样数。
        let granule = self.granule + self.pending_samples;
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&self.serial.to_le_bytes());
        page.extend_from_slice(&self.page_seq.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes()); // crc 占位
        page.push(lacing.len() as u8);
        page.extend_from_slice(&lacing);
        for (payload, _) in &self.pending {
            page.extend_from_slice(payload);
        }
        // CRC 覆盖整页且计算时 crc 字段必须为 0（已占位）。
        let crc = ogg_crc32(&page);
        let crc_off = PAGE_HEADER_LEN - 5;
        page[crc_off..crc_off + 4].copy_from_slice(&crc.to_le_bytes());
        self.out.write_all(&page)?;
        self.bytes += page.len() as u64;
        self.pages += 1;
        self.page_seq = self.page_seq.wrapping_add(1);
        self.granule = granule;
        self.pending.clear();
        self.pending_segments = 0;
        self.pending_samples = 0;
        Ok(())
    }

    /// 写 `OpusHead` 与 `OpusTags` 两个头页。
    fn write_headers(&mut self, channels: u8, sample_rate: u32) -> io::Result<()> {
        let mut head = Vec::with_capacity(OPUS_HEAD_LEN);
        head.extend_from_slice(&OPUS_HEAD_MAGIC);
        head.push(1); // version
        head.push(channels);
        head.extend_from_slice(&DEFAULT_PRE_SKIP.to_le_bytes());
        head.extend_from_slice(&sample_rate.to_le_bytes());
        head.extend_from_slice(&0i16.to_le_bytes()); // output gain
        head.push(0); // mapping family 0 = mono/stereo
        self.write_single_packet_page(&head, FLAG_BOS)?;

        let vendor = b"vigilrec";
        let mut tags = Vec::with_capacity(OPUS_TAGS_PREFIX_LEN + vendor.len());
        tags.extend_from_slice(&OPUS_TAGS_MAGIC);
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        tags.extend_from_slice(&0u32.to_le_bytes()); // 用户注释条数
        self.write_single_packet_page(&tags, 0)?;
        Ok(())
    }

    /// 写一个只装单包、granule 不推进的页（头两页专用）。
    fn write_single_packet_page(&mut self, payload: &[u8], flags: u8) -> io::Result<()> {
        let mut lacing = Vec::with_capacity(2);
        push_lacing(&mut lacing, payload.len());
        let mut page = Vec::with_capacity(PAGE_HEADER_LEN + lacing.len() + payload.len());
        page.extend_from_slice(&OGG_CAPTURE);
        page.push(0);
        page.push(flags);
        page.extend_from_slice(&0u64.to_le_bytes()); // 头页 granule 为 0
        page.extend_from_slice(&self.serial.to_le_bytes());
        page.extend_from_slice(&self.page_seq.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes());
        page.push(lacing.len() as u8);
        page.extend_from_slice(&lacing);
        page.extend_from_slice(payload);
        let crc = ogg_crc32(&page);
        let crc_off = PAGE_HEADER_LEN - 5;
        page[crc_off..crc_off + 4].copy_from_slice(&crc.to_le_bytes());
        self.out.write_all(&page)?;
        self.bytes += page.len() as u64;
        self.pages += 1;
        self.page_seq = self.page_seq.wrapping_add(1);
        Ok(())
    }
}

/// 解析一个 Ogg 页（测试与诊断用）。
///
/// 只解出定位信息，不校验 CRC——校验由调用方按需调 [`ogg_crc32`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OggPage {
    /// 页头标志。
    pub flags: u8,
    /// 累计采样数。
    pub granule: u64,
    /// 逻辑流序列号。
    pub serial: u32,
    /// 页序号。
    pub page_seq: u32,
    /// 页头里的 CRC 值。
    pub crc: u32,
    /// 段表。
    pub lacing: Vec<u8>,
    /// 页体。
    pub body: Vec<u8>,
}

impl OggPage {
    /// 整页字节（CRC 字段为 0，用于校验）。
    #[must_use]
    pub fn to_bytes_zero_crc(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(PAGE_HEADER_LEN + self.lacing.len() + self.body.len());
        out.extend_from_slice(&OGG_CAPTURE);
        out.push(0);
        out.push(self.flags);
        out.extend_from_slice(&self.granule.to_le_bytes());
        out.extend_from_slice(&self.serial.to_le_bytes());
        out.extend_from_slice(&self.page_seq.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.push(self.lacing.len() as u8);
        out.extend_from_slice(&self.lacing);
        out.extend_from_slice(&self.body);
        out
    }

    /// 按段表切出页内的包。
    #[must_use]
    pub fn packets(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut start = 0usize;
        let mut cur = Vec::new();
        for &seg in &self.lacing {
            let end = (start + usize::from(seg)).min(self.body.len());
            cur.extend_from_slice(&self.body[start..end]);
            start = end;
            if seg < LACING_MAX as u8 {
                out.push(std::mem::take(&mut cur));
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    }
}

/// 从字节流里逐页解析（测试与崩溃恢复用）。
///
/// 遇到不完整页直接停，不报错——录制中途的文件天然可能截在页中间。
#[must_use]
pub fn parse_pages(data: &[u8]) -> Vec<OggPage> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + PAGE_HEADER_LEN <= data.len() {
        if data[off..off + 4] != OGG_CAPTURE {
            break;
        }
        let flags = data[off + 5];
        let mut granule_bytes = [0u8; 8];
        granule_bytes.copy_from_slice(&data[off + 6..off + 14]);
        let mut serial_bytes = [0u8; 4];
        serial_bytes.copy_from_slice(&data[off + 14..off + 18]);
        let mut seq_bytes = [0u8; 4];
        seq_bytes.copy_from_slice(&data[off + 18..off + 22]);
        let mut crc_bytes = [0u8; 4];
        crc_bytes.copy_from_slice(&data[off + 22..off + 26]);
        let nseg = usize::from(data[off + 26]);
        let lacing_start = off + PAGE_HEADER_LEN;
        if lacing_start + nseg > data.len() {
            break;
        }
        let lacing = data[lacing_start..lacing_start + nseg].to_vec();
        let body_len: usize = lacing.iter().map(|v| usize::from(*v)).sum();
        let body_start = lacing_start + nseg;
        if body_start + body_len > data.len() {
            break;
        }
        out.push(OggPage {
            flags,
            granule: u64::from_le_bytes(granule_bytes),
            serial: u32::from_le_bytes(serial_bytes),
            page_seq: u32::from_le_bytes(seq_bytes),
            crc: u32::from_le_bytes(crc_bytes),
            lacing,
            body: data[body_start..body_start + body_len].to_vec(),
        });
        off = body_start + body_len;
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn tmp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("vigilrec-ogg-{}-{name}", std::process::id()))
    }

    fn write_and_read(name: &str, packets: &[(Vec<u8>, u64)]) -> Vec<OggPage> {
        let path = tmp_path(name);
        let mut w = OggOpusWriter::new(&path, 2, 48_000, 0x1234_5678).unwrap();
        for (payload, samples) in packets {
            w.write_packet(payload, *samples).unwrap();
        }
        let total = w.finish().unwrap();
        let expected: u64 = packets.iter().map(|(_, s)| *s).sum();
        assert_eq!(total, expected, "finish 返回的采样数应等于累计");
        let data = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        parse_pages(&data)
    }

    #[test]
    fn crc_matches_rfc_3533_polynomial() {
        // 全零输入初值为 0，逐位推进后仍是 0。
        assert_eq!(ogg_crc32(&[0, 0, 0, 0]), 0);
        // 单字节 0x01：最高位在 8 次移位后被移出，中途异或一次多项式。
        // 手算：0x01000000 经 7 次左移变成 0x80000000，第 8 次异或 0x04c11db7。
        assert_eq!(ogg_crc32(&[0x01]), 0x04c1_1db7);
        // 与 zlib 的 CRC-32 必须不同，否则说明误用了标准 CRC。
        assert_ne!(ogg_crc32(b"OggS"), 0x2c5b_5e3c);
    }

    #[test]
    fn lacing_covers_exact_multiples() {
        assert_eq!(lacing_count(0), 1);
        assert_eq!(lacing_count(1), 1);
        assert_eq!(lacing_count(254), 1);
        assert_eq!(lacing_count(255), 2);
        assert_eq!(lacing_count(256), 2);
        assert_eq!(lacing_count(510), 3);
        let mut v = Vec::new();
        push_lacing(&mut v, 255);
        assert_eq!(v, vec![255, 0]);
        let mut v2 = Vec::new();
        push_lacing(&mut v2, 300);
        assert_eq!(v2, vec![255, 45]);
    }

    #[test]
    fn headers_are_bos_then_tags() {
        let pages = write_and_read("headers.ogg", &[]);
        // 头两页 + 空结束页：EOS 页即使没有待写包也必须写，否则解复用器
        // 会把文件当成「录制中途截断」。
        assert_eq!(pages.len(), 3, "无包时也应写出头两页 + 空结束页");
        assert_eq!(pages[2].flags & FLAG_EOS, FLAG_EOS);
        assert_eq!(pages[2].lacing.len(), 0, "空结束页不带任何段");
        assert_eq!(pages[0].flags & FLAG_BOS, FLAG_BOS);
        assert_eq!(pages[0].granule, 0);
        assert_eq!(
            pages[0].packets()[0],
            OPUS_HEAD_MAGIC
                .to_vec()
                .into_iter()
                .chain([1u8, 2])
                .chain(DEFAULT_PRE_SKIP.to_le_bytes())
                .chain(48_000u32.to_le_bytes())
                .chain([0u8, 0, 0])
                .collect::<Vec<u8>>()
        );
        assert_eq!(&pages[1].packets()[0][..8], &OPUS_TAGS_MAGIC);
    }

    #[test]
    fn granule_accumulates_across_pages() {
        // 每包 960 采样（20ms），攒页 1 秒 → 每 50 包一页。
        let packets: Vec<(Vec<u8>, u64)> =
            (0..120).map(|i| (vec![0xAB; 40 + i % 3], 960u64)).collect();
        let pages = write_and_read("granule.ogg", &packets);
        // 头两页 + 三个音频页 + 结束页（待写包已在第三个音频页落完，结束页为空）。
        assert!(pages.len() >= 5, "页数偏少：{}", pages.len());
        // 跳过前两页（OpusHead / OpusTags 的 granule 恒为 0），也跳过 EOS 页。
        let audio: Vec<&OggPage> = pages
            .iter()
            .skip(2)
            .filter(|p| p.flags & FLAG_EOS == 0)
            .collect();
        let mut prev = 0u64;
        for p in &audio {
            assert!(p.granule > prev, "granule 必须单调递增");
            prev = p.granule;
        }
        // 尾部残余包会被收进 EOS 页，所以「等于总采样数」要看最后一页。
        assert!(prev > 0, "至少要写出一个音频页");
        assert!(prev <= 120 * 960);
        let last = pages.last().unwrap();
        assert_eq!(last.flags & FLAG_EOS, FLAG_EOS);
        assert_eq!(last.granule, 120 * 960, "最后一页 granule 应等于总采样数");
    }

    #[test]
    fn every_page_crc_validates() {
        let packets: Vec<(Vec<u8>, u64)> = (0..10).map(|_| (vec![7u8; 100], 960u64)).collect();
        let pages = write_and_read("crc.ogg", &packets);
        for p in &pages {
            assert_eq!(
                ogg_crc32(&p.to_bytes_zero_crc()),
                p.crc,
                "第 {} 页 CRC 不符",
                p.page_seq
            );
        }
    }

    #[test]
    fn page_sequence_is_contiguous() {
        let packets: Vec<(Vec<u8>, u64)> = (0..200).map(|_| (vec![1u8; 60], 960u64)).collect();
        let pages = write_and_read("seq.ogg", &packets);
        for (i, p) in pages.iter().enumerate() {
            assert_eq!(p.page_seq, i as u32);
            assert_eq!(p.serial, 0x1234_5678);
        }
    }

    #[test]
    fn packets_round_trip_through_lacing() {
        let payloads: Vec<Vec<u8>> = vec![
            vec![1u8; 1],
            vec![2u8; 254],
            vec![3u8; 255],
            vec![4u8; 256],
            vec![5u8; 510],
        ];
        let packets: Vec<(Vec<u8>, u64)> = payloads.iter().map(|p| (p.clone(), 960u64)).collect();
        let pages = write_and_read("lacing.ogg", &packets);
        let mut got: Vec<Vec<u8>> = Vec::new();
        for p in pages.iter().skip(2) {
            got.extend(p.packets());
        }
        assert_eq!(got, payloads, "按段表切回的包必须与写入一致");
    }

    #[test]
    fn oversized_packet_is_rejected() {
        let path = tmp_path("oversize.ogg");
        let mut w = OggOpusWriter::new(&path, 2, 48_000, 1).unwrap();
        // 单页最多 255 个段 × 255 字节 = 65025 字节，超过就装不进一页。
        let err = w.write_packet(&vec![0u8; 66_000], 960).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_after_finish_fails() {
        let path = tmp_path("closed.ogg");
        let mut w = OggOpusWriter::new(&path, 2, 48_000, 1).unwrap();
        w.write_packet(&[1, 2, 3], 960).unwrap();
        w.finish().unwrap();
        assert!(w.is_closed());
        let err = w.write_packet(&[1], 960).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        // 重复 finish 幂等。
        assert_eq!(w.finish().unwrap(), 960);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn zero_sample_packet_does_not_advance_granule() {
        let path = tmp_path("zerosample.ogg");
        let mut w = OggOpusWriter::new(&path, 2, 48_000, 1).unwrap();
        w.write_packet(&[9u8; 20], 0).unwrap();
        assert_eq!(w.finish().unwrap(), 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn empty_payload_is_skipped() {
        let path = tmp_path("emptypayload.ogg");
        let mut w = OggOpusWriter::new(&path, 2, 48_000, 1).unwrap();
        w.write_packet(&[], 960).unwrap();
        assert_eq!(w.finish().unwrap(), 0, "空包不写也不推进 granule");
        let _ = std::fs::remove_file(&path);
    }
}
