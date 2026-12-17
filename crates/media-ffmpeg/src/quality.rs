//! 录制质量完整性校验（`docs/2-分层设计/10-L3录制核心.md` §7.8）。
//!
//! # 只校验时长是不够的
//!
//! 24h 连录一定会产生坏片，而「时长对得上」的坏片最阴：文件大小正常、ffprobe
//! 报的时长也对，播起来却花屏或中途卡死。原因是时间轴（容器）是好的，码流
//! （内容）是坏的——时长校验只读容器，碰不到码流。
//!
//! 所以这里做四件事，每件盯一种坏法：
//!
//! | 检查 | 抓的坏法 | 判据 |
//! |---|---|---|
//! | 结构完整 | 尾部半截 box / 孤立 moof | `boxed::check_tail` |
//! | 时长窗口 | 只录到第一片（直拼静默截断） | `probe::verify_output` |
//! | 可解码抽检 | 花屏、PPS/SPS 缺失、码流断裂 | `-count_frames` 实际帧数 vs 期望 |
//! | 掉帧率 | 网络抖动导致的持续丢帧 | `avg_frame_rate` 与实测帧数偏差 |
//!
//! # 一律不删源
//!
//! 任何一项失败只把成品标 `suspect`（`docs/2-分层设计/10-L3录制核心.md` §7.8 的
//! 「动作」），**分片全留**。理由：判 `suspect` 的判据本身可能误判（比如源端
//! 就是低帧率），删了源就连人工重合并的机会都没了。

use std::path::Path;
use std::time::Duration;

use crate::probe::{self, MediaProbe, ProbeError, VerifyOutcome};
use crate::proc::{run_with_timeout, ProcError};

/// 帧率偏差阈值：与 [`probe::FRAME_RATE_TOLERANCE`] 同源，判「质量降级」。
/// 实际判定由 [`probe::frame_rate_degraded`] 完成，这里只作兼容暴露。
pub const FRAME_RATE_DRIFT_TOLERANCE: f64 = probe::FRAME_RATE_TOLERANCE;

/// 抽检最短时长（秒）。比它还短的成品不做掉帧率判定——样本太少，结论不可信。
pub const MIN_DURATION_FOR_DRIFT: f64 = 5.0;

/// 单次质量检查的 ffmpeg/ffprobe 超时。
pub const QUALITY_TIMEOUT_SECS: u64 = 120;

/// 大文件快检阈值：时长/体积超过任一上限改走轻量抽检，不做全量解码。
///
/// 全量 `-count_frames` + `blackdetect` + `silencedetect` 会把 1GB 级成品反复解码
/// 数分钟、占满单核；大成品改用「包数统计 + 首/中/尾短窗解码抽检」，保留坏流
/// 检测能力但 CPU 降到秒级。
pub const FULL_DECODE_MAX_SECS: f64 = 120.0;
/// 大文件快检体积阈值（字节）。
pub const FULL_DECODE_MAX_BYTES: u64 = 128 * 1024 * 1024;
/// 大文件抽检窗口长度（秒）。
pub const SAMPLE_WINDOW_SECS: f64 = 2.0;

/// 黑屏判定阈值（秒）：连续黑屏超过它告警。
pub const BLACK_MIN_DURATION_SECS: f64 = 10.0;

/// 静音判定阈值（秒）：连续静音超过它告警。**默认偏长**——正常直播里说话间隙
/// 常有几秒静音，阈值太短会把每场都报成异常。
pub const SILENCE_MIN_DURATION_SECS: f64 = 30.0;

/// 黑屏像素阈值（`blackdetect` 的 `pic_th`，0..1）。
pub const BLACK_PIXEL_THRESHOLD: f64 = 0.98;

/// 静音电平阈值（dB）。
pub const SILENCE_NOISE_DB: f64 = -50.0;

/// 单项检查结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckVerdict {
    /// 通过。
    Pass,
    /// 不通过（`suspect`），带原因。
    Suspect(String),
    /// 无法判定（工具缺失/探测失败）——**不等于通过，也不等于不通过**。
    Unknown(String),
}

impl CheckVerdict {
    /// 是否通过。
    pub fn is_pass(&self) -> bool {
        matches!(self, Self::Pass)
    }

    /// 是否判可疑。
    pub fn is_suspect(&self) -> bool {
        matches!(self, Self::Suspect(_))
    }

    /// 原因文本（通过为 `None`）。
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Pass => None,
            Self::Suspect(r) | Self::Unknown(r) => Some(r),
        }
    }
}

