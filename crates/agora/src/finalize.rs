//! 收尾与封装计划（`docs/2-分层设计/11-媒体面.md` §6.5.8）。
//!
//! 本模块只产出**计划**：要执行哪条 ffmpeg 命令、哪些片要合并、末片该不该补。
//! 真正拉起进程的是 `vigilrec-media-ffmpeg`（依赖边约束：`agora` 只依赖
//! `config` + `media`，见 `docs/1-架构/03-目录结构.md` §2）。这样切的好处是
//! 全部判定逻辑都能离线单测，不需要装 ffmpeg 也能验证「该不该补末帧」。
//!
//! ## 六条按顺序执行、顺序错了就出问题的步骤
//!
//! 1. **等收流协程退出**（5s 上限）——不等就封装，mux 会读到未 `Sync` 的半截文件。
//! 2. **封末片**（>1024B 才封，序号取视频侧切到的那个）。
//! 3. **等所有异步封片协程**结束。
//! 4. **单片去掉 `-1` 后缀**；多片全部留在 staging 交上层合并。
//! 5. **ffmpeg 只换容器**：`-c:v copy` 是硬约束，音频按 `AudioMode` 决定。
//! 6. **`ffprobe` 逐流核对**——只验时长不够，ffmpeg 可能静默丢音轨产出无声 mp4。
//!
//! ## 帧率为什么优先墙钟
//!
//! `11§6.5.8` 第 5 条写明：`segFPS` 优先 `(segVCount-1)/(vLast-vFirst)` 的**墙钟**
//! 跨度，墙钟 ≤0.1s 才回退 RTP 时间戳跨度 / 90000。RTP 时间戳在「暂停后继续」
//! 与「中途改分辨率」时会跳变，按它算出的帧率可能是 7 或 120，写进 `-r` 会让
//! 时间轴整体被压缩或拉伸。

use crate::segment::MIN_SEAL_BYTES;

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

/// 帧率模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameRateMode {
    /// 用探测帧率作 `-r`（默认）。
    Auto,
    /// 不强制 `-r`（可变帧率源）。
    Vfr,
}

impl FrameRateMode {
    /// 字面量。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vfr => "vfr",
        }
    }

    /// 从配置解析。
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "vfr" => Self::Vfr,
            _ => Self::Auto,
        }
    }
}

/// 音频码率（AAC 模式）。
pub const AAC_BITRATE: &str = "128k";
/// 墙钟跨度的最小可信值（秒）：低于它说明采样点太少，回退 RTP 时间戳。
pub const MIN_WALL_SPAN_SEC: f64 = 0.1;
/// RTP 视频时钟频率。
pub const RTP_VIDEO_CLOCK: f64 = 90_000.0;
/// 音画尾部差补齐阈值（秒）：音频比视频长这么多才补。
pub const TAIL_PAD_THRESHOLD_SEC: f64 = 1.5;
/// 收流协程退出等待上限（秒）。
pub const DRAIN_TIMEOUT_SECS: u64 = 5;
/// 封装超时（秒）。
pub const MUX_TIMEOUT_SECS: u64 = 600;

/// 一次封装的输入形态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuxInput {
    /// 单片：直接换容器到最终输出。
    Single {
        /// 裸流路径。
        raw: String,
        /// 输出路径。
        output: String,
    },
    /// 多片：按序号顺序合并。
    Parts {
        /// 按序号排好的裸流路径。
        parts: Vec<String>,
        /// 输出路径。
        output: String,
    },
}

impl MuxInput {
    /// 输入文件数。
    #[must_use]
    pub fn count(&self) -> usize {
        match self {
            Self::Single { .. } => 1,
            Self::Parts { parts, .. } => parts.len(),
        }
    }

    /// 输出路径。
    #[must_use]
    pub fn output(&self) -> &str {
        match self {
            Self::Single { output, .. } => output,
            Self::Parts { output, .. } => output,
        }
    }

    /// 是否多片。
    #[must_use]
    pub fn is_multi(&self) -> bool {
        matches!(self, Self::Parts { .. })
    }
}

/// 封装计划（喂给 `vigilrec-media-ffmpeg`）。
#[derive(Debug, Clone, PartialEq)]
pub struct FinalizePlan {
    /// 输入。
    pub input: MuxInput,
    /// 音频模式。
    pub audio: AudioMode,
    /// 帧率模式。
    pub fps: FrameRateMode,
    /// 探测到的帧率（`Auto` 模式下写进 `-r`）。
    pub fps_value: Option<f64>,
    /// 独立音频输入（Ogg Opus 裸文件），`None` 表示音频已混在视频输入里。
    ///
    /// Agora 路径的音频与视频来自两条 RTP 轨、分别落成两个文件，所以**必然**
    /// 需要第二路输入。缺了这个字段就只能先自己把 Ogg 合进裸流——那等于自己
    /// 实现一遍 mp4 封装，红线 ③ 之外又多一处出错点。
    pub audio_raw: Option<String>,
    /// 是否需要补末帧（视频轨先停）。
    pub pad_tail: bool,
    /// 期望总时长（秒，用于 ffprobe 校验）。
    pub expected_secs: f64,
}

