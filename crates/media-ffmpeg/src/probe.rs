//! `ffprobe` 探测：时长 / 分辨率 / 帧率 / 流构成。
//!
//! # 为什么时长要减 `start_time`
//!
//! FLV 与部分 TS 源的 `format.start_time` **不是 0**，而是分片在整个流里的绝对起点
//! （典型值像 `1723456789.123`）。只读 `format.duration` 会得到「这一段有多长」，
//! 但只读 `duration` 又会被 CDN 把绝对时间戳塞进 `duration` 的情况骗到——所以
//! 真实时长 = `duration - start_time`，并且**只接受 `0 < 结果 < 86400s`**。
//! 不加这道闸，一片 3 秒的分片会被算成 20 天，合并分组立刻判「已达成品上限」，
//! 每次只并一片。
//!
//! # 为什么必须逐流核对
//!
//! 只验总时长不够：ffmpeg `-c copy` 在源只有一条轨时会**静默丢另一条轨**，
//! 产出一个「时长完全正确但没声音」的 mp4。判「可播」必须同时看
//! `codec_type == video` 存在且时长有效；`has_video && !has_audio` 只告警不判废
//! （纯视频源是合法输入）。

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;

use crate::proc::{in_use, run_with_timeout, ProcError, DEFAULT_PROC_TIMEOUT_SECS};

/// 判定「可播」的最短时长（秒）。低于它基本是崩溃截断的残片。
pub const MIN_PLAYABLE_SECS: f64 = 0.3;

/// 合理时长上限（秒）。超过必是把绝对时间戳当成了长度。
pub const MAX_REASONABLE_SECS: f64 = 86_400.0;

/// 帧率偏差告警阈值（相对误差）。
pub const FRAME_RATE_TOLERANCE: f64 = 0.15;

/// 合理帧率上限；超过它说明 ffprobe 把 TS 时基（如 90000）当成了帧率。
pub const MAX_PLAUSIBLE_FRAME_RATE: f64 = 240.0;

fn plausible_frame_rate(v: f64) -> bool {
    v.is_finite() && (0.1..=MAX_PLAUSIBLE_FRAME_RATE).contains(&v)
}

/// 一条流的探测结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamInfo {
    /// `codec_type`（`video` / `audio` / `subtitle` / `data`）。
    pub codec_type: String,
    /// 编码名（`h264` / `aac` / …）。
    pub codec_name: Option<String>,
    /// 宽（仅视频）。
    pub width: Option<u32>,
    /// 高（仅视频）。
    pub height: Option<u32>,
    /// 平均帧率（仅视频，解析自 `avg_frame_rate`）。
    pub avg_frame_rate: Option<f64>,
    /// 标称帧率（仅视频，解析自 `r_frame_rate`）。
    pub r_frame_rate: Option<f64>,
    /// 该流自身的时长（秒，解析自 `stream.duration`）。
    ///
    /// 音轨常比视频轨长（BIGO 原生断流后音频多出几秒），容器总时长会被音频
    /// 拉长；合并校验/帧率统计必须以视频流时长为准。
    pub duration_secs: Option<f64>,
}

impl StreamInfo {
    /// 是否视频轨。
    pub fn is_video(&self) -> bool {
        self.codec_type == "video"
    }

    /// 是否音频轨。
    pub fn is_audio(&self) -> bool {
        self.codec_type == "audio"
    }

    /// 分辨率 `(w, h)`，任一为 0 视为未知。
    pub fn resolution(&self) -> Option<(u32, u32)> {
        match (self.width, self.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
            _ => None,
        }
    }

    /// 分辨率字符串 `WxH`。
    pub fn resolution_str(&self) -> Option<String> {
        self.resolution().map(|(w, h)| format!("{w}x{h}"))
    }

    /// 有效帧率（优先 `avg_frame_rate`，回退 `r_frame_rate`；拒绝 TS 时基伪值）。
    pub fn frame_rate(&self) -> Option<f64> {
        self.avg_frame_rate
            .filter(|v| plausible_frame_rate(*v))
            .or_else(|| self.r_frame_rate.filter(|v| plausible_frame_rate(*v)))
    }
}