/// 质量报告。
#[derive(Debug, Clone, PartialEq)]
pub struct QualityReport {
    /// 结构完整性。
    pub structure: CheckVerdict,
    /// 时长窗口。
    pub duration: CheckVerdict,
    /// 可解码抽检。
    pub decodable: CheckVerdict,
    /// 掉帧率。
    pub frame_rate: CheckVerdict,
    /// 黑屏检测。
    pub black: CheckVerdict,
    /// 静音检测。
    pub silence: CheckVerdict,
    /// 音轨完整性（缺音轨告警，不判废）。
    pub audio: CheckVerdict,
    /// 实际时长（秒，探不到为 `None`）。
    pub duration_sec: Option<f64>,
    /// 实际帧数（探不到为 `None`）。
    pub frame_count: Option<u64>,
}

impl Default for QualityReport {
    fn default() -> Self {
        Self {
            structure: CheckVerdict::Pass,
            duration: CheckVerdict::Pass,
            decodable: CheckVerdict::Pass,
            frame_rate: CheckVerdict::Pass,
            black: CheckVerdict::Pass,
            silence: CheckVerdict::Pass,
            audio: CheckVerdict::Pass,
            duration_sec: None,
            frame_count: None,
        }
    }
}

impl QualityReport {
    /// 是否应标 `suspect`（任一硬检查不通过）。
    ///
    /// 黑屏/静音**不算**硬失败：正常直播里主播可以长时间不说话、可以关灯。
    /// 它们只进告警，不进 `suspect`——把正常内容判成坏片会让人不再看告警。
    pub fn is_suspect(&self) -> bool {
        self.structure.is_suspect()
            || self.duration.is_suspect()
            || self.decodable.is_suspect()
            || self.frame_rate.is_suspect()
    }

    /// 全部失败原因（含告警项）。
    pub fn reasons(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (name, v) in [
            ("structure", &self.structure),
            ("duration", &self.duration),
            ("decodable", &self.decodable),
            ("frame_rate", &self.frame_rate),
            ("black", &self.black),
            ("silence", &self.silence),
            ("audio", &self.audio),
        ] {
            if let Some(r) = v.reason() {
                out.push(format!("{name}: {r}"));
            }
        }
        out
    }

    /// 是否有告警级问题（黑屏/静音/缺音轨）。
    pub fn has_warnings(&self) -> bool {
        self.black.is_suspect() || self.silence.is_suspect() || self.audio.is_suspect()
    }

    /// 是否有「无法判定」项（工具缺失等）。
    pub fn has_unknowns(&self) -> bool {
        [
            &self.structure,
            &self.duration,
            &self.decodable,
            &self.frame_rate,
            &self.black,
            &self.silence,
            &self.audio,
        ]
        .iter()
        .any(|v| matches!(v, CheckVerdict::Unknown(_)))
    }
}

/// 由实测帧数算实际帧率。
pub fn measured_frame_rate(frames: u64, duration_sec: f64) -> Option<f64> {
    if frames == 0 || !duration_sec.is_finite() || duration_sec <= 0.0 {
        return None;
    }
    let fps = frames as f64 / duration_sec;
    if fps.is_finite() && fps > 0.0 {
        Some(fps)
    } else {
        None
    }
}

/// 音轨完整性判定：有视频无音频 → 告警（缺音轨合法但需告警，不判废）。
///
/// 生产调用 [`MediaProbe::missing_audio`]：`ffmpeg -c copy` 在源只有视频轨时
/// 会静默丢音轨，产物时长与画面都正常，只有音轨构成能发现。
pub fn judge_audio(probe: &MediaProbe) -> CheckVerdict {
    if probe.missing_audio() {
        CheckVerdict::Suspect("有视频轨但无音频轨（可能被静默丢弃）".into())
    } else {
        CheckVerdict::Pass
    }
}

/// 帧率偏差判定：`declared`（容器声明）与 `measured`（实际帧数算出）相差
/// 超过 [`FRAME_RATE_DRIFT_TOLERANCE`] 判降级。
///
/// 任一侧缺失 → `Unknown`（**不能当通过**：没有实测帧数就没做这项检查）。
pub fn judge_frame_rate(
    declared: Option<f64>,
    measured: Option<f64>,
    duration_sec: Option<f64>,
) -> CheckVerdict {
    let (Some(d), Some(m)) = (declared, measured) else {
        return CheckVerdict::Unknown("缺少帧率或实测帧数".into());
    };
    if !d.is_finite() || d <= 0.0 || !m.is_finite() || m <= 0.0 {
        return CheckVerdict::Unknown("帧率数值无效".into());
    }
    // 样本太短不判
    if duration_sec
        .map(|x| x < MIN_DURATION_FOR_DRIFT)
        .unwrap_or(false)
    {
        return CheckVerdict::Pass;
    }
    // 掉帧判定统一走 probe::frame_rate_degraded：这是它唯一的生产调用点，
    // 结果直接决定 frame_rate verdict（进而进 is_suspect → 标记 suspect）。
    match probe::frame_rate_degraded(Some(d), Some(m)) {
        Some(true) => {
            let drift = (m - d).abs() / d;
            CheckVerdict::Suspect(format!(
                "帧率偏差 {:.1}%（声明 {d:.2}fps，实测 {m:.2}fps）",
                drift * 100.0
            ))
        }
        Some(false) => CheckVerdict::Pass,
        None => CheckVerdict::Unknown("帧率无法判定".into()),
    }
}

