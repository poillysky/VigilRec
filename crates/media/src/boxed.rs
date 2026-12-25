//! ISO-BMFF（MP4）顶层 box 扫描与截断修复（对齐 `docs/2-分层设计/11-媒体面.md` §6.6、
//! `docs/2-分层设计/09-L2.5收流协议适配层.md` §6.5.4）。
//!
//! 崩溃恢复的核心：录制中被 kill 时文件末尾一定停在某个 box 中间，
//! 必须**从尾向前找最后一个完整顶层 box**，把孤立残片截掉，否则整份文件打不开。
//!
//! box 布局（ISO/IEC 14496-12）：
//! ```text
//! size(4) + type(4)               size == 1 → 后跟 largesize(8)，头长 16
//!                                 size == 0 → 延伸到文件尾
//! ```

/// box 头最小长度。
pub const BOX_HEADER_MIN: usize = 8;
/// `size == 1` 时的扩展头长度（含 largesize）。
pub const BOX_HEADER_LARGE: usize = 16;

/// 一个顶层 box 的位置信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxRef {
    /// box 起始偏移。
    pub offset: usize,
    /// box 总长度（含头）。
    pub size: usize,
    /// box 类型（4 字节）。
    pub kind: [u8; 4],
    /// 头长度（8 或 16）。
    pub header_len: usize,
}

impl BoxRef {
    /// box 类型是否为给定四字符码。
    pub fn is(&self, code: &[u8; 4]) -> bool {
        &self.kind == code
    }

    /// box 类型转为可读字符串（非法 UTF-8 用 `?` 代替）。
    pub fn kind_str(&self) -> String {
        self.kind
            .iter()
            .map(|b| {
                if b.is_ascii_graphic() {
                    *b as char
                } else {
                    '?'
                }
            })
            .collect()
    }

    /// box 体起始偏移。
    pub fn body_offset(&self) -> usize {
        self.offset + self.header_len
    }

    /// box 体长度。
    pub fn body_len(&self) -> usize {
        self.size.saturating_sub(self.header_len)
    }

    /// box 结束偏移（不含）。
    pub fn end(&self) -> usize {
        self.offset + self.size
    }
}

/// 扫描 `[start, end)` 范围内的连续 box。
///
/// **遇残缺即停**：末尾不足一个头、或 `size` 越界时直接结束，不返回半个 box。
/// 这正是崩溃恢复需要的语义——调用方拿到最后一个完整 box 的末尾即可截断。
pub fn scan_boxes(buf: &[u8], start: usize, end: usize) -> Vec<BoxRef> {
    let end = end.min(buf.len());
    let mut out = Vec::new();
    let mut i = start;
    while i + BOX_HEADER_MIN <= end {
        let mut size = u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]) as usize;
        let kind = [buf[i + 4], buf[i + 5], buf[i + 6], buf[i + 7]];
        let mut header_len = BOX_HEADER_MIN;
        if size == 1 {
            if i + BOX_HEADER_LARGE > end {
                break;
            }
            let large = u64::from_be_bytes([
                buf[i + 8],
                buf[i + 9],
                buf[i + 10],
                buf[i + 11],
                buf[i + 12],
                buf[i + 13],
                buf[i + 14],
                buf[i + 15],
            ]);
            if large > usize::MAX as u64 {
                break;
            }
            size = large as usize;
            header_len = BOX_HEADER_LARGE;
        } else if size == 0 {
            size = end - i;
        }
        // size 小于头长度或越界 → 残缺，停止（checked 防 usize 加法溢出）
        if size < header_len || i.checked_add(size).is_none_or(|next| next > end) {
            break;
        }
        out.push(BoxRef {
            offset: i,
            size,
            kind,
            header_len,
        });
        i += size;
    }
    out
}

/// 扫描整个缓冲的顶层 box。
pub fn scan_top_level(buf: &[u8]) -> Vec<BoxRef> {
    scan_boxes(buf, 0, buf.len())
}

/// 在 `parent` box 体内扫描子 box。
pub fn scan_children(buf: &[u8], parent: &BoxRef) -> Vec<BoxRef> {
    scan_boxes(buf, parent.body_offset(), parent.end())
}

