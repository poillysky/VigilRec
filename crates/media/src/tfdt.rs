//! fMP4 时间轴平移（`moof/traf/tfdt` 补丁）。
//!
//! 合并层需要「以原始直播时间轴为基座」的产物（`docs/03` §4.0 `preserved` 口径）：
//! 每个分片先 `-c copy` remux 成自初始化 fMP4（每片时间戳归零），再把它的
//! `tfdt.baseMediaDecodeTime` 平移到该片在清单里的**累计位置**。合起来成品的时间轴
//! 就等于直播时间轴，断流空洞原样保留。
//!
//! 对齐 `refs/StripchatRecorder/backend/src/recording/ffmpeg_util.rs::patch_m4s_tfdt`
//! 的基座语义（该实现把 tfdt 直接改写成累计位置；我们这里是「原值 + 偏移」的平移，
//! 因为分片已由 ffmpeg 归零，平移量就是累计位置）。
//!
//! 边界：**只改 `tfdt` 的 `base_media_decode_time`**，不动其它任何 box、不解码码流，
//! 所以仍是零转码。偏移按各轨自己的 `mdhd.timescale` 从毫秒换算，视频/音频各算各的；
//! 同一个文件里多个 `moof` 统统加同一个偏移——平移不改片内相对时间轴。

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::boxed::{full_box_header, read_u32, read_u64, scan_children, scan_top_level};
use crate::fmp4::{track_scales, TrackScale};

/// 单个 `moof` 的体积上限（8 MiB）。
///
/// 平移是逐 `moof` 读写文件的，一个正常 `moof` 只有几 KB（样本表）；超过这个量级
/// 说明 box 头已经不可信（损坏/伪 size），不能按它分配内存。
pub const MOOF_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// `moov` 的体积上限（8 MiB）。自初始化 fMP4 的 `moov` 是空表，只有几百字节。
pub const MOOV_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// tfdt 平移错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TfdtError {
    /// 分片里没有任何 `tfdt`：不是 fMP4 分片（普通 mp4 / TS / FLV），无法按时间轴平移。
    #[error("分片里没有任何 tfdt（不是 fMP4 分片）")]
    NoTfdt,
    /// 找不到 `moov`/`mdhd` 的 timescale，无法把毫秒偏移换算成轨道时间基。
    #[error("找不到 moov 的轨道 timescale，无法平移 tfdt")]
    NoTimescale,
    /// 平移后溢出（v0 超出 u32、v1 超出 u64）。
    #[error("tfdt 平移溢出（轨道 {track}：{base} + {delta}）")]
    Overflow {
        /// 轨道 id。
        track: u32,
        /// 原 `base_media_decode_time`。
        base: u64,
        /// 本次要加的时间基偏移。
        delta: u64,
    },
    /// 部分轨道平移成功、部分失败（`moov` 里缺某条轨的 timescale）。
    ///
    /// 只改一半会拼出音视频时间轴错位的坏文件，宁可整片报错让上层退回
    /// `compressed` 口径。
    #[error("tfdt 只平移了 {patched}/{seen} 条轨道（部分轨道缺 timescale）")]
    Partial {
        /// 见到的 `tfdt` 个数。
        seen: usize,
        /// 实际改写的个数。
        patched: usize,
    },
    /// box 结构非法（越界 / size 不可信）。
    #[error("box 结构非法：{0}")]
    BadBox(String),
    /// 文件读写失败。
    #[error("文件读写失败：{0}")]
    Io(String),
}

/// 一次平移的统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ShiftCounts {
    /// 见到的 `tfdt` 个数。
    tfdt_seen: usize,
    /// 实际改写的 `tfdt` 个数。
    patched: usize,
}

