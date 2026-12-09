//! 会话内分片（`docs/2-分层设计/11-媒体面.md` §6.5.6）与换轨判定（§6.5.7）。
//!
//! 分片**在同一条 RTP 流里就地切文件**：不结束整段、不重新进房、片间无断档。
//! 这与 HLS 的分片是两件完全不同的事——HLS 的分片边界由 CDN 清单给定，
//! Agora 的分片边界由我们自己按「最长时长 / 最大体积」决定。
//!
//! ## 三条不能含糊的规则
//!
//! 1. **只在 IDR 处切**（`pionrec.go:1150-1170`）。RTP 包中间切开，下一个文件
//!    开头就是半帧，播放器要么黑屏要么花屏——而且这种花屏在 ffprobe 里看不出来
//!    （时长与轨道都正常），只有真的播一遍才发现。
//! 2. **新片头必须补 `AUD + SPS + PPS`**（§6.5.6 末句）。裸流分片是独立文件，
//!    不带参数集就无法单独解码。
//! 3. **序号由视频侧统一切**，音频跟随（`setSegSeq`）。各切各的会让音视频分片
//!    数量对不上，合并时按序号配对的逻辑直接错位。
//!
//! ## 换轨（rejoin）的判定
//!
//! 连麦/上麦会让推流分辨率变化，旧轨不可用。判定靠 `checkSPS`——比对 SPS 里解出的
//! 宽高，变了就请求重进房。**用户主动停止时不能置 rejoin**，否则普通停止会被当成
//! 续录自动重开，表现为「点了停止又自己开始录」。

use crate::rtp::{H264Depacketizer, NAL_SPS};

/// 分片检查间隔（`11§6.5.6`「ticker 每 5s 检查」）。
pub const SEGMENT_CHECK_MS: u64 = 5_000;
/// 单片最长时长默认值（秒）。0 表示不按时长切。
pub const DEFAULT_MAX_SEGMENT_SEC: u64 = 3_600;
/// 单片最大体积默认值（MiB）。0 表示不按体积切。
pub const DEFAULT_MAX_SEGMENT_MB: u64 = 4_096;
/// 末片封装下限（字节）：`11§6.5.8` 的「>1024B 才封」。
pub const MIN_SEAL_BYTES: u64 = 1_024;

/// 切分触发原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitTrigger {
    /// 单片时长到点。
    MaxDuration,
    /// 单片体积到点。
    MaxSize,
    /// 收到结束信号（下播/取消），封末片。
    Ending,
    /// 换轨 rejoin，旧轨必须封片。
    Rejoin,
}

impl SplitTrigger {
    /// 字面量。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MaxDuration => "max_duration",
            Self::MaxSize => "max_size",
            Self::Ending => "ending",
            Self::Rejoin => "rejoin",
        }
    }

    /// 中文短名（日志用）。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::MaxDuration => "时长到点",
            Self::MaxSize => "体积到点",
            Self::Ending => "下播收尾",
            Self::Rejoin => "换轨重连",
        }
    }
}

/// 分片规划参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentLimits {
    /// 单片最长时长（秒），0 表示不限。
    pub max_duration_sec: u64,
    /// 单片最大体积（字节），0 表示不限。
    pub max_bytes: u64,
}

impl SegmentLimits {
    /// 从配置构造（`0` 一律视为「不限」）。
    #[must_use]
    pub fn new(max_duration_sec: u64, max_bytes: u64) -> Self {
        Self {
            max_duration_sec,
            max_bytes,
        }
    }

    /// 默认值。
    #[must_use]
    pub fn defaults() -> Self {
        Self::new(
            DEFAULT_MAX_SEGMENT_SEC,
            vigilrec_config::units::mb_to_bytes(DEFAULT_MAX_SEGMENT_MB),
        )
    }

    /// 不限（单片到底，只在结束时封）。
    #[must_use]
    pub fn unlimited() -> Self {
        Self::new(0, 0)
    }