impl FinalizePlan {
    /// 新建。
    #[must_use]
    pub fn new(input: MuxInput, expected_secs: f64) -> Self {
        Self {
            input,
            audio: AudioMode::Aac,
            fps: FrameRateMode::Auto,
            fps_value: None,
            audio_raw: None,
            pad_tail: false,
            expected_secs,
        }
    }

    /// 设置音频模式。
    #[must_use]
    pub fn with_audio(mut self, mode: AudioMode) -> Self {
        self.audio = mode;
        self
    }

    /// 设置帧率。
    #[must_use]
    pub fn with_fps(mut self, mode: FrameRateMode, value: Option<f64>) -> Self {
        self.fps = mode;
        self.fps_value = value.filter(|v| v.is_finite() && *v > 0.0);
        self
    }

    /// 设置独立音频输入（Ogg Opus 文件）。
    ///
    /// 传空串等价于不设：调用方常常是 `Option<PathBuf>` 转字符串，
    /// 空串进去会让 ffmpeg 报 `No such file or directory`，错误信息还指不到根因。
    #[must_use]
    pub fn with_audio_file(mut self, path: impl Into<String>) -> Self {
        let p = path.into();
        if !p.trim().is_empty() {
            self.audio_raw = Some(p);
        }
        self
    }

    /// 标记需要补末帧。
    #[must_use]
    pub fn with_pad_tail(mut self, pad: bool) -> Self {
        self.pad_tail = pad;
        self
    }

    /// 是否使用 `-c:v copy`（**永远是**，红线 ③）。
    #[must_use]
    pub fn video_copy(&self) -> bool {
        true
    }

    /// 生成 ffmpeg 参数（不含可执行文件路径）。
    ///
    /// 视频侧**永远** `-c:v copy`；`-r` 只在 `Auto` 且探测到可信帧率时出现。
    #[must_use]
    pub fn args(&self) -> Vec<String> {
        let mut a: Vec<String> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
        ];
        match &self.input {
            MuxInput::Single { raw, .. } => {
                a.push("-i".into());
                a.push(raw.clone());
            }
            MuxInput::Parts { parts, .. } => {
                // 多片用 concat demuxer 而不是 concat filter：filter 会重编码，
                // 直接违背红线 ③。demuxer 要求每片编码参数完全一致，而 Agora
                // 会话内分片本来就来自同一条流，天然满足。
                let list = concat_list_content(parts);
                a.push("-f".into());
                a.push("concat".into());
                a.push("-safe".into());
                a.push("0".into());
                a.push("-i".into());
                a.push(list);
            }
        }
        if let Some(raw) = &self.audio_raw {
            // Ogg 必须显式 `-f ogg`：`ffmpeg -i x.ogg` 能自动探测，但探测要在
            // 打开输入时多读一段；这里文件可能只有几百字节（刚开播就下播），
            // 探测失败会让整条命令失败，显式给格式就绕开了。
            a.push("-f".into());
            a.push("ogg".into());
            a.push("-i".into());
            a.push(raw.clone());
            a.push("-map".into());
            a.push("0:v:0".into());
            a.push("-map".into());
            a.push("1:a:0".into());
        } else {
            // 没有独立音频时也要显式 `-map 0:v:0`：裸流文件里没有音轨，
            // 不给 `-map` 时 ffmpeg 会按「挑一条最好的」处理，遇到只有
            // 视频的输入正常，但遇到带 `AAC` 残留的输入会选出第二路。
            a.push("-map".into());
            a.push("0:v:0".into());
        }
        a.extend([
            "-c:v".into(),
            "copy".into(),
            "-c:a".into(),
            match self.audio {
                AudioMode::Aac => "aac".into(),
                AudioMode::Copy => "copy".into(),
            },
        ]);
        if self.audio == AudioMode::Aac {
            a.push("-b:a".into());
            a.push(AAC_BITRATE.into());
        }
        if self.fps == FrameRateMode::Auto {
            if let Some(v) = self.fps_value {
                a.push("-r".into());
                a.push(format!("{v:.3}"));
            }
        }
        a.push("-movflags".into());
        a.push("+faststart".into());
        a.push(self.input.output().to_string());
        a
    }

    /// 参数里是否含转码特征（自检用，恒为 `false`）。
    #[must_use]
    pub fn contains_transcode(&self) -> bool {
        let args = self.args();
        args.iter().any(|x| {
            let l = x.to_ascii_lowercase();
            matches!(
                l.as_str(),
                "libx264" | "libx265" | "libvpx" | "h264_videotoolbox" | "hevc_videotoolbox"
            )
        })
    }
}

