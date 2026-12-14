//! Agora 可调参数与 Go→Rust 类型映射（`11§6.5.9` / `§6.5.11` / M-17）。
//!
//! ## 为什么参数要集中成一张表
//!
//! §6.5.9 那张表里每一个数字都是**踩坑换来的**：`videoStartSec=120` 是因为
//! 主播可能晚来或切后台，按默认 30 秒判失败会漏录开场；`rtpReorder=60` 是
//! 实测弱网下重排窗口小于它就开始持续花屏。这些数字散落在各模块里，改一个
//! 就再也说不清当初为什么是这个值。集中到 [`OptionsSnapshot`] 后，装配层
//! 只在一处读配置、其余模块只认 `OptionsSnapshot`。
//!
//! ## Go → Rust 映射
//!
//! §6.5.11 的表把 girlcams 的 `Options` 拆成 [`AgoraOptions`]（输入：app_id/
//! 频道/token/uid/output）与 [`WebRtcPlan`]（产出给 `crates/agora` 消费的
//! 协商计划）。两者分开的理由：`AgoraOptions` 由 `crates/sources` 的 adapter
//! 产出（要读平台凭据），`WebRtcPlan` 是协商的输入（要读 ortc 模板），
//! 生命周期与来源都不同。

/// 音频采样率（`11§6.5.9`）。
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// 音频声道数。
pub const AUDIO_CHANNELS: u8 = 2;
/// 接入瞬间突发包丢弃时长（秒）。
pub const AUDIO_BURST_SKIP_SEC: f64 = 1.0;
/// 视频帧超此时长不推进 → 尝试重订阅视频。
pub const VIDEO_STALL_SEC: f64 = 6.0;
/// 停滞后每 8 秒重订阅一次。
pub const VIDEO_STALL_RESUB_GAP_SEC: f64 = 8.0;
/// 连续重订阅无帧上限。
pub const MAX_VIDEO_STALL_RESUB: u32 = 12;
/// 首次视频等待放宽（主播可能晚来/切后台）。
pub const VIDEO_START_SEC: f64 = 120.0;
/// RTP 重排窗口。
///
/// 必须覆盖「NACK → RTX 重传」的往返：窗口 60 在 25fps/1200B 包下只有约
/// 0.1–0.3s，重传往往在窗口 flush 之后才到，于是每次丢包都被判成永久空洞、
/// 解包器进修复态只写 IDR（实测多彩 gaps 2/s、文件只有几帧）。512 包≈2–3s，
/// 足够等到重传把洞补上；录制侧多这点缓冲延迟无影响。
pub const RTP_REORDER_WINDOW: usize = 512;
/// 最大重连失败次数。
pub const MAX_RECONNECT_FAIL: u32 = 10;
/// NACK 缓冲大小。
pub const NACK_BUFFER: usize = 8192;
/// 每包最多 NACK 重传请求数。
pub const NACK_MAX_PER_PACKET: usize = 20;
/// 主动 NACK 的发送间隔（毫秒）。
///
/// 参考实现用 pion `ConfigureNack` interceptor（`pionrec.go:632-641`，缓冲
/// 8192 / 每包最多请求 20 次）；本实现按「窗口内现算缺失 + 定时节流」等价
/// 实现：间隔太密会刷爆 RTCP，太疏则重传往返变长、窗口 flush 前补不齐。
/// 100ms ≈ 每个洞在窗口（512 包 ≈ 2–3s）内能请求 20+ 次，正好对齐
/// `NACK_MAX_PER_PACKET` 的语义。
pub const NACK_INTERVAL_MS: u64 = 100;
/// 单个 RTCP NACK 报文最多携带的序号对数（NackPair）。
///
/// RFC 3550 没有硬上限；取 64 对 = 最多报告约 1024 个连续缺失，足够覆盖
/// 一个重排窗口的突发丢失，又不会让单个 UDP 报文过大。
pub const NACK_MAX_PAIRS: usize = 64;

/// codec 枚举（`11§6.5.9` 的「codec 映射」行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodecId {
    /// H264（SDK 值 2 或 7）。
    #[default]
    H264,
    /// H265（SDK 值 3）。
    H265,
    /// 未知。
    Unknown(i32),
}

impl CodecId {
    /// 从 SDK 枚举值解析。
    pub fn from_sdk(v: i32) -> Self {
        match v {
            2 | 7 => Self::H264,
            3 => Self::H265,
            other => Self::Unknown(other),
        }
    }

    /// 裸流格式名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
            Self::Unknown(_) => "unknown",
        }
    }
}

/// 平台编码名 → codec（`11§6.5.11` 的 codec 映射）。
pub fn codec_name(id: CodecId) -> &'static str {
    id.as_str()
}

/// girlcams `Options` 的 Rust 对应（§6.5.11 第一行）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgoraOptions {
    /// `app_id`。
    pub app_id: String,
    /// `channel`（频道名；纯数字时即主播 uid）。
    pub channel: String,
    /// `token`。
    pub token: String,
    /// `uid`（数字或字符串，见 `signal::UidMode`）。
    pub uid: String,
    /// 输出目录。
    pub output_dir: String,
    /// 是否字符串 uid 平台。
    pub string_uid: bool,
}

