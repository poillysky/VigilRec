//! Agora 收尾用到的纯判定（`docs/2-分层设计/11-媒体面.md` §6.5.8）。
//!
//! 真正拉起 ffmpeg 的是 `session.rs`（它持有 job、路径与超时）。本模块只保留
//! **能离线单测**的判定：分片帧率、逐流校验、单片命名、音频模式解析。这样
//! 「该不该把时间轴按墙钟铺」这类规则不需要装 ffmpeg 也能验证。
//!
//! 曾有一份 `FinalizePlan`（拼 ffmpeg 参数）只被测试使用、生产 `session.rs`
//! 自己拼——两套实现必然漂移，已删除；ffmpeg 参数只在 `session::mux_part`
//! 维护一份。
//!
//! ## 帧率为什么优先墙钟
//!
//! `11§6.5.8` 第 5 条写明：`segFPS` 优先 `(segVCount-1)/(vLast-vFirst)` 的**墙钟**
//! 跨度，墙钟 ≤0.1s 才回退 RTP 时间戳跨度 / 90000。RTP 时间戳在「暂停后继续」
//! 与「中途改分辨率」时会跳变，按它算出的帧率可能是 7 或 120，写进 `-r` 会让
//! 时间轴整体被压缩或拉伸。

/// 音频处理方式（`11§6.5.8` 第 5 条）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioMode {
    /// 转 AAC 128k（兼容优先：Opus 直封在部分播放器/剪辑软件里打不开）。
    Aac,
    /// 原样复制（无损优先）。
    Copy,
}

impl AudioMode {
    /// 字面量（配置与日志用）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aac => "aac",
            Self::Copy => "copy",
        }
    }

    /// 从配置解析：**默认 `Copy`（零转码红线）**，只有显式 `aac` 才转码。
    ///
    /// `config.yml` 的 `agora.audio_mode` 留空或写错时绝不能悄悄开始转码：
    /// Agora 录的是 Opus，直封 mp4 在部分播放器打不开，但「能播的原始文件」
    /// 仍然比「默认重编码一遍」更符合零转码红线。要转码必须写清楚 `aac`。
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "aac" => Self::Aac,
            _ => Self::Copy,
        }
    }
}

/// 音频码率（AAC 模式）。
pub const AAC_BITRATE: &str = "128k";
/// 墙钟跨度的最小可信值（秒）：低于它说明采样点太少，回退 RTP 时间戳。
pub const MIN_WALL_SPAN_SEC: f64 = 0.1;
/// RTP 视频时钟频率。
pub const RTP_VIDEO_CLOCK: f64 = 90_000.0;
/// 收流协程退出等待上限（秒）。
pub const DRAIN_TIMEOUT_SECS: u64 = 5;
/// 封装超时（秒）。
pub const MUX_TIMEOUT_SECS: u64 = 600;

/// 计算分片帧率（`11§6.5.8` 第 5 条）。
///
/// 优先墙钟跨度；墙钟 ≤ [`MIN_WALL_SPAN_SEC`] 时回退 RTP 时间戳跨度 / 90000。
/// **下限只防 0 与负数**——`11§6.5.8` 明确写了「不可写死 5，否则低帧率源被压缩
/// 时间轴、视频比音频短致尾部定格」。
#[must_use]
pub fn segment_fps(frames: u64, wall_span_sec: f64, rtp_first: u32, rtp_last: u32) -> Option<f64> {
    if frames < 2 {
        return None;
    }
    let n = (frames - 1) as f64;
    if wall_span_sec.is_finite() && wall_span_sec > MIN_WALL_SPAN_SEC {
        let fps = n / wall_span_sec;
        return sanitize_fps(fps);
    }
    // RTP 时间戳是 u32，回绕时 last < first，用 wrapping 差值。
    let delta = rtp_last.wrapping_sub(rtp_first);
    if delta == 0 {
        return None;
    }
    sanitize_fps(n * RTP_VIDEO_CLOCK / f64::from(delta))
}

fn sanitize_fps(fps: f64) -> Option<f64> {
    if !fps.is_finite() || fps <= 0.0 || fps > 240.0 {
        return None;
    }
    Some((fps * 1000.0).round() / 1000.0)
}

/// 逐流核对结果（`11§6.5.8` 第 6 条）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamCheck {
    /// 视频与音频都在。
    Complete,
    /// 缺音频（ffmpeg 静默丢轨）。
    MissingAudio,
    /// 缺视频。
    MissingVideo,
    /// 两条都缺。
    Empty,
}

impl StreamCheck {
    /// 是否可接受。
    #[must_use]
    pub fn is_ok(self) -> bool {
        matches!(self, Self::Complete)
    }

    /// 错误码（不可接受时用）。
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::Complete => "agora.streams_ok",
            Self::MissingAudio => "agora.missing_audio",
            Self::MissingVideo => "agora.missing_video",
            Self::Empty => "agora.no_streams",
        }
    }

    /// 中文说明。
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::Complete => "视频与音频轨齐全",
            Self::MissingAudio => "成品缺少音频轨（ffmpeg 静默丢轨）",
            Self::MissingVideo => "成品缺少视频轨",
            Self::Empty => "成品没有任何流",
        }
    }
}