/// 一段黑屏。
#[derive(Debug, Clone, PartialEq)]
pub struct BlackSpan {
    /// 起点（秒）。
    pub start_sec: f64,
    /// 终点（秒）。
    pub end_sec: f64,
}

impl BlackSpan {
    /// 时长（秒）。
    pub fn duration_sec(&self) -> f64 {
        (self.end_sec - self.start_sec).max(0.0)
    }
}

/// 一段静音。
#[derive(Debug, Clone, PartialEq)]
pub struct SilenceSpan {
    /// 起点（秒）。
    pub start_sec: f64,
    /// 终点（秒）。
    pub end_sec: f64,
}

impl SilenceSpan {
    /// 时长（秒）。
    pub fn duration_sec(&self) -> f64 {
        (self.end_sec - self.start_sec).max(0.0)
    }
}

/// 从 `blackdetect` 的 stderr 里抽黑屏段。
///
/// 行形态：`[blackdetect @ 0x...] black_start:0 black_end:10.5 black_duration:10.5`
/// 只认**带 `black_end`** 的行：正在进行的黑屏段还没结束，报「已经黑屏 3 秒」
/// 会把一次正常转场报成告警。
pub fn parse_blackdetect(text: &str) -> Vec<BlackSpan> {
    let mut out = Vec::new();
    for line in text.lines() {
        if !line.contains("black_start") {
            continue;
        }
        let start = field_f64(line, "black_start:");
        let end = field_f64(line, "black_end:");
        if let (Some(s), Some(e)) = (start, end) {
            if e >= s {
                out.push(BlackSpan {
                    start_sec: s,
                    end_sec: e,
                });
            }
        }
    }
    out
}

/// 从 `silencedetect` 的 stderr 里抽静音段。
///
/// 行形态：`[silencedetect @ 0x...] silence_start: 1.23` / `silence_end: 4.56 | silence_duration: 3.33`
/// 必须把 `silence_start` 与后续的 `silence_end` 配对；只有 start 没 end 的
/// 是「静音还没结束」，不当告警。
pub fn parse_silencedetect(text: &str) -> Vec<SilenceSpan> {
    let mut out = Vec::new();
    let mut pending: Option<f64> = None;
    for line in text.lines() {
        if let Some(s) = field_f64(line, "silence_start:") {
            pending = Some(s);
        }
        if let Some(e) = field_f64(line, "silence_end:") {
            if let Some(s) = pending.take() {
                if e >= s {
                    out.push(SilenceSpan {
                        start_sec: s,
                        end_sec: e,
                    });
                }
            }
        }
    }
    out
}

fn field_f64(line: &str, key: &str) -> Option<f64> {
    let idx = line.find(key)?;
    let rest = &line[idx + key.len()..];
    let token: String = rest
        .trim_start()
        .chars()
        .take_while(|c| {
            c.is_ascii_digit() || *c == '.' || *c == '-' || *c == 'e' || *c == 'E' || *c == '+'
        })
        .collect();
    token.parse::<f64>().ok()
}

/// 黑屏判定。
pub fn judge_black(spans: &[BlackSpan]) -> CheckVerdict {
    let worst = spans
        .iter()
        .map(|s| s.duration_sec())
        .fold(0.0f64, f64::max);
    if worst > BLACK_MIN_DURATION_SECS {
        CheckVerdict::Suspect(format!(
            "存在 {worst:.1}s 连续黑屏（阈值 {BLACK_MIN_DURATION_SECS}s）"
        ))
    } else {
        CheckVerdict::Pass
    }
}

/// 静音判定。
pub fn judge_silence(spans: &[SilenceSpan]) -> CheckVerdict {
    let worst = spans
        .iter()
        .map(|s| s.duration_sec())
        .fold(0.0f64, f64::max);
    if worst > SILENCE_MIN_DURATION_SECS {
        CheckVerdict::Suspect(format!(
            "存在 {worst:.1}s 连续静音（阈值 {SILENCE_MIN_DURATION_SECS}s）"
        ))
    } else {
        CheckVerdict::Pass
    }
}

/// 结构完整性判定（`trim_incomplete_tail` 之后还应重新检查一次）。
pub fn judge_structure(needs_trim: bool, orphan_moof: bool) -> CheckVerdict {
    if orphan_moof {
        CheckVerdict::Suspect("尾部存在孤立 moof（缺 mdat）".into())
    } else if needs_trim {
        CheckVerdict::Suspect("尾部存在不完整 box".into())
    } else {
        CheckVerdict::Pass
    }
}

/// `-count_frames` 的 nb_read_frames 解析。
pub fn parse_frame_count(text: &str) -> Option<u64> {
    // `-show_entries stream=nb_read_frames -of csv=p=0` 输出形如 `1234`
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_digit()))
        .and_then(|l| l.parse().ok())
}