/// concat demuxer 的清单内容（`file '<path>'` 每行一条）。
///
/// 单引号必须转义成 `'\''`：路径里带单引号（房间名里出现 `'` 完全可能）会让
/// 清单解析错位，ffmpeg 报 `Impossible to open`，而错误信息里看不出是引号问题。
#[must_use]
pub fn concat_list_content(parts: &[String]) -> String {
    let mut s = String::new();
    for p in parts {
        s.push_str("file '");
        s.push_str(&p.replace('\'', "'\\''"));
        s.push_str("'\n");
    }
    s
}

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

/// 是否需要补末帧（`11§6.5.8` 第 5 条末项）。
///
/// 主播关摄像头时视频轨先停，成品视频比音频短，播放器会停在末帧定格。
#[must_use]
pub fn needs_tail_pad(audio_sec: f64, video_sec: f64) -> bool {
    if !audio_sec.is_finite() || !video_sec.is_finite() {
        return false;
    }
    audio_sec > video_sec + TAIL_PAD_THRESHOLD_SEC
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

/// 收尾步骤（`11§6.5.8` 六步，顺序即执行顺序）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FinalizeStep {
    /// 等收流协程退出。
    DrainReaders,
    /// 封末片。
    SealTail,
    /// 等异步封片协程。
    WaitSealers,
    /// 单片去 `-1` 后缀。
    RenameSingle,
    /// ffmpeg 换容器。
    Mux,
    /// ffprobe 逐流核对。
    Verify,
}

impl FinalizeStep {
    /// 字面量。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DrainReaders => "drain_readers",
            Self::SealTail => "seal_tail",
            Self::WaitSealers => "wait_sealers",
            Self::RenameSingle => "rename_single",
            Self::Mux => "mux",
            Self::Verify => "verify",
        }
    }

    /// 中文短名。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::DrainReaders => "等待收流退出",
            Self::SealTail => "封末片",
            Self::WaitSealers => "等待封片完成",
            Self::RenameSingle => "单片改名",
            Self::Mux => "换封装",
            Self::Verify => "逐流校验",
        }
    }

    /// 该步的超时（秒）。0 表示不设（纯内存操作）。
    #[must_use]
    pub fn timeout_secs(self) -> u64 {
        match self {
            Self::DrainReaders => DRAIN_TIMEOUT_SECS,
            Self::WaitSealers => DRAIN_TIMEOUT_SECS,
            Self::Mux => MUX_TIMEOUT_SECS,
            Self::Verify => 30,
            Self::SealTail | Self::RenameSingle => 0,
        }
    }

    /// 全部步骤（按执行顺序）。
    #[must_use]
    pub fn all() -> [Self; 6] {
        [
            Self::DrainReaders,
            Self::SealTail,
            Self::WaitSealers,
            Self::RenameSingle,
            Self::Mux,
            Self::Verify,
        ]
    }
}