/// 一个文件的探测结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaProbe {
    /// 容器名（`mp4` / `flv` / `mpegts` / …）。
    pub format_name: Option<String>,
    /// `format.duration` 原值（秒）。
    pub duration_secs: Option<f64>,
    /// `format.start_time` 原值（秒）。
    pub start_time_secs: Option<f64>,
    /// 总码率（bps）。
    pub bit_rate: Option<u64>,
    /// 全部流。
    pub streams: Vec<StreamInfo>,
}

impl MediaProbe {
    /// 真实播放时长，且必须落在 `(0, 86400)`。
    ///
    /// `start_time` 缺省按 0 处理（多数 mp4 确实没有）。只有「`duration` 看起来
    /// 是绝对结束时间戳」（`duration > start_time`，典型是 FLV）才减去起点；
    /// TS 分片的 `format.start_time` 是巨大的绝对 PTS（如 6554s），而
    /// `format.duration` 已经是真实长度（11.8s），此时相减会得到负数、把
    /// 时长判丢。对齐参考 `merge.rs` 的 `if start_sec > 0.0 && duration_sec > start_sec`。
    pub fn playable_duration(&self) -> Option<f64> {
        let dur = self.duration_secs?;
        let start = self.start_time_secs.unwrap_or(0.0);
        let real = if start > 0.0 && dur > start {
            dur - start
        } else {
            dur
        };
        if !real.is_finite() || real <= 0.0 || real >= MAX_REASONABLE_SECS {
            return None;
        }
        Some(real)
    }

    /// 第一条视频流。
    pub fn video(&self) -> Option<&StreamInfo> {
        self.streams.iter().find(|s| s.is_video())
    }

    /// 第一条音频流。
    pub fn audio(&self) -> Option<&StreamInfo> {
        self.streams.iter().find(|s| s.is_audio())
    }

    /// 视频流自身时长（优先流级 `duration`，缺失时回退容器时长）。
    pub fn video_duration(&self) -> Option<f64> {
        self.video()
            .and_then(|s| s.duration_secs)
            .or_else(|| self.playable_duration())
    }

    /// 音频流自身时长。
    pub fn audio_duration(&self) -> Option<f64> {
        self.audio().and_then(|s| s.duration_secs)
    }

    /// 是否含视频轨。
    pub fn has_video(&self) -> bool {
        self.video().is_some()
    }

    /// 是否含音频轨。
    pub fn has_audio(&self) -> bool {
        self.audio().is_some()
    }

    /// 分辨率 `(w, h)`。
    pub fn resolution(&self) -> Option<(u32, u32)> {
        self.video().and_then(|v| v.resolution())
    }

    /// 分辨率字符串 `WxH`。
    pub fn resolution_str(&self) -> Option<String> {
        self.resolution().map(|(w, h)| format!("{w}x{h}"))
    }

    /// 视频帧率。
    pub fn frame_rate(&self) -> Option<f64> {
        self.video().and_then(|v| v.frame_rate())
    }

    /// 可播判定：有时长且有时长有效的视频轨。
    ///
    /// 只有音频（`audio_only` 录制）时退化为「有时长且有音频轨」。
    pub fn is_playable(&self) -> bool {
        let Some(dur) = self.playable_duration() else {
            return false;
        };
        if dur < MIN_PLAYABLE_SECS {
            return false;
        }
        self.has_video() || self.has_audio()
    }

    /// 缺音轨但能播（需要告警，不判废）。
    pub fn missing_audio(&self) -> bool {
        self.has_video() && !self.has_audio()
    }
}

/// 探测失败原因（在 [`ProcError`] 之上补「输出不可解析」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// 进程层失败。
    Proc(ProcError),
    /// ffprobe 输出不是合法 JSON。
    BadJson(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Proc(e) => write!(f, "ffprobe: {e}"),
            Self::BadJson(e) => write!(f, "ffprobe 输出无法解析: {e}"),
        }
    }
}

impl std::error::Error for ProbeError {}