/// 就地把整份 fMP4 里所有 `moof/traf/tfdt` 的 `base_media_decode_time` 加上
/// `offset_ms` 毫秒（按各轨 timescale 换算）。
///
/// - 一个 `moof` 里多条 `traf`（视频+音频）各按自己的 timescale 换算，互不影响；
/// - 多个 `moof`（一片多关键帧）统统加同一个偏移；
/// - `offset_ms == 0` 也走完整校验（要求确实存在 `tfdt`），便于调用方无条件调用。
///
/// 返回 `Err` 时**缓冲区未被修改**（先收集所有要写的位置与值，全部校验通过才落笔），
/// 调用方可以安全地按 `compressed` 口径整组降级，不会留下半改的坏文件。
pub fn shift_tfdt(buf: &mut [u8], offset_ms: u64) -> Result<(), TfdtError> {
    let scales = track_scales(buf);
    if scales.is_empty() {
        return Err(TfdtError::NoTimescale);
    }
    let counts = shift_boxes(buf, offset_ms, &scales)?;
    settle(counts)
}

/// 就地平移**文件**里的 tfdt（`shift_tfdt` 的落盘版）。
///
/// 合并层用的是这个入口：分片动辄几百 MB，整份读进内存不值得。这里按顶层 box
/// 逐个 seek 扫描，只把 `moov`（取 timescale）和各个 `moof`（几 KB）读进内存，
/// 其余 `mdat` 原字节不动（既不读也不写），内存上界 = `moov` + 单个 `moof`。
///
/// 与 [`shift_tfdt`] 同样的错误语义：不是 fMP4 → `NoTfdt`；缺 timescale → `NoTimescale`；
/// 溢出 → `Overflow`（此时**一个字节都没改**，因为逐 `moof` 先算后写）。
pub fn shift_tfdt_file(path: &Path, offset_ms: u64) -> Result<(), TfdtError> {
    let io = |e: std::io::Error| TfdtError::Io(format!("{}: {e}", path.display()));
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io)?;
    let len = file.metadata().map_err(io)?.len();

    // 第一遍：只读 box 头，定位 moov 与全部 moof。残缺尾部（崩溃/截断）直接停止
    // 扫描——不猜 `size`，也不动任何字节。
    let mut moov: Option<(u64, u64)> = None;
    let mut moofs: Vec<(u64, u64)> = Vec::new();
    let mut pos = 0u64;
    while pos + 8 <= len {
        file.seek(SeekFrom::Start(pos)).map_err(io)?;
        let mut head = [0u8; 16];
        let read = file.read(&mut head).map_err(io)?;
        if read < 8 {
            break;
        }
        let mut size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        let kind = [head[4], head[5], head[6], head[7]];
        let mut header_len = 8u64;
        if size == 1 {
            if read < 16 {
                break;
            }
            size = u64::from_be_bytes([
                head[8], head[9], head[10], head[11], head[12], head[13], head[14], head[15],
            ]);
            header_len = 16;
        } else if size == 0 {
            // size==0 表示延伸到文件尾。
            size = len - pos;
        }
        if size < header_len || pos + size > len {
            break;
        }
        match &kind {
            b"moov" => moov = Some((pos, size)),
            b"moof" => moofs.push((pos, size)),
            _ => {}
        }
        pos += size;
    }

    if moofs.is_empty() {
        return Err(TfdtError::NoTfdt);
    }
    let (moov_off, moov_size) = moov.ok_or(TfdtError::NoTimescale)?;
    if moov_size > MOOV_MAX_BYTES {
        return Err(TfdtError::BadBox(format!(
            "moov 体积 {moov_size} 超出上限 {MOOV_MAX_BYTES}"
        )));
    }
    let moov_buf = read_range(&mut file, moov_off, moov_size).map_err(io)?;
    let scales = track_scales(&moov_buf);
    if scales.is_empty() {
        return Err(TfdtError::NoTimescale);
    }

    // 第二遍：逐个 moof 读入 → 算新值，全部校验通过后才统一写回。
    // 逐个「算完就写」会在第 N 个 moof 报错时留下前 N-1 个已改的数据，
    // 违背「Err 时一个字节都没改」的契约。
    let mut seen = 0usize;
    let mut patched = 0usize;
    let mut pending: Vec<(u64, Vec<u8>)> = Vec::new();
    for (off, size) in moofs {
        if size > MOOF_MAX_BYTES {
            return Err(TfdtError::BadBox(format!(
                "moof 体积 {size} 超出上限 {MOOF_MAX_BYTES}"
            )));
        }
        let mut buf = read_range(&mut file, off, size).map_err(io)?;
        let counts = shift_boxes(&mut buf, offset_ms, &scales)?;
        seen += counts.tfdt_seen;
        patched += counts.patched;
        if counts.patched > 0 {
            pending.push((off, buf));
        }
    }
    // 先把计数收敛成错误，出错前一个字节都不落盘。
    settle(ShiftCounts {
        tfdt_seen: seen,
        patched,
    })?;
    for (off, buf) in pending {
        file.seek(SeekFrom::Start(off)).map_err(io)?;
        file.write_all(&buf).map_err(io)?;
    }
    Ok(())
}

