//! fMP4（fragmented MP4）拼接与 tfdt 补丁（对齐 `docs/2-分层设计/11-媒体面.md` §6.6、
//! `docs/2-分层设计/09-L2.5收流协议适配层.md` §6.5.4、`docs/3-专题/21-收流协议规范总表.md` §2.4）。
//!
//! 两件事：
//! 1. **按 init 变化插段**：`EXT-X-MAP` 变了（编码/分辨率切换）就必须先写新的 init，
//!    否则后续 moof 引用的 sample description 不存在，播放器直接报错；
//! 2. **tfdt 补丁**：源侧 `tfdt` 不可靠（CDN 重发/重基线会归零），而拼接后的文件靠
//!    `moof/traf/tfdt.baseMediaDecodeTime` 排时间轴。全 0 的分片会塌缩叠在同一位置，
//!    所以按清单 `EXTINF` 累计位置逐轨重写。

use crate::boxed::{full_box_header, read_u32, read_u64, scan_children, scan_top_level, BoxRef};
use std::collections::HashMap;

/// fMP4 处理错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Fmp4Error {
    /// 找不到 `moov`（无法得知 timescale）。
    #[error("找不到 moov，无法确定轨道 timescale")]
    NoMoov,
    /// 找不到 `tkhd` 或 `mdhd`。
    #[error("轨道 {0} 缺 tkhd 或 mdhd")]
    BadTrack(u32),
    /// 找不到任何 `tfdt`（不是 fMP4 分片）。
    #[error("分片里没有任何 tfdt")]
    NoTfdt,
    /// box 结构非法（越界）。
    #[error("box 结构非法：{0}")]
    BadBox(String),
    /// `tfdt` v0 的 `baseMediaDecodeTime` 只有 32 位，累计偏移超出它（不能截断）。
    #[error("tfdt v0 溢出：轨道 {track}")]
    TfdtOverflow { track: u32 },
}

/// 一条轨道的 timescale 与 track_id。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackScale {
    /// `tkhd.track_ID`。
    pub track_id: u32,
    /// `mdhd.timescale`（每秒的媒体时间单位）。
    pub timescale: u32,
}

/// 从 `moov` 里读出所有轨道的 `(track_id, timescale)`。
///
/// 找不到 `mdhd` 的轨道会被跳过（不致命：该轨道的时间轴由别人兜）。
pub fn track_scales(buf: &[u8]) -> Vec<TrackScale> {
    let mut out = Vec::new();
    for top in scan_top_level(buf) {
        if !top.is(b"moov") {
            continue;
        }
        for trak in scan_children(buf, &top) {
            if !trak.is(b"trak") {
                continue;
            }
            let mut track_id = None;
            let mut timescale = None;
            for child in scan_children(buf, &trak) {
                if child.is(b"tkhd") {
                    // tkhd: version+flags(4)，v0 track_id 在 body+4+8，
                    // v1 因为 creation/modification 是 64 位，track_id 在 body+4+16
                    let (ver, _) = match full_box_header(buf, &child) {
                        Some(v) => v,
                        None => continue,
                    };
                    let pos = child.body_offset() + if ver == 1 { 20 } else { 12 };
                    track_id = read_u32(buf, pos);
                } else if child.is(b"mdia") {
                    for m in scan_children(buf, &child) {
                        if !m.is(b"mdhd") {
                            continue;
                        }
                        let (ver, _) = match full_box_header(buf, &m) {
                            Some(v) => v,
                            None => continue,
                        };
                        let pos = m.body_offset() + if ver == 1 { 20 } else { 12 };
                        timescale = read_u32(buf, pos);
                    }
                }
            }
            if let (Some(id), Some(ts)) = (track_id, timescale) {
                if ts > 0 {
                    out.push(TrackScale {
                        track_id: id,
                        timescale: ts,
                    });
                }
            }
        }
    }
    out
}

