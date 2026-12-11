//! 视频参数稳定性观测与「只按时长/体积切分」的轮转策略。
//!
//! 录制侧有一条硬约束：**分片切分只由 `recorder.max_duration` / `recorder.max_size_mb`
//! 决定**。分辨率、帧率、码率这些参数在直播里随时可能变（平台自适应降档、
//! 主播改设置、Agora 高低流切换），但它们**不再作为切分动因**——那会把一场
//! 直播切成几十个碎片，归档时又因宽高不一致被迫二分。
//!
//! 所以这里只提供两件事：
//!
//! 1. [`ParamWatcher`]：观测参数变化，产出 [`ParamChange`]。变化只用于**日志与
//!    告警**，不触发切片、不触发重进房；
//! 2. [`RotationPolicy`]：只有时长/体积两个维度，明确**没有分辨率**。
//!
//! 参数变化后的归档一致性由合并侧负责（同编码同画幅走 TS 归一化直拼）。

use crate::h264::{parse_sps_size, PictureSize};

/// 观测到的视频参数（当前只需要尺寸）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoParams {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
}

impl VideoParams {
    /// 新建。
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// 是否竖屏（高 > 宽）。
    #[must_use]
    pub fn is_portrait(self) -> bool {
        self.height > self.width
    }

    /// 是否与另一个尺寸「同画幅」（横竖一致）。
    ///
    /// 归档合并的判断依据：同画幅不同分辨率可以经 TS 归一化直拼；横竖切换
    /// 则必须分组，否则播放器会在接缝处把画面拉伸/旋转。
    #[must_use]
    pub fn same_orientation(self, other: Self) -> bool {
        self.is_portrait() == other.is_portrait()
    }
}

impl From<PictureSize> for VideoParams {
    fn from(p: PictureSize) -> Self {
        Self::new(p.width, p.height)
    }
}

/// 参数变化结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamChange {
    /// 首次观测到参数。
    First(VideoParams),
    /// 与上次一致。
    Unchanged,
    /// 尺寸变了（分辨率换档）。
    Resolution {
        /// 旧尺寸。
        from: VideoParams,
        /// 新尺寸。
        to: VideoParams,
    },
    /// 解析不出参数（截断的 SPS 很常见），保持现状。
    Unknown,
}

impl ParamChange {
    /// 本次观测是否发生了尺寸变化。
    #[must_use]
    pub fn changed(self) -> bool {
        matches!(self, Self::Resolution { .. })
    }
}

/// 参数观测器：记住上一次的尺寸，比对新的 SPS。
#[derive(Debug, Clone, Default)]
pub struct ParamWatcher {
    current: Option<VideoParams>,
    changes: u32,
}

impl ParamWatcher {
    /// 新建。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前参数。
    #[must_use]
    pub fn current(&self) -> Option<VideoParams> {
        self.current
    }

    /// 累计尺寸变化次数。
    #[must_use]
    pub fn changes(&self) -> u32 {
        self.changes
    }

    /// 喂一个 SPS（含 NAL 头）。
    pub fn observe_sps(&mut self, sps: &[u8]) -> ParamChange {
        match parse_sps_size(sps) {
            Some(size) => self.observe_params(size.into()),
            None => ParamChange::Unknown,
        }
    }

    /// 直接喂已解析出的参数。
    pub fn observe_params(&mut self, params: VideoParams) -> ParamChange {
        match self.current {
            None => {
                self.current = Some(params);
                ParamChange::First(params)
            }
            Some(old) if old == params => ParamChange::Unchanged,
            Some(old) => {
                self.current = Some(params);
                self.changes = self.changes.saturating_add(1);
                ParamChange::Resolution {
                    from: old,
                    to: params,
                }
            }
        }
    }
}

/// 「超阈值 20% 仍等不到关键帧就强制切」的默认分母。
pub const ROTATION_FORCE_MARGIN_DIVISOR: u64 = 5;

/// 分片轮转策略：**只有时长与体积**。
///
/// 刻意不包含分辨率：参数变化不切片，避免把一场直播切碎。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RotationPolicy {
    max_duration_ms: u64,
    max_bytes: u64,
}

impl RotationPolicy {
    /// 新建。两项均为 0 表示不切。
    #[must_use]
    pub fn new(max_duration_ms: u64, max_bytes: u64) -> Self {
        Self {
            max_duration_ms,
            max_bytes,
        }
    }

    /// 是否完全不切。
    #[must_use]
    pub fn is_unlimited(&self) -> bool {
        self.max_duration_ms == 0 && self.max_bytes == 0
    }

    /// 是否达到阈值（任一维度）。
    #[must_use]
    pub fn over(&self, elapsed_ms: u64, bytes: u64) -> bool {
        let over_time = self.max_duration_ms > 0 && elapsed_ms >= self.max_duration_ms;
        let over_size = self.max_bytes > 0 && bytes >= self.max_bytes;
        over_time || over_size
    }

    /// 是否严重超阈值（超过 20%），用于「等不到关键帧也必须切」。
    #[must_use]
    pub fn way_over(&self, elapsed_ms: u64, bytes: u64) -> bool {
        let margin = ROTATION_FORCE_MARGIN_DIVISOR;
        let over_time = self.max_duration_ms > 0
            && elapsed_ms >= self.max_duration_ms + self.max_duration_ms / margin;
        let over_size = self.max_bytes > 0 && bytes >= self.max_bytes + self.max_bytes / margin;
        over_time || over_size
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const SPS_1080P: &[u8] = &[
        0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0x00, 0x00, 0x03,
        0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x60, 0xc6, 0x58,
    ];
    const SPS_720P: &[u8] = &[
        0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x6c, 0x80,
    ];

    #[test]
    fn watcher_reports_first_unchanged_and_change() {
        let mut w = ParamWatcher::new();
        assert_eq!(
            w.observe_sps(SPS_1080P),
            ParamChange::First(VideoParams::new(1920, 1080))
        );
        assert_eq!(w.observe_sps(SPS_1080P), ParamChange::Unchanged);
        assert_eq!(w.changes(), 0);
        assert_eq!(
            w.observe_sps(SPS_720P),
            ParamChange::Resolution {
                from: VideoParams::new(1920, 1080),
                to: VideoParams::new(1280, 720),
            }
        );
        assert_eq!(w.changes(), 1);
        assert_eq!(w.current(), Some(VideoParams::new(1280, 720)));
    }

    #[test]
    fn watcher_ignores_truncated_sps() {
        let mut w = ParamWatcher::new();
        assert_eq!(w.observe_sps(&[0x67, 0x64]), ParamChange::Unknown);
        assert!(w.current().is_none());
    }

    #[test]
    fn orientation_detection() {
        assert!(VideoParams::new(540, 960).is_portrait());
        assert!(!VideoParams::new(960, 540).is_portrait());
        assert!(VideoParams::new(540, 960).same_orientation(VideoParams::new(720, 1280)));
        assert!(!VideoParams::new(540, 960).same_orientation(VideoParams::new(1280, 720)));
    }

    #[test]
    fn rotation_policy_only_uses_duration_and_size() {
        let p = RotationPolicy::new(1_800_000, 500 * 1024 * 1024);
        assert!(!p.over(1_799_000, 1));
        assert!(p.over(1_800_000, 1));
        assert!(p.over(0, 500 * 1024 * 1024));
        // 超过 20%：强制切。
        assert!(!p.way_over(1_800_000, 0));
        assert!(p.way_over(2_160_000, 0));
        assert!(RotationPolicy::new(0, 0).is_unlimited());
    }
}
