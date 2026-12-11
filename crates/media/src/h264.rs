//! H.264 参数集的最小解析（纯函数、零 IO）。
//!
//! 全仓只有一件事需要从码流里读参数：**画面尺寸**（判断源是否换档，用于
//! 日志与告警，不再触发重进房）。实现从 `crates/agora/src/segment.rs` 迁到这里，
//! 让 FLV / TS / Agora 三条链路共用同一份解析，避免各自维护一套「SPS 读宽高」
//! 后出现结论不一致。
//!
//! 只解析到 `frame_cropping` 为止：多读一个字段就多一处与编码器版本不兼容的
//! 可能，而截断的 SPS 在直播里很常见——失败一律返 `None`，调用方不得因此中断录制。

/// NAL 类型：SPS。
pub const NAL_SPS: u8 = 7;

/// 画面尺寸（像素）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureSize {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
}

impl PictureSize {
    /// 新建。
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// 是否竖屏（高 > 宽）。用于归档侧判断「同画幅但不同分辨率」能否直拼。
    #[must_use]
    pub fn is_portrait(self) -> bool {
        self.height > self.width
    }
}

/// 从 SPS 字节（**含 NAL 头**）解出画面尺寸。
///
/// 失败返 `None`（截断的 SPS 在直播里很常见，不能因此中断录制）。
#[must_use]
pub fn parse_sps_size(sps: &[u8]) -> Option<PictureSize> {
    if sps.len() < 4 || sps[0] & 0x1f != NAL_SPS {
        return None;
    }
    // 跳过 NAL 头，再做 emulation prevention（去掉 0x000003 里的 0x03）。
    let mut rbsp = Vec::with_capacity(sps.len());
    let mut zeros = 0usize;
    for &b in &sps[1..] {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        rbsp.push(b);
    }
    if rbsp.len() < 4 {
        return None;
    }

    let profile_idc = rbsp[0];
    let mut r = BitReader::new(&rbsp[3..]);
    let _seq_parameter_set_id = r.read_ue()?;

    let mut chroma_format_idc = 1u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.read_ue()?;
        if chroma_format_idc == 3 {
            let _separate_colour_plane = r.read_bit()?;
        }
        let _bit_depth_luma_minus8 = r.read_ue()?;
        let _bit_depth_chroma_minus8 = r.read_ue()?;
        let _qpprime_y_zero_transform_bypass = r.read_bit()?;
        let seq_scaling_matrix_present = r.read_bit()? != 0;
        if seq_scaling_matrix_present {
            let count = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..count {
                if r.read_bit()? != 0 {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let _log2_max_frame_num_minus4 = r.read_ue()?;
    let pic_order_cnt_type = r.read_ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_pic_order_cnt_lsb_minus4 = r.read_ue()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_pic_order_always_zero = r.read_bit()?;
        let _offset_for_non_ref_pic = r.read_se()?;
        let _offset_for_top_to_bottom_field = r.read_se()?;
        let n = r.read_ue()?;
        for _ in 0..n.min(256) {
            let _offset = r.read_se()?;
        }
    }
    let _max_num_ref_frames = r.read_ue()?;
    let _gaps_in_frame_num_allowed = r.read_bit()?;
    let width_in_mbs_minus1 = r.read_ue()?;
    let height_in_map_units_minus1 = r.read_ue()?;
    let frame_mbs_only = r.read_bit()?;

    // frame_cropping 在 map_units 之后；不读它会得到 1920x1088 这类 16 对齐尺寸，
    // 与实际画面（1920x1080）差 8 行，换轨/比较会把「同一路流」判成不同。
    if frame_mbs_only == 0 {
        let _mb_adaptive_frame_field = r.read_bit()?;
    }
    let _direct_8x8_inference = r.read_bit()?;
    let cropping = r.read_bit()? != 0;

    let mut crop_l = 0u32;
    let mut crop_r = 0u32;
    let mut crop_t = 0u32;
    let mut crop_b = 0u32;
    if cropping {
        crop_l = r.read_ue()?;
        crop_r = r.read_ue()?;
        crop_t = r.read_ue()?;
        crop_b = r.read_ue()?;
    }

    let width = (width_in_mbs_minus1 + 1) * 16;
    let height_map = (height_in_map_units_minus1 + 1) * 16;
    let height = height_map * if frame_mbs_only == 1 { 1 } else { 2 };

    let (sub_w, sub_h) = match chroma_format_idc {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let crop_unit_x = if chroma_format_idc == 0 { 1 } else { sub_w };
    let crop_unit_y = if chroma_format_idc == 0 {
        1
    } else {
        sub_h * if frame_mbs_only == 1 { 1 } else { 2 }
    };

    let w = width.saturating_sub((crop_l + crop_r) * crop_unit_x);
    let h = height.saturating_sub((crop_t + crop_b) * crop_unit_y);
    if w == 0 || h == 0 {
        return None;
    }
    Some(PictureSize::new(w, h))
}

fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last = 8i64;
    let mut next = 8i64;
    for _ in 0..size {
        if next != 0 {
            let delta = r.read_se()?;
            next = (last + delta + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// 极简 bit reader（只服务 SPS 解析）。
struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.bit / 8)?;
        let shift = 7 - (self.bit % 8);
        self.bit += 1;
        Some(u32::from((byte >> shift) & 1))
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let mut value = 0u32;
        for _ in 0..zeros {
            value = (value << 1) | self.read_bit()?;
        }
        Some((1u32 << zeros) - 1 + value)
    }

    fn read_se(&mut self) -> Option<i64> {
        let ue = i64::from(self.read_ue()?);
        Some(if ue % 2 == 1 { (ue + 1) / 2 } else { -(ue / 2) })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// 真实 SPS：1920x1080（coded 1920x1088，底部裁 4 行）。
    const SPS_1080P: &[u8] = &[
        0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0x00, 0x00, 0x03,
        0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x60, 0xc6, 0x58,
    ];

    /// 真实 SPS：1280x720。
    const SPS_720P: &[u8] = &[
        0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x6c, 0x80,
    ];

    #[test]
    fn parses_common_sps() {
        assert_eq!(
            parse_sps_size(SPS_1080P).unwrap(),
            PictureSize::new(1920, 1080)
        );
        assert_eq!(
            parse_sps_size(SPS_720P).unwrap(),
            PictureSize::new(1280, 720)
        );
    }

    #[test]
    fn rejects_truncated_and_non_sps() {
        assert!(parse_sps_size(&[0x67, 0x64]).is_none());
        // PPS（type 8）不是 SPS。
        assert!(parse_sps_size(&[0x68, 0xce, 0x3c, 0x80]).is_none());
    }

    #[test]
    fn portrait_detection() {
        assert!(PictureSize::new(540, 960).is_portrait());
        assert!(!PictureSize::new(960, 540).is_portrait());
    }
}