/// 一个 `trun` 的样本总时长（轨道 timescale 单位）。
///
/// `trun` 布局：version+flags(4)、sample_count(4)、可选 data_offset(4, flag 0x1)、
/// 可选 first_sample_flags(4, flag 0x4)，其后每样本条目按 flag 位含
/// duration(0x100)/size(0x200)/flags(0x400)/cts(0x800)，**duration 恒为首字段**。
/// 无逐样本时长时退化为 `sample_count × tfhd.default_sample_duration`。
pub fn trun_duration(buf: &[u8], trun: &BoxRef, tfhd_default: Option<u64>) -> Option<u64> {
    let body = trun.body_offset();
    let (_, flags) = full_box_header(buf, trun)?;
    let count = read_u32(buf, body + 4)? as u64;
    if flags & 0x100 == 0 {
        return tfhd_default.map(|d| d * count);
    }
    let mut p = body + 8;
    if flags & 0x1 != 0 {
        p += 4;
    }
    if flags & 0x4 != 0 {
        p += 4;
    }
    let fields = ((flags & 0x100 != 0) as usize)
        + ((flags & 0x200 != 0) as usize)
        + ((flags & 0x400 != 0) as usize)
        + ((flags & 0x800 != 0) as usize);
    if fields == 0 {
        return Some(0);
    }
    let mut total = 0u64;
    for _ in 0..count {
        total += read_u32(buf, p)? as u64;
        p += fields * 4;
    }
    Some(total)
}

/// 一次 tfdt 补丁的统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PatchStats {
    /// 被改写的 `tfdt` 个数。
    pub patched: usize,
    /// 处理过的 `moof` 个数。
    pub moofs: usize,
    /// 参与补丁的轨道数。
    pub tracks: usize,
    /// 是否改写了顶层 `sidx` 的 `earliest_presentation_time`（与 tfdt 归一到同轴）。
    pub sidx_patched: bool,
}

/// 就地重写所有 `moof/traf/tfdt` 的 `baseMediaDecodeTime`，把它们按 `offset_secs`
/// 起的累计位置排开。
///
/// - 每轨独立推进：同一 `moof` 里视频与音频各算各的；
/// - `offset_secs` 是该分片在清单里的累计起点（由 `EXTINF` 累加得出，不信源侧 tfdt）；
/// - 一个 `moof` 里有多条 `trun`（多关键帧）时按 `trun` 时长继续推进。
///
/// 返回统计；`moov` 不存在或没有任何 `tfdt` 时报错（说明这份数据不是 fMP4 分片）。
pub fn patch_tfdt(buf: &mut [u8], offset_secs: f64) -> Result<PatchStats, Fmp4Error> {
    let scales = track_scales(buf);
    if scales.is_empty() {
        return Err(Fmp4Error::NoMoov);
    }
    patch_tfdt_with_scales(buf, offset_secs, &scales)
}