impl From<ProcError> for ProbeError {
    fn from(e: ProcError) -> Self {
        Self::Proc(e)
    }
}

// ---- serde 反序列化（ffprobe -of json 的形状） ----

#[derive(Debug, Deserialize)]
struct RawProbe {
    #[serde(default)]
    streams: Vec<RawStream>,
    #[serde(default)]
    format: Option<RawFormat>,
}

#[derive(Debug, Deserialize)]
struct RawStream {
    #[serde(default)]
    codec_type: Option<String>,
    #[serde(default)]
    codec_name: Option<String>,
    #[serde(default)]
    width: Option<i64>,
    #[serde(default)]
    height: Option<i64>,
    #[serde(default)]
    avg_frame_rate: Option<String>,
    #[serde(default)]
    r_frame_rate: Option<String>,
    #[serde(default)]
    duration: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawFormat {
    #[serde(default)]
    format_name: Option<String>,
    #[serde(default)]
    duration: Option<String>,
    #[serde(default)]
    start_time: Option<String>,
    #[serde(default)]
    bit_rate: Option<String>,
}

/// 解析 ffprobe 的 JSON 输出（纯函数，可单测）。
pub fn parse_probe_json(text: &str) -> Result<MediaProbe, ProbeError> {
    let raw: RawProbe =
        serde_json::from_str(text).map_err(|e| ProbeError::BadJson(e.to_string()))?;

    let streams = raw
        .streams
        .into_iter()
        .map(|s| StreamInfo {
            codec_type: s.codec_type.unwrap_or_default(),
            codec_name: s.codec_name.filter(|v| !v.is_empty()),
            width: s
                .width
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0),
            height: s
                .height
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0),
            avg_frame_rate: s.avg_frame_rate.as_deref().and_then(parse_rational),
            r_frame_rate: s.r_frame_rate.as_deref().and_then(parse_rational),
            duration_secs: s.duration.as_deref().and_then(parse_f64),
        })
        .collect();

    let (format_name, duration_secs, start_time_secs, bit_rate) = match raw.format {
        Some(f) => (
            f.format_name.filter(|v| !v.is_empty()),
            f.duration.as_deref().and_then(parse_f64),
            f.start_time.as_deref().and_then(parse_f64),
            f.bit_rate
                .as_deref()
                .and_then(|v| v.trim().parse::<u64>().ok()),
        ),
        None => (None, None, None, None),
    };

    Ok(MediaProbe {
        format_name,
        duration_secs,
        start_time_secs,
        bit_rate,
        streams,
    })
}

/// 解析 `"30000/1001"` 形式的有理数；`0/0`、`0/1`、分母 0 一律 `None`。
pub fn parse_rational(text: &str) -> Option<f64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let (num, den) = match t.split_once('/') {
        Some((a, b)) => (a.trim().parse::<f64>().ok()?, b.trim().parse::<f64>().ok()?),
        None => (t.parse::<f64>().ok()?, 1.0),
    };
    if den == 0.0 {
        return None;
    }
    let v = num / den;
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    Some(v)
}

fn parse_f64(text: &str) -> Option<f64> {
    let v = text.trim().parse::<f64>().ok()?;
    if v.is_finite() {
        Some(v)
    } else {
        None
    }
}

/// 帧率是否明显偏离标称值（掉帧判定）。
///
/// `expected` 为源标称帧率；`actual` 为实测。任一缺失返回 `None`（无法判定）。
pub fn frame_rate_degraded(expected: Option<f64>, actual: Option<f64>) -> Option<bool> {
    let (e, a) = (expected?, actual?);
    if e <= 0.0 {
        return None;
    }
    let diff = (e - a).abs() / e;
    Some(diff > FRAME_RATE_TOLERANCE)
}