/// 从 `(codec_type, 数量)` 列表判定。
#[must_use]
pub fn check_streams(streams: &[(&str, u32)]) -> StreamCheck {
    let mut video = 0u32;
    let mut audio = 0u32;
    for (kind, n) in streams {
        match *kind {
            "video" => video += *n,
            "audio" => audio += *n,
            _ => {}
        }
    }
    match (video > 0, audio > 0) {
        (true, true) => StreamCheck::Complete,
        (true, false) => StreamCheck::MissingAudio,
        (false, true) => StreamCheck::MissingVideo,
        (false, false) => StreamCheck::Empty,
    }
}

/// 单片输出名：去掉 `-1`/`_p1` 后缀，得到用户预期的文件名。
///
/// 只处理**单片**场景（`11§6.5.8` 第 4 条）。多片必须全保留在 staging，
/// 否则合并时会缺片。
#[must_use]
pub fn single_output_name(segment: &str) -> String {
    // 优先去掉 `_p1.mp4` 这类分片后缀。
    if let Some(rest) = segment.strip_suffix("_p1.mp4") {
        return format!("{rest}.mp4");
    }
    if let Some(rest) = segment.strip_suffix("-1.mp4") {
        return format!("{rest}.mp4");
    }
    // 分片落在盘上的是 Annex-B 裸流（`.h264`/`.h265`），收尾必须换成 `.mp4`；
    // 沿用原名会让 ffmpeg 报 `Output ... same as Input #0 - exiting`。
    if let Some(rest) = segment
        .strip_suffix(".h264")
        .or_else(|| segment.strip_suffix(".h265"))
    {
        return format!("{rest}.mp4");
    }
    segment.to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn audio_mode_parse_defaults_to_copy_and_only_aac_transcodes() {
        // 默认零转码：空串、未知值、显式 copy 同义词全部 Copy。
        assert_eq!(AudioMode::parse(""), AudioMode::Copy);
        assert_eq!(AudioMode::parse("garbage"), AudioMode::Copy);
        assert_eq!(AudioMode::parse("copy"), AudioMode::Copy);
        assert_eq!(AudioMode::parse("Passthrough"), AudioMode::Copy);
        assert_eq!(AudioMode::parse("passthru"), AudioMode::Copy);
        // 只有显式 aac 才转码（大小写与空白不敏感）。
        assert_eq!(AudioMode::parse("aac"), AudioMode::Aac);
        assert_eq!(AudioMode::parse("  AAC  "), AudioMode::Aac);
        assert_eq!(AudioMode::Aac.as_str(), "aac");
        assert_eq!(AudioMode::Copy.as_str(), "copy");
    }

    #[test]
    fn fps_prefers_wall_clock() {
        // 30 帧、1 秒墙钟 → 29 帧间隔 / 1s = 29 fps
        let fps = segment_fps(30, 1.0, 0, 90_000).unwrap();
        assert!((fps - 29.0).abs() < 0.01, "实得 {fps}");
    }

    #[test]
    fn fps_falls_back_to_rtp_when_wall_span_is_tiny() {
        // 墙钟 0.05s 不可信；31 帧、RTP 跨度 90000 → 30 帧 / 1s = 30 fps
        let fps = segment_fps(31, 0.05, 0, 90_000).unwrap();
        assert!((fps - 30.0).abs() < 0.01, "实得 {fps}");
    }

    #[test]
    fn fps_handles_rtp_wraparound() {
        let fps = segment_fps(31, 0.0, u32::MAX - 44_999, 45_000).unwrap();
        assert!((fps - 30.0).abs() < 0.01, "实得 {fps}");
    }

    #[test]
    fn fps_rejects_degenerate_inputs() {
        assert_eq!(segment_fps(1, 1.0, 0, 90_000), None);
        assert_eq!(segment_fps(0, 1.0, 0, 90_000), None);
        assert_eq!(segment_fps(30, 0.0, 5, 5), None);
        // 超过 240fps 视为探测错误。
        assert_eq!(segment_fps(10_000, 1.0, 0, 90_000), None);
    }

    #[test]
    fn stream_check_covers_four_cases() {
        assert_eq!(
            check_streams(&[("video", 1), ("audio", 1)]),
            StreamCheck::Complete
        );
        assert_eq!(check_streams(&[("video", 1)]), StreamCheck::MissingAudio);
        assert_eq!(check_streams(&[("audio", 1)]), StreamCheck::MissingVideo);
        assert_eq!(check_streams(&[]), StreamCheck::Empty);
        assert_eq!(
            check_streams(&[("data", 3), ("video", 1), ("audio", 2)]),
            StreamCheck::Complete
        );
        assert!(StreamCheck::Complete.is_ok());
        assert!(!StreamCheck::MissingAudio.is_ok());
        assert_eq!(StreamCheck::MissingAudio.code(), "agora.missing_audio");
        assert!(!StreamCheck::Empty.message().is_empty());
    }

    #[test]
    fn single_output_strips_part_suffix() {
        assert_eq!(
            single_output_name("alice_20240102_030405_p1.mp4"),
            "alice_20240102_030405.mp4"
        );
        assert_eq!(single_output_name("alice-1.mp4"), "alice.mp4");
        assert_eq!(single_output_name("alice.mp4"), "alice.mp4");
        // 裸流分片必须换成 mp4，否则 ffmpeg 输出路径与输入相同。
        assert_eq!(
            single_output_name("e2e_20261205_134454_p1.h264"),
            "e2e_20261205_134454_p1.mp4"
        );
        assert_eq!(single_output_name("alice.h265"), "alice.mp4");
    }
}