/// 用外部提供的轨道 timescale 表补 tfdt。
///
/// **这是分片下载路径真正用的入口**：HLS 的 fMP4 分片只有 `moof+mdat`，`moov` 在
/// `EXT-X-MAP` 的 init 段里。分片自身查不到 timescale，必须由调用方把 init 解析出的
/// 表传进来（[`track_scales`] 对 init 调用一次即可）。
pub fn patch_tfdt_with_scales(
    buf: &mut [u8],
    offset_secs: f64,
    scales: &[TrackScale],
) -> Result<PatchStats, Fmp4Error> {
    if scales.is_empty() {
        return Err(Fmp4Error::NoMoov);
    }
    let by_id: HashMap<u32, u32> = scales.iter().map(|s| (s.track_id, s.timescale)).collect();

    // 先把所有要改的位置收集起来，避免边遍历边可变借用
    let mut writes: Vec<(usize, bool, u64)> = Vec::new();
    let mut elapsed: HashMap<u32, u64> = HashMap::new();
    let mut stats = PatchStats {
        tracks: scales.len(),
        ..Default::default()
    };

    let top = scan_top_level(buf);
    for moof in top.iter().filter(|b| b.is(b"moof")) {
        stats.moofs += 1;
        for traf in scan_children(buf, moof) {
            if !traf.is(b"traf") {
                continue;
            }
            let mut track_id = None;
            let mut tfdt: Option<(usize, bool)> = None;
            let mut frag_duration = 0u64;
            let mut default_dur: Option<u64> = None;
            for b in scan_children(buf, &traf) {
                if b.is(b"tfhd") {
                    let (_, flags) = match full_box_header(buf, &b) {
                        Some(v) => v,
                        None => continue,
                    };
                    let body = b.body_offset();
                    track_id = read_u32(buf, body + 4);
                    // 可选字段按 flag 位顺排：base_data_offset(0x1, 8B)、
                    // sample_desc_index(0x2, 4B)、default_sample_duration(0x8, 4B)
                    let mut p = body + 8;
                    if flags & 0x1 != 0 {
                        p += 8;
                    }
                    if flags & 0x2 != 0 {
                        p += 4;
                    }
                    if flags & 0x8 != 0 {
                        default_dur = read_u32(buf, p).map(u64::from);
                    }
                } else if b.is(b"tfdt") {
                    let (ver, _) = match full_box_header(buf, &b) {
                        Some(v) => v,
                        None => continue,
                    };
                    tfdt = Some((b.body_offset() + 4, ver == 1));
                } else if b.is(b"trun") {
                    frag_duration += trun_duration(buf, &b, default_dur).unwrap_or(0);
                }
            }
            let Some(id) = track_id else { continue };
            let Some(&scale) = by_id.get(&id) else {
                continue;
            };
            let base = *elapsed
                .entry(id)
                .or_insert_with(|| (offset_secs.max(0.0) * scale as f64).round() as u64);
            if let Some((pos, wide)) = tfdt {
                // v0 只有 32 位：超了必须报错，不能 `as u32` 截断（时间轴会倒退）。
                if !wide && base > u64::from(u32::MAX) {
                    return Err(Fmp4Error::TfdtOverflow { track: id });
                }
                writes.push((pos, wide, base));
                stats.patched += 1;
            }
            elapsed.insert(id, base + frag_duration);
        }
    }

    // sidx 与 tfdt 一起归一（对齐 girlscam tfdt.rs::patch_tfdt_tracks）。
    // 分片自带的顶层 sidx 记的是 CDN 直播的【绝对时间轴】（earliest_presentation_time
    // 可能是 LIVE_START×timescale），只归零 tfdt 而不动 sidx 会让两轴自相矛盾：ffprobe /
    // 播放器以 sidx 为准，会把几秒分片报成上千秒、seek 错乱。sidx 自带 timescale，
    // 直接用 offset_secs 换算。**即使分片无 tfdt 也要修 sidx**（先修 sidx 再判错）。
    stats.sidx_patched = patch_sidx_times(buf, offset_secs);

    if stats.patched == 0 {
        return Err(Fmp4Error::NoTfdt);
    }
    for (pos, wide, value) in writes {
        if wide {
            let bytes = value.to_be_bytes();
            let dst = buf
                .get_mut(pos..pos + 8)
                .ok_or_else(|| Fmp4Error::BadBox("tfdt v1 越界".into()))?;
            dst.copy_from_slice(&bytes);
        } else {
            let bytes = (value as u32).to_be_bytes();
            let dst = buf
                .get_mut(pos..pos + 4)
                .ok_or_else(|| Fmp4Error::BadBox("tfdt v0 越界".into()))?;
            dst.copy_from_slice(&bytes);
        }
    }
    Ok(stats)
}