/// 视频包时间信息（直拼接缝对齐用）。
///
/// 归一化后的分片首帧通常不是 PTS=0：B 帧重排让首包带着一段合成偏移
/// （`first_pts - first_dts`）。concat demuxer 按容器时长推进，这段偏移
/// 就会变成接缝处的空洞。这里把首包、显示首尾都取出来，供调用方纠偏。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoTiming {
    /// 所有视频包里的最小显示 PTS。
    pub min_pts: f64,
    /// 所有视频包里的最大显示 PTS。
    pub max_pts: f64,
    /// 首包（解码顺序）的 PTS。
    pub first_pts: f64,
    /// 首包（解码顺序）的 DTS。
    pub first_dts: f64,
    /// 典型帧间隔（秒）：取正间隔里 ≤200ms 的中位数，忽略重连大空洞。
    pub frame_interval: f64,
}

impl VideoTiming {
    /// 首包合成偏移（PTS - DTS），负值按 0 处理。
    pub fn comp_offset(&self) -> f64 {
        (self.first_pts - self.first_dts).max(0.0)
    }
}

/// 取视频包的时间信息。走 `packet=` 只解复用、不解码，成本很低。
pub fn video_timing(ffprobe: &str, path: &Path, timeout: Duration) -> Option<VideoTiming> {
    let _guard = in_use();
    let mut cmd = Command::new(ffprobe);
    cmd.arg("-v")
        .arg("error")
        .arg("-select_streams")
        .arg("v:0")
        .arg("-show_entries")
        .arg("packet=pts_time,dts_time")
        .arg("-of")
        .arg("csv=p=0")
        .arg(path);
    let out = run_with_timeout(cmd, timeout).ok()?;
    parse_video_timing_csv(&out.stdout)
}

/// 解析 `ffprobe -of csv=p=0` 的 `pts_time,dts_time` 行。
fn parse_video_timing_csv(text: &str) -> Option<VideoTiming> {
    let mut min_pts = f64::INFINITY;
    let mut max_pts = f64::NEG_INFINITY;
    let mut first: Option<(f64, f64)> = None;
    let mut pts_values: Vec<f64> = Vec::new();
    for line in text.lines() {
        let line = line.trim().trim_end_matches(',');
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split(',');
        let Some(pts) = fields.next().and_then(|s| s.trim().parse::<f64>().ok()) else {
            continue;
        };
        // 缺 DTS 时按 PTS 处理（零偏移）。
        let dts = fields
            .next()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(pts);
        if !pts.is_finite() {
            continue;
        }
        first.get_or_insert((pts, dts));
        min_pts = min_pts.min(pts);
        max_pts = max_pts.max(pts);
        pts_values.push(pts);
    }
    let (first_pts, first_dts) = first?;
    if !min_pts.is_finite() || !max_pts.is_finite() {
        return None;
    }
    Some(VideoTiming {
        min_pts,
        max_pts,
        first_pts,
        first_dts,
        frame_interval: median_frame_interval(&mut pts_values),
    })
}

/// 典型帧间隔：只统计 0 < Δ ≤ 200ms，避开重连/断流造成的秒级空洞。
fn median_frame_interval(pts: &mut [f64]) -> f64 {
    pts.sort_by(f64::total_cmp);
    let mut deltas: Vec<f64> = pts
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|d| *d > 0.0 && *d <= 0.2)
        .collect();
    if deltas.is_empty() {
        return 0.0;
    }
    deltas.sort_by(f64::total_cmp);
    let mid = deltas.len() / 2;
    if deltas.len().is_multiple_of(2) {
        (deltas[mid - 1] + deltas[mid]) / 2.0
    } else {
        deltas[mid]
    }
}

/// 构造 ffprobe 命令（统一 `-v error -of json`）。
fn probe_command(ffprobe: &str, path: &Path, entries: &str) -> Command {
    let mut cmd = Command::new(ffprobe);
    cmd.arg("-v")
        .arg("error")
        .arg("-show_entries")
        .arg(entries)
        .arg("-of")
        .arg("json")
        .arg(path);
    cmd
}

/// 探测一个媒体文件的完整信息。
///
/// 调用方应在 `spawn_blocking` 里调用（本函数内部 `std::thread::sleep` 轮询子进程）。
pub fn probe(ffprobe: &str, path: &Path) -> Result<MediaProbe, ProbeError> {
    probe_with_timeout(
        ffprobe,
        path,
        Duration::from_secs(DEFAULT_PROC_TIMEOUT_SECS),
    )
}