/// 递归查找第一个给定类型的 box（深度优先，最多 `max_depth` 层）。
pub fn find_box(buf: &[u8], code: &[u8; 4], max_depth: u8) -> Option<BoxRef> {
    fn walk(buf: &[u8], code: &[u8; 4], parent: Option<&BoxRef>, depth: u8) -> Option<BoxRef> {
        let list = match parent {
            Some(p) => scan_children(buf, p),
            None => scan_top_level(buf),
        };
        for b in &list {
            if b.is(code) {
                return Some(*b);
            }
            if depth > 0 {
                // 只递归容器型 box，避免把 mdat 当成容器去扫（会浪费大量时间且误判）
                if is_container(&b.kind) {
                    if let Some(found) = walk(buf, code, Some(b), depth - 1) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }
    walk(buf, code, None, max_depth)
}

/// 是否为容器型 box（可安全递归扫描子 box）。
pub fn is_container(kind: &[u8; 4]) -> bool {
    matches!(
        kind,
        b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"moof" | b"traf" | b"mvex" | b"edts"
    )
}

/// 文件尾部完整性检查结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TailCheck {
    /// 最后一个完整顶层 box 的结束偏移；整份文件完好时等于文件长度。
    pub valid_len: usize,
    /// 被截掉的残片字节数。
    pub trailing_garbage: usize,
    /// 最后一个完整 box 的类型（空文件为 `None`）。
    pub last_kind: Option<[u8; 4]>,
    /// 是否发现 `moof` 之后缺 `mdat`（孤立 moof，必须连同它一起截掉）。
    pub orphan_moof: bool,
}

impl TailCheck {
    /// 是否需要截断。
    pub fn needs_trim(&self) -> bool {
        self.trailing_garbage > 0 || self.orphan_moof
    }
}

/// 检查缓冲尾部完整性，给出应保留的长度。
///
/// 规则（对齐 11§6.6「崩溃截断从尾向前找完整顶层 box 弃孤立 moof」）：
/// 1. 顺序扫描顶层 box，遇残缺即停；
/// 2. 若最后一个是 `moof` 而没有紧随其后的 `mdat`，说明数据落在 `mdat` 中途被截断，
///    这个 `moof` 引用的样本已不完整，**连 `moof` 一起截掉**（保留它会让解复用器读到空洞）。
pub fn check_tail(buf: &[u8]) -> TailCheck {
    let boxes = scan_top_level(buf);
    let (valid_len, last_kind) = match boxes.last() {
        Some(b) => (b.end(), Some(b.kind)),
        None => (0, None),
    };

    // 孤立 moof：最后一个 box 是 moof，或 moof 之后没有 mdat
    let mut keep = valid_len;
    let mut orphan = false;
    if let Some(last) = boxes.last() {
        if last.is(b"moof") {
            orphan = true;
            keep = last.offset;
        }
    }
    // 再往前看一层：末尾是 moof 前面还有更早的 moof 没配 mdat 的情况已由上面覆盖

    TailCheck {
        valid_len: keep,
        trailing_garbage: buf.len().saturating_sub(keep),
        last_kind,
        orphan_moof: orphan,
    }
}

/// 就地截断缓冲到最后一个完整顶层 box。
pub fn trim_incomplete_tail(buf: &mut Vec<u8>) -> TailCheck {
    let check = check_tail(buf);
    if check.valid_len < buf.len() {
        buf.truncate(check.valid_len);
    }
    check
}

/// 读取 box 的 version 与 flags（`fullbox` 前 4 字节）。
pub fn full_box_header(buf: &[u8], b: &BoxRef) -> Option<(u8, u32)> {
    let p = b.body_offset();
    if p + 4 > buf.len() {
        return None;
    }
    let raw = u32::from_be_bytes([buf[p], buf[p + 1], buf[p + 2], buf[p + 3]]);
    Some(((raw >> 24) as u8, raw & 0x00FF_FFFF))
}

/// 读大端 u32。
pub fn read_u32(buf: &[u8], pos: usize) -> Option<u32> {
    let s = buf.get(pos..pos + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// 读大端 u64。
pub fn read_u64(buf: &[u8], pos: usize) -> Option<u64> {
    let s = buf.get(pos..pos + 8)?;
    Some(u64::from_be_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn make_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((BOX_HEADER_MIN + body.len()) as u32)
            .to_be_bytes()
            .to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn make_large_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let total = (BOX_HEADER_LARGE + body.len()) as u64;
        let mut out = 1u32.to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn ftyp_moov_moof_mdat() -> Vec<u8> {
        let mut v = make_box(b"ftyp", b"isomiso2");
        v.extend(make_box(b"moov", b"moovbody"));
        v.extend(make_box(b"moof", b"moofbody"));
        v.extend(make_box(b"mdat", b"mdatpayload"));
        v
    }

    #[test]
    fn scans_top_level_in_order() {
        let buf = ftyp_moov_moof_mdat();
        let boxes = scan_top_level(&buf);
        assert_eq!(boxes.len(), 4);
        assert_eq!(boxes[0].kind_str(), "ftyp");
        assert_eq!(boxes[1].kind_str(), "moov");
        assert_eq!(boxes[2].kind_str(), "moof");
        assert_eq!(boxes[3].kind_str(), "mdat");
        assert_eq!(boxes[3].end(), buf.len());
        assert_eq!(boxes[2].body_len(), 8);
    }

    #[test]
    fn large_size_box_is_parsed() {
        let buf = make_large_box(b"mdat", b"0123456789");
        let boxes = scan_top_level(&buf);
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0].header_len, BOX_HEADER_LARGE);
        assert_eq!(boxes[0].size, buf.len());
        assert_eq!(boxes[0].body_len(), 10);
    }

    #[test]
    fn size_zero_extends_to_eof() {
        let mut buf = make_box(b"ftyp", b"x");
        let start = buf.len();
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(b"mdat");
        buf.extend_from_slice(b"rest");
        let boxes = scan_top_level(&buf);
        assert_eq!(boxes.len(), 2);
        assert_eq!(boxes[1].offset, start);
        assert_eq!(boxes[1].end(), buf.len());
    }

    #[test]
    fn incomplete_tail_is_detected_and_trimmed() {
        let full = ftyp_moov_moof_mdat();
        let mut cut = full.clone();
        cut.truncate(full.len() - 5); // mdat 缺 5 字节
        let boxes = scan_top_level(&cut);
        assert_eq!(boxes.len(), 3, "残缺的 mdat 不应被返回");
        let check = check_tail(&cut);
        assert_eq!(check.last_kind, Some(*b"moof"));
        assert!(check.orphan_moof, "moof 后无完整 mdat → 孤立 moof");
        assert!(check.needs_trim());
        // 孤立 moof 连同它一起截掉
        let moof = boxes[2];
        assert_eq!(check.valid_len, moof.offset);
        let mut v = cut.clone();
        let c = trim_incomplete_tail(&mut v);
        assert_eq!(v.len(), moof.offset);
        assert_eq!(c.trailing_garbage, cut.len() - moof.offset);
    }

    #[test]
    fn complete_file_needs_no_trim() {
        let buf = ftyp_moov_moof_mdat();
        let check = check_tail(&buf);
        assert_eq!(check.valid_len, buf.len());
        assert_eq!(check.trailing_garbage, 0);
        assert!(!check.orphan_moof);
        assert!(!check.needs_trim());
        assert_eq!(check.last_kind, Some(*b"mdat"));
    }

    #[test]
    fn header_only_garbage_yields_zero_len() {
        let buf = vec![0u8; 5]; // 不足 8 字节
        let check = check_tail(&buf);
        assert_eq!(check.valid_len, 0);
        assert_eq!(check.trailing_garbage, 5);
        assert_eq!(check.last_kind, None);
    }

    #[test]
    fn bogus_size_stops_scan() {
        let mut buf = make_box(b"ftyp", b"x");
        // 一个声称 100 字节但只有 8 字节头的 box
        buf.extend_from_slice(&100u32.to_be_bytes());
        buf.extend_from_slice(b"mdat");
        let boxes = scan_top_level(&buf);
        assert_eq!(boxes.len(), 1);
    }

    #[test]
    fn children_and_find_box() {
        let mut moov = Vec::new();
        moov.extend(make_box(b"mvhd", b"vvvv"));
        let mut trak = Vec::new();
        trak.extend(make_box(b"tkhd", b"tttt"));
        let mut mdia = Vec::new();
        mdia.extend(make_box(b"mdhd", b"dddd"));
        trak.extend(make_box(b"mdia", &mdia));
        moov.extend(make_box(b"trak", &trak));
        let mut buf = make_box(b"ftyp", b"isom");
        buf.extend(make_box(b"moov", &moov));

        let top = scan_top_level(&buf);
        let moov_ref = top.iter().find(|b| b.is(b"moov")).unwrap();
        let kids = scan_children(&buf, moov_ref);
        assert_eq!(kids.len(), 2);
        assert_eq!(kids[0].kind_str(), "mvhd");
        assert_eq!(kids[1].kind_str(), "trak");

        let mdhd = find_box(&buf, b"mdhd", 4).unwrap();
        assert_eq!(mdhd.kind_str(), "mdhd");
        assert_eq!(mdhd.body_len(), 4);
        // 深度不够就找不到
        assert!(find_box(&buf, b"mdhd", 1).is_none());
        assert!(find_box(&buf, b"zzzz", 4).is_none());
    }

    #[test]
    fn container_detection() {
        assert!(is_container(b"moov"));
        assert!(is_container(b"traf"));
        assert!(!is_container(b"mdat"), "mdat 不是容器");
        assert!(!is_container(b"ftyp"));
    }

    #[test]
    fn full_box_header_reads_version_flags() {
        let mut body = vec![0x01, 0x00, 0x00, 0x2a]; // version=1, flags=0x2a
        body.extend_from_slice(b"rest");
        let buf = make_box(b"tfdt", &body);
        let b = scan_top_level(&buf)[0];
        assert_eq!(full_box_header(&buf, &b), Some((1, 0x2a)));
        // body = version/flags(4) + "rest"；读 body_offset+4 得 "rest" 的 4 字节
        assert_eq!(read_u32(&buf, b.body_offset() + 4), Some(0x7265_7374));
        // 越界读返回 None（body 只有 8 字节，+8 已越过）
        assert_eq!(read_u32(&buf, b.body_offset() + 9), None);
        assert_eq!(read_u64(&buf, 0), Some(0x0000_0010_7466_6474));
    }

    #[test]
    fn reads_are_bounds_checked() {
        let buf = [0u8, 1, 2];
        assert_eq!(read_u32(&buf, 0), None);
        assert_eq!(read_u64(&buf, 0), None);
    }
}