/// 把片段内每个顶层 `sidx` 的 `earliest_presentation_time` 改写为
/// `base_secs × sidx.timescale`，使其与归零后的 `tfdt` 落在同一条时间轴上。
///
/// `sidx` 结构：`size(4) type(4)` 头之后 → `version(1) flags(3)` → `reference_ID(4)`
/// → `timescale(4)` → `earliest_presentation_time`（v0: 4B / v1: 8B）。
/// 返回是否至少改了一个 `sidx`。
pub fn patch_sidx_times(fragment: &mut [u8], base_secs: f64) -> bool {
    if !base_secs.is_finite() || base_secs < 0.0 {
        return false;
    }
    // 先收集要改的位置（只读借用期间无法可变写入）。
    let mut writes: Vec<(usize, bool, u64)> = Vec::new();
    for b in scan_top_level(fragment).iter().filter(|b| b.is(b"sidx")) {
        let payload = b.body_offset();
        // version(1)+flags(3) 之后是 reference_ID(4)+timescale(4)+ept。
        if payload + 12 > b.end() {
            continue;
        }
        let version = fragment[payload];
        let Some(scale) = read_u32(fragment, payload + 8) else {
            continue;
        };
        if scale == 0 {
            continue;
        }
        let scaled = (base_secs * f64::from(scale)).round();
        let ept = payload + 12;
        if version == 1 {
            if ept + 8 <= b.end() {
                writes.push((ept, true, scaled as u64));
            }
        } else if ept + 4 <= b.end() && scaled <= f64::from(u32::MAX) {
            writes.push((ept, false, scaled as u64));
        }
    }
    if writes.is_empty() {
        return false;
    }
    for (pos, wide, value) in writes {
        if wide {
            if let Some(dst) = fragment.get_mut(pos..pos + 8) {
                dst.copy_from_slice(&value.to_be_bytes());
            }
        } else if let Some(dst) = fragment.get_mut(pos..pos + 4) {
            dst.copy_from_slice(&(value as u32).to_be_bytes());
        }
    }
    true
}

/// 读第一个 `moof/traf/tfdt` 的 `baseMediaDecodeTime`（调试/断言用）。
pub fn first_tfdt(buf: &[u8]) -> Option<u64> {
    for moof in scan_top_level(buf).iter().filter(|b| b.is(b"moof")) {
        for traf in scan_children(buf, moof) {
            if !traf.is(b"traf") {
                continue;
            }
            for b in scan_children(buf, &traf) {
                if !b.is(b"tfdt") {
                    continue;
                }
                let (ver, _) = full_box_header(buf, &b)?;
                let pos = b.body_offset() + 4;
                return if ver == 1 {
                    read_u64(buf, pos)
                } else {
                    read_u32(buf, pos).map(u64::from)
                };
            }
        }
    }
    None
}

/// 分片的时间轴登记簿：按清单顺序累计 `EXTINF`，给每片一个确定的 tfdt 起点。
///
/// 为什么不用源侧 tfdt：CDN 重发、源重基线、以及切源都会让 tfdt 归零或跳变，
/// 直接沿用会在拼接文件里造成时间倒流，播放器表现为卡住或音画不同步。
#[derive(Debug, Clone, Default)]
pub struct SegmentTimeline {
    /// 已登记分片的 `(seq, 起点秒, 时长秒)`。
    entries: Vec<(u64, f64, f64)>,
    /// 累计总时长（秒）。
    total_secs: f64,
}

impl SegmentTimeline {
    /// 新建空登记簿。
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一片，返回它的起点秒数。
    ///
    /// 重复 seq 直接返回已登记的起点（重试下载不应把时间轴推两次）。
    pub fn register(&mut self, seq: u64, duration_secs: f64) -> f64 {
        if let Some((_, start, _)) = self.entries.iter().find(|(s, _, _)| *s == seq) {
            return *start;
        }
        let start = self.total_secs;
        let dur = duration_secs.max(0.0);
        self.entries.push((seq, start, dur));
        self.total_secs += dur;
        start
    }

    /// 累计总时长（秒）。
    pub fn total_secs(&self) -> f64 {
        self.total_secs
    }

    /// 已登记分片数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 查某片的起点。
    pub fn start_of(&self, seq: u64) -> Option<f64> {
        self.entries
            .iter()
            .find(|(s, _, _)| *s == seq)
            .map(|(_, start, _)| *start)
    }

    /// 清空（新录制任务）。
    pub fn reset(&mut self) {
        self.entries.clear();
        self.total_secs = 0.0;
    }
}

/// fMP4 合并器：按 init 变化插段，把一串分片拼成一个自包含文件。
#[derive(Debug, Default)]
pub struct Fmp4Writer {
    out: Vec<u8>,
    current_init: Option<Vec<u8>>,
    /// 写过的 init 段数（含首个）。
    init_writes: usize,
    /// 写过的分片数。
    segments: usize,
    /// 登记簿。
    timeline: SegmentTimeline,
    /// 是否需要补 tfdt（`false` 时完全原样写，用于已带正确时间轴的源）。
    patch_tfdt_enabled: bool,
    /// 从 init 段解析出的轨道 timescale 表（分片自身没有 moov，必须由 init 提供）。
    scales: Vec<TrackScale>,
    /// 因缺 timescale 而跳过的分片数。
    skipped_patch: usize,
}