/// 数实际解码帧数（`-count_frames`，**会真的解码一遍**，慢）。
pub fn count_frames(ffprobe: &str, path: &Path, timeout: Duration) -> Result<u64, QualityError> {
    let mut cmd = std::process::Command::new(ffprobe);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-count_frames",
        "-show_entries",
        "stream=nb_read_frames",
        "-of",
        "csv=p=0",
    ])
    .arg(path);
    let out = run_with_timeout(cmd, timeout)?;
    let text = out.stdout.as_str();
    parse_frame_count(text)
        .ok_or_else(|| QualityError::BadOutput(format!("无法解析帧数：{text:?}")))
}

/// 快速统计视频包数（`-count_packets`：只解复用不解码，秒级完成）。
///
/// 大文件快检用它替代 `-count_frames` 判断包数/掉帧率；H264/HEVC 等 MP4 视频
/// 通常一包一帧，足以发现整段缺失/空流。
pub fn count_packets(ffprobe: &str, path: &Path, timeout: Duration) -> Result<u64, QualityError> {
    let mut cmd = std::process::Command::new(ffprobe);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-count_packets",
        "-show_entries",
        "stream=nb_read_packets",
        "-of",
        "csv=p=0",
    ])
    .arg(path);
    let out = run_with_timeout(cmd, timeout)?;
    let text = out.stdout.as_str();
    parse_frame_count(text)
        .ok_or_else(|| QualityError::BadOutput(format!("无法解析包数：{text:?}")))
}

/// 是否需要走大文件轻量抽检（时长或体积超阈值）。
///
/// 时长未知但体积已超限也走快检；两者都无法判断（极小的损坏文件）走全量路径。
pub fn needs_fast_path(duration_sec: Option<f64>, size_bytes: u64) -> bool {
    duration_sec.is_some_and(|d| d > FULL_DECODE_MAX_SECS) || size_bytes > FULL_DECODE_MAX_BYTES
}

/// 大文件解码抽检窗口：`(起始秒, 窗口时长)`，覆盖首/中/尾三段。
///
/// 时长不足三段时不重复采样；调用方对短文件本来会走全量 `-count_frames`，这里
/// 主要保证纯函数可测与边界安全。
pub fn sample_windows(duration_sec: f64) -> Vec<(f64, f64)> {
    if !duration_sec.is_finite() || duration_sec <= 0.0 {
        return Vec::new();
    }
    let win = SAMPLE_WINDOW_SECS.min(duration_sec).max(0.0);
    let last = (duration_sec - win).max(0.0);
    let mid = ((duration_sec - win) / 2.0).max(0.0);
    let mut out = vec![(0.0, win)];
    for start in [mid, last] {
        if out.iter().all(|(s, _)| (s - start).abs() > 0.001) {
            out.push((start, win));
        }
    }
    out
}

/// 对首/中/尾窗口各解 2 秒，快速验证码流是否可解码（比全量解码省一个数量级）。
fn sample_decode_check(
    ffmpeg: &str,
    path: &Path,
    duration_sec: f64,
    timeout: Duration,
) -> CheckVerdict {
    let windows = sample_windows(duration_sec);
    if windows.is_empty() {
        return CheckVerdict::Unknown("时长未知，无法确定解码抽检窗口".into());
    }
    for (start, win) in windows {
        let mut cmd = std::process::Command::new(ffmpeg);
        cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-xerror", "-ss"])
            .arg(format!("{start:.3}"))
            .arg("-i")
            .arg(path)
            .args([
                "-t",
                &format!("{win:.3}"),
                "-map",
                "0:v:0",
                "-an",
                "-f",
                "null",
                "-",
            ]);
        match run_with_timeout(cmd, timeout) {
            Ok(_) => {}
            Err(ProcError::NotFound(p)) => {
                return CheckVerdict::Unknown(format!("解码抽检工具缺失：{p}"));
            }
            Err(ProcError::Timeout { secs }) => {
                return CheckVerdict::Unknown(format!("解码抽检超时（{secs}s）"));
            }
            Err(e @ ProcError::Exit { .. }) => {
                return CheckVerdict::Suspect(format!("解码抽检失败（{start:.1}s 起）：{e}"));
            }
            Err(e) => return CheckVerdict::Unknown(format!("解码抽检异常：{e}")),
        }
    }
    CheckVerdict::Pass
}

/// 跑 `blackdetect`。
pub fn detect_black(
    ffmpeg: &str,
    path: &Path,
    timeout: Duration,
) -> Result<Vec<BlackSpan>, QualityError> {
    let filter = format!("blackdetect=d=0.5:pic_th={BLACK_PIXEL_THRESHOLD}:pix_th=0.10");
    let text = run_filter(ffmpeg, path, &filter, FilterKind::Video, timeout)?;
    Ok(parse_blackdetect(&text))
}