    /// 是否完全没设限制。
    #[must_use]
    pub fn is_unlimited(&self) -> bool {
        self.max_duration_sec == 0 && self.max_bytes == 0
    }

    /// 该片是否已到切点。
    #[must_use]
    pub fn exceeded(&self, elapsed_sec: u64, bytes: u64) -> Option<SplitTrigger> {
        if self.max_duration_sec > 0 && elapsed_sec >= self.max_duration_sec {
            return Some(SplitTrigger::MaxDuration);
        }
        if self.max_bytes > 0 && bytes >= self.max_bytes {
            return Some(SplitTrigger::MaxSize);
        }
        None
    }
}

impl Default for SegmentLimits {
    fn default() -> Self {
        Self::defaults()
    }
}

/// 分片规划器：决定「该不该切」与「什么时候真的切」。
///
/// **`request` 与 `ready` 是两步**：`request` 只置一个待切标志（ticker 到点调用），
/// 真正切分发生在下一个 IDR 到达时（`ready`）。中间这段时间包继续写进旧片——
/// 宁可旧片长几百毫秒，也不能把半帧写进新片。
#[derive(Debug, Clone)]
pub struct SegmentPlanner {
    limits: SegmentLimits,
    index: u32,
    elapsed_ms: u64,
    bytes: u64,
    pending: Option<SplitTrigger>,
    sealed: u32,
}

impl SegmentPlanner {
    /// 新建。
    #[must_use]
    pub fn new(limits: SegmentLimits) -> Self {
        Self {
            limits,
            index: 1,
            elapsed_ms: 0,
            bytes: 0,
            pending: None,
            sealed: 0,
        }
    }

    /// 当前片序号（从 1 开始）。
    #[must_use]
    pub fn index(&self) -> u32 {
        self.index
    }

    /// 已封片数。
    #[must_use]
    pub fn sealed(&self) -> u32 {
        self.sealed
    }

    /// 当前片已累计时长（毫秒）。
    #[must_use]
    pub fn elapsed_ms(&self) -> u64 {
        self.elapsed_ms
    }

    /// 当前片已累计字节。
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// 是否有待处理的切分请求。
    #[must_use]
    pub fn pending(&self) -> Option<SplitTrigger> {
        self.pending
    }

    /// 累加一个包（`is_idr` 表示这个包是不是关键帧起点）。
    ///
    /// 返回 `Some(trigger)` 表示**这一刻**应该切：调用方封旧片、开新片。
    pub fn advance(&mut self, duration_ms: u64, bytes: u64, is_idr: bool) -> Option<SplitTrigger> {
        self.elapsed_ms = self.elapsed_ms.saturating_add(duration_ms);
        self.bytes = self.bytes.saturating_add(bytes);

        if self.pending.is_none() {
            if let Some(t) = self.limits.exceeded(self.elapsed_ms / 1_000, self.bytes) {
                self.pending = Some(t);
            }
        }
        // 只有在 IDR 处才真正切（规则 1）。
        if self.pending.is_some() && is_idr {
            let t = self.pending.take().unwrap_or(SplitTrigger::MaxDuration);
            self.seal();
            return Some(t);
        }
        None
    }

    /// 主动请求切分（下播收尾 / 换轨）。
    ///
    /// 仍然等 IDR，但**允许调用方强制封片**：下播时不会再有关键帧到来，
    /// 死等 IDR 会让末片永远封不掉。所以收尾路径用 [`Self::force_seal`]。
    pub fn request(&mut self, trigger: SplitTrigger) {
        if self.pending.is_none() {
            self.pending = Some(trigger);
        }
    }

    /// 强制封片（不等 IDR）。返回本次封片的触发原因。
    pub fn force_seal(&mut self) -> Option<SplitTrigger> {
        let trigger = self.pending.take()?;
        self.seal();
        Some(trigger)
    }