impl AgoraOptions {
    /// 新建。
    pub fn new(
        app_id: impl Into<String>,
        channel: impl Into<String>,
        token: impl Into<String>,
        uid: impl Into<String>,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            channel: channel.into(),
            token: token.into(),
            uid: uid.into(),
            output_dir: String::new(),
            string_uid: false,
        }
    }

    /// 设置输出目录。
    #[must_use]
    pub fn with_output(mut self, dir: impl Into<String>) -> Self {
        self.output_dir = dir.into();
        self
    }

    /// 标记字符串 uid 平台。
    #[must_use]
    pub fn as_string_uid(mut self) -> Self {
        self.string_uid = true;
        self
    }

    /// 必填字段是否齐备。
    ///
    /// `token` 为空在 Agora 是**合法**的（未开启 App Certificate 的项目），
    /// 所以这里不校验它。
    pub fn is_complete(&self) -> bool {
        !self.app_id.is_empty() && !self.channel.is_empty() && !self.uid.is_empty()
    }

    /// 按 `string_uid` 标记与 uid 形态决定 uid 表达。
    pub fn uid_mode(&self) -> crate::signal::UidMode {
        if self.string_uid {
            crate::signal::UidMode::Text(self.uid.clone())
        } else {
            crate::signal::UidMode::parse(&self.uid)
        }
    }
}

/// 协商计划（§6.5.11 `WebRtcPlan`）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WebRtcPlan {
    /// AP 选路后的 edge WS 地址。
    pub edge_url: String,
    /// 服务端 ortc 里的 `iceParameters`。
    pub ice_ufrag: String,
    /// 服务端 ortc 里的 `icePwd`。
    pub ice_pwd: String,
    /// 服务端 DTLS 指纹。
    pub fingerprint: String,
    /// 指纹算法。
    pub fingerprint_algo: String,
    /// 期望 codec。
    pub codec: CodecId,
}

impl WebRtcPlan {
    /// 是否可用于构造 offer。
    pub fn is_ready(&self) -> bool {
        !self.edge_url.is_empty() && !self.ice_ufrag.is_empty() && !self.ice_pwd.is_empty()
    }
}

/// 全部可调参数的一份快照（§6.5.9 表）。
#[derive(Debug, Clone, PartialEq)]
pub struct OptionsSnapshot {
    /// 音频采样率。
    pub audio_sample_rate: u32,
    /// 音频声道。
    pub audio_channels: u8,
    /// 突发丢弃秒数。
    pub audio_burst_skip_sec: f64,
    /// 视频停滞阈值。
    pub video_stall_sec: f64,
    /// 重订阅间隔。
    pub video_stall_resub_gap_sec: f64,
    /// 最大重订阅次数。
    pub max_video_stall_resub: u32,
    /// 首次视频等待。
    pub video_start_sec: f64,
    /// RTP 重排窗口。
    pub rtp_reorder: usize,
    /// 最大重连失败。
    pub max_reconnect_fail: u32,
    /// NACK 缓冲。
    pub nack_buffer: usize,
    /// 每包 NACK 上限。
    pub nack_max_per_packet: usize,
}

/// 默认快照（等于 §6.5.9 表）。
pub fn default_options() -> OptionsSnapshot {
    OptionsSnapshot {
        audio_sample_rate: AUDIO_SAMPLE_RATE,
        audio_channels: AUDIO_CHANNELS,
        audio_burst_skip_sec: AUDIO_BURST_SKIP_SEC,
        video_stall_sec: VIDEO_STALL_SEC,
        video_stall_resub_gap_sec: VIDEO_STALL_RESUB_GAP_SEC,
        max_video_stall_resub: MAX_VIDEO_STALL_RESUB,
        video_start_sec: VIDEO_START_SEC,
        rtp_reorder: RTP_REORDER_WINDOW,
        max_reconnect_fail: MAX_RECONNECT_FAIL,
        nack_buffer: NACK_BUFFER,
        nack_max_per_packet: NACK_MAX_PER_PACKET,
    }
}

impl Default for OptionsSnapshot {
    fn default() -> Self {
        default_options()
    }
}

impl OptionsSnapshot {
    /// 夹到安全范围。
    ///
    /// 三处硬约束：①重排窗口 <1 会让任何乱序都判丢包（等价于关闭重排）；
    /// ②`video_start_sec` 小于停滞阈值时，「首次等待」比「停滞判定」还短，
    /// 开播稍慢就被判死；③NACK 每包上限不能超过缓冲大小。
    pub fn sanitized(mut self) -> Self {
        self.rtp_reorder = self.rtp_reorder.clamp(1, 4096);
        self.video_stall_sec = self.video_stall_sec.max(1.0);
        self.video_start_sec = self.video_start_sec.max(self.video_stall_sec);
        self.max_video_stall_resub = self.max_video_stall_resub.min(1000);
        self.nack_max_per_packet = self.nack_max_per_packet.clamp(1, self.nack_buffer.max(1));
        self.nack_buffer = self.nack_buffer.max(1);
        self.audio_channels = self.audio_channels.clamp(1, 2);
        self.audio_sample_rate = if self.audio_sample_rate == 0 {
            AUDIO_SAMPLE_RATE
        } else {
            self.audio_sample_rate
        };
        self
    }