/// 带超时的完整探测。
pub fn probe_with_timeout(
    ffprobe: &str,
    path: &Path,
    timeout: Duration,
) -> Result<MediaProbe, ProbeError> {
    let _guard = in_use();
    let entries = "format=format_name,duration,start_time,bit_rate:\
                   stream=codec_type,codec_name,width,height,avg_frame_rate,r_frame_rate,duration";
    let out = run_with_timeout(probe_command(ffprobe, path, entries), timeout)?;
    parse_probe_json(&out.stdout)
}

/// 展示用探测：TS 直播文件没有索引，`avg_frame_rate` 常为 `0/0`、
/// `r_frame_rate` 会退化成时基 `90000/1`；此时用 `-count_packets` 按
/// 「视频包数 / 视频流时长」估算真实帧率（仅 UI 探测调用，内部校验不走这里）。
pub fn probe_display_with_timeout(
    ffprobe: &str,
    path: &Path,
    timeout: Duration,
) -> Result<MediaProbe, ProbeError> {
    let mut probe = probe_with_timeout(ffprobe, path, timeout)?;
    let needs_fps = probe.video().is_some_and(|v| v.frame_rate().is_none());
    if needs_fps {
        if let Some(fps) = frame_rate_by_packets(ffprobe, path, timeout) {
            if let Some(video) = probe.streams.iter_mut().find(|s| s.is_video()) {
                video.avg_frame_rate = Some(fps);
            }
        }
    }
    Ok(probe)
}

/// 通过视频包数 / 时长估算帧率（流式 TS 无帧率头，只能这样算）。
pub fn frame_rate_by_packets(ffprobe: &str, path: &Path, timeout: Duration) -> Option<f64> {
    let _guard = in_use();
    let mut cmd = Command::new(ffprobe);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-count_packets",
        "-show_entries",
        "stream=duration,nb_read_packets",
        "-of",
        "json",
    ])
    .arg(path);
    let out = run_with_timeout(cmd, timeout).ok()?;
    let value: serde_json::Value = serde_json::from_str(&out.stdout).ok()?;
    let stream = value.get("streams")?.as_array()?.first()?;
    let duration = stream.get("duration").and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
    })?;
    let packets = stream.get("nb_read_packets").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
    })?;
    if duration <= 0.0 || packets == 0 {
        return None;
    }
    let fps = packets as f64 / duration;
    plausible_frame_rate(fps).then_some(fps)
}

/// 只取时长（秒，已减 `start_time`）。
///
/// 比 [`probe`] 少解析流信息，用于合并分组的批量探测。
pub fn duration_secs(ffprobe: &str, path: &Path, timeout: Duration) -> Option<f64> {
    let _guard = in_use();
    let out = run_with_timeout(
        probe_command(ffprobe, path, "format=duration,start_time"),
        timeout,
    )
    .ok()?;
    let probe = parse_probe_json(&out.stdout).ok()?;
    probe.playable_duration()
}

/// 只取分辨率 `WxH`。
pub fn resolution(ffprobe: &str, path: &Path, timeout: Duration) -> Option<String> {
    let _guard = in_use();
    let out = run_with_timeout(
        probe_command(ffprobe, path, "stream=codec_type,width,height"),
        timeout,
    )
    .ok()?;
    parse_probe_json(&out.stdout).ok()?.resolution_str()
}

/// 校验合并产物：必须存在、非空、时长落在期望区间、且有可播轨。
///
/// 期望区间按 `docs/3-专题/18-分片落盘与转移.md` §5.5：
/// `[期望×95% - 2s, 期望×110% + 2s]`。
#[derive(Debug, Clone, PartialEq)]
pub enum VerifyOutcome {
    /// 通过。
    Ok {
        /// 实测时长。
        duration: f64,
    },
    /// 时长低于下界（拼接丢了内容）。
    TooShort {
        /// 实测时长。
        duration: f64,
        /// 期望下界。
        min: f64,
    },
    /// 时长高于上界（重复拼接/时间戳错）。
    TooLong {
        /// 实测时长。
        duration: f64,
        /// 期望上界。
        max: f64,
    },
    /// 探测不出时长或没有可播轨。
    Unplayable {
        /// 失败描述。
        reason: String,
    },
}