/// 跑 `silencedetect`。
pub fn detect_silence(
    ffmpeg: &str,
    path: &Path,
    timeout: Duration,
) -> Result<Vec<SilenceSpan>, QualityError> {
    let filter = format!("silencedetect=noise={SILENCE_NOISE_DB}dB:d=2");
    let text = run_filter(ffmpeg, path, &filter, FilterKind::Audio, timeout)?;
    Ok(parse_silencedetect(&text))
}

/// 滤镜挂载位置：视频滤镜必须走 `-vf`，音频滤镜走 `-af`。
///
/// 之前统一用 `-af`，`blackdetect`（视频滤镜）被挂到音频图上，ffmpeg 报
/// `Filtergraph has a video output, cannot connect it to audio output stream`
/// （退出码 234），导致所有成品黑屏检测失败。
#[derive(Debug, Clone, Copy)]
enum FilterKind {
    Video,
    Audio,
}

fn run_filter(
    ffmpeg: &str,
    path: &Path,
    filter: &str,
    kind: FilterKind,
    timeout: Duration,
) -> Result<String, QualityError> {
    let mut cmd = std::process::Command::new(ffmpeg);
    // 只保留被检测的那一路：视频检测 `-an`、音频检测 `-vn`，
    // 避免 `-f null` 把另一条流也接进 filtergraph。
    let (flag, drop_other) = match kind {
        FilterKind::Video => ("-vf", "-an"),
        FilterKind::Audio => ("-af", "-vn"),
    };
    cmd.arg("-hide_banner")
        .arg("-nostdin")
        .args(["-i"])
        .arg(path)
        .arg(flag)
        .arg(filter)
        .arg(drop_other)
        .args(["-f", "null", "-"]);
    let out = run_with_timeout(cmd, timeout)?;
    // blackdetect/silencedetect 把结果写 stderr；但 run_with_timeout 只留末 12 行
    // ——这里需要全部，所以改成直接读完整 stderr。
    Ok(out.stderr_tail)
}

/// 质量检查错误。
#[derive(Debug)]
pub enum QualityError {
    /// 子进程失败。
    Proc(ProcError),
    /// 探测失败。
    Probe(ProbeError),
    /// 输出无法解析。
    BadOutput(String),
}