    fn seal(&mut self) {
        self.index = self.index.saturating_add(1);
        self.sealed = self.sealed.saturating_add(1);
        self.elapsed_ms = 0;
        self.bytes = 0;
    }
}

/// 分片文件名：`<host>_<YYYYMMDD_HHMMSS>_p<N>.mp4`（`11§6.5.6`）。
///
/// 时间用**分片开始时刻**而不是封片时刻：异步封装时封片时间会比实际开始晚几秒，
/// 按封片时间命名会让分片顺序与内容顺序错位。
#[must_use]
pub fn segment_name(host: &str, start_secs: i64, index: u32) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(start_secs);
    format!(
        "{}_{y:04}{mo:02}{d:02}_{h:02}{mi:02}{s:02}_p{index}.mp4",
        sanitize_host(host)
    )
}

/// 把主机名里不适合做文件名的字符换成 `_`。
///
/// 必须保留 Unicode：主播名绝大多数是中文/emoji，只放行 ASCII 的话
/// 「别急她18」会变成 `___18`，而同一场由 state 层 `sanitize_component`
/// 命名的成品 mp4 又保留中文，裸流和成品文件名对不上，排障只能靠时间猜。
#[must_use]
pub fn sanitize_host(host: &str) -> String {
    if host.trim().trim_matches('.').is_empty() {
        return "room".to_string();
    }
    let cleaned: String = host
        .chars()
        .map(|c| {
            let bad = matches!(
                c,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'
            ) || c.is_control()
                || c.is_whitespace();
            if bad {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "room".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Unix 秒 → `(年, 月, 日, 时, 分, 秒)`（UTC）。
///
/// 自己算而不引 `chrono`：这里只需要「把一个 i64 秒数格式化成固定宽度字段」，
/// 引入日期库会为了一行 `format!` 拖进整个时区数据库。
#[must_use]
pub fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let h = (rem / 3_600) as u32;
    let mi = ((rem % 3_600) / 60) as u32;
    let s = (rem % 60) as u32;
    (y, m, d, h, mi, s)
}

/// Howard Hinnant 的 `civil_from_days`（proleptic Gregorian）。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// SPS 里解出的画面尺寸。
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
}

/// 从 SPS 字节（含 NAL 头）解出画面尺寸。
///
/// 只解析到 `pic_height_in_map_units_minus1` 为止，不做完整 SPS 解析——我们只需要
/// 宽高来判断换轨，多解析一个字段就多一处可能与编码器版本不兼容的地方。
///
/// 失败返 `None`（截断的 SPS 在直播里很常见，不能因此中断录制）。
#[must_use]
pub fn parse_sps_size(sps: &[u8]) -> Option<PictureSize> {
    if sps.len() < 4 || sps[0] & 0x1f != NAL_SPS {
        return None;
    }
    // 跳过 NAL 头 + profile_idc + constraint flags + level_idc，再做 emulation prevention。
    let mut rbsp = Vec::with_capacity(sps.len());
    let mut zeros = 0usize;
    for &b in &sps[1..] {
        if zeros >= 2 && b == 0x03 {
            // 0x03 是防竞争字节，丢掉。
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

    let mut r = BitReader::new(&rbsp[3..]);
    let profile_idc = rbsp[0];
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
    // 与实际画面（1920x1080）差 8 行，换轨判定会把「同一路流」误判成换轨。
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

/// 换轨判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackChange {
    /// 尺寸未变，继续录。
    Unchanged,
    /// 尺寸变了，需要 rejoin。
    Resolution {
        /// 旧尺寸。
        from: PictureSize,
        /// 新尺寸。
        to: PictureSize,
    },
    /// 首个 SPS，只记录不判定。
    First,
    /// SPS 解析不出来（截断），保持现状。
    Unknown,
}

impl TrackChange {
    /// 是否需要重进房。
    #[must_use]
    pub fn needs_rejoin(self) -> bool {
        matches!(self, Self::Resolution { .. })
    }
}

/// 换轨探测器：记住上一次的尺寸，比对新的 SPS。
#[derive(Debug, Clone, Default)]
pub struct TrackWatcher {
    current: Option<PictureSize>,
    changes: u32,
}

impl TrackWatcher {
    /// 新建。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前尺寸。
    #[must_use]
    pub fn current(&self) -> Option<PictureSize> {
        self.current
    }

    /// 累计检测到的换轨次数。
    #[must_use]
    pub fn changes(&self) -> u32 {
        self.changes
    }

    /// 喂一个 SPS。
    pub fn observe(&mut self, sps: &[u8]) -> TrackChange {
        let Some(size) = parse_sps_size(sps) else {
            return TrackChange::Unknown;
        };
        match self.current {
            None => {
                self.current = Some(size);
                TrackChange::First
            }
            Some(old) if old == size => TrackChange::Unchanged,
            Some(old) => {
                self.current = Some(size);
                self.changes = self.changes.saturating_add(1);
                TrackChange::Resolution {
                    from: old,
                    to: size,
                }
            }
        }
    }

    /// 直接从解包器取缓存的 SPS 观察一次。
    pub fn observe_depacketizer(&mut self, d: &H264Depacketizer) -> TrackChange {
        let (sps, _) = d.param_sets();
        if sps.is_empty() {
            return TrackChange::Unknown;
        }
        let owned = sps.to_vec();
        self.observe(&owned)
    }
}

/// rejoin 决策（`11§6.5.7`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejoinPlan {
    /// 是否重进房。
    pub rejoin: bool,
    /// 是否续录（新场次接着旧场次的序号与目录）。
    pub segment_continue: bool,
    /// 触发原因。
    pub reason: RejoinReason,
}

/// rejoin 触发原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejoinReason {
    /// 分辨率变化。
    Resolution,
    /// 视频轨长时间无帧（`videoStallSec`）。
    Stall,
    /// 不需要重连。
    None,
    /// 用户主动停止——**绝不能置 rejoin**。
    UserStop,
}

impl RejoinReason {
    /// 字面量。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resolution => "resolution",
            Self::Stall => "stall",
            Self::None => "none",
            Self::UserStop => "user_stop",
        }
    }
}