impl VerifyOutcome {
    /// 是否通过。
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }
}

/// 时长容差：下界系数 / 上界系数 / 绝对余量（秒）。
pub const VERIFY_LOWER_RATIO: f64 = 0.95;
/// 上界系数。
pub const VERIFY_UPPER_RATIO: f64 = 1.10;
/// 绝对余量（秒）。
pub const VERIFY_MARGIN_SECS: f64 = 2.0;

/// 计算期望区间 `(min, max)`。
pub fn expected_window(expected_secs: f64) -> (f64, f64) {
    let e = expected_secs.max(0.0);
    (
        e * VERIFY_LOWER_RATIO - VERIFY_MARGIN_SECS,
        e * VERIFY_UPPER_RATIO + VERIFY_MARGIN_SECS,
    )
}

/// 判定探测结果是否落在期望区间。
pub fn judge_probe(probe: &MediaProbe, expected_secs: f64) -> VerifyOutcome {
    if !probe.is_playable() {
        let reason = match probe.playable_duration() {
            None => "无可信时长".to_string(),
            Some(d) => format!("时长 {d:.2}s 或轨道构成不满足可播条件"),
        };
        return VerifyOutcome::Unplayable { reason };
    }
    let Some(duration) = probe.playable_duration() else {
        return VerifyOutcome::Unplayable {
            reason: "无可信时长".into(),
        };
    };
    let (min, max) = expected_window(expected_secs);
    if duration < min {
        return VerifyOutcome::TooShort { duration, min };
    }
    if duration > max {
        return VerifyOutcome::TooLong { duration, max };
    }
    VerifyOutcome::Ok { duration }
}