/// 读文件区间（最多 `size` 字节）。
fn read_range(file: &mut std::fs::File, offset: u64, size: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; usize::try_from(size).unwrap_or(0)];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// 把 `tfdt` 计数收敛成错误：一个都没见到 = 不是 fMP4；见到但一个都改不了 = 缺 timescale。
fn settle(counts: ShiftCounts) -> Result<(), TfdtError> {
    if counts.tfdt_seen == 0 {
        return Err(TfdtError::NoTfdt);
    }
    if counts.patched == 0 {
        return Err(TfdtError::NoTimescale);
    }
    // 只改一半（某条轨缺 timescale）会留下音视频时间轴错位的文件：必须整片失败，
    // 让合并层按 `compressed` 口径重来。
    if counts.patched < counts.tfdt_seen {
        return Err(TfdtError::Partial {
            seen: counts.tfdt_seen,
            patched: counts.patched,
        });
    }
    Ok(())
}

/// 在 `buf`（整份文件或单个 `moof`）里平移所有 `tfdt`。
///
/// 先只读遍历收集 `(写入位置, 是否 64 位, 新值)`，全部校验通过才落笔：边遍历边写会
/// 同时触发可变与不可变借用，而且溢出时报错会留下「改了一半」的数据。
fn shift_boxes(
    buf: &mut [u8],
    offset_ms: u64,
    scales: &[TrackScale],
) -> Result<ShiftCounts, TfdtError> {
    let mut writes: Vec<(usize, bool, u64)> = Vec::new();
    let mut counts = ShiftCounts::default();
    for moof in scan_top_level(buf).iter().filter(|b| b.is(b"moof")) {
        for traf in scan_children(buf, moof) {
            if !traf.is(b"traf") {
                continue;
            }
            let mut track_id = None;
            let mut tfdt: Option<(usize, bool)> = None;
            for b in scan_children(buf, &traf) {
                if b.is(b"tfhd") {
                    track_id = read_u32(buf, b.body_offset() + 4);
                } else if b.is(b"tfdt") {
                    let (ver, _) = match full_box_header(buf, &b) {
                        Some(v) => v,
                        None => continue,
                    };
                    tfdt = Some((b.body_offset() + 4, ver == 1));
                }
            }
            let (Some(id), Some((pos, wide))) = (track_id, tfdt) else {
                continue;
            };
            counts.tfdt_seen += 1;
            // 轨道不在 moov 里（moov 被裁掉 / 轨道被换）时无从换算：跳过该 traf，
            // 由 `settle` 统一报 `NoTimescale`（一条都改不了才算失败）。
            let Some(scale) = scales
                .iter()
                .find(|s| s.track_id == id)
                .map(|s| s.timescale)
            else {
                continue;
            };
            let delta = ms_to_ticks(offset_ms, scale);
            let base = if wide {
                read_u64(buf, pos).ok_or_else(|| TfdtError::BadBox("tfdt v1 越界".into()))?
            } else {
                u64::from(
                    read_u32(buf, pos).ok_or_else(|| TfdtError::BadBox("tfdt v0 越界".into()))?,
                )
            };
            let shifted = base.checked_add(delta).ok_or(TfdtError::Overflow {
                track: id,
                base,
                delta,
            })?;
            // v0 字段只有 32 位：加完超 u32 就是真溢出，不能截断（截断会让时间轴倒退）。
            if !wide && shifted > u64::from(u32::MAX) {
                return Err(TfdtError::Overflow {
                    track: id,
                    base,
                    delta,
                });
            }
            writes.push((pos, wide, shifted));
            counts.patched += 1;
        }
    }

    // 落笔前先确认「全都改得了」：只改一半（某条轨缺 timescale）会留下音视频
    // 时间轴错位的文件，比直接失败更糟。校验放在写之前，缓冲区保持原样。
    if counts.tfdt_seen > 0 && counts.patched < counts.tfdt_seen {
        return Err(TfdtError::Partial {
            seen: counts.tfdt_seen,
            patched: counts.patched,
        });
    }

    for (pos, wide, value) in writes {
        if wide {
            let dst = buf
                .get_mut(pos..pos + 8)
                .ok_or_else(|| TfdtError::BadBox("tfdt v1 越界".into()))?;
            dst.copy_from_slice(&value.to_be_bytes());
        } else {
            let dst = buf
                .get_mut(pos..pos + 4)
                .ok_or_else(|| TfdtError::BadBox("tfdt v0 越界".into()))?;
            dst.copy_from_slice(&(value as u32).to_be_bytes());
        }
    }
    Ok(counts)
}