/// 判定是否该 rejoin。
///
/// `user_stop` 是**第一判据**：用户点了停止就返回 `rejoin: false`，无论分辨率
/// 是否变化。这一条反了会表现为「点了停止又自己开始录」——最难解释的 bug。
#[must_use]
pub fn decide_rejoin(change: TrackChange, stalled: bool, user_stop: bool) -> RejoinPlan {
    if user_stop {
        return RejoinPlan {
            rejoin: false,
            segment_continue: false,
            reason: RejoinReason::UserStop,
        };
    }
    if change.needs_rejoin() {
        return RejoinPlan {
            rejoin: true,
            segment_continue: true,
            reason: RejoinReason::Resolution,
        };
    }
    if stalled {
        return RejoinPlan {
            rejoin: true,
            segment_continue: true,
            reason: RejoinReason::Stall,
        };
    }
    RejoinPlan {
        rejoin: false,
        segment_continue: false,
        reason: RejoinReason::None,
    }
}

/// 末片是否值得封（`11§6.5.8` 的「>1024B 才封」）。
///
/// 小于这个体积的裸流封出来是一个 0 帧 mp4，ffprobe 报 `Invalid data`，
/// 归档阶段会被判 `TooSmall` 移进 damaged —— 不如直接不封，少一个垃圾文件。
#[must_use]
pub fn worth_sealing(bytes: u64) -> bool {
    bytes > MIN_SEAL_BYTES
}