/// 探测 + 判定（合并产物校验的完整入口）。
pub fn verify_output(
    ffprobe: &str,
    path: &Path,
    expected_secs: f64,
    timeout: Duration,
) -> Result<VerifyOutcome, ProbeError> {
    let probe = probe_with_timeout(ffprobe, path, timeout)?;
    Ok(judge_probe(&probe, expected_secs))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn video_timing_csv_parses_span_and_first_packet() {
        // 首包 PTS 0.098 / DTS 0，末帧 PTS 12.05；末尾逗号也要容错。
        let csv = "0.098000,0.000000\n0.143000,0.045000\n0.188000,0.090000\n12.050000,12.005000,\n";
        let t = parse_video_timing_csv(csv).unwrap();
        assert!((t.min_pts - 0.098).abs() < 1e-9);
        assert!((t.max_pts - 12.05).abs() < 1e-9);
        assert!((t.first_pts - 0.098).abs() < 1e-9);
        assert!((t.first_dts - 0.0).abs() < 1e-9);
        assert!((t.comp_offset() - 0.098).abs() < 1e-9);
        assert!(
            (t.frame_interval - 0.045).abs() < 1e-9,
            "{}",
            t.frame_interval
        );
        assert_eq!(parse_video_timing_csv(""), None);
    }

    const MP4_JSON: &str = r#"{
        "streams": [
            {"codec_type":"video","codec_name":"h264","width":1920,"height":1080,
             "avg_frame_rate":"30000/1001","r_frame_rate":"30/1"},
            {"codec_type":"audio","codec_name":"aac"}
        ],
        "format": {"format_name":"mov,mp4,m4a,3gp,3g2,mj2","duration":"12.345000",
                   "start_time":"0.000000","bit_rate":"2500000"}
    }"#;

    const FLV_JSON: &str = r#"{
        "streams": [{"codec_type":"video","codec_name":"h264","width":1280,"height":720,
                     "avg_frame_rate":"25/1","r_frame_rate":"25/1"}],
        "format": {"format_name":"flv","duration":"1723456800.500000",
                   "start_time":"1723456797.200000"}
    }"#;

    #[test]
    fn parses_mp4_probe() {
        let p = parse_probe_json(MP4_JSON).unwrap();
        assert_eq!(p.format_name.as_deref(), Some("mov,mp4,m4a,3gp,3g2,mj2"));
        assert!(p.has_video() && p.has_audio());
        assert_eq!(p.resolution(), Some((1920, 1080)));
        assert_eq!(p.resolution_str().as_deref(), Some("1920x1080"));
        assert!((p.playable_duration().unwrap() - 12.345).abs() < 1e-6);
        assert!(p.is_playable());
        assert!(!p.missing_audio());
    }

    #[test]
    fn flv_absolute_start_time_is_subtracted() {
        let p = parse_probe_json(FLV_JSON).unwrap();
        let d = p.playable_duration().unwrap();
        assert!((d - 3.3).abs() < 1e-6, "真实时长应为 3.3s，得到 {d}");
        assert!(
            p.duration_secs.unwrap() > MAX_REASONABLE_SECS,
            "原始 duration 确实是绝对时间戳"
        );
    }

    #[test]
    fn ts_absolute_pts_keeps_duration() {
        // TS 分片的 format.start_time 是绝对 PTS（如 6554s），duration 已是真实
        // 长度（11.79s）。不能相减，否则得到负数、时长判丢，合并校验的期望时长
        // 会退化成墙钟差，导致整组误判 TooLong。
        let json = r#"{"streams":[{"codec_type":"video"}],
                       "format":{"format_name":"mpegts","duration":"11.791111",
                                 "start_time":"6554.579333"}}"#;
        let p = parse_probe_json(json).unwrap();
        let d = p.playable_duration().unwrap();
        assert!((d - 11.791111).abs() < 1e-6, "TS 真实时长 11.79s，得到 {d}");
    }

    #[test]
    fn absolute_duration_without_start_time_is_rejected() {
        let json = r#"{"streams":[{"codec_type":"video"}],
                       "format":{"duration":"1723456800.5"}}"#;
        let p = parse_probe_json(json).unwrap();
        assert_eq!(
            p.playable_duration(),
            None,
            "无 start_time 的超大 duration 必须判不可信，不能当 20 天"
        );
        assert!(!p.is_playable());
    }

    #[test]
    fn zero_and_negative_durations_are_unplayable() {
        for dur in ["0", "-1.5", "0.1"] {
            let json = format!(
                r#"{{"streams":[{{"codec_type":"video"}}],"format":{{"duration":"{dur}"}}}}"#
            );
            let p = parse_probe_json(&json).unwrap();
            assert!(!p.is_playable(), "duration={dur} 不该可播");
        }
    }

    #[test]
    fn audio_only_is_playable_but_flagged() {
        let json = r#"{"streams":[{"codec_type":"audio"}],
                       "format":{"duration":"30.0"}}"#;
        let p = parse_probe_json(json).unwrap();
        assert!(p.is_playable(), "audio_only 录制是合法输入");
        assert!(!p.missing_audio(), "纯音频不算缺音轨");
    }

    #[test]
    fn video_without_audio_is_playable_but_flagged() {
        let json = r#"{"streams":[{"codec_type":"video"}],
                       "format":{"duration":"30.0"}}"#;
        let p = parse_probe_json(json).unwrap();
        assert!(p.is_playable());
        assert!(p.missing_audio(), "ffmpeg 静默丢音轨必须能被发现");
    }

    #[test]
    fn bad_json_is_reported() {
        let err = parse_probe_json("not json").unwrap_err();
        assert!(matches!(err, ProbeError::BadJson(_)));
    }

    #[test]
    fn zero_dimensions_become_unknown() {
        let json = r#"{"streams":[{"codec_type":"video","width":0,"height":0,
                        "avg_frame_rate":"0/0","r_frame_rate":"25/1"}],
                       "format":{"duration":"5"}}"#;
        let p = parse_probe_json(json).unwrap();
        assert_eq!(p.resolution(), None, "0x0 不是分辨率");
        assert_eq!(p.frame_rate(), Some(25.0), "avg 为 0/0 时回退 r_frame_rate");
    }

    #[test]
    fn rational_parsing() {
        assert!((parse_rational("30000/1001").unwrap() - 29.970_029).abs() < 1e-3);
        assert_eq!(parse_rational("25"), Some(25.0));
        assert_eq!(parse_rational("0/0"), None);
        assert_eq!(parse_rational("30/0"), None);
        assert_eq!(parse_rational(""), None);
        assert_eq!(parse_rational("-25/1"), None);
    }

    #[test]
    fn frame_rate_rejects_ts_timebase_value() {
        let v = StreamInfo {
            codec_type: "video".into(),
            avg_frame_rate: None,
            r_frame_rate: Some(90_000.0),
            ..Default::default()
        };
        assert_eq!(v.frame_rate(), None);
        let ok = StreamInfo {
            codec_type: "video".into(),
            avg_frame_rate: Some(14.8),
            r_frame_rate: Some(90_000.0),
            ..Default::default()
        };
        assert_eq!(ok.frame_rate(), Some(14.8));
    }

    #[test]
    fn frame_rate_degradation() {
        assert_eq!(frame_rate_degraded(Some(30.0), Some(29.0)), Some(false));
        assert_eq!(frame_rate_degraded(Some(30.0), Some(20.0)), Some(true));
        assert_eq!(frame_rate_degraded(None, Some(30.0)), None);
        assert_eq!(frame_rate_degraded(Some(0.0), Some(30.0)), None);
    }

    #[test]
    fn expected_window_matches_doc() {
        let (min, max) = expected_window(100.0);
        assert!((min - 93.0).abs() < 1e-6, "100*0.95-2=93");
        assert!((max - 112.0).abs() < 1e-6, "100*1.10+2=112");
    }

    #[test]
    fn judge_accepts_in_window() {
        let p = parse_probe_json(MP4_JSON).unwrap();
        assert!(matches!(
            judge_probe(&p, 12.0),
            VerifyOutcome::Ok { duration } if (duration - 12.345).abs() < 1e-6
        ));
    }

    #[test]
    fn judge_rejects_short_and_long() {
        let p = parse_probe_json(MP4_JSON).unwrap();
        assert!(matches!(
            judge_probe(&p, 100.0),
            VerifyOutcome::TooShort { .. }
        ));
        assert!(matches!(
            judge_probe(&p, 5.0),
            VerifyOutcome::TooLong { .. }
        ));
    }

    #[test]
    fn judge_rejects_unplayable() {
        let json = r#"{"streams":[],"format":{"duration":"0"}}"#;
        let p = parse_probe_json(json).unwrap();
        assert!(matches!(
            judge_probe(&p, 10.0),
            VerifyOutcome::Unplayable { .. }
        ));
        assert!(!judge_probe(&p, 10.0).is_ok());
    }

    #[test]
    fn stream_duration_is_parsed_for_av_tail() {
        // BIGO 的场景：音频尾比视频长，容器时长被音频拉长。帧率与剪尾都必须
        // 拿到「视频流自身时长」，不能退回容器时长。
        let json = r#"{
            "streams": [
                {"codec_type":"video","avg_frame_rate":"2235/100","duration":"70.528556"},
                {"codec_type":"audio","duration":"94.849320"}
            ],
            "format": {"format_name":"mov,mp4","duration":"96.467325","start_time":"0.000000"}
        }"#;
        let p = parse_probe_json(json).unwrap();
        assert_eq!(p.video_duration(), Some(70.528556));
        assert_eq!(p.audio_duration(), Some(94.849320));
        assert_eq!(p.playable_duration(), Some(96.467325));
    }

    #[test]
    fn empty_json_is_tolerated() {
        let p = parse_probe_json("{}").unwrap();
        assert_eq!(p.streams.len(), 0);
        assert!(!p.is_playable());
        assert_eq!(p.playable_duration(), None);
    }

    #[test]
    fn missing_ffprobe_reports_proc_error() {
        let err = probe(
            "vigilrec-definitely-not-a-real-ffprobe",
            Path::new("/tmp/x.mp4"),
        )
        .unwrap_err();
        assert!(matches!(err, ProbeError::Proc(ProcError::NotFound(_))));
    }
}