impl Fmp4Writer {
    /// 新建（默认开启 tfdt 补丁）。
    pub fn new() -> Self {
        Self {
            patch_tfdt_enabled: true,
            ..Default::default()
        }
    }

    /// 关闭 tfdt 补丁（源侧时间轴可信时用，保证零改动）。
    pub fn without_tfdt_patch(mut self) -> Self {
        self.patch_tfdt_enabled = false;
        self
    }

    /// 已写入的 init 段数。
    pub fn init_writes(&self) -> usize {
        self.init_writes
    }

    /// 已写入的分片数。
    pub fn segments(&self) -> usize {
        self.segments
    }

    /// 当前输出字节数。
    pub fn len(&self) -> usize {
        self.out.len()
    }

    /// 输出是否为空。
    pub fn is_empty(&self) -> bool {
        self.out.is_empty()
    }

    /// 取走已拼好的字节（不清空内部状态，后续仍可继续追加）。
    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// 取只读视图。
    pub fn as_bytes(&self) -> &[u8] {
        &self.out
    }

    /// 追加一个分片。
    ///
    /// - `init`：该分片的 `EXT-X-MAP` 内容（`None` 表示沿用上一个）；
    /// - `seq`：归一化序号，用于登记时间轴；
    /// - `duration_secs`：`EXTINF` 时长；
    /// - `data`：分片原始字节。
    ///
    /// init 内容与上次不同（含首次）时先写入 init，再写分片。
    pub fn push(
        &mut self,
        init: Option<&[u8]>,
        seq: u64,
        duration_secs: f64,
        data: &[u8],
    ) -> Result<(), Fmp4Error> {
        if let Some(init_bytes) = init {
            let changed = self
                .current_init
                .as_ref()
                .is_none_or(|cur| cur.as_slice() != init_bytes);
            if changed {
                self.out.extend_from_slice(init_bytes);
                self.current_init = Some(init_bytes.to_vec());
                self.init_writes += 1;
                // init 变了 → timescale 可能变，必须重新解析
                self.scales = track_scales(init_bytes);
            }
        }
        let start = self.timeline.register(seq, duration_secs);
        if self.patch_tfdt_enabled && !data.is_empty() && !self.scales.is_empty() {
            let mut seg = data.to_vec();
            // 分片里没有 tfdt 不算错误（有些源不带），原样写
            if patch_tfdt_with_scales(&mut seg, start, &self.scales).is_err() {
                self.skipped_patch += 1;
            }
            self.out.extend_from_slice(&seg);
        } else {
            self.out.extend_from_slice(data);
        }
        self.segments += 1;
        Ok(())
    }

    /// 因缺 timescale 或分片无 tfdt 而跳过的补丁数。
    pub fn skipped_patch(&self) -> usize {
        self.skipped_patch
    }

    /// 当前 init 是否已写。
    pub fn has_init(&self) -> bool {
        self.current_init.is_some()
    }