impl std::fmt::Display for QualityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Proc(e) => write!(f, "{e}"),
            Self::Probe(e) => write!(f, "{e}"),
            Self::BadOutput(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for QualityError {}

impl From<ProcError> for QualityError {
    fn from(e: ProcError) -> Self {
        Self::Proc(e)
    }
}

impl From<ProbeError> for QualityError {
    fn from(e: ProbeError) -> Self {
        Self::Probe(e)
    }
}

/// 质量检查配置。
#[derive(Debug, Clone, PartialEq)]
pub struct QualityConfig {
    /// ffmpeg 可执行文件。
    pub ffmpeg: String,
    /// ffprobe 可执行文件。
    pub ffprobe: String,
    /// 单项超时。
    pub timeout: Duration,
    /// 是否跑黑屏/静音（要真解码一遍，慢，可按需关）。
    pub check_black_silence: bool,
}

impl QualityConfig {
    /// 构造。
    pub fn new(ffmpeg: impl Into<String>, ffprobe: impl Into<String>) -> Self {
        Self {
            ffmpeg: ffmpeg.into(),
            ffprobe: ffprobe.into(),
            timeout: Duration::from_secs(QUALITY_TIMEOUT_SECS),
            check_black_silence: true,
        }
    }

    /// 关掉黑屏/静音（省一次全量解码）。
    pub fn without_black_silence(mut self) -> Self {
        self.check_black_silence = false;
        self
    }
}

/// 跑一次完整质量检查。
///
/// `expected_secs` 是期望时长（来自各片 EXTINF 之和）。任何一项「工具不可用」
/// 都记 `Unknown` 而不是 `Suspect`——缺 ffmpeg 不该让所有成品都变可疑。
///
/// # 为什么结构完整性是入参
///
/// box 扫描在 `vigilrec_media::boxed`，而 `vigilrec-media-ffmpeg` 与 `vigilrec-media`
/// **互不依赖**（`docs/1-架构/03-目录结构.md` §2 依赖边），本 crate 只负责拉外部进程。
/// 所以调用方（`crates/capture/src/merge.rs`）先扫 box 得结论再传进来。
pub fn inspect(
    cfg: &QualityConfig,
    path: &Path,
    expected_secs: f64,
    structure: CheckVerdict,
) -> QualityReport {
    let mut report = QualityReport {
        structure,
        ..QualityReport::default()
    };

    // 2) 时长窗口
    let probe: Option<MediaProbe> = match probe::probe_with_timeout(&cfg.ffprobe, path, cfg.timeout)
    {
        Ok(p) => Some(p),
        Err(e) => {
            report.duration = CheckVerdict::Unknown(format!("探测失败：{e}"));
            report.audio = CheckVerdict::Unknown("探测失败，无法判定音轨".into());
            None
        }
    };
    if let Some(p) = &probe {
        report.duration_sec = p.playable_duration();
        report.duration = match probe::judge_probe(p, expected_secs) {
            VerifyOutcome::Ok { .. } => CheckVerdict::Pass,
            VerifyOutcome::TooShort { duration, min } => {
                CheckVerdict::Suspect(format!("时长 {duration:.1}s 低于下限 {min:.1}s"))
            }
            VerifyOutcome::TooLong { duration, max } => {
                CheckVerdict::Suspect(format!("时长 {duration:.1}s 超过上限 {max:.1}s"))
            }
            VerifyOutcome::Unplayable { reason } => CheckVerdict::Suspect(reason),
        };
        // 音轨完整性：缺音轨只告警不判废（纯视频源是合法输入）。
        report.audio = judge_audio(p);
    }

    // 3) 可解码抽检 + 4) 掉帧率
    // 大成品走轻量快检（包数 + 首/中/尾短窗解码），小成品保留全量 count_frames。
    let timed_secs = probe
        .as_ref()
        .and_then(|p| p.video_duration())
        .or(report.duration_sec)
        .unwrap_or(0.0);
    let declared = probe.as_ref().and_then(|p| p.frame_rate());
    let size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let fast_path = needs_fast_path(report.duration_sec, size_bytes);
    if fast_path {
        let packets = count_packets(&cfg.ffprobe, path, cfg.timeout);
        let sampled = sample_decode_check(
            &cfg.ffmpeg,
            path,
            report.duration_sec.unwrap_or(0.0),
            cfg.timeout,
        );
        report.frame_count = packets.as_ref().ok().copied();
        report.decodable = match (&sampled, &packets) {
            (CheckVerdict::Suspect(r), _) => CheckVerdict::Suspect(r.clone()),
            (_, Ok(0)) => CheckVerdict::Suspect("解出 0 个视频包".into()),
            (CheckVerdict::Pass, Ok(_)) => CheckVerdict::Pass,
            (CheckVerdict::Unknown(r), Ok(_)) => CheckVerdict::Unknown(r.clone()),
            (_, Err(e)) => CheckVerdict::Unknown(format!("无法统计视频包数：{e}")),
        };
        report.frame_rate = match packets.as_ref().ok().copied() {
            Some(n) if n > 0 => {
                let measured = measured_frame_rate(n, timed_secs);
                judge_frame_rate(declared, measured, report.duration_sec)
            }
            _ => CheckVerdict::Unknown("缺少视频包数".into()),
        };
    } else {
        match count_frames(&cfg.ffprobe, path, cfg.timeout) {
            Ok(frames) => {
                report.frame_count = Some(frames);
                report.decodable = if frames == 0 {
                    CheckVerdict::Suspect("解出 0 帧".into())
                } else {
                    CheckVerdict::Pass
                };
                let measured = measured_frame_rate(frames, timed_secs);
                report.frame_rate = judge_frame_rate(declared, measured, report.duration_sec);
            }
            Err(e) => {
                report.decodable = CheckVerdict::Unknown(format!("无法解码抽检：{e}"));
                report.frame_rate = CheckVerdict::Unknown("缺少实测帧数".into());
            }
        }
    }

    // 5) 黑屏 / 静音（告警级，不进 suspect）
    if cfg.check_black_silence {
        if fast_path {
            // 大文件不跑两遍全量解码扫黑屏/静音：保留为 Unknown 便于诊断，
            // 不把「没扫」冒充为通过。
            report.black = CheckVerdict::Unknown("大文件快检跳过全量黑屏检测".into());
            report.silence = CheckVerdict::Unknown("大文件快检跳过全量静音检测".into());
        } else {
            report.black = match detect_black(&cfg.ffmpeg, path, cfg.timeout) {
                Ok(spans) => judge_black(&spans),
                Err(e) => CheckVerdict::Unknown(format!("黑屏检测失败：{e}")),
            };
            // Agora 等音视频分轨源可能整组无音频：此时 silencedetect 没有音频输入，
            // ffmpeg 会报 `Output file does not contain any stream`（退出码 234）。
            // 无音频不是「静音检测失败」，直接跳过，由 audio 检查给出 warning。
            let has_audio = probe.as_ref().map(|p| p.audio().is_some()).unwrap_or(true);
            report.silence = if has_audio {
                match detect_silence(&cfg.ffmpeg, path, cfg.timeout) {
                    Ok(spans) => judge_silence(&spans),
                    Err(e) => CheckVerdict::Unknown(format!("静音检测失败：{e}")),
                }
            } else {
                CheckVerdict::Unknown("无音频轨，跳过静音检测".into())
            };
        }
    }

    report
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn frame_rate_from_counts() {
        assert_eq!(measured_frame_rate(300, 10.0), Some(30.0));
        assert_eq!(measured_frame_rate(0, 10.0), None);
        assert_eq!(measured_frame_rate(300, 0.0), None);
        assert_eq!(measured_frame_rate(300, f64::NAN), None);
    }

    #[test]
    fn drift_within_tolerance_passes() {
        // 30 声明、31 实测 → 3.3% 偏差
        assert!(judge_frame_rate(Some(30.0), Some(31.0), Some(60.0)).is_pass());
        // 边界：刚好 15%
        assert!(judge_frame_rate(Some(30.0), Some(34.5), Some(60.0)).is_pass());
    }

    #[test]
    fn drift_beyond_tolerance_is_suspect() {
        let v = judge_frame_rate(Some(30.0), Some(20.0), Some(60.0));
        assert!(v.is_suspect());
        assert!(v.reason().unwrap().contains("33.3%"));
    }

    #[test]
    fn short_clips_skip_drift_judgement() {
        // 3 秒样本，实测差一半也不判
        assert!(judge_frame_rate(Some(30.0), Some(15.0), Some(3.0)).is_pass());
    }

    #[test]
    fn missing_inputs_are_unknown_not_pass() {
        assert!(matches!(
            judge_frame_rate(None, Some(30.0), Some(60.0)),
            CheckVerdict::Unknown(_)
        ));
        assert!(matches!(
            judge_frame_rate(Some(30.0), None, Some(60.0)),
            CheckVerdict::Unknown(_)
        ));
        assert!(matches!(
            judge_frame_rate(Some(0.0), Some(30.0), Some(60.0)),
            CheckVerdict::Unknown(_)
        ));
    }

    #[test]
    fn structure_verdicts() {
        assert!(judge_structure(false, false).is_pass());
        assert!(judge_structure(true, false).is_suspect());
        let v = judge_structure(true, true);
        assert!(v.reason().unwrap().contains("moof"));
    }

    #[test]
    fn blackdetect_parsing() {
        let text = "[blackdetect @ 0x7f] black_start:0 black_end:2.5 black_duration:2.5\n\
                    [blackdetect @ 0x7f] black_start:100.25 black_end:130.75 black_duration:30.5\n";
        let spans = parse_blackdetect(text);
        assert_eq!(spans.len(), 2);
        assert!((spans[0].duration_sec() - 2.5).abs() < 1e-9);
        assert!((spans[1].duration_sec() - 30.5).abs() < 1e-9);
    }

    #[test]
    fn blackdetect_ignores_open_span() {
        // 只有 black_start 没有 black_end：还在黑，不算
        let text = "[blackdetect @ 0x7f] black_start:12.5 black_duration:3.0\n";
        assert!(parse_blackdetect(text).is_empty());
    }

    #[test]
    fn blackdetect_tolerates_garbage() {
        assert!(parse_blackdetect("").is_empty());
        assert!(parse_blackdetect("nothing here").is_empty());
        assert!(parse_blackdetect("black_start:abc black_end:def").is_empty());
    }

    #[test]
    fn silencedetect_pairs_start_and_end() {
        let text = "[silencedetect @ 0x1] silence_start: 1.23\n\
                    [silencedetect @ 0x1] silence_end: 4.56 | silence_duration: 3.33\n\
                    [silencedetect @ 0x1] silence_start: 100\n\
                    [silencedetect @ 0x1] silence_end: 140.5 | silence_duration: 40.5\n";
        let spans = parse_silencedetect(text);
        assert_eq!(spans.len(), 2);
        assert!((spans[1].duration_sec() - 40.5).abs() < 1e-9);
    }

    #[test]
    fn silencedetect_ignores_unterminated() {
        let text = "[silencedetect @ 0x1] silence_start: 5.0\n";
        assert!(parse_silencedetect(text).is_empty());
    }

    #[test]
    fn black_and_silence_thresholds() {
        assert!(judge_black(&[BlackSpan {
            start_sec: 0.0,
            end_sec: 9.0
        }])
        .is_pass());
        assert!(judge_black(&[BlackSpan {
            start_sec: 0.0,
            end_sec: 11.0
        }])
        .is_suspect());
        assert!(judge_silence(&[SilenceSpan {
            start_sec: 0.0,
            end_sec: 29.0
        }])
        .is_pass());
        assert!(judge_silence(&[SilenceSpan {
            start_sec: 0.0,
            end_sec: 31.0
        }])
        .is_suspect());
    }

    #[test]
    fn frame_count_parsing() {
        assert_eq!(parse_frame_count("1234\n"), Some(1234));
        assert_eq!(parse_frame_count("\n\n99"), Some(99));
        assert_eq!(parse_frame_count(""), None);
        assert_eq!(parse_frame_count("N/A"), None);
        assert_eq!(parse_frame_count("12\n34"), Some(12));
    }

    #[test]
    fn report_aggregation() {
        let mut r = QualityReport::default();
        assert!(!r.is_suspect());
        assert!(r.reasons().is_empty());

        r.black = CheckVerdict::Suspect("黑屏".into());
        assert!(!r.is_suspect(), "黑屏只是告警，不进 suspect");
        assert!(r.has_warnings());
        assert_eq!(r.reasons().len(), 1);

        r.decodable = CheckVerdict::Suspect("花屏".into());
        assert!(r.is_suspect());
        assert_eq!(r.reasons().len(), 2);
    }

    #[test]
    fn unknown_is_not_suspect_but_reported() {
        let r = QualityReport {
            duration: CheckVerdict::Unknown("ffprobe 缺失".into()),
            ..QualityReport::default()
        };
        assert!(!r.is_suspect());
        assert!(r.has_unknowns());
        assert_eq!(r.reasons().len(), 1);
    }

    #[test]
    fn judge_audio_warns_on_missing_track() {
        use crate::probe::parse_probe_json;
        let with_audio = parse_probe_json(
            r#"{"streams":[{"codec_type":"video","codec_name":"h264"},
                           {"codec_type":"audio","codec_name":"aac"}],
                "format":{"duration":"10"}}"#,
        )
        .unwrap();
        assert!(judge_audio(&with_audio).is_pass());

        let video_only = parse_probe_json(
            r#"{"streams":[{"codec_type":"video","codec_name":"h264"}],
                "format":{"duration":"10"}}"#,
        )
        .unwrap();
        let verdict = judge_audio(&video_only);
        assert!(verdict.is_suspect(), "缺音轨必须产出告警 verdict");

        let report = QualityReport {
            audio: verdict,
            ..Default::default()
        };
        assert!(!report.is_suspect(), "缺音轨不判废（纯视频源合法）");
        assert!(report.has_warnings(), "缺音轨必须进告警通道");
        assert!(report.reasons().iter().any(|r| r.contains("audio")));
    }

    #[test]
    fn frame_rate_degraded_drives_suspect_verdict() {
        // 生产链路：judge_frame_rate → probe::frame_rate_degraded → frame_rate verdict → is_suspect
        let degraded = judge_frame_rate(Some(30.0), Some(20.0), Some(60.0));
        assert!(degraded.is_suspect());
        assert_eq!(
            probe::frame_rate_degraded(Some(30.0), Some(20.0)),
            Some(true)
        );
        assert!(judge_frame_rate(Some(30.0), Some(29.5), Some(60.0)).is_pass());

        let report = QualityReport {
            frame_rate: degraded,
            ..Default::default()
        };
        assert!(report.is_suspect(), "帧率降级必须进 suspect 判定");
    }

    #[test]
    fn fast_path_selection_and_sampling_windows() {
        assert!(!needs_fast_path(Some(60.0), 10 * 1024 * 1024));
        assert!(needs_fast_path(Some(121.0), 10 * 1024 * 1024));
        assert!(needs_fast_path(Some(10.0), FULL_DECODE_MAX_BYTES + 1));
        assert!(!needs_fast_path(None, 10 * 1024 * 1024));

        let w = sample_windows(600.0);
        assert_eq!(w.len(), 3, "首/中/尾三段");
        assert_eq!(w[0], (0.0, SAMPLE_WINDOW_SECS));
        assert!(w[1].0 > 200.0 && w[1].0 < 400.0);
        assert!(w[2].0 > 590.0);
        for (start, win) in &w {
            assert!(*start >= 0.0 && *start + *win <= 600.0 + 1e-6);
        }
        assert_eq!(sample_windows(1.0), vec![(0.0, 1.0)]);
        assert!(sample_windows(0.0).is_empty());
    }

    #[test]
    fn config_builder() {
        let c = QualityConfig::new("ffmpeg", "ffprobe");
        assert!(c.check_black_silence);
        assert_eq!(c.timeout, Duration::from_secs(QUALITY_TIMEOUT_SECS));
        assert!(!c.without_black_silence().check_black_silence);
    }

    #[test]
    fn missing_tool_is_unknown_not_suspect() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.mp4");
        std::fs::write(&p, b"not a real mp4").unwrap();
        let cfg = QualityConfig {
            ffmpeg: "/nonexistent/ffmpeg".into(),
            ffprobe: "/nonexistent/ffprobe".into(),
            timeout: Duration::from_secs(5),
            check_black_silence: true,
        };
        let r = inspect(&cfg, &p, 10.0, CheckVerdict::Pass);
        assert!(r.has_unknowns());
        assert!(!r.is_suspect(), "工具缺失不该让成品变可疑");
    }

    #[test]
    fn field_parser_handles_negative_and_float() {
        assert_eq!(
            field_f64("x black_start:-1.5 y", "black_start:"),
            Some(-1.5)
        );
        assert_eq!(field_f64("a: 42 b", "a:"), Some(42.0));
        assert_eq!(field_f64("no key", "a:"), None);
    }
}