/// 末片该不该封。
#[must_use]
pub fn should_seal_tail(bytes: u64) -> bool {
    bytes > MIN_SEAL_BYTES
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
    }

    #[test]
    fn frame_rate_mode_parse() {
        assert_eq!(FrameRateMode::parse("vfr"), FrameRateMode::Vfr);
        assert_eq!(FrameRateMode::parse("VFR"), FrameRateMode::Vfr);
        assert_eq!(FrameRateMode::parse("auto"), FrameRateMode::Auto);
        assert_eq!(FrameRateMode::parse(""), FrameRateMode::Auto);
    }

    #[test]
    fn single_plan_copies_video_and_encodes_audio() {
        let plan = FinalizePlan::new(
            MuxInput::Single {
                raw: "/tmp/a.h264".into(),
                output: "/tmp/a.mp4".into(),
            },
            12.5,
        );
        let args = plan.args();
        let joined = args.join(" ");
        assert!(joined.contains("-c:v copy"), "视频必须 copy：{joined}");
        assert!(joined.contains("-c:a aac"));
        assert!(joined.contains("-b:a 128k"));
        assert!(joined.contains("-movflags +faststart"));
        assert!(joined.ends_with("/tmp/a.mp4"));
        assert!(!plan.contains_transcode());
    }

    #[test]
    fn copy_audio_mode_has_no_bitrate_flag() {
        let plan = FinalizePlan::new(
            MuxInput::Single {
                raw: "a".into(),
                output: "b".into(),
            },
            1.0,
        )
        .with_audio(AudioMode::Copy);
        let joined = plan.args().join(" ");
        assert!(joined.contains("-c:a copy"));
        assert!(!joined.contains("-b:a"));
    }

    #[test]
    fn multi_part_uses_concat_demuxer_not_filter() {
        let plan = FinalizePlan::new(
            MuxInput::Parts {
                parts: vec!["p1.h264".into(), "p2.h264".into()],
                output: "out.mp4".into(),
            },
            20.0,
        );
        let args = plan.args();
        let joined = args.join(" ");
        assert!(joined.contains("-f concat"));
        assert!(joined.contains("-safe 0"));
        assert!(!joined.contains("filter_complex"), "filter 会重编码");
        assert_eq!(plan.input.count(), 2);
        assert!(plan.input.is_multi());
    }

    #[test]
    fn auto_fps_adds_rate_flag_only_with_value() {
        let base = MuxInput::Single {
            raw: "a".into(),
            output: "b".into(),
        };
        let with = FinalizePlan::new(base.clone(), 1.0)
            .with_fps(FrameRateMode::Auto, Some(29.97))
            .args()
            .join(" ");
        assert!(with.contains("-r 29.970"), "{with}");

        let without = FinalizePlan::new(base.clone(), 1.0)
            .with_fps(FrameRateMode::Auto, None)
            .args()
            .join(" ");
        assert!(!without.contains(" -r "));

        let vfr = FinalizePlan::new(base, 1.0)
            .with_fps(FrameRateMode::Vfr, Some(30.0))
            .args()
            .join(" ");
        assert!(!vfr.contains(" -r "), "vfr 不得强制帧率");
    }

    #[test]
    fn invalid_fps_value_is_ignored() {
        let plan = FinalizePlan::new(
            MuxInput::Single {
                raw: "a".into(),
                output: "b".into(),
            },
            1.0,
        )
        .with_fps(FrameRateMode::Auto, Some(0.0));
        assert!(plan.fps_value.is_none());
    }

    #[test]
    fn separate_audio_input_adds_ogg_and_maps_both_tracks() {
        let plan = FinalizePlan::new(
            MuxInput::Single {
                raw: "v.h264".into(),
                output: "o.mp4".into(),
            },
            10.0,
        )
        .with_audio_file("a.ogg");
        let args = plan.args();
        let joined = args.join(" ");
        assert!(joined.contains("-f ogg -i a.ogg"), "{joined}");
        assert!(joined.contains("-map 0:v:0"), "{joined}");
        assert!(joined.contains("-map 1:a:0"), "{joined}");
        assert!(joined.contains("-c:v copy"), "{joined}");
        assert!(!plan.contains_transcode());
    }

    #[test]
    fn video_only_input_still_maps_video_explicitly() {
        let plan = FinalizePlan::new(
            MuxInput::Single {
                raw: "v.h264".into(),
                output: "o.mp4".into(),
            },
            10.0,
        );
        let joined = plan.args().join(" ");
        assert!(joined.contains("-map 0:v:0"), "{joined}");
        assert!(!joined.contains("1:a:0"), "{joined}");
        assert!(!joined.contains("-f ogg"), "{joined}");
    }

    #[test]
    fn blank_audio_path_is_ignored() {
        let plan = FinalizePlan::new(
            MuxInput::Single {
                raw: "v.h264".into(),
                output: "o.mp4".into(),
            },
            1.0,
        )
        .with_audio_file("   ");
        assert!(plan.audio_raw.is_none());
    }

    #[test]
    fn concat_list_escapes_single_quotes() {
        let list = concat_list_content(&["a'b.h264".to_string(), "c.h264".to_string()]);
        assert_eq!(list, "file 'a'\\''b.h264'\nfile 'c.h264'\n");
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
    fn tail_pad_threshold_is_respected() {
        assert!(!needs_tail_pad(10.0, 10.0));
        assert!(!needs_tail_pad(11.4, 10.0));
        assert!(needs_tail_pad(11.6, 10.0));
        assert!(!needs_tail_pad(f64::NAN, 10.0));
        assert!(!needs_tail_pad(10.0, f64::INFINITY));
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
    fn finalize_steps_are_ordered_as_documented() {
        let steps = FinalizeStep::all();
        for w in steps.windows(2) {
            assert!(w[0] < w[1], "{:?} 应在 {:?} 之前", w[0], w[1]);
        }
        assert_eq!(steps[0], FinalizeStep::DrainReaders);
        assert_eq!(steps[5], FinalizeStep::Verify);
        assert_eq!(
            FinalizeStep::DrainReaders.timeout_secs(),
            DRAIN_TIMEOUT_SECS
        );
        assert_eq!(FinalizeStep::SealTail.timeout_secs(), 0);
        for s in steps {
            assert!(!s.as_str().is_empty());
            assert!(!s.label().is_empty());
        }
    }

    #[test]
    fn tail_seal_matches_segment_rule() {
        assert!(!should_seal_tail(MIN_SEAL_BYTES));
        assert!(should_seal_tail(MIN_SEAL_BYTES + 1));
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