    /// 时间轴登记簿引用。
    pub fn timeline(&self) -> &SegmentTimeline {
        &self.timeline
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn mk_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    /// 造一个带单轨 moov 的 init（track_id=1, timescale=1000）。
    fn init_segment(timescale: u32) -> Vec<u8> {
        let mut tkhd_body = vec![0u8; 12]; // version+flags(4) + creation(4) + modification(4)
        tkhd_body.extend_from_slice(&1u32.to_be_bytes()); // track_id
        tkhd_body.extend_from_slice(&[0u8; 8]);
        let tkhd = mk_box(b"tkhd", &tkhd_body);

        let mut mdhd_body = vec![0u8; 12];
        mdhd_body.extend_from_slice(&timescale.to_be_bytes());
        mdhd_body.extend_from_slice(&0u32.to_be_bytes()); // duration
        let mdhd = mk_box(b"mdhd", &mdhd_body);

        let mdia = mk_box(b"mdia", &mdhd);
        let mut trak_body = tkhd;
        trak_body.extend_from_slice(&mdia);
        let trak = mk_box(b"trak", &trak_body);

        let mut moov_body = trak;
        moov_body.extend_from_slice(&mk_box(b"mvex", &mk_box(b"trex", &[0u8; 20])));
        let moov = mk_box(b"moov", &moov_body);

        let mut out = mk_box(b"ftyp", b"isomiso5dash");
        out.extend_from_slice(&moov);
        out
    }

    /// 造一个带 tfdt 的 moof + mdat。
    fn fragment(tfdt_value: u32, payload: &[u8]) -> Vec<u8> {
        let mut tfhd_body = vec![0u8; 4]; // version+flags = 0
        tfhd_body.extend_from_slice(&1u32.to_be_bytes()); // track_id
        let tfhd = mk_box(b"tfhd", &tfhd_body);

        let mut tfdt_body = vec![0u8; 4]; // version 0, flags 0
        tfdt_body.extend_from_slice(&tfdt_value.to_be_bytes());
        let tfdt = mk_box(b"tfdt", &tfdt_body);

        // trun: flags 0x000100 (sample_duration_present)，count=2，两样本各 500
        let mut trun_body = vec![0u8, 0, 0x01, 0x00];
        trun_body.extend_from_slice(&2u32.to_be_bytes());
        trun_body.extend_from_slice(&500u32.to_be_bytes());
        trun_body.extend_from_slice(&500u32.to_be_bytes());
        let trun = mk_box(b"trun", &trun_body);

        let mut traf_body = tfhd;
        traf_body.extend_from_slice(&tfdt);
        traf_body.extend_from_slice(&trun);
        let traf = mk_box(b"traf", &traf_body);

        let moof = mk_box(b"moof", &traf);
        let mdat = mk_box(b"mdat", payload);
        let mut out = moof;
        out.extend_from_slice(&mdat);
        out
    }

    #[test]
    fn reads_track_scales() {
        let init = init_segment(1000);
        let scales = track_scales(&init);
        assert_eq!(scales.len(), 1);
        assert_eq!(scales[0].track_id, 1);
        assert_eq!(scales[0].timescale, 1000);
    }

    #[test]
    fn patch_rewrites_tfdt_to_offset() {
        let mut init = init_segment(1000);
        init.extend_from_slice(&fragment(0, b"aaaa"));
        // offset 2.5s @ timescale 1000 → 2500
        let stats = patch_tfdt(&mut init, 2.5).unwrap();
        assert_eq!(stats.patched, 1);
        assert_eq!(stats.moofs, 1);
        assert_eq!(stats.tracks, 1);
        assert_eq!(first_tfdt(&init), Some(2500));
    }

    #[test]
    fn patch_advances_across_multiple_moofs() {
        let mut buf = init_segment(1000);
        buf.extend_from_slice(&fragment(0, b"a"));
        buf.extend_from_slice(&fragment(0, b"b"));
        patch_tfdt(&mut buf, 0.0).unwrap();
        // 第一个 moof: 0；trun 时长 500+500=1000 → 第二个 moof: 1000
        let moofs: Vec<u64> = scan_top_level(&buf)
            .iter()
            .filter(|b| b.is(b"moof"))
            .map(|m| {
                let slice = &buf[m.offset..m.end()];
                first_tfdt_in_moof(slice)
            })
            .collect();
        assert_eq!(moofs, vec![0, 1000]);
    }

    /// 在单 moof 切片里取 tfdt（测试辅助）。
    fn first_tfdt_in_moof(slice: &[u8]) -> u64 {
        let moof = scan_top_level(slice)[0];
        for traf in scan_children(slice, &moof) {
            for b in scan_children(slice, &traf) {
                if b.is(b"tfdt") {
                    return read_u32(slice, b.body_offset() + 4).unwrap() as u64;
                }
            }
        }
        0
    }

    #[test]
    fn fragment_alone_needs_external_scales() {
        // HLS 分片只有 moof+mdat，自身没有 moov
        let mut frag = fragment(0, b"x");
        assert_eq!(patch_tfdt(&mut frag, 3.0), Err(Fmp4Error::NoMoov));
        let scales = [TrackScale {
            track_id: 1,
            timescale: 1000,
        }];
        let stats = patch_tfdt_with_scales(&mut frag, 3.0, &scales).unwrap();
        assert_eq!(stats.patched, 1);
        assert_eq!(first_tfdt(&frag), Some(3000));
    }

    #[test]
    fn patch_rejects_non_fragment() {
        let mut buf = init_segment(1000);
        assert_eq!(patch_tfdt(&mut buf, 0.0), Err(Fmp4Error::NoTfdt));
        let mut empty: Vec<u8> = Vec::new();
        assert_eq!(patch_tfdt(&mut empty, 0.0), Err(Fmp4Error::NoMoov));
    }

    #[test]
    fn trun_duration_reads_per_sample() {
        let frag = fragment(0, b"x");
        let moof = scan_top_level(&frag)[0];
        let traf = scan_children(&frag, &moof)[0];
        let trun = scan_children(&frag, &traf)
            .into_iter()
            .find(|b| b.is(b"trun"))
            .unwrap();
        assert_eq!(trun_duration(&frag, &trun, None), Some(1000));
    }

    #[test]
    fn trun_duration_falls_back_to_default() {
        // flags 无 0x100 → 用 tfhd 默认值
        let mut trun_body = vec![0u8, 0, 0x00, 0x00];
        trun_body.extend_from_slice(&3u32.to_be_bytes());
        let trun = mk_box(b"trun", &trun_body);
        let mut buf = mk_box(b"moof", &mk_box(b"traf", &trun));
        let r = scan_top_level(&buf)[0];
        let traf = scan_children(&buf, &r)[0];
        let t = scan_children(&buf, &traf)[0];
        assert_eq!(trun_duration(&buf, &t, Some(40)), Some(120));
        assert_eq!(trun_duration(&buf, &t, None), None);
        buf.clear();
    }

    #[test]
    fn timeline_accumulates_and_is_idempotent() {
        let mut tl = SegmentTimeline::new();
        assert_eq!(tl.register(10, 2.0), 0.0);
        assert_eq!(tl.register(11, 3.0), 2.0);
        assert_eq!(tl.register(12, 1.5), 5.0);
        assert_eq!(tl.total_secs(), 6.5);
        // 重复 seq 不再推进
        assert_eq!(tl.register(11, 3.0), 2.0);
        assert_eq!(tl.total_secs(), 6.5);
        assert_eq!(tl.len(), 3);
        assert_eq!(tl.start_of(12), Some(5.0));
        assert_eq!(tl.start_of(99), None);
        tl.reset();
        assert!(tl.is_empty());
        assert_eq!(tl.total_secs(), 0.0);
    }

    #[test]
    fn writer_inserts_init_only_on_change() {
        let init1 = init_segment(1000);
        let init2 = init_segment(90000);
        let frag1 = fragment(0, b"a");
        let frag2 = fragment(0, b"b");

        let mut w = Fmp4Writer::new();
        w.push(Some(&init1), 0, 2.0, &frag1).unwrap();
        assert_eq!(w.init_writes(), 1);
        // 同 init 不重复写
        w.push(Some(&init1), 1, 2.0, &frag2).unwrap();
        assert_eq!(w.init_writes(), 1);
        // init 变化必须插新 init
        w.push(Some(&init2), 2, 2.0, &frag1).unwrap();
        assert_eq!(w.init_writes(), 2);
        assert_eq!(w.segments(), 3);

        let out = w.take();
        assert!(w.is_empty(), "take 后内部缓冲应清空");
        // 输出里应有两个 moov（两个 init）
        let moovs = scan_top_level(&out)
            .iter()
            .filter(|b| b.is(b"moov"))
            .count();
        assert_eq!(moovs, 2);
    }

    #[test]
    fn writer_patches_tfdt_by_timeline() {
        let init = init_segment(1000);
        let mut w = Fmp4Writer::new();
        w.push(Some(&init), 0, 2.0, &fragment(0, b"a")).unwrap();
        assert_eq!(w.skipped_patch(), 0, "init 提供 timescale 后应能补 tfdt");
        w.push(None, 1, 2.0, &fragment(0, b"b")).unwrap();
        let out = w.as_bytes();
        let moofs: Vec<u64> = scan_top_level(out)
            .iter()
            .filter(|b| b.is(b"moof"))
            .map(|m| first_tfdt_in_moof(&out[m.offset..m.end()]))
            .collect();
        // 第二片起点 2.0s @ 1000 → 2000
        assert_eq!(moofs, vec![0, 2000]);
    }

    #[test]
    fn writer_can_disable_patching() {
        let init = init_segment(1000);
        let mut w = Fmp4Writer::new().without_tfdt_patch();
        let frag = fragment(777, b"a");
        w.push(Some(&init), 0, 2.0, &frag).unwrap();
        let out = w.as_bytes();
        let moof = scan_top_level(out)
            .into_iter()
            .find(|b| b.is(b"moof"))
            .unwrap();
        assert_eq!(first_tfdt_in_moof(&out[moof.offset..moof.end()]), 777);
    }

    /// 造一个 sidx box：version+flags(4) + reference_ID(4) + timescale(4) +
    /// earliest_presentation_time(v0:4 / v1:8) + reserved(2) + reference_count(2)。
    fn sidx_box(version: u8, timescale: u32, ept: u64) -> Vec<u8> {
        let mut body = vec![version, 0, 0, 0];
        body.extend_from_slice(&1u32.to_be_bytes()); // reference_ID
        body.extend_from_slice(&timescale.to_be_bytes());
        if version == 1 {
            body.extend_from_slice(&ept.to_be_bytes());
        } else {
            body.extend_from_slice(&(ept as u32).to_be_bytes());
        }
        body.extend_from_slice(&[0u8; 4]); // reserved(2)+reference_count(2)
        mk_box(b"sidx", &body)
    }

    /// 读 sidx 里 earliest_presentation_time（box 起始后，按 version）。
    fn sidx_ept(buf: &[u8], box_start: usize, version: u8) -> u64 {
        let body = box_start + 8; // header
        let ept = body + 12; // version/flags(4)+ref(4)+timescale(4)
        if version == 1 {
            read_u64(buf, ept).unwrap()
        } else {
            u64::from(read_u32(buf, ept).unwrap())
        }
    }

    #[test]
    fn sidx_v1_ept_rebased() {
        // 复现真实故障：分片自带 sidx earliest_pts=762303000（CDN 绝对轴），
        // 与归零后的 tfdt 矛盾。patch 后应 = base_secs×timescale。
        let mut buf = sidx_box(1, 90_000, 762_303_000);
        assert!(patch_sidx_times(&mut buf, 0.0));
        assert_eq!(sidx_ept(&buf, 0, 1), 0);
        // 第二片 base_secs=0.5 → 45000。
        assert!(patch_sidx_times(&mut buf, 0.5));
        assert_eq!(sidx_ept(&buf, 0, 1), 45_000);
    }

    #[test]
    fn sidx_v0_ept_rebased() {
        let mut buf = sidx_box(0, 1000, 999_999);
        assert!(patch_sidx_times(&mut buf, 2.0));
        assert_eq!(sidx_ept(&buf, 0, 0), 2000);
    }

    #[test]
    fn patch_tfdt_also_rebases_sidx() {
        // 一个含 moof(tfdt) + 顶层 sidx 的分片：两条时间轴必须一起归一到 offset。
        let frag = fragment(762_303_000, b"x");
        let mut buf = frag.clone();
        buf.extend_from_slice(&sidx_box(1, 90_000, 762_303_000));
        let scales = vec![TrackScale {
            track_id: 1,
            timescale: 1000,
        }];
        let stats = patch_tfdt_with_scales(&mut buf, 3.0, &scales).unwrap();
        assert!(stats.sidx_patched);
        // sidx 在 frag 长度之后。
        let sidx_off = frag.len();
        assert_eq!(sidx_ept(&buf, sidx_off, 1), 3 * 90_000);
    }
}