/// 末片序号（`11§6.5.8` 第 2 条）。
///
/// **必须用视频侧切到的序号，不能用 `已封片数 + 1`**：异步封装时前者可能已经
/// 前进到 5 而后者还是 3，按后者命名会让末片覆盖掉第 4 片。
#[must_use]
pub fn tail_index(sealed: u32, current: u32) -> u32 {
    current.max(sealed.saturating_add(1))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_host_keeps_unicode_and_strips_separators() {
        assert_eq!(sanitize_host("别急她18"), "别急她18");
        assert_eq!(sanitize_host("a/b:c"), "a_b_c");
        assert_eq!(sanitize_host("🌱晓文文"), "🌱晓文文");
        assert_eq!(sanitize_host("   "), "room");
    }

    #[test]
    fn limits_report_the_first_hit_trigger() {
        let l = SegmentLimits::new(10, 1_000);
        assert_eq!(l.exceeded(9, 999), None);
        assert_eq!(l.exceeded(10, 0), Some(SplitTrigger::MaxDuration));
        assert_eq!(l.exceeded(0, 1_000), Some(SplitTrigger::MaxSize));
    }

    #[test]
    fn unlimited_limits_never_trigger() {
        let l = SegmentLimits::unlimited();
        assert!(l.is_unlimited());
        assert_eq!(l.exceeded(100_000, u64::MAX), None);
    }

    #[test]
    fn planner_only_splits_at_idr() {
        let mut p = SegmentPlanner::new(SegmentLimits::new(2, 0));
        // 2 秒到点，但不是 IDR → 不切，只记 pending。
        assert_eq!(p.advance(2_100, 1_000, false), None);
        assert_eq!(p.pending(), Some(SplitTrigger::MaxDuration));
        // 继续累加到 IDR 才切。
        assert_eq!(p.advance(100, 10, true), Some(SplitTrigger::MaxDuration));
        assert_eq!(p.index(), 2);
        assert_eq!(p.sealed(), 1);
        assert_eq!(p.elapsed_ms(), 0);
        assert_eq!(p.bytes(), 0);
    }

    #[test]
    fn planner_splits_on_size() {
        let mut p = SegmentPlanner::new(SegmentLimits::new(0, 5_000));
        assert_eq!(p.advance(100, 4_999, true), None);
        assert_eq!(p.advance(100, 1, true), Some(SplitTrigger::MaxSize));
    }

    #[test]
    fn force_seal_works_without_idr() {
        let mut p = SegmentPlanner::new(SegmentLimits::new(60, 0));
        p.request(SplitTrigger::Ending);
        assert_eq!(p.force_seal(), Some(SplitTrigger::Ending));
        assert_eq!(p.sealed(), 1);
        // 没有 pending 时再 force 什么都不做。
        assert_eq!(p.force_seal(), None);
    }

    #[test]
    fn request_keeps_the_first_trigger() {
        let mut p = SegmentPlanner::new(SegmentLimits::unlimited());
        p.request(SplitTrigger::MaxSize);
        p.request(SplitTrigger::Rejoin);
        assert_eq!(p.pending(), Some(SplitTrigger::MaxSize));
    }

    #[test]
    fn segment_name_uses_start_time_and_index() {
        // 2024-01-02T03:04:05Z = 1704164645
        assert_eq!(
            segment_name("alice", 1_704_164_645, 3),
            "alice_20240102_030405_p3.mp4"
        );
    }

    #[test]
    fn segment_name_sanitizes_host() {
        assert_eq!(
            segment_name("a/b:c d", 1_704_164_645, 1),
            "a_b_c_d_20240102_030405_p1.mp4"
        );
        assert_eq!(
            segment_name("", 1_704_164_645, 1),
            "room_20240102_030405_p1.mp4"
        );
    }

    #[test]
    fn civil_conversion_handles_epoch_and_leap_day() {
        assert_eq!(civil_from_unix(0), (1970, 1, 1, 0, 0, 0));
        // 2024-02-29T12:34:56Z = 1709210096
        assert_eq!(civil_from_unix(1_709_210_096), (2024, 2, 29, 12, 34, 56));
    }

    #[test]
    fn sps_parses_1080p_with_cropping() {
        // 真实 SPS：1920x1080（coded 1920x1088，底部裁 4 行）。
        let sps = [
            0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0x00, 0x00,
            0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x60, 0xc6, 0x58,
        ];
        let size = parse_sps_size(&sps).expect("必须能解出尺寸");
        assert_eq!(size.width, 1920);
        assert_eq!(size.height, 1080);
    }

    #[test]
    fn sps_rejects_non_sps_and_truncated() {
        assert_eq!(parse_sps_size(&[0x68, 0xCE, 0x3C, 0x80]), None);
        assert_eq!(parse_sps_size(&[0x67, 0x64]), None);
        assert_eq!(parse_sps_size(&[]), None);
    }

    #[test]
    fn watcher_detects_resolution_change() {
        let mut w = TrackWatcher::new();
        let a = [
            0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0x00, 0x00,
            0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x60, 0xc6, 0x58,
        ];
        assert_eq!(w.observe(&a), TrackChange::First);
        assert_eq!(w.observe(&a), TrackChange::Unchanged);
        assert_eq!(w.changes(), 0);
        // 换一个不同尺寸的 SPS（720p）。
        let b = [
            0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x6c, 0x80,
        ];
        match w.observe(&b) {
            TrackChange::Resolution { from, to } => {
                assert_eq!(from.width, 1920);
                assert_eq!(to.width, 1280);
            }
            other => panic!("应判定为换轨，实得 {other:?}"),
        }
        assert_eq!(w.changes(), 1);
    }

    #[test]
    fn watcher_ignores_unknown_sps() {
        let mut w = TrackWatcher::new();
        assert_eq!(w.observe(&[0x67, 0x64]), TrackChange::Unknown);
        assert!(w.current().is_none());
    }

    #[test]
    fn user_stop_never_rejoins() {
        let change = TrackChange::Resolution {
            from: PictureSize::new(1920, 1080),
            to: PictureSize::new(1280, 720),
        };
        let plan = decide_rejoin(change, true, true);
        assert!(!plan.rejoin);
        assert!(!plan.segment_continue);
        assert_eq!(plan.reason, RejoinReason::UserStop);
    }

    #[test]
    fn resolution_change_rejoins_with_continue() {
        let change = TrackChange::Resolution {
            from: PictureSize::new(1920, 1080),
            to: PictureSize::new(1280, 720),
        };
        let plan = decide_rejoin(change, false, false);
        assert!(plan.rejoin);
        assert!(plan.segment_continue);
        assert_eq!(plan.reason, RejoinReason::Resolution);
    }

    #[test]
    fn stall_rejoins_even_without_resolution_change() {
        let plan = decide_rejoin(TrackChange::Unchanged, true, false);
        assert!(plan.rejoin);
        assert_eq!(plan.reason, RejoinReason::Stall);
    }

    #[test]
    fn no_change_no_stall_means_no_rejoin() {
        let plan = decide_rejoin(TrackChange::Unchanged, false, false);
        assert!(!plan.rejoin);
        assert_eq!(plan.reason, RejoinReason::None);
    }

    #[test]
    fn tiny_tail_is_not_sealed() {
        assert!(!worth_sealing(MIN_SEAL_BYTES));
        assert!(worth_sealing(MIN_SEAL_BYTES + 1));
    }

    #[test]
    fn tail_index_never_goes_backwards() {
        // 异步封装落后时，末片序号必须取更大的那个，否则会覆盖已封的片。
        assert_eq!(tail_index(3, 5), 5);
        assert_eq!(tail_index(5, 3), 6);
    }

    #[test]
    fn trigger_labels_are_stable() {
        for t in [
            SplitTrigger::MaxDuration,
            SplitTrigger::MaxSize,
            SplitTrigger::Ending,
            SplitTrigger::Rejoin,
        ] {
            assert!(!t.as_str().is_empty());
            assert!(!t.label().is_empty());
        }
    }
}