    /// 首帧等待预算（毫秒）。
    pub fn video_start_budget_ms(&self) -> u64 {
        (self.video_start_sec * 1000.0) as u64
    }

    /// 停滞阈值（毫秒）。
    pub fn stall_threshold_ms(&self) -> u64 {
        (self.video_stall_sec * 1000.0) as u64
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_documented_table() {
        let o = default_options();
        assert_eq!(o.audio_sample_rate, 48_000);
        assert_eq!(o.audio_channels, 2);
        assert!((o.audio_burst_skip_sec - 1.0).abs() < f64::EPSILON);
        assert!((o.video_stall_sec - 6.0).abs() < f64::EPSILON);
        assert!((o.video_stall_resub_gap_sec - 8.0).abs() < f64::EPSILON);
        assert_eq!(o.max_video_stall_resub, 12);
        assert!((o.video_start_sec - 120.0).abs() < f64::EPSILON);
        // 重排窗口覆盖 NACK→RTX 往返；60 会让重传总晚于窗口 flush（丢包被
        // 误判成永久空洞 → 只写 IDR）。这里只校验非零与足够大。
        assert!(o.rtp_reorder >= 256);
        assert_eq!(o.max_reconnect_fail, 10);
        assert_eq!(o.nack_buffer, 8192);
        assert_eq!(o.nack_max_per_packet, 20);
    }

    #[test]
    fn codec_mapping_matches_doc() {
        assert_eq!(CodecId::from_sdk(2), CodecId::H264);
        assert_eq!(CodecId::from_sdk(7), CodecId::H264);
        assert_eq!(CodecId::from_sdk(3), CodecId::H265);
        assert_eq!(CodecId::from_sdk(9), CodecId::Unknown(9));
        assert_eq!(codec_name(CodecId::H264), "h264");
        assert_eq!(codec_name(CodecId::H265), "h265");
    }

    #[test]
    fn reorder_window_cannot_be_zero() {
        let o = OptionsSnapshot {
            rtp_reorder: 0,
            ..default_options()
        }
        .sanitized();
        assert_eq!(o.rtp_reorder, 1, "窗口 0 等于关闭重排");
    }

    #[test]
    fn first_frame_budget_is_at_least_stall_threshold() {
        // 首次等待比停滞判定还短会让开播稍慢就判死。
        let o = OptionsSnapshot {
            video_stall_sec: 30.0,
            video_start_sec: 10.0,
            ..default_options()
        }
        .sanitized();
        assert!(o.video_start_sec >= o.video_stall_sec);
    }

    #[test]
    fn nack_per_packet_is_clamped_to_buffer() {
        let o = OptionsSnapshot {
            nack_buffer: 8,
            nack_max_per_packet: 100,
            ..default_options()
        }
        .sanitized();
        assert_eq!(o.nack_max_per_packet, 8);
    }

    #[test]
    fn zero_sample_rate_falls_back() {
        let o = OptionsSnapshot {
            audio_sample_rate: 0,
            ..default_options()
        }
        .sanitized();
        assert_eq!(o.audio_sample_rate, AUDIO_SAMPLE_RATE);
    }

    #[test]
    fn budgets_convert_to_millis() {
        let o = default_options();
        assert_eq!(o.video_start_budget_ms(), 120_000);
        assert_eq!(o.stall_threshold_ms(), 6_000);
    }

    #[test]
    fn options_completeness_ignores_empty_token() {
        // 未开启 App Certificate 的项目 token 为空是合法的。
        let o = AgoraOptions::new("app", "chan", "", "123");
        assert!(o.is_complete());
        assert!(!AgoraOptions::new("", "chan", "t", "1").is_complete());
        assert!(!AgoraOptions::new("app", "", "t", "1").is_complete());
    }

    #[test]
    fn uid_mode_follows_string_uid_flag() {
        let numeric = AgoraOptions::new("a", "c", "t", "12345");
        assert_eq!(numeric.uid_mode(), crate::signal::UidMode::Numeric(12345));
        let forced = AgoraOptions::new("a", "c", "t", "12345").as_string_uid();
        assert_eq!(
            forced.uid_mode(),
            crate::signal::UidMode::Text("12345".into())
        );
    }

    #[test]
    fn plan_readiness_requires_edge_and_ice() {
        assert!(!WebRtcPlan::default().is_ready());
        let p = WebRtcPlan {
            edge_url: "wss://x/".into(),
            ice_ufrag: "u".into(),
            ice_pwd: "p".into(),
            ..Default::default()
        };
        assert!(p.is_ready());
    }

    #[test]
    fn default_codec_is_h264() {
        assert_eq!(CodecId::default(), CodecId::H264);
    }

    #[test]
    fn snapshot_default_matches_helper() {
        assert_eq!(OptionsSnapshot::default(), default_options());
    }
}