/// 毫秒 → 轨道时间基。用 u128 中间量，保证 `offset_ms × timescale` 不溢出。
fn ms_to_ticks(offset_ms: u64, timescale: u32) -> u64 {
    let ticks = u128::from(offset_ms) * u128::from(timescale) / 1000;
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn make_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    /// `full box` 头：version(1) + flags(3)。
    fn full(version: u8) -> Vec<u8> {
        vec![version, 0, 0, 0]
    }

    fn tkhd(track_id: u32) -> Vec<u8> {
        let mut body = full(0);
        body.extend_from_slice(&[0; 8]); // creation + modification
        body.extend_from_slice(&track_id.to_be_bytes());
        make_box(b"tkhd", &body)
    }

    fn mdhd(timescale: u32) -> Vec<u8> {
        let mut body = full(0);
        body.extend_from_slice(&[0; 8]); // creation + modification
        body.extend_from_slice(&timescale.to_be_bytes());
        make_box(b"mdhd", &body)
    }

    fn trak(track_id: u32, timescale: u32) -> Vec<u8> {
        let mut body = tkhd(track_id);
        body.extend_from_slice(&make_box(b"mdia", &mdhd(timescale)));
        make_box(b"trak", &body)
    }

    fn moov(tracks: &[(u32, u32)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, scale) in tracks {
            body.extend_from_slice(&trak(*id, *scale));
        }
        make_box(b"moov", &body)
    }

    fn tfhd(track_id: u32) -> Vec<u8> {
        let mut body = full(0);
        body.extend_from_slice(&track_id.to_be_bytes());
        make_box(b"tfhd", &body)
    }

    fn tfdt(version: u8, value: u64) -> Vec<u8> {
        let mut body = full(version);
        if version == 1 {
            body.extend_from_slice(&value.to_be_bytes());
        } else {
            body.extend_from_slice(&(value as u32).to_be_bytes());
        }
        make_box(b"tfdt", &body)
    }

    fn traf(track_id: u32, version: u8, value: u64) -> Vec<u8> {
        let mut body = tfhd(track_id);
        body.extend_from_slice(&tfdt(version, value));
        make_box(b"traf", &body)
    }

    fn moof(trafs: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        for t in trafs {
            body.extend_from_slice(t);
        }
        make_box(b"moof", &body)
    }

    /// 一个最小的自初始化 fMP4 分片：ftyp + moov（视频轨 ts=1000、音频轨 ts=90000）+ moof/mdat。
    fn fragment(moofs: &[Vec<u8>]) -> Vec<u8> {
        let mut buf = make_box(b"ftyp", b"isomiso2");
        buf.extend_from_slice(&moov(&[(1, 1000), (2, 90_000)]));
        for m in moofs {
            buf.extend_from_slice(m);
            buf.extend_from_slice(&make_box(b"mdat", b"payload"));
        }
        buf
    }

    /// 整理出每个 traf 的 `(track_id, tfdt)`，便于断言「按各轨 timescale 换算」。
    fn all_tfdts(buf: &[u8]) -> Vec<(u32, u64)> {
        let mut out = Vec::new();
        for moof in scan_top_level(buf).iter().filter(|b| b.is(b"moof")) {
            for traf in scan_children(buf, moof) {
                let mut id = 0;
                let mut value = None;
                for b in scan_children(buf, &traf) {
                    if b.is(b"tfhd") {
                        id = read_u32(buf, b.body_offset() + 4).unwrap();
                    } else if b.is(b"tfdt") {
                        let (ver, _) = full_box_header(buf, &b).unwrap();
                        let pos = b.body_offset() + 4;
                        value = Some(if ver == 1 {
                            read_u64(buf, pos).unwrap()
                        } else {
                            u64::from(read_u32(buf, pos).unwrap())
                        });
                    }
                }
                out.push((id, value.unwrap()));
            }
        }
        out
    }

    #[test]
    fn v0_tfdt_is_shifted_by_milliseconds() {
        let mut buf = fragment(&[moof(&[traf(1, 0, 0), traf(2, 0, 0)])]);
        shift_tfdt(&mut buf, 1500).unwrap();
        // 视频轨 timescale=1000 → 1500ms = 1500 ticks；音频轨 90000 → 135000。
        assert_eq!(all_tfdts(&buf), vec![(1, 1500), (2, 135_000)]);
        // 再加一次：是「平移」不是「覆盖」，两次叠加等于加两次。
        shift_tfdt(&mut buf, 500).unwrap();
        assert_eq!(all_tfdts(&buf), vec![(1, 2000), (2, 180_000)]);
    }

    #[test]
    fn v1_tfdt_uses_64bit_field() {
        let big = 5_000_000_000u64;
        let mut buf = fragment(&[moof(&[traf(2, 1, big)])]);
        shift_tfdt(&mut buf, 1000).unwrap();
        // v1 才能装下这么大的 base，且不能被截断成 u32。
        assert_eq!(all_tfdts(&buf), vec![(2, big + 90_000)]);
    }

    #[test]
    fn every_moof_in_file_is_shifted() {
        let mut buf = fragment(&[
            moof(&[traf(1, 0, 0)]),
            moof(&[traf(1, 0, 1000)]),
            moof(&[traf(1, 0, 2000)]),
        ]);
        shift_tfdt(&mut buf, 2000).unwrap();
        // 平移不改片内相对间距：0/1000/2000 → 2000/3000/4000。
        assert_eq!(
            all_tfdts(&buf),
            vec![(1, 2000), (1, 3000), (1, 4000)],
            "多个 moof 必须统统加同一个偏移"
        );
    }

    #[test]
    fn zero_offset_still_validates_and_changes_nothing() {
        let mut buf = fragment(&[moof(&[traf(1, 0, 700)])]);
        let before = buf.clone();
        shift_tfdt(&mut buf, 0).unwrap();
        assert_eq!(buf, before);
    }

    #[test]
    fn v0_overflow_is_reported_and_buffer_untouched() {
        let mut buf = fragment(&[moof(&[traf(1, 0, u64::from(u32::MAX) - 10)])]);
        let before = buf.clone();
        let err = shift_tfdt(&mut buf, 1000).unwrap_err();
        assert!(
            matches!(err, TfdtError::Overflow { track: 1, .. }),
            "v0 加完超 u32 必须报溢出：{err}"
        );
        assert_eq!(buf, before, "报错时不许留下改了一半的数据");
    }

    #[test]
    fn overflow_error_message_is_actionable() {
        let err = TfdtError::Overflow {
            track: 2,
            base: u64::MAX - 1,
            delta: 10,
        };
        let msg = err.to_string();
        assert!(msg.contains("溢出") && msg.contains("轨道 2"), "{msg}");
    }

    #[test]
    fn non_fragment_without_tfdt_is_rejected() {
        // 普通 mp4（ftyp + moov，无 moof/tfdt）：不是 fMP4 分片，必须报 NoTfdt。
        let mut buf = make_box(b"ftyp", b"isomiso2");
        buf.extend_from_slice(&moov(&[(1, 1000)]));
        assert_eq!(shift_tfdt(&mut buf, 1000), Err(TfdtError::NoTfdt));
        let mut junk = b"not an mp4 at all".to_vec();
        assert!(shift_tfdt(&mut junk, 1000).is_err());
    }

    #[test]
    fn fragment_without_moov_timescale_is_rejected() {
        // 只有 moof/mdat 的裸分片（moov 在 EXT-X-MAP 里）算不出时间基：
        // 必须报 NoTimescale，由调用方决定降级，不许瞎猜一个 timescale。
        let mut buf = moof(&[traf(1, 0, 0)]);
        buf.extend_from_slice(&make_box(b"mdat", b"payload"));
        assert_eq!(shift_tfdt(&mut buf, 1000), Err(TfdtError::NoTimescale));
    }

    #[test]
    fn partial_track_patch_is_rejected_and_buffer_untouched() {
        // moov 只声明了轨 1，moof 里却有轨 1 和轨 2 两条 traf：只改一半会拼出
        // 音视频时间轴错位的文件，必须整片失败（上层退回 compressed）。
        let mut buf = make_box(b"ftyp", b"isomiso2");
        buf.extend_from_slice(&moov(&[(1, 1000)]));
        buf.extend_from_slice(&moof(&[traf(1, 0, 0), traf(2, 1, 0)]));
        buf.extend_from_slice(&make_box(b"mdat", b"payload"));
        let before = buf.clone();
        assert_eq!(
            shift_tfdt(&mut buf, 1000),
            Err(TfdtError::Partial {
                seen: 2,
                patched: 1
            })
        );
        assert_eq!(buf, before, "报错时缓冲区必须一个字节都没改");
    }

    #[test]
    fn ms_to_ticks_handles_large_values() {
        assert_eq!(ms_to_ticks(1500, 1000), 1500);
        assert_eq!(ms_to_ticks(1000, 90_000), 90_000);
        assert_eq!(ms_to_ticks(0, 44_100), 0);
        // 2h × 90kHz = 648M ticks，用 u128 中间量算不溢出。
        assert_eq!(ms_to_ticks(7_200_000, 90_000), 648_000_000);
    }

    /// 落盘版：只改 tfdt 那几字节，`mdat` 原字节（这里用 payload 占位）必须一动不动。
    #[test]
    fn file_shift_patches_tfdt_and_keeps_mdat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("frag.mp4");
        let original = fragment(&[moof(&[traf(1, 0, 0)]), moof(&[traf(1, 0, 1000)])]);
        std::fs::write(&path, &original).unwrap();

        shift_tfdt_file(&path, 3000).unwrap();
        let patched = std::fs::read(&path).unwrap();
        assert_eq!(
            all_tfdts(&patched),
            vec![(1, 3000), (1, 4000)],
            "落盘版必须与内存版结果一致"
        );
        assert_eq!(patched.len(), original.len(), "不许增删字节");
        // mdat 负载（"payload"）原样保留，说明没有重写文件语义。
        assert!(
            patched.windows(7).filter(|w| *w == b"payload").count()
                == original.windows(7).filter(|w| *w == b"payload").count(),
            "mdat 内容与数量都不能变"
        );
    }

    #[test]
    fn file_shift_rejects_non_fragment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plain.mp4");
        let mut buf = make_box(b"ftyp", b"isomiso2");
        buf.extend_from_slice(&moov(&[(1, 1000)]));
        std::fs::write(&path, &buf).unwrap();
        assert_eq!(shift_tfdt_file(&path, 1000), Err(TfdtError::NoTfdt));
    }

    #[test]
    fn file_shift_overflow_leaves_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("frag.mp4");
        let original = fragment(&[moof(&[traf(1, 0, u64::from(u32::MAX) - 10)])]);
        std::fs::write(&path, &original).unwrap();
        assert!(matches!(
            shift_tfdt_file(&path, 1000),
            Err(TfdtError::Overflow { .. })
        ));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "溢出时报错，文件必须原样保留"
        );
    }
}
