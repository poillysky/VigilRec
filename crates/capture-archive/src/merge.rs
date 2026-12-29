//! run 合并（`docs/3-专题/18-分片落盘与转移.md` §5）。
//!
//! # 顺序不能换
//!
//! ```text
//! 探测各片时长 → 分组 → 逐片归零 → 直拼 → 校验成品 → 落 archive → 删分片
//!                                                        ↑
//!                              校验不通过就在这里返回，**一个分片都不删**
//! ```
//!
//! 校验必须在删分片之前：直拼失败最典型的产物是「时长只有第一片」的坏文件
//! （concat demuxer 遇到编码参数不一致会静默截断）。如果先删分片再校验，坏
//! 产物就是**唯一**留下来的东西——整段内容彻底丢失，且无法重试。所以
//! [`merge_group`] 里删分片是最后一步，且只在 [`VerifyOutcome::Ok`] 之后执行。
//!
//! # 直拼失败直接报错，不偷偷转码
//!
//! `archive_merge_copy=true`（默认，直拼）时只走归零 + `-c copy`：任何一步失败
//! 都直接返回错误、保留源片（不再降级重编码保底）。`archive_merge_copy=false`
//! 是用户显式选择的重编路径，会跳过直拼走 concat filter。
//!
//! # 缺音轨隔离（不产无音轨成品、不剥好片音轨）
//!
//! 组内明确缺音轨的分片直接剔除出合并与清源列表（源文件保留），只对剩余有音轨
//! 分片正常直拼；整组全缺音轨返回 `MergeError::MissingAudio` 并全留源片（`docs/03` §3.6）。

use std::path::{Path, PathBuf};
use std::time::Duration;

use vigilrec_media_ffmpeg::concat::{
    concat_copy_with_durations, concat_reencode_with_audio, normalize_all, normalize_all_frag,
    normalize_all_ts, remux, trim_to_duration, ConcatError, CONCAT_TIMEOUT_SECS,
};
use vigilrec_media_ffmpeg::probe::{self, VerifyOutcome};
use vigilrec_media_ffmpeg::quality::{self, CheckVerdict, QualityConfig};

use crate::finalize::{copy_to, place, remove_session, PlaceError};
use vigilrec_capture_core::run::{
    expected_total_secs, group_parts, FormatSignature, Group, GroupMode, PartFile,
};

/// 「只有容器头」的空片体积上限。
///
/// 断流瞬间切出的残片只有几百字节（FLV 头 + script tag）；超过这个大小却仍
/// 探测不到任何流的片，视为「半截但含数据」（典型是丢了 moov 的 mp4），
/// 必须拒绝合并、保留源片，不能当空片丢掉。
const EMPTY_PART_MAX_BYTES: u64 = 64 * 1024;

/// 是否「只有容器头的空片」：体积很小，且 ffprobe 判不出可播内容——
/// 可播时长缺失、或短于 `probe::MIN_PLAYABLE_SECS`（0.3s）。
///
/// 判据必须用**可播性**而非「时长是否为 None」：实测断流残片会带一个
/// 0.006s 的伪时长（FLV 头 + script tag），按 None 判会漏掉，随后它的
/// `0x0` 分辨率又会在格式签名比较里把整组打成「格式不一致」。
///
/// 注意：探测**失败**（ffprobe 不可用 / 文件彻底无法解析）不算空片——那种情况
/// 无法区分「空」和「半截但有数据」，必须保守拒绝合并、保留源片。
fn is_header_only(pb: &probe::MediaProbe, media: &Path, bytes: u64) -> bool {
    let bytes = std::fs::metadata(media).map(|m| m.len()).unwrap_or(bytes);
    if bytes > EMPTY_PART_MAX_BYTES {
        return false;
    }
    match pb.playable_duration() {
        None => true,
        Some(d) => d < probe::MIN_PLAYABLE_SECS,
    }
}

/// `probe` 失败时的结构兜底：文件是否「只有容器头，没有任何音视频负载」。
///
/// 抖音等平台会在流开头单独下发一个**纯元数据分片**（FLV 头 + `onMetaData`，
/// 没有任何音视频 tag）。它可能几百 KB，超过 [`EMPTY_PART_MAX_BYTES`]，而
/// ffprobe 遇到它直接非零退出（`End of file`），`MediaProbe` 根本拿不到，
/// [`is_header_only`] 无从判断。若仍按 [`MergeError::UnplayablePart`] 拒绝，
/// 这个开录残片会把整组永久卡在 staging，后面的好分片永远不合并、不转移。
///
/// 只有结构扫描**确认**无媒体负载（`Some(true)`）才当空片；`None`（未知容器 /
/// 结构损坏 / 文件过大）保持保守，仍按无法播放拒绝，避免丢掉半截但有数据的片。
fn structurally_header_only(media: &Path) -> bool {
    matches!(
        vigilrec_media::sniff::is_header_only_file(media),
        Some(true)
    )
}

/// 单片可播预检结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartPlayability {
    /// 可播：进合并。
    Playable,
    /// 空片（0 字节 / 仅容器头）：不进合并，可按 `delete_parts` 清理，不算失败。
    Empty,
    /// 自身不可播（半截 / moov 缺失，且不是空片）：不进合并，调用方应判 `failed`
    /// 并保留源片，避免每次启动重试同一组、源片永久滞留 staging。
    Broken,
}

/// 给单片下「可播 / 空片 / 损坏」结论，供合并与归档前剔除共用同一口径。
///
/// 返回结论与探测到的媒体时长（秒）；`ffprobe` 失败时时长为 `None`，由调用方
/// 回退墙钟 / 台账口径。判据与 [`merge_group`] 内部完全一致：
///
/// 1. 0 字节 → [`PartPlayability::Empty`]；
/// 2. `probe` 可播 → [`PartPlayability::Playable`]；
/// 3. `probe` 成功但不可播、且属于「仅容器头」→ [`PartPlayability::Empty`]；
/// 4. `probe` 失败但结构扫描确认「仅容器头」→ [`PartPlayability::Empty`]；
/// 5. 其余不可播 → [`PartPlayability::Broken`]。
pub fn classify_media(ffprobe: &str, media: &Path, bytes: u64) -> (PartPlayability, Option<f64>) {
    let file_bytes = std::fs::metadata(media).map(|m| m.len()).unwrap_or(bytes);
    if file_bytes == 0 {
        return (PartPlayability::Empty, None);
    }
    let probed = probe::probe(ffprobe, media);
    let duration = probed
        .as_ref()
        .ok()
        .and_then(|pb| pb.video_duration().or_else(|| pb.audio_duration()));
    if probed.as_ref().is_ok_and(|x| x.is_playable()) {
        return (PartPlayability::Playable, duration);
    }
    let header_only = match probed.as_ref() {
        Ok(pb) => is_header_only(pb, media, file_bytes),
        Err(_) => structurally_header_only(media),
    };
    if header_only {
        (PartPlayability::Empty, duration)
    } else {
        (PartPlayability::Broken, duration)
    }
}

/// 合并结果。
#[derive(Debug)]
pub enum MergeOutcome {
    /// 产出成品。
    Merged {
        /// 成品路径（archive 内）。
        artifact: PathBuf,
        /// 字节数。
        bytes: u64,
        /// 实际时长（秒）。
        duration_sec: f64,
        /// 合并了几片。
        parts: usize,
        /// 是否走了显式重编（`output.archive_merge_copy=false`）。
        reencoded: bool,
        /// 质量检查是否判可疑（`docs/2-分层设计/10-L3录制核心.md` §7.8）。
        ///
        /// **判可疑不等于删**：成品留在 archive、分片也留着，只标记待人工复核。
        suspect: bool,
        /// 质量检查的失败/告警原因（空表示全通过）。
        quality_reasons: Vec<String>,
        /// 实际参与合并的分片媒体路径（空片/缺音轨片已在合并层剔除，不在其中）。
        kept_media: Vec<PathBuf>,
    },
    /// 单片组：直接搬运，没拼。
    Single {
        /// 成品路径。
        artifact: PathBuf,
        /// 字节数。
        bytes: u64,
        /// 是否标可疑（缺音轨降级时置 true）。
        suspect: bool,
        /// 可疑原因（空表示无）。
        quality_reasons: Vec<String>,
        /// 实际参与归档的分片媒体路径（单片组即该片自身）。
        kept_media: Vec<PathBuf>,
    },
    /// 没有可合并的片。
    Nothing,
}

/// 合并错误。
#[derive(Debug)]
pub enum MergeError {
    /// 归零/直拼/重编码都失败。
    Concat(ConcatError),
    /// 组内某片自身无法播放（半截 / moov 缺失）：整组不拼，源片保留。
    UnplayablePart {
        /// 组内下标。
        index: usize,
    },
    /// 成品校验不通过（**分片已保留**）。
    Verify {
        /// 期望时长（秒）。
        expected: f64,
        /// 判定结果。
        outcome: VerifyOutcome,
    },
    /// 转移失败。
    Place(PlaceError),
    /// 删分片失败（成品已就位，只是源没清掉——记警告，不算致命）。
    Cleanup(PlaceError),
    /// 格式不一致（分辨率/编码变了，不能直拼）。
    FormatMismatch {
        /// 第几片（组内下标）。
        index: usize,
    },
    /// 清单缺片超阈值，按 `block` 策略阻断合并（**一个源片都没删、没跑 ffmpeg**）。
    MissingFragments {
        /// 清单声明片数（实到 + 缺口）。
        declared: u64,
        /// 实到片数。
        arrived: u64,
        /// 缺口片数。
        missing: u64,
        /// 触发阈值（缺口占比上限）。
        max_ratio: f64,
    },
    /// 组内全部分片均缺少音轨（或单片缺音轨）：拒绝产出无音轨合并成品，源片全部保留。
    MissingAudio,
    /// `preserved` 口径的时间轴处理失败（分片里没有 `tfdt` / 平移溢出），
    /// 由调用方把**整组**降级到 `compressed` 口径，绝不产出坏文件。
    TimelineShift {
        /// 组内第几片（跳过空片后的下标）。
        index: usize,
        /// 失败原因。
        detail: String,
    },
}

impl std::fmt::Display for MergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Concat(e) => write!(f, "{e}"),
            Self::UnplayablePart { index } => write!(
                f,
                "第 {} 片自身无法播放（半截 / 缺 moov），整组不合并、源片已保留",
                index + 1
            ),
            Self::Verify { expected, outcome } => {
                write!(f, "成品校验不通过（期望 {expected:.1}s）：{outcome:?}")
            }
            Self::Place(e) => write!(f, "归档转移失败：{e}"),
            Self::Cleanup(e) => write!(f, "清理分片失败：{e}"),
            Self::FormatMismatch { index } => {
                write!(f, "组内第 {index} 片格式与首片不一致，不能直拼")
            }
            Self::MissingFragments {
                declared,
                arrived,
                missing,
                max_ratio,
            } => write!(
                f,
                "清单缺片 {missing}/{declared}（实到 {arrived}）超过阈值 {}%，按缺片守卫 block 阻断合并，源片已保留",
                max_ratio * 100.0
            ),
            Self::MissingAudio => {
                write!(f, "分片缺少音轨，拒绝产出无音轨合并成品（源片已保留）")
            }
            Self::TimelineShift { index, detail } => write!(
                f,
                "preserved 时间轴处理失败（第 {} 片：{detail}），整组降级到 compressed 合并",
                index + 1
            ),
        }
    }
}

impl std::error::Error for MergeError {}

impl From<ConcatError> for MergeError {
    fn from(e: ConcatError) -> Self {
        Self::Concat(e)
    }
}

impl From<PlaceError> for MergeError {
    fn from(e: PlaceError) -> Self {
        Self::Place(e)
    }
}

/// 缺片守卫策略（`docs/03` §4.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingGuardPolicy {
    /// 不检查。
    Off,
    /// 缺口超阈值只告警，继续合并。
    Warn,
    /// 缺口超阈值阻断合并，组内源片全留。
    Block,
}

/// 合并前缺片守卫配置。
///
/// 输入是组内各 part 的会话台账（`PartFile::declared_frags` /
/// `PartFile::missing_frags`）：清单声明片数 = 实到 + 缺口。台账缺失时声明片数为
/// 0，守卫不触发（不知道 ≠ 没缺片，但也不能凭空按「全缺」处理）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MissingGuard {
    /// 策略。
    pub policy: MissingGuardPolicy,
    /// 触发守卫的缺口占比上限（缺口 ÷ 声明片数）。
    pub max_ratio: f64,
}

impl Default for MissingGuard {
    /// 默认关：`MergeConfig::new` 的其它调用方（finalize 尾片等）行为不变，
    /// 由引擎按 `output.archive_merge_missing_guard` 显式打开。
    fn default() -> Self {
        Self {
            policy: MissingGuardPolicy::Off,
            max_ratio: 0.05,
        }
    }
}

impl MissingGuard {
    /// 由配置构造（`output.archive_merge_missing_guard` / `..._max_ratio`）。
    pub fn from_config(mode: &str, max_ratio: f64) -> Self {
        let policy = match mode.trim().to_ascii_lowercase().as_str() {
            "off" => MissingGuardPolicy::Off,
            "block" => MissingGuardPolicy::Block,
            _ => MissingGuardPolicy::Warn,
        };
        Self {
            policy,
            max_ratio: if max_ratio.is_finite() {
                max_ratio.clamp(0.0, 1.0)
            } else {
                0.05
            },
        }
    }

    /// 是否触发（策略为 `off`、台账未知、无缺口、或占比未超阈值都不触发）。
    pub fn triggered(&self, missing: u64, declared: u64) -> bool {
        if self.policy == MissingGuardPolicy::Off || declared == 0 || missing == 0 {
            return false;
        }
        missing as f64 / declared as f64 > self.max_ratio
    }
}

/// 合并成品的时间轴口径（`output.archive_merge_timeline`，`docs/03` §4.0）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimelineMode {
    /// **默认**：以原始直播时间轴为基座——各片 `tfdt` 平移到清单累计位置，断流空洞
    /// 保留，成品时长 ≈ 直播跨度（对账 / 二次剪辑用；对齐 refs 的 tfdt 基座）。
    #[default]
    Preserved,
    /// 旧行为：每片 `-reset_timestamps 1` 归零后拼接，空洞压掉，成品时长 ≈ 可播
    /// 时长之和（纯回看）。
    Compressed,
}

impl TimelineMode {
    /// 由配置构造（`output.archive_merge_timeline`）。
    ///
    /// 只有明确写 `compressed` 才压缩；空串/非法值（`validate` 已拦截）按默认
    /// `preserved`——默认口径宁可「多留一段空洞」也不要悄悄改语义。
    pub fn from_config(mode: &str) -> Self {
        if mode.trim().eq_ignore_ascii_case("compressed") {
            Self::Compressed
        } else {
            Self::Preserved
        }
    }
}

/// 墙钟跨度与容器探测时长之间允许的常规偏差（秒）。
///
/// TS/FLV 的容器时长包含起始 PTS 偏移与关键帧切点对齐，与「下一片开写时刻 -
/// 本片开写时刻」常有 1~3 秒的正常差；旧实现这里按 0.5s 判定直接把正常多片 FLV
/// 判成「时间轴退化」并 WARN。5s 内视为同一片的基准差：取本片时长、不计退化；
/// 超过 5s 的倒挂（时钟回拨/乱序）才计退化并告警。
const WALL_MEDIA_TOLERANCE_SECS: f64 = 5.0;

/// `preserved` 口径的时间轴计划（纯计算，不碰文件、不启 ffmpeg）。
///
/// 组内第 i 片的时间轴位置 = 前 i 片占用跨度的累计和；跨度按
/// [`plan_preserved_by_timeline`]（清单累计位置）→ [`plan_preserved`]（墙钟跨度）
/// → 按片时长累加 的优先级取（`docs/03` §4.0）。
#[derive(Debug, Clone, PartialEq)]
struct PreservedPlan {
    /// 每片 `tfdt` 的目标累计偏移（毫秒），与组内片数等长。
    offsets_ms: Vec<u64>,
    /// concat list 的 `duration` 指令（推进到下一片的时间，秒）；最后一项为 `None`。
    durations: Vec<Option<f64>>,
    /// 预计成品时长（秒）= 末片累计偏移 + 末片时长 ≈ 直播跨度。
    total_secs: f64,
    /// 带空洞（跨度 > 本片时长）的片数。
    gaps: usize,
    /// 拿不到墙钟跨度/明显倒挂（偏差超过 `WALL_MEDIA_TOLERANCE_SECS`）、退化成本片时长累加的片数。
    degraded: usize,
}

/// `preserved` 失败后是否应把**整组**降级到 `compressed`（纯策略函数）。
///
/// 只在「本次确实按 preserved 口径尝试过（有 plan）」且「没走重编码保底」时才降级；
/// 其它失败（缺片阻断、格式不一致、真拼不出来）维持原错误语义，不许被这里吞掉。
fn should_fall_back_to_compressed(err: &MergeError, has_plan: bool, need_reencode: bool) -> bool {
    has_plan && !need_reencode && matches!(err, MergeError::TimelineShift { .. })
}

/// 计算 `preserved` 口径的时间轴计划。
///
/// - `starts_ms[i]`：第 i 片自己的开始时刻（墙钟毫秒）；未知给 `None`。
/// - `media_secs[i]`：第 i 片的真实容器时长（秒）；未知给 `None`。
///
/// 规则（`docs/03` §4.0）：
/// 1. `span[i] = 下一片起始 - 本片起始`（末片用本片时长），**含断流空洞**；
/// 2. `span[i]` 不得小于本片时长（墙钟回拨 / part 乱序时夹回本片时长，避免时间轴倒退）；
/// 3. 拿不到墙钟跨度 → 退化为本片时长，并计入 `degraded` 让调用方 WARN。
fn plan_preserved(starts_ms: &[Option<i64>], media_secs: &[Option<f64>]) -> PreservedPlan {
    let n = media_secs.len();
    let mut offsets_ms = Vec::with_capacity(n);
    let mut durations = Vec::with_capacity(n);
    let mut gaps = 0usize;
    let mut degraded = 0usize;
    let mut cursor_secs = 0.0f64;

    for i in 0..n {
        let media = media_secs
            .get(i)
            .copied()
            .flatten()
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(0.0);
        let span = if i + 1 < n {
            match (
                starts_ms.get(i).copied().flatten(),
                starts_ms.get(i + 1).copied().flatten(),
            ) {
                (Some(a), Some(b)) if b > a => {
                    let wall = (b - a) as f64 / 1000.0;
                    if wall + 0.5 < media {
                        // 墙钟跨度比容器时长还短：夹回本片时长，时间轴宁可「紧一点」
                        // 也不能倒退。偏差在容忍带内（TS 起始偏移/关键帧切点）属正常，
                        // 只有明显倒挂才计入退化并让调用方 WARN。
                        if wall + WALL_MEDIA_TOLERANCE_SECS < media {
                            degraded += 1;
                        }
                        media
                    } else {
                        if wall > media + 0.5 {
                            gaps += 1;
                        }
                        wall
                    }
                }
                _ => {
                    degraded += 1;
                    media
                }
            }
        } else {
            media
        };
        offsets_ms.push(secs_to_ms(cursor_secs));
        cursor_secs += span.max(0.0);
        durations.push(if i + 1 < n { Some(span.max(0.0)) } else { None });
    }

    PreservedPlan {
        offsets_ms,
        durations,
        total_secs: cursor_secs,
        gaps,
        degraded,
    }
}

/// 秒 → 毫秒（四舍五入，负数/非有限值夹到 0）。偏移只用于 tfdt 平移，1ms 精度足够。
fn secs_to_ms(secs: f64) -> u64 {
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    (secs * 1000.0).round().max(0.0) as u64
}

/// 清单口径的偏移容忍度（毫秒）：下一片起点比本片终点早的量不超过它就不算矛盾。
///
/// 清单位置是录制侧按 `#EXTINF` 累加出来的，与 ffprobe 实测时长天然有几十~几百
/// 毫秒的差（末片帧对齐、AAC 填充）。0.5s 足够容掉正常抖动，又能抓住「时钟回拨/
/// 台账写错」这种秒级以上矛盾。
const TIMELINE_TOLERANCE_MS: i64 = 500;

/// 按**清单累计位置**算 `preserved` 偏移（最高优先级口径，`docs/03` §4.0）。
///
/// - `positions_ms[i]`：第 i 片首帧在清单时间轴上的累计位置（毫秒）；
///   `None` = 该片没有清单台账（旧 `.idx` / 非 HLS 协议）。
/// - `media_secs[i]`：第 i 片真实容器时长（秒）；调用方保证全部已知且 > 0。
///
/// 规则：
/// 1. 只要有一片带位置就按清单口径，**整组统一**；缺的片用「相邻片位置 + 该片
///    时长」补齐（向前/向后各补一段），补不出（全组都没有）返回 `None`；
/// 2. 位置差即跨度，天然含缺口——录制侧已经把缺序号按目标时长补进累计；
/// 3. **一致性校验**：不单调、或下一片起点比本片终点早超过
///    [`TIMELINE_TOLERANCE_MS`] 判为矛盾 → 返回 `None` 让调用方回落墙钟口径，
///    绝不产出倒退的时间轴。
fn plan_preserved_by_timeline(
    positions_ms: &[Option<u64>],
    media_secs: &[Option<f64>],
) -> Option<PreservedPlan> {
    let n = media_secs.len();
    if n == 0 || positions_ms.len() != n {
        return None;
    }
    let media_ms: Vec<i64> = media_secs
        .iter()
        .map(|s| {
            s.filter(|d| d.is_finite() && *d > 0.0)
                .map(|d| secs_to_ms(d) as i64)
        })
        .collect::<Option<Vec<i64>>>()?;
    if media_ms.iter().any(|ms| *ms <= 0) {
        return None;
    }
    let anchor = positions_ms
        .iter()
        .position(Option::is_some)
        .map(|i| (i, positions_ms[i].unwrap_or(0) as i64))?;

    // 补齐：锚点之前按「减本片时长」倒推，锚点之后按「加本片时长」顺推。
    let mut pos = vec![0i64; n];
    pos[anchor.0] = anchor.1;
    for i in (0..anchor.0).rev() {
        pos[i] = pos[i + 1].saturating_sub(media_ms[i]);
    }
    for i in anchor.0 + 1..n {
        pos[i] = match positions_ms[i] {
            Some(v) => v as i64,
            None => pos[i - 1].saturating_add(media_ms[i - 1]),
        };
    }

    // 一致性校验：不单调 / 与片时长矛盾 → 整组回落（WARN 由调用方打）。
    for i in 1..n {
        if pos[i] < pos[i - 1] {
            return None;
        }
    }
    for i in 0..n - 1 {
        if pos[i + 1] + TIMELINE_TOLERANCE_MS < pos[i].saturating_add(media_ms[i]) {
            return None;
        }
    }

    let base = pos[0];
    let offsets_ms: Vec<u64> = pos
        .iter()
        .map(|p| u64::try_from(p.saturating_sub(base)).unwrap_or(0))
        .collect();
    let mut durations = Vec::with_capacity(n);
    let mut gaps = 0usize;
    for i in 0..n {
        if i + 1 < n {
            let span_ms = pos[i + 1].saturating_sub(pos[i]);
            if span_ms > media_ms[i] + TIMELINE_TOLERANCE_MS {
                gaps += 1;
            }
            durations.push(Some(span_ms as f64 / 1000.0));
        } else {
            durations.push(None);
        }
    }
    let total_ms = offsets_ms
        .last()
        .map(|off| *off as i64)
        .unwrap_or(0)
        .saturating_add(media_ms[n - 1]);
    Some(PreservedPlan {
        offsets_ms,
        durations,
        total_secs: total_ms as f64 / 1000.0,
        gaps,
        degraded: 0,
    })
}

/// 合并配置。
#[derive(Debug, Clone, PartialEq)]
pub struct MergeConfig {
    /// ffmpeg 可执行文件。
    pub ffmpeg: String,
    /// ffprobe 可执行文件。
    pub ffprobe: String,
    /// 分组模式。
    pub mode: GroupMode,
    /// 成品容器（`output.container`，默认 `mp4`）。
    ///
    /// 单片搬运要看它决定「能不能直接 rename」；换封装/重编码也用它的扩展名
    /// 钉 ffmpeg 的 muxer——不钉的话 FLV 源会输出 FLV 字节却叫 `.mp4`。
    pub archive_container: String,
    /// part 间隔超过它强制分组（秒）。
    pub gap_sec: f64,
    /// 合并后删已消费分片。
    pub delete_parts: bool,
    /// `true`（默认，直拼）：只走归零 + `-c copy`，失败直接返回错误、保留源片。
    /// `false`（重编）：用户显式选择，跳过直拼直接 concat filter 重编码。
    /// 对齐 `output.archive_merge_copy`；不存在「直拼失败自动重编」的兜底。
    pub copy: bool,
    /// 单次 ffmpeg 调用超时。
    pub timeout: Duration,
    /// 工作目录（放 list 与归零中间产物）。
    pub work_dir: PathBuf,
    /// 质量检查配置；`None` 只做时长校验，不做解码抽检/黑屏静音。
    pub quality: Option<QualityConfig>,
    /// 合并前缺片守卫（`docs/03` §4.3）；默认 `off`，由引擎按配置打开。
    pub missing_guard: MissingGuard,
    /// 时间轴口径（`output.archive_merge_timeline`，`docs/03` §4.0）。
    pub timeline: TimelineMode,
}

impl MergeConfig {
    /// 由配置构造。
    pub fn new(
        ffmpeg: impl Into<String>,
        ffprobe: impl Into<String>,
        mode: GroupMode,
        gap_sec: i64,
        delete_parts: bool,
        work_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            ffmpeg: ffmpeg.into(),
            ffprobe: ffprobe.into(),
            mode,
            archive_container: "mp4".to_string(),
            gap_sec: if gap_sec > 0 { gap_sec as f64 } else { 0.0 },
            delete_parts,
            copy: true,
            timeout: Duration::from_secs(CONCAT_TIMEOUT_SECS),
            work_dir: work_dir.into(),
            quality: None,
            missing_guard: MissingGuard::default(),
            timeline: TimelineMode::default(),
        }
    }

    /// 成品容器（`output.container`）。单片搬运、换封装、重编码三条路径都用它。
    pub fn with_archive_container(mut self, container: impl Into<String>) -> Self {
        self.archive_container = container.into();
        self
    }

    /// 设置合并方式（`output.archive_merge_copy`）：`true` = 只直拼（失败报错），
    /// `false` = 用户显式选择的重编路径。
    pub fn with_copy(mut self, copy: bool) -> Self {
        self.copy = copy;
        self
    }

    /// 挂上质量检查（`docs/2-分层设计/10-L3录制核心.md` §7.8）。
    pub fn with_quality(mut self, quality: QualityConfig) -> Self {
        self.quality = Some(quality);
        self
    }

    /// 挂上缺片守卫（`docs/03` §4.3）。
    pub fn with_missing_guard(mut self, guard: MissingGuard) -> Self {
        self.missing_guard = guard;
        self
    }

    /// 设置时间轴口径（`output.archive_merge_timeline`，`docs/03` §4.0）。
    pub fn with_timeline(mut self, timeline: TimelineMode) -> Self {
        self.timeline = timeline;
        self
    }
}

/// 组内分片对账：返回 `(声明片数, 缺口片数)`（`docs/03` §4.3）。
///
/// 每个 part 的缺口先夹到它的声明片数内，避免台账脏数据（`missing > declared`）
/// 把占比算成负数或超过 1。
fn tally_fragments(parts: &[PartFile]) -> (u64, u64) {
    let mut declared = 0u64;
    let mut missing = 0u64;
    for p in parts {
        declared = declared.saturating_add(p.declared_frags);
        missing = missing.saturating_add(p.missing_frags.min(p.declared_frags));
    }
    (declared, missing)
}

/// 这个 part 直接搬进 archive 时，字节是否已经是目标容器。
///
/// `Unknown` **不算匹配**：认不出来的文件不能靠 rename 当成归档成品
/// （半截 mp4 / 空文件都会落到这个分支），必须交给换封装/直拼去处理。
fn part_matches_archive(kind: vigilrec_media::ContainerKind, want: &str) -> bool {
    !matches!(kind, vigilrec_media::ContainerKind::Unknown) && kind.as_str() == want
}

/// 画幅（横/竖）。宽高缺失或为 0 时返回 `None`（无法判定，不参与比较）。
fn orientation(width: Option<u32>, height: Option<u32>) -> Option<bool> {
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(h > w),
        _ => None,
    }
}

/// 合并一组 part 到一个成品。
///
/// `dest` 是 archive 里的目标路径（由 `layout.archive_path` 渲染）。同名冲突
/// 由 [`place`] 处理。`work_dir` 用于放 concat list 与归零中间产物，函数返回
/// 前会清理。
pub fn merge_group(
    cfg: &MergeConfig,
    group: &[PartFile],
    dest: &Path,
    work_dir: &Path,
) -> Result<MergeOutcome, MergeError> {
    if group.is_empty() {
        return Ok(MergeOutcome::Nothing);
    }

    // 单片：直接搬（非 mp4 先换封装），不经 concat
    //
    // `delete_parts=false` 时用 copy 而不是 move：源要保留，成品也要完整。
    if group.len() == 1 {
        let p = &group[0];
        // 只有容器头的空片（断流瞬间切出的几百字节 FLV/MP4）没有任何音视频流，
        // 搬进 archive 或换封装都只会产出打不开的文件。直接清掉，按「无片」返回。
        // `probe` 失败时（纯元数据分片会触发）再用字节结构兜底判一次，避免
        // 把「只有 onMetaData、没有一帧媒体」的 descriptor part 当成坏片。
        let probed_single = probe::probe(&cfg.ffprobe, &p.media);
        let header_only = match &probed_single {
            Ok(pb) => is_header_only(pb, &p.media, p.bytes),
            Err(_) => structurally_header_only(&p.media),
        };
        if header_only {
            tracing::warn!(
                media = %p.media.display(),
                bytes = p.bytes,
                "空分片（仅容器头，无音视频流），不入库"
            );
            if cfg.delete_parts {
                let _ = remove_session(&p.media, &p.index);
            }
            return Ok(MergeOutcome::Nothing);
        }
        // 单片缺音轨：不产无音轨合并成品、不删源片，交由上层判隔离/保留。
        if matches!(&probed_single, Ok(pb) if !pb.has_audio()) {
            tracing::warn!(
                media = %p.media.display(),
                "单片缺少音轨：拒绝产出无音轨成品，源片保留"
            );
            return Err(MergeError::MissingAudio);
        }
        // **不能只看扩展名**：HLS 的 staging 一律叫 `.mp4`，真实字节可能是 TS
        // （经典 TS 分片 / 平台线路不同）。只看扩展名会把 TS 原样搬成 `.mp4`，
        // 播放器按 mp4 解析直接打不开。这里以 ffprobe 的真实容器为准；探测失败
        // （ffprobe 缺失 / 非法样本）才退回扩展名，与旧行为一致。
        // 归档目标容器由调用方给（`output.container`）：切片一律搬成它，不是
        // 搬成「mp4」。硬编码 mp4 会在 `output.container` 改成 ts/flv 时
        // 出现「字节是 ts、扩展名是 mp4」的错位。
        let want = cfg.archive_container.as_str();
        // 先看文件头（纯 Rust、不启子进程），头里认不出来再用 ffprobe 复核。
        // 只在「疑似已经是目标容器」时复核：这种判定放行后就直接 rename，错判
        // 会把 FLV 冒充成 mp4 落进 archive，代价比多跑一次 ffprobe 大得多。
        let sniffed = vigilrec_media::sniff_file(&p.media);
        let is_mp4 = if matches!(sniffed, vigilrec_media::ContainerKind::Unknown) {
            match probe::probe(&cfg.ffprobe, &p.media) {
                Ok(x) => x
                    .format_name
                    .as_deref()
                    .map(|f| {
                        f.split(',')
                            .any(|part| matches!(part.trim(), "mp4" | "mov"))
                    })
                    .unwrap_or(false),
                // ffprobe 也认不出来：一律走换封装，不靠扩展名猜。
                Err(_) => false,
            }
        } else {
            part_matches_archive(sniffed, want)
        };
        let placed = if is_mp4 {
            if cfg.delete_parts {
                place(&p.media, dest)?
            } else {
                copy_to(&p.media, dest)?
            }
        } else {
            std::fs::create_dir_all(work_dir)
                .map_err(|e| MergeError::Concat(ConcatError::List(e)))?;
            // 中间名必须带**目标**容器扩展名：`-f` 由扩展名推导（见
            // `concat::muxer_args`），写死 `.mp4` 就等于写死输出容器。
            let remuxed = work_dir.join(format!("remux.{want}"));
            match remux(&cfg.ffmpeg, &p.media, &remuxed, cfg.timeout) {
                Ok(_) => {
                    if cfg.delete_parts {
                        place(&remuxed, dest)?
                    } else {
                        copy_to(&remuxed, dest)?
                    }
                }
                // ffmpeg 不可用/换封装失败：TS 容器走纯 Rust TsDemuxer 兜底。
                // 探测确认可播就原样保留 TS（红线 P8：零转码、零 remux），
                // 否则维持原失败语义——分片留着、不落半成品到 archive。
                Err(e) => {
                    let keepable = vigilrec_capture_core::ts_probe::is_keepable_raw_ts(&p.media);
                    let should_keep = keepable.unwrap_or_else(|pe| {
                        tracing::warn!(
                            media = %p.media.display(),
                            error = %pe,
                            "TS 纯 Rust 兜底探测失败，维持原合并失败"
                        );
                        false
                    });
                    if !should_keep {
                        return Err(MergeError::Concat(e));
                    }
                    let raw_dest = dest.with_extension("ts");
                    tracing::warn!(
                        media = %p.media.display(),
                        artifact = %raw_dest.display(),
                        error = %e,
                        "ffmpeg 换封装失败，纯 Rust TS 探测确认可播，保留原始 TS 容器（零转码）"
                    );
                    if cfg.delete_parts {
                        place(&p.media, &raw_dest)?
                    } else {
                        copy_to(&p.media, &raw_dest)?
                    }
                }
            }
        };
        if cfg.delete_parts {
            let _ = remove_session(&p.media, &p.index);
        }
        return Ok(MergeOutcome::Single {
            artifact: placed.dest,
            bytes: placed.bytes,
            suspect: false,
            quality_reasons: Vec::new(),
            kept_media: vec![p.media.clone()],
        });
    }

    // 合并前缺片对账（`docs/03` §4.3）：清单层缺口（滑窗滑出 / 重试耗尽）只有会话
    // 台账知道，合并层不核对就会把「有空洞的短内容」当正常成品入库。
    //
    // 只判多片组：单片组的合并只是搬运原件，文件本身就是录到的全部内容，阻断没有
    // 意义。判定放在空片过滤**之前**，0 字节 / 仅容器头空片的跳过规则不受影响。
    let (declared_frags, missing_frags) = tally_fragments(group);
    if cfg.missing_guard.triggered(missing_frags, declared_frags) {
        let arrived = declared_frags.saturating_sub(missing_frags);
        match cfg.missing_guard.policy {
            MissingGuardPolicy::Block => {
                tracing::warn!(
                    declared = declared_frags,
                    arrived,
                    missing = missing_frags,
                    max_ratio = cfg.missing_guard.max_ratio,
                    "清单缺片超阈值，按 block 策略阻断合并（源片全留）"
                );
                return Err(MergeError::MissingFragments {
                    declared: declared_frags,
                    arrived,
                    missing: missing_frags,
                    max_ratio: cfg.missing_guard.max_ratio,
                });
            }
            MissingGuardPolicy::Warn => tracing::warn!(
                declared = declared_frags,
                arrived,
                missing = missing_frags,
                max_ratio = cfg.missing_guard.max_ratio,
                "清单缺片超阈值，按 warn 策略继续合并（成品会带空洞）"
            ),
            MissingGuardPolicy::Off => {}
        }
    }

    // 多片：先确认每片都能播（可播预检），再确认格式一致
    //
    // 可播预检必须在归零/直拼**之前**：切片节点把前一片封口后流立刻断，会留下
    // 一个只有 init、没有 moov/fragment 的半截文件。这种片进 concat 只会得到
    // `moov atom not found`（退出码 183），而且会把整组合并拖失败、源片全留。
    // 单片分支早就做了这件事，多片分支此前只比签名——半截片照样被塞进 concat。
    let mut signatures: Vec<Option<FormatSignature>> = Vec::with_capacity(group.len());
    // 每片是否有音轨：Agora 音视频分轨，个别分片可能没有音频流（音频订阅晚到）。
    // 过滤掉「只有容器头、没有任何流」的空片与明确缺音轨的分片：明确缺音轨的片
    // 源文件保留（不进 kept → 不进 sources → 绝不删除），不参与合并、不剥好片音轨。
    let mut skipped_no_audio = 0usize;
    // 它自身不可播，但组内其它片是好的。以前这种片会让整组永久卡在 staging，
    // 现在跳过它继续合并（`delete_parts` 时顺手清掉）。
    let mut kept: Vec<PartFile> = Vec::with_capacity(group.len());
    // 每个保留分片的**媒体时长**。墙钟时长在断流/重连时会包含空洞（BIGO 原生
    // 时钟跳变后一个 part 墙钟 22s、媒体只有 19s），拿它当合并期望会把正常
    // 成品判成 TooShort，整组卡在 staging 永远合不了。探测成功时优先用媒体时长。
    let mut probed_secs: Vec<Option<f64>> = Vec::with_capacity(group.len());
    // 每个被保留分片在原 `group` 里的下标：`FormatMismatch` 回传原组下标，
    // 让调用方能按原 slice 正确二分（跳过空片后 kept 下标与 group 不再一致）。
    let mut kept_orig: Vec<usize> = Vec::with_capacity(group.len());
    for (i, p) in group.iter().enumerate() {
        // 0 字节分片（轮转后立刻断连/收尾，一帧都没写进去）不可探测；直接跳过，
        // 否则 `probe` 失败会走 `UnplayablePart`，整组永久卡在 staging。
        let file_bytes = std::fs::metadata(&p.media)
            .map(|m| m.len())
            .unwrap_or(p.bytes);
        if file_bytes == 0 {
            tracing::warn!(
                media = %p.media.display(),
                "空分片（0 字节，无任何媒体），跳过合并"
            );
            if cfg.delete_parts {
                let _ = remove_session(&p.media, &p.index);
            }
            continue;
        }
        let probed = probe::probe(&cfg.ffprobe, &p.media);
        // 用「可播」而不是「有时长」：0.006s 的伪时长残片必须落入空片分支，
        // 否则它的 0x0 分辨率会让格式签名比较把整组判成不一致。
        let playable = probed.as_ref().is_ok_and(|x| x.is_playable());
        if !playable {
            // `probe` 成功用可播时长判；失败则回到字节结构，识别「只有
            // onMetaData、没有一帧媒体」的 descriptor part（ffprobe 对它
            // 直接 `End of file`，拿不到 `MediaProbe`）。
            let header_only = match probed.as_ref() {
                Ok(pb) => is_header_only(pb, &p.media, file_bytes),
                Err(_) => structurally_header_only(&p.media),
            };
            if header_only {
                tracing::warn!(
                    media = %p.media.display(),
                    bytes = p.bytes,
                    "空分片（仅容器头，无音视频流），跳过合并"
                );
                if cfg.delete_parts {
                    let _ = remove_session(&p.media, &p.index);
                }
                continue;
            }
            return Err(MergeError::UnplayablePart { index: i });
        }
        if !probed.as_ref().is_ok_and(|pb| pb.audio().is_some()) {
            skipped_no_audio += 1;
            tracing::warn!(
                media = %p.media.display(),
                session_id = p.session_id,
                "分片缺少音轨：剔除出合并并保留源文件，不影响同组其余有音轨分片"
            );
            continue;
        }
        probed_secs.push(
            probed
                .as_ref()
                .ok()
                .and_then(|pb| pb.video_duration().or_else(|| pb.audio_duration())),
        );
        signatures.push(probed.ok().map(|x| FormatSignature::from_probe(&x)));
        kept_orig.push(i);
        kept.push(p.clone());
    }
    if kept.is_empty() {
        if skipped_no_audio > 0 {
            return Err(MergeError::MissingAudio);
        }
        return Ok(MergeOutcome::Nothing);
    }
    if kept.len() == 1 {
        // 空片被剔除后只剩一片：回到单片路径（搬运/换封装），不为一片走 concat。
        return merge_group(cfg, &kept, dest, work_dir);
    }
    // 编码或画幅不一致 = 真的不能拼，硬失败二分；**同编码、同画幅但分辨率不同**
    // 不做二分（那会把一场直播切出几十个碎片），改为 TS 归一化后直拼。
    // 帧率波动也不再触发重编码：直拼按各片真实时长推进，接缝不会卡顿。
    let mut same_resolution = true;
    if let Some(first) = signatures.first().and_then(|s| s.as_ref()) {
        for (i, sig) in signatures.iter().enumerate().skip(1) {
            if let Some(s) = sig {
                if first.vcodec != s.vcodec {
                    let orig = kept_orig.get(i).copied().unwrap_or(i);
                    return Err(MergeError::FormatMismatch { index: orig });
                }
                // 横竖画幅切换无法用「同一条视频流」表达，必须分组。
                if let (Some(a), Some(b)) = (
                    orientation(first.width, first.height),
                    orientation(s.width, s.height),
                ) {
                    if a != b {
                        let orig = kept_orig.get(i).copied().unwrap_or(i);
                        return Err(MergeError::FormatMismatch { index: orig });
                    }
                }
                if first.width != s.width || first.height != s.height {
                    same_resolution = false;
                }
            }
        }
    }

    let wall_expected = expected_total_secs(&kept);
    let media_expected = probed_secs
        .iter()
        .copied()
        .collect::<Option<Vec<f64>>>()
        .map(|secs| secs.iter().sum::<f64>())
        .filter(|secs| *secs > 0.0);
    let expected = media_expected.unwrap_or(wall_expected);
    let extra_reasons: Vec<String> = Vec::new();
    std::fs::create_dir_all(work_dir).map_err(|e| MergeError::Concat(ConcatError::List(e)))?;
    let inputs: Vec<PathBuf> = kept.iter().map(|p| p.media.clone()).collect();

    // 合并方式显式二选一：`copy=true` 只直拼（失败直接报错、不降级重编）；
    // `copy=false` 是用户显式选择的重编。时间轴口径（`docs/03` §4.0）：
    // `preserved` 先算好每片在直播时间轴上的位置；重编路径会压掉空洞，不能按
    // preserved 的跨度校验，故仅直拼时计算 plan。
    let need_reencode = !cfg.copy;
    let plan = if cfg.timeline == TimelineMode::Preserved && !need_reencode {
        build_plan(&kept, &probed_secs)
    } else {
        None
    };
    let expected = plan
        .as_ref()
        .map(|p| p.total_secs)
        .filter(|secs| *secs > 0.0)
        .unwrap_or(expected);
    let attempt = run_concat(
        cfg,
        &inputs,
        work_dir,
        expected,
        &ConcatPolicy {
            need_reencode,
            same_resolution,
            plan: plan.as_ref(),
        },
    );
    let (produced, reencoded, expected) = match attempt {
        Ok(v) => v,
        // `preserved` 的时间轴处理失败（分片里没有 tfdt / 平移溢出）：**整组**降级到
        // `compressed` 口径继续合，不许因为口径问题把整组卡在 staging，更不许产坏文件。
        Err(ref e) if should_fall_back_to_compressed(e, plan.is_some(), need_reencode) => {
            if let MergeError::TimelineShift { index, detail } = e {
                tracing::warn!(
                    parts = inputs.len(),
                    index = *index,
                    detail = %detail,
                    "preserved 时间轴处理失败，整组降级到 compressed 口径（每片归零后拼接）"
                );
            }
            let compressed_expected = media_expected.unwrap_or(wall_expected);
            run_concat(
                cfg,
                &inputs,
                work_dir,
                compressed_expected,
                &ConcatPolicy {
                    need_reencode,
                    same_resolution,
                    plan: None,
                },
            )?
        }
        // 直拼失败直接报错并保留源片，绝不降级重编码。
        Err(e) => return Err(e),
    };

    // preserved 直拼遇到「组内断流空洞」时，补片会把成片撑得比期望长（实测期望
    // 2681.7s / 成片 3157.2s → `TooLong`），这类组靠重试永远不会收敛，只会把
    // staging 焊死。这里预校验一次：时长与期望不符就丢掉直拼产物、降级
    // compressed（每片归零后拼接）重来，保证出片且时长与素材一致。
    let (produced, reencoded, expected) = if plan.is_some()
        && matches!(
            probe::verify_output(&cfg.ffprobe, &produced, expected, cfg.timeout),
            Ok(VerifyOutcome::TooLong { .. } | VerifyOutcome::TooShort { .. })
        ) {
        let _ = std::fs::remove_file(&produced);
        tracing::warn!(
            parts = inputs.len(),
            expected_secs = expected,
            "preserved 直拼时长与期望不符（空洞补片），降级 compressed 重新合并"
        );
        run_concat(
            cfg,
            &inputs,
            work_dir,
            media_expected.unwrap_or(wall_expected),
            &ConcatPolicy {
                need_reencode,
                same_resolution,
                plan: None,
            },
        )?
    } else {
        (produced, reencoded, expected)
    };

    let sources: Vec<SourcePart> = kept
        .iter()
        .map(|p| SourcePart {
            media: p.media.clone(),
            index: p.index.clone(),
        })
        .collect();
    finish_merged(
        cfg,
        MergeFinish {
            dest,
            work_dir,
            produced,
            expected,
            reencoded,
            parts: kept.len(),
            sources: &sources,
            allow_empty_expected: false,
            extra_reasons,
        },
    )
}

/// 由组内分片构造 `preserved` 时间轴计划。
///
/// `probed_secs` 与 `kept` 一一对应（`merge_group` 里探测得到的真实容器时长）。
///
/// 偏移口径按优先级取（`docs/03` §4.0）：
/// 1. **清单累计位置**（`PartFile::timeline_start_ms`，来自 `.idx`）：HLS 有清单，
///    缺口天然在位置差里，且不受系统时钟回拨影响；
/// 2. **墙钟跨度**（`started_ms`）；
/// 3. **按片时长累加**（拿不到任何起止时刻时退化，WARN）。
///
/// 三者一致时结果不变——正常网络下清单位置差与墙钟跨度逐片对齐。
fn build_plan(kept: &[PartFile], probed_secs: &[Option<f64>]) -> Option<PreservedPlan> {
    if kept.is_empty() || probed_secs.len() != kept.len() {
        return None;
    }
    // 有分片探测不出时长时不能按 preserved 走：未知时长会被当成 0，导致下一片
    // 的偏移不前进、两片落在同一段媒体时间轴上（播放器丢轨），比压掉空洞更糟。
    if let Some(idx) = probed_secs
        .iter()
        .position(|s| !s.is_some_and(|v| v.is_finite() && v > 0.0))
    {
        tracing::warn!(
            part = idx,
            total = kept.len(),
            "有分片探测不出容器时长，整组退回 compressed 口径（避免时间轴重叠）"
        );
        return None;
    }
    // 1) 清单累计位置优先：整组任一片有值就全组按清单口径。
    let positions: Vec<Option<u64>> = kept.iter().map(|p| p.timeline_start_ms).collect();
    if positions.iter().any(Option::is_some) {
        match plan_preserved_by_timeline(&positions, probed_secs) {
            Some(plan) => {
                if plan.gaps > 0 {
                    tracing::info!(
                        parts = kept.len(),
                        gaps = plan.gaps,
                        total_secs = plan.total_secs,
                        "preserved 时间轴：按清单累计位置计算，组内存在断流空洞"
                    );
                }
                return Some(plan);
            }
            None => tracing::warn!(
                parts = kept.len(),
                "清单累计位置不单调或与分片时长矛盾（台账异常），整组回落墙钟口径"
            ),
        }
    }
    // 2) 墙钟跨度；3) 墙钟也不可用时 `plan_preserved` 内部退化为按片时长累加。
    let media_ms = |i: usize| -> i64 {
        probed_secs
            .get(i)
            .and_then(|v| *v)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v * 1000.0).round() as i64)
            .unwrap_or(0)
    };
    let mut starts: Vec<Option<i64>> = kept
        .iter()
        .map(|p| (p.started_ms > 0).then_some(p.started_ms))
        .collect();
    // 旧台账/恢复记录可能只缺起点但有结束时刻：先用 `ended_ms - 本片时长` 反推，
    // 避免整组掉进「按片时长累加」退化口径把真实空洞压掉。
    for (i, p) in kept.iter().enumerate() {
        if starts[i].is_none() {
            if let Some(end) = p.ended_ms.filter(|e| *e > 0) {
                let dur = media_ms(i);
                if dur > 0 {
                    starts[i] = Some(end.saturating_sub(dur));
                }
            }
        }
    }
    // 仍缺起点（既无起点又无结束时刻）时，用相邻已知起点的分片按媒体时长补齐。
    for i in (0..kept.len()).rev() {
        if starts[i].is_none() {
            if let Some(next) = starts.get(i + 1).copied().flatten() {
                let dur = media_ms(i);
                if dur > 0 {
                    starts[i] = Some(next.saturating_sub(dur));
                }
            }
        }
    }
    for i in 1..kept.len() {
        if starts[i].is_none() {
            if let Some(prev) = starts[i - 1] {
                let dur = media_ms(i - 1);
                if dur > 0 {
                    starts[i] = Some(prev.saturating_add(dur));
                }
            }
        }
    }
    let plan = plan_preserved(&starts, probed_secs);
    if plan.degraded > 0 {
        tracing::warn!(
            parts = kept.len(),
            degraded = plan.degraded,
            "拿不到部分分片的墙钟跨度，累计偏移退化为「按相邻片时长累加」（空洞可能被压掉）"
        );
    }
    if plan.gaps > 0 {
        tracing::info!(
            parts = kept.len(),
            gaps = plan.gaps,
            total_secs = plan.total_secs,
            "preserved 时间轴：组内存在断流空洞，成品时长按直播跨度计算"
        );
    }
    Some(plan)
}

/// 扫 box 判结构完整性。
///
/// `vigilrec-media-ffmpeg` 与 `vigilrec-media` 互不依赖（`docs/1-架构/03-目录结构.md`
/// §2 依赖边），所以 box 扫描在调用方做、结论传进去。读失败记 `Unknown` 而不是
/// `Suspect`——读不出来不等于文件坏。
fn judge_structure_of(path: &Path) -> CheckVerdict {
    match std::fs::read(path) {
        Ok(buf) => {
            let check = vigilrec_media::boxed::check_tail(&buf);
            quality::judge_structure(check.needs_trim(), check.orphan_moof)
        }
        Err(e) => CheckVerdict::Unknown(format!("读取失败：{e}")),
    }
}

/// 待清理的源片（媒体 + 同名 `.idx`）。
///
/// 两条合并路径的源片元数据不同（`PartFile` vs 裸路径），统一成这个最小结构，
/// 让「什么时候删源」只有一份实现。
struct SourcePart {
    media: PathBuf,
    index: PathBuf,
}

/// 一次合并的执行策略（`run_concat` 的入参）。
struct ConcatPolicy<'a> {
    /// `true` = 用户显式选择重编（`archive_merge_copy=false`）；`false` = 直拼。
    need_reencode: bool,
    /// 组内分辨率是否一致（`false` → TS 归一化后直拼）。
    same_resolution: bool,
    /// `preserved` 口径的时间轴计划；`None` = `compressed`。
    plan: Option<&'a PreservedPlan>,
}

/// concat 执行器：按 `need_reencode` 选择零转码直拼或用户显式重编。
///
/// 两条合并路径（滚动分组 / finalize 尾片）都只调这一个执行器：直拼失败一律
/// 直接返回错误并保留源片，**绝不**降级重编码。
fn run_concat(
    cfg: &MergeConfig,
    inputs: &[PathBuf],
    work_dir: &Path,
    expected: f64,
    policy: &ConcatPolicy<'_>,
) -> Result<(PathBuf, bool, f64), MergeError> {
    let ConcatPolicy {
        need_reencode,
        same_resolution,
        plan,
    } = *policy;
    if need_reencode {
        let out = work_dir.join(format!("reencoded.{}", cfg.archive_container.as_str()));
        concat_reencode_with_audio(&cfg.ffmpeg, inputs, &out, true, cfg.timeout)?;
        return Ok((out, true, expected));
    }
    let (p, normalized_secs) = try_copy_path(cfg, inputs, work_dir, same_resolution, plan)?;
    // 直拼成品的真实长度：`compressed` = 归零后可播时长之和（断流空洞已被压掉）；
    // `preserved` = 累计跨度（空洞保留，见 [`plan_preserved`]）。
    let expected = normalized_secs
        .filter(|secs| secs.is_finite() && *secs > 0.0)
        .unwrap_or(expected);
    Ok((p, false, expected))
}

/// 合并后半段的入参。
struct MergeFinish<'a> {
    dest: &'a Path,
    work_dir: &'a Path,
    produced: PathBuf,
    expected: f64,
    reencoded: bool,
    parts: usize,
    sources: &'a [SourcePart],
    allow_empty_expected: bool,
    /// 额外可疑原因（如缺音轨降级）：非空即判 suspect 并写入标记。
    extra_reasons: Vec<String>,
}

/// 合并后半段（两条合并路径共用）：剪音尾 → 校验 → 质量检查 → 落 archive →
/// 可疑标记 → 清源。
///
/// **安全顺序只在这里维护一次**：校验不通过就返回、一个源片都不删；落 archive
/// 成功之后才删源。以前两条链各写一遍，改一处漏一处。
fn finish_merged(cfg: &MergeConfig, req: MergeFinish<'_>) -> Result<MergeOutcome, MergeError> {
    let MergeFinish {
        dest,
        work_dir,
        produced,
        expected,
        reencoded,
        parts,
        sources,
        allow_empty_expected,
        extra_reasons,
    } = req;

    // 校验（**必须在删分片之前**）：探测本身失败也按「无法确认」处理，
    // 确认不了就绝不能删分片。
    let duration = if expected > 0.0 || !allow_empty_expected {
        match probe::verify_output(&cfg.ffprobe, &produced, expected, cfg.timeout) {
            Ok(VerifyOutcome::Ok { duration }) => duration,
            Ok(other) => {
                let _ = std::fs::remove_file(&produced);
                return Err(MergeError::Verify {
                    expected,
                    outcome: other,
                });
            }
            Err(e) => {
                let _ = std::fs::remove_file(&produced);
                return Err(MergeError::Verify {
                    expected,
                    outcome: VerifyOutcome::Unplayable {
                        reason: format!("产物无法探测：{e}"),
                    },
                });
            }
        }
    } else {
        // 源时长探测不出来时不臆造期望值，只要求产物非空；时长校验交给调用方
        // 现有的 `probe_duration` + `judge_keep`。
        let bytes = std::fs::metadata(&produced).map(|m| m.len()).unwrap_or(0);
        if bytes == 0 {
            let _ = std::fs::remove_file(&produced);
            return Err(MergeError::Concat(ConcatError::NoInput));
        }
        0.0
    };

    // 校验通过后再剪音频尾巴：顺序不能反——先剪会让成品短于各片容器时长
    // 之和（音频尾被算进源时长），被 `verify_output` 判 TooShort，整组卡在
    // staging。剪完后用成品的真实时长作为质量检查的期望值，避免把「主动剪掉
    // 音频尾」又判成时长异常。
    let (produced, trimmed_secs) = trim_audio_tail_if_needed(cfg, produced, work_dir);
    let duration = trimmed_secs.unwrap_or(duration);
    let quality_expected = trimmed_secs.unwrap_or(expected);

    // 质量完整性校验（10-L3 §7.8）：判可疑**不删**，只打标。
    // 放在落 archive 之前：box 扫描要读整个成品，落盘后再扫要重读一遍。
    let (mut suspect, mut quality_reasons) = match &cfg.quality {
        Some(qc) => {
            let structure = judge_structure_of(&produced);
            let report = quality::inspect(qc, &produced, quality_expected, structure);
            if report.is_suspect() || report.has_warnings() {
                tracing::warn!(
                    artifact = %produced.display(),
                    suspect = report.is_suspect(),
                    warnings = report.has_warnings(),
                    reasons = ?report.reasons(),
                    "成品质量检查未全通过（保留分片与成品，标记待复核）"
                );
            }
            (report.is_suspect(), report.reasons())
        }
        None => (false, Vec::new()),
    };
    if !extra_reasons.is_empty() {
        suspect = true;
        quality_reasons.extend(extra_reasons);
    }

    // 落 archive（delete_parts=false 时源分片要留，故用 copy）。
    let placed = if cfg.delete_parts {
        place(&produced, dest)?
    } else {
        copy_to(&produced, dest)?
    };

    // 可疑标记落到成品旁边（§7.8）。必须在 `place` 之后：跨盘复制后旧路径
    // 已不存在，在旧路径打标记会留下孤儿。失败只告警，不影响数据完整性。
    if suspect {
        if let Err(e) = vigilrec_state::suspect::mark(&placed.dest, &quality_reasons) {
            tracing::warn!(
                artifact = %placed.dest.display(),
                error = %e,
                "写可疑标记失败（成品已归档，仅影响淘汰顺序）"
            );
        }
    }

    // 删源（最后一步，且只在成品已就位后）。成品已归档，源没删掉只是占空间，
    // 不应让整次合并失败。
    if cfg.delete_parts {
        for s in sources {
            if let Err(e) = remove_session(&s.media, &s.index) {
                tracing::warn!(
                    media = %s.media.display(),
                    error = %e,
                    "合并后清理分片失败（成品已归档，仅残留源文件）"
                );
            }
        }
    }

    Ok(MergeOutcome::Merged {
        artifact: placed.dest,
        bytes: placed.bytes,
        duration_sec: duration,
        parts,
        reencoded,
        suspect,
        quality_reasons,
        kept_media: sources.iter().map(|s| s.media.clone()).collect(),
    })
}

/// 归零 + 直拼；返回（成品路径, 归零后各片容器时长之和）。
///
/// 第二个返回值是**实际会被拼进去的可播时长**：BIGO 原生断流重连会在一个
/// part 的媒体时间轴上留下十几秒空洞（TS 探测只看到首末 PTS 跨度），归零后
/// 空洞被压掉，直拼成品自然短于各片原始跨度之和。调用方拿这个和做期望值，
/// 才不会把正常成品判成 `TooShort`、让整组永远卡在 staging。
fn try_copy_path(
    cfg: &MergeConfig,
    inputs: &[PathBuf],
    work_dir: &Path,
    same_resolution: bool,
    plan: Option<&PreservedPlan>,
) -> Result<(PathBuf, Option<f64>), MergeError> {
    // HEVC 的 sample entry 必须落 `hvc1`：ffmpeg 的 mp4 muxer 对 HEVC 默认写
    // `hev1`，Apple 生态（QuickTime / Finder / Safari）只认 `hvc1`，产物双击
    // 表现为「不可播放」。改标签仍是 `-c copy`，不动码流。
    let video_tag = probe::probe_with_timeout(&cfg.ffprobe, &inputs[0], cfg.timeout)
        .ok()
        .and_then(|p| p.video().and_then(|v| v.codec_name.clone()))
        .filter(|name| name.eq_ignore_ascii_case("hevc"))
        .map(|_| "hvc1");
    // 同编码但分辨率不同：MP4 只能锁一套 sample entry，直接拼会让音视频时长
    // 错乱（实测视频 623s / 音频 516s）。先各片转 TS（允许流内 SPS 变化）再拼，
    // 实测时长一致、接缝处画面正常切换，仍是 `-c copy` 零转码。
    let normalized = if same_resolution {
        match plan {
            // `preserved`：归一化成自初始化 fMP4（保留 moof/tfdt），供下一步平移时间轴。
            Some(_) => normalize_all_frag(&cfg.ffmpeg, inputs, work_dir, cfg.timeout, video_tag)?,
            None => normalize_all(&cfg.ffmpeg, inputs, work_dir, cfg.timeout, video_tag)?,
        }
    } else {
        tracing::warn!(
            parts = inputs.len(),
            "组内分辨率不一致（同编码同画幅），改走 TS 归一化后直拼"
        );
        // TS 的时间轴由 PES PTS 承载、没有 tfdt：`preserved` 下不做 tfdt 平移，
        // 累计空洞仍由下面「跨度当 duration 指令」推进（见 docs/03 §4.0）。
        normalize_all_ts(&cfg.ffmpeg, inputs, work_dir, cfg.timeout)?
    };
    // `preserved`：把每片 tfdt 平移到它在直播时间轴上的累计位置。**任一片失败就
    // 整组退回 `compressed`**（调用方按 `MergeError::TimelineShift` 重来），
    // 绝不能拿「一半平移一半没平移」的列表去拼接——那会拼出时间轴倒退的坏文件。
    if let (Some(plan), true) = (plan, same_resolution) {
        for (i, path) in normalized.iter().enumerate() {
            let offset_ms = plan.offsets_ms.get(i).copied().unwrap_or(0);
            vigilrec_media::tfdt::shift_tfdt_file(path, offset_ms).map_err(|e| {
                MergeError::TimelineShift {
                    index: i,
                    detail: e.to_string(),
                }
            })?;
        }
    }
    // 直拼推进量：**用归零后每片的真实容器时长**，而非最末帧 PTS 估算。
    //
    // 历史 `seam_duration`（`prev.max_pts - next.min_pts - comp + interval`）想修
    // 接缝空洞，但每片已被 `-reset_timestamps 1` 归零、各自从 0 起算，`max_pts`
    // 比真实可播时长少了「末帧时长 + 音频尾」，用它当 concat `duration` 反而会
    // **截断前一片**（实测 n1 真身 22.27s 被当成 21.63s，2 片就丢 0.64s；3 片丢
    // 5s+ → 触发成品 TooShort 误杀，整组卡 staging 永不合）。容器时长是解码器
    // 认得的真身长度，直接用它当推进量，接缝既不截断也不留空洞。
    //
    // 回退链：容器时长探测失败 → 退回 `seam_duration` → 再不行给 `None`（concat
    // demuxer 自带按文件时长推进，仍正确）。
    //
    // `preserved` 口径改传**跨度**（本片起始→下一片起始，含断流空洞）：concat
    // demuxer 的 `duration` 指令决定「下一片从哪开始」，给跨度就等于在成品里留出
    // 空洞——这是 ffmpeg 真正认的时间轴旋钮（实测：两片 2s + `duration 100` →
    // 成品 102s；不给 duration → 4s）。tfdt 平移让每片自身也落在绝对位置上，
    // 两者口径一致，不会叠加。
    let mut normalized_secs = 0.0;
    let mut all_probed = true;
    let durations: Vec<Option<f64>> = match plan {
        Some(plan) => plan.durations.clone(),
        None => (0..normalized.len())
            .map(|i| {
                let probed = probe::duration_secs(&cfg.ffprobe, &normalized[i], cfg.timeout);
                match probed {
                    Some(secs) if secs.is_finite() && secs > 0.0 => normalized_secs += secs,
                    _ => all_probed = false,
                }
                // 最后一片不需要 duration 指令（concat 以文件结尾为准）。
                if i + 1 >= normalized.len() {
                    None
                } else {
                    probed
                }
            })
            .collect(),
    };
    let list = work_dir.join("concat.txt");
    let out = work_dir.join("merged.mp4");
    concat_copy_with_durations(
        &cfg.ffmpeg,
        &normalized,
        &durations,
        &list,
        &out,
        cfg.timeout,
        video_tag,
    )?;
    if !out.exists() {
        return Err(MergeError::Concat(ConcatError::NoInput));
    }
    // `preserved` 的期望时长是累计跨度，不是可播时长之和。
    if let Some(plan) = plan {
        if plan.total_secs > 0.0 {
            return Ok((out, Some(plan.total_secs)));
        }
    }
    Ok((out, all_probed.then_some(normalized_secs)))
}

/// finalize 专用零转码合并入口（`docs/3-专题/18-分片落盘与转移.md` §5）。
///
/// HLS/DASH 会话在 staging 里是「一个会话一个媒体文件」（分片顺序追加），
/// 归档前用它做归零 + ffconcat `-c copy` 直拼，交付给 archive 的成品时间戳
/// 从 0 开始，走的是与多 part 完全相同的零转码通路。
///
/// 与 [`merge_group`] 的两点区别：
/// - 输入是已经落盘的成品路径，不带 `PartFile` 元数据；
/// - **永远不删源**：finalize 负责后续清理，任何失败都必须保留原分片。
///
/// 失败返回 [`MergeError`]，调用方落告警后回退原归档路径，不 panic。
pub fn finalize_concat_copy(
    cfg: &MergeConfig,
    inputs: &[PathBuf],
    dest: &Path,
    work_dir: &Path,
) -> Result<MergeOutcome, MergeError> {
    let out = finalize_concat_copy_inner(cfg, inputs, dest, work_dir);
    // 工作目录（归零片 / concat list / merged）无论成败都不留在 staging：
    // 留在日期目录里既占空间，也会让用户看到 `.tmp-*-merge-*` 一堆中间产物。
    // 源分片是否删除由 `delete_parts` 决定，与工作目录无关。
    let _ = std::fs::remove_dir_all(work_dir);
    out
}

fn finalize_concat_copy_inner(
    cfg: &MergeConfig,
    inputs: &[PathBuf],
    dest: &Path,
    work_dir: &Path,
) -> Result<MergeOutcome, MergeError> {
    let mut present: Vec<PathBuf> = inputs.iter().filter(|p| p.is_file()).cloned().collect();
    if present.is_empty() {
        return Ok(MergeOutcome::Nothing);
    }
    // 缺音轨输入一律剔除出合并与清源列表（源文件保留），绝不剥掉同组好片音轨；
    // 全部被剔除则不产出无音轨成品、返回 MissingAudio。
    let had_present = !present.is_empty();
    present.retain(|p| {
        if let Ok(pb) = probe::probe(&cfg.ffprobe, p) {
            if !pb.has_audio() {
                tracing::warn!(media = %p.display(), "输入缺少音轨：跳过合并并保留源文件");
                return false;
            }
        }
        true
    });
    if present.is_empty() {
        return if had_present {
            Err(MergeError::MissingAudio)
        } else {
            Ok(MergeOutcome::Nothing)
        };
    }

    std::fs::create_dir_all(work_dir).map_err(|e| MergeError::Concat(ConcatError::List(e)))?;

    // 每条输入的可播时长（逐片探测，既当期望时长也算时间轴计划）。
    let media_secs = probe_media_secs(cfg, &present);
    let media_sum = media_secs.iter().flatten().sum::<f64>();
    // 这条路径的输入是裸路径、不带 `started_ms`：拿不到墙钟跨度，`preserved` 只能
    // 退化为「按相邻片时长累加」（无空洞）。时间轴口径仍保持一致（tfdt 平移到累计
    // 位置），成品与 `compressed` 等价，不额外 WARN 打扰——这是设计内的退化。
    let plan = (cfg.timeline == TimelineMode::Preserved
        && media_secs
            .iter()
            .all(|s| s.is_some_and(|v| v.is_finite() && v > 0.0)))
    .then(|| plan_preserved(&vec![None; present.len()], &media_secs));
    let expected = plan
        .as_ref()
        .map(|p| p.total_secs)
        .filter(|secs| *secs > 0.0)
        .unwrap_or(media_sum);
    // `archive_merge_copy=false` 是用户显式选择的重编路径；`true` 只走归零 +
    // `-c copy` 直拼，失败直接返回 Err、保留源片（不降级重编）。
    let attempt = run_concat(
        cfg,
        &present,
        work_dir,
        expected,
        &ConcatPolicy {
            need_reencode: !cfg.copy,
            same_resolution: true,
            plan: plan.as_ref(),
        },
    );
    let (produced, reencoded, expected) = match attempt {
        Ok(v) => v,
        // `preserved` 时间轴处理失败：退回 `compressed` 口径重来（不转码、不产坏文件）。
        Err(ref e) if should_fall_back_to_compressed(e, plan.is_some(), !cfg.copy) => {
            if let MergeError::TimelineShift { index, detail } = e {
                tracing::warn!(
                    parts = present.len(),
                    index = *index,
                    detail = %detail,
                    "preserved 时间轴处理失败，整组降级到 compressed 口径（每片归零后拼接）"
                );
            }
            run_concat(
                cfg,
                &present,
                work_dir,
                media_sum,
                &ConcatPolicy {
                    need_reencode: false,
                    same_resolution: true,
                    plan: None,
                },
            )?
        }
        Err(e) => return Err(e),
    };

    let sources: Vec<SourcePart> = present
        .iter()
        .map(|p| SourcePart {
            media: p.clone(),
            index: vigilrec_state::layout::index_path(p),
        })
        .collect();
    finish_merged(
        cfg,
        MergeFinish {
            dest,
            work_dir,
            produced,
            expected,
            reencoded,
            parts: present.len(),
            sources: &sources,
            allow_empty_expected: true,
            extra_reasons: Vec::new(),
        },
    )
}

/// 逐条输入的可播时长（探不到给 `None`）。
fn probe_media_secs(cfg: &MergeConfig, inputs: &[PathBuf]) -> Vec<Option<f64>> {
    inputs
        .iter()
        .map(|p| {
            probe::probe(&cfg.ffprobe, p)
                .ok()
                .and_then(|m| m.video_duration().or_else(|| m.audio_duration()))
                .filter(|d| d.is_finite() && *d > 0.0)
        })
        .collect()
}

/// 音频比视频长出 1 秒以上时，剪掉音频尾巴（`-c copy`，不转码）。
///
/// BIGO 原生断流后音轨常比视频多几秒，直拼会把容器时长拉长；播放器表现为
/// 「画面结束还在响」，质量检查也会把实测帧率误判低 20%+。
///
/// 返回 `(成品路径, 剪后真实时长)`；没剪时第二项为 `None`（沿用原期望值）。
fn trim_audio_tail_if_needed(
    cfg: &MergeConfig,
    produced: PathBuf,
    work_dir: &Path,
) -> (PathBuf, Option<f64>) {
    let Ok(parsed) = probe::probe_with_timeout(&cfg.ffprobe, &produced, cfg.timeout) else {
        return (produced, None);
    };
    let (Some(video), Some(audio)) = (parsed.video_duration(), parsed.audio_duration()) else {
        return (produced, None);
    };
    if !video.is_finite() || !audio.is_finite() || audio <= video + 1.0 {
        return (produced, None);
    }
    let trimmed = work_dir.join(format!("trimmed.{}", cfg.archive_container.as_str()));
    // 多留 50ms：避免 `-t` 正好落在视频最后一帧之前把它截掉。
    match trim_to_duration(&cfg.ffmpeg, &produced, &trimmed, video + 0.05, cfg.timeout) {
        Ok(_) if trimmed.metadata().map(|m| m.len() > 0).unwrap_or(false) => {
            let _ = std::fs::remove_file(&produced);
            let secs = probe::duration_secs(&cfg.ffprobe, &trimmed, cfg.timeout);
            (trimmed, secs)
        }
        Ok(_) => {
            let _ = std::fs::remove_file(&trimmed);
            (produced, None)
        }
        Err(err) => {
            tracing::warn!(error = %err, "剪音频尾巴失败，保留原合并产物");
            let _ = std::fs::remove_file(&trimmed);
            (produced, None)
        }
    }
}

/// 合并一个 run 的所有 part（`merge_run`）。
///
/// 逐组调用 [`merge_group`]；**某组失败不影响其它组**（各自独立成品），
/// 返回 `(成功列表, 失败列表)`，调用方据此记账与告警。
///
/// `dest_for` 由调用方给：把组内首片映射到 archive 目标路径（走
/// `layout.archive_path`，不在这里拼路径）。
pub fn merge_run<F>(
    cfg: &MergeConfig,
    parts: &[PartFile],
    sealed_only: bool,
    mut dest_for: F,
) -> (Vec<MergeOutcome>, Vec<MergeError>)
where
    F: FnMut(&[PartFile]) -> PathBuf,
{
    let groups: Vec<Group> = group_parts(parts, cfg.mode, cfg.gap_sec, sealed_only);
    let mut ok = Vec::new();
    let mut errs = Vec::new();
    for (i, g) in groups.iter().enumerate() {
        let slice = &parts[g.start..g.end];
        let dest = dest_for(slice);
        let work = cfg.work_dir.join(format!("group_{i:03}"));
        match merge_group(cfg, slice, &dest, &work) {
            Ok(o) => ok.push(o),
            Err(e) => {
                tracing::error!(
                    group = i,
                    parts = slice.len(),
                    error = %e,
                    "合并失败（分片保留，可重试）"
                );
                errs.push(e);
            }
        }
        // 中间产物一律清掉（成品已搬走，剩下的是 list 与归零片）
        let _ = std::fs::remove_dir_all(&work);
    }
    (ok, errs)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use vigilrec_capture_core::run::MB;

    fn part(no: u32, started_ms: i64, dur: f64, path: &Path) -> PartFile {
        PartFile {
            part_no: no,
            media: path.to_path_buf(),
            index: path.with_extension("idx"),
            session_id: 100 + u64::from(no),
            started_ms,
            duration_sec: dur,
            bytes: 1024,
            ended_ms: None,
            rollover: false,
            jitter: false,
            declared_frags: 0,
            missing_frags: 0,
            timeline_start_ms: None,
        }
    }

    /// 带清单累计位置的分片（HLS 口径）。
    fn part_at(no: u32, started_ms: i64, dur: f64, timeline_ms: u64, path: &Path) -> PartFile {
        PartFile {
            timeline_start_ms: Some(timeline_ms),
            ..part(no, started_ms, dur, path)
        }
    }

    /// 写一个真能被 ffprobe 认出的极小 mp4（0.5s）。
    ///
    /// 时长必须 ≥ `probe::MIN_PLAYABLE_SECS`（0.3s）：更短会被合并层判成
    /// 「只有容器头的空片」，测试夹具要模拟可播分片，不能踩到这条规则。
    ///
    /// 注意：这是**测试夹具**，不是生产路径——生产里合并不允许调 ffmpeg 以外的
    /// 东西，这里只是为了给「可播预检」一个能通过的输入。
    fn write_playable_mp4(dest: &Path) {
        let out = dest.with_extension("fixture.mp4");
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=16x16:r=25:d=0.5",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=mono",
                "-t",
                "0.5",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
                out.to_string_lossy().as_ref(),
            ])
            .status()
            .expect("生成测试 mp4 需要 ffmpeg");
        assert!(st.success(), "ffmpeg 生成测试 mp4 失败");
        std::fs::rename(&out, dest).unwrap();
    }

    /// 生成指定分辨率的测试 mp4（用于验证同编码不同分辨率的合并路径）。
    fn write_mp4_size(dest: &Path, w: u32, h: u32, secs: f64) {
        let out = dest.with_extension("fixture.mp4");
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("color=c=black:s={w}x{h}:r=25:d={secs}"),
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=mono",
                "-t",
                &format!("{secs}"),
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
                out.to_string_lossy().as_ref(),
            ])
            .status()
            .expect("生成测试 mp4 需要 ffmpeg");
        assert!(st.success(), "ffmpeg 生成测试 mp4 失败");
        std::fs::rename(&out, dest).unwrap();
    }

    #[test]
    fn mixed_resolution_same_orientation_merges_without_reencode() {
        // 720x1280 / 540x960 这类「同编码、同画幅、不同分辨率」不能二分：
        // 必须走 TS 归一化直拼，且仍是零转码。
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        write_mp4_size(&a, 320, 240, 0.6);
        write_mp4_size(&b, 240, 180, 0.6);
        let parts = vec![part(0, 0, 0.6, &a), part(1, 600, 0.6, &b)];
        let out = merge_group(
            &cfg(dir.path()),
            &parts,
            &dir.path().join("merged.mp4"),
            &dir.path().join("work"),
        )
        .unwrap();
        match out {
            MergeOutcome::Merged {
                duration_sec,
                reencoded,
                ..
            } => {
                assert!(!reencoded, "同编码同画幅不同分辨率必须零转码直拼");
                assert!(
                    (duration_sec - 1.2).abs() < 0.5,
                    "成品时长应接近两片之和（TS 归一化后直拼），实得 {duration_sec:.3}s"
                );
            }
            other => panic!("应产出 Merged，实得 {other:?}"),
        }
    }

    fn cfg(dir: &Path) -> MergeConfig {
        MergeConfig::new(
            "ffmpeg",
            "ffprobe",
            GroupMode::from_config(7200, 2048),
            5,
            true,
            dir.join("work"),
        )
    }

    #[test]
    fn archive_merge_copy_switch_defaults_on_and_can_be_disabled() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            cfg(dir.path()).copy,
            "MergeConfig::new 默认直拼（对齐 girlscam 默认 true）"
        );
        assert!(!cfg(dir.path()).with_copy(false).copy);
        assert!(cfg(dir.path()).with_copy(false).with_copy(true).copy);
    }

    /// 写一个只有视频轨、没有音轨的极小 mp4（用于验证缺音轨闸门）。
    fn write_video_only_mp4(dest: &Path) {
        let out = dest.with_extension("fixture.mp4");
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=16x16:r=25:d=0.5",
                "-t",
                "0.5",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
                out.to_string_lossy().as_ref(),
            ])
            .status()
            .expect("生成无音频测试 mp4 需要 ffmpeg");
        assert!(st.success(), "ffmpeg 生成无音频测试 mp4 失败");
        std::fs::rename(&out, dest).unwrap();
    }

    #[test]
    fn missing_audio_single_part_keeps_source_and_rejects_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("noaudio.mp4");
        write_video_only_mp4(&media);
        let parts = vec![part(0, 0, 0.5, &media)];
        let dest = dir.path().join("out.mp4");
        let err = merge_group(&cfg(dir.path()), &parts, &dest, &dir.path().join("work"))
            .expect_err("缺音轨单片必须拒绝产出无音轨成品");
        assert!(matches!(err, MergeError::MissingAudio));
        assert!(media.exists(), "源片必须保留，不能删除");
        assert!(!dest.exists(), "不得落下无音轨归档成品");
    }

    #[test]
    fn missing_audio_multi_part_excludes_bad_part_keeps_good_audio() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        let c = dir.path().join("c.mp4");
        write_playable_mp4(&a);
        write_video_only_mp4(&b);
        write_playable_mp4(&c);
        let parts = vec![
            part(0, 0, 0.5, &a),
            part(1, 500, 0.5, &b),
            part(2, 1000, 0.5, &c),
        ];
        let dest = dir.path().join("out.mp4");
        let c_cfg = cfg(dir.path());
        let out = merge_group(&c_cfg, &parts, &dest, &dir.path().join("work"))
            .expect("其余有音轨分片应正常合并，不受缺音片拖累");
        match out {
            MergeOutcome::Merged {
                artifact, suspect, ..
            } => {
                assert_eq!(artifact, dest);
                assert!(!suspect, "正常有音轨合并成品不应标可疑");
                let pb = probe::probe(&c_cfg.ffprobe, &artifact).unwrap();
                assert!(pb.has_audio(), "合并成品必须保留正常片的音轨");
            }
            other => panic!("期望 Merged，得到 {other:?}"),
        }
        assert!(b.exists(), "被剔除的缺音轨源片必须留在原地，绝不能删除");
    }

    #[test]
    fn all_parts_missing_audio_keep_all_sources() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("na1.mp4");
        let b = dir.path().join("na2.mp4");
        write_video_only_mp4(&a);
        write_video_only_mp4(&b);
        let parts = vec![part(0, 0, 0.5, &a), part(1, 500, 0.5, &b)];
        let dest = dir.path().join("out.mp4");
        let err = merge_group(&cfg(dir.path()), &parts, &dest, &dir.path().join("work"))
            .expect_err("整组全缺音轨必须返回 MissingAudio");
        assert!(matches!(err, MergeError::MissingAudio));
        assert!(a.exists() && b.exists(), "整组源片必须全部保留");
        assert!(!dest.exists());
    }

    #[cfg(unix)]
    #[test]
    fn copy_failure_does_not_fallback_to_reencode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        write_playable_mp4(&a);
        write_playable_mp4(&b);
        let log = dir.path().join("ffmpeg.log");
        let fake = dir.path().join("fake-ffmpeg.sh");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 1\n",
            log.display()
        );
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut c = cfg(dir.path());
        c.ffmpeg = fake.to_string_lossy().to_string();
        let parts = vec![part(0, 0, 0.5, &a), part(1, 500, 0.5, &b)];
        let err = merge_group(
            &c,
            &parts,
            &dir.path().join("out.mp4"),
            &dir.path().join("work"),
        )
        .unwrap_err();
        assert!(matches!(err, MergeError::Concat(_)));
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(!calls.is_empty(), "直拼路径应调用过 ffmpeg");
        assert!(
            !calls.contains("libx264"),
            "直拼失败不得降级重编码，实际调用：{calls}"
        );
        assert!(a.exists() && b.exists(), "失败时源片必须保留");
    }

    /// 缺片守卫的 PartFile 夹具：在 [`part`] 基础上补台账片数。
    fn part_with_frags(
        no: u32,
        started_ms: i64,
        dur: f64,
        path: &Path,
        declared: u64,
        missing: u64,
    ) -> PartFile {
        PartFile {
            declared_frags: declared,
            missing_frags: missing,
            ..part(no, started_ms, dur, path)
        }
    }

    #[test]
    fn missing_guard_trigger_edges() {
        let g = MissingGuard::from_config("warn", 0.05);
        assert!(!g.triggered(0, 100), "无缺口不触发");
        assert!(!g.triggered(5, 100), "正好等于阈值不触发（严格大于才算超）");
        assert!(g.triggered(6, 100));
        assert!(!g.triggered(3, 0), "台账未知（声明 0）不触发");
        assert!(!MissingGuard::from_config("off", 0.0).triggered(50, 100));
        assert!(MissingGuard::from_config("block", 0.0).triggered(1, 100));
        // 非法值按 warn 处理，与 config normalize 口径一致。
        assert_eq!(
            MissingGuard::from_config("bogus", 0.05).policy,
            MissingGuardPolicy::Warn
        );
    }

    #[test]
    fn tally_fragments_clamps_dirty_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let parts = vec![
            part_with_frags(0, 0, 1.0, &dir.path().join("a.mp4"), 10, 4),
            // 脏台账：缺口数大于声明片数，必须夹到声明片数内。
            part_with_frags(1, 1000, 1.0, &dir.path().join("b.mp4"), 5, 9),
        ];
        assert_eq!(tally_fragments(&parts), (15, 9));
    }

    /// `block`：缺口超阈值时不跑 ffmpeg、一个源片都不删。
    #[test]
    fn missing_guard_block_keeps_parts_without_touching_them() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        std::fs::write(&a, b"payload-a").unwrap();
        std::fs::write(&b, b"payload-b").unwrap();
        let parts = vec![
            part_with_frags(0, 0, 10.0, &a, 100, 10),
            part_with_frags(1, 10_000, 10.0, &b, 40, 10),
        ];
        let cfg = MergeConfig {
            ffmpeg: "/nonexistent/ffmpeg".into(),
            ..cfg(dir.path())
        }
        .with_missing_guard(MissingGuard::from_config("block", 0.05));
        let err = merge_group(
            &cfg,
            &parts,
            &dir.path().join("o.mp4"),
            &dir.path().join("w"),
        )
        .unwrap_err();
        let msg = err.to_string();
        match err {
            MergeError::MissingFragments {
                declared,
                arrived,
                missing,
                ..
            } => assert_eq!((declared, arrived, missing), (140, 120, 20)),
            other => panic!("期望 MissingFragments，得到 {other:?}"),
        }
        assert!(msg.contains("缺片"), "错误信息要能直接读懂：{msg}");
        assert!(a.exists() && b.exists(), "阻断合并绝不能删源片");
    }

    /// `warn`：缺口超阈值仍然合并，成品照常产出。
    #[test]
    fn missing_guard_warn_still_merges() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        write_playable_mp4(&a);
        write_playable_mp4(&b);
        let parts = vec![
            part_with_frags(0, 0, 0.5, &a, 50, 2),
            part_with_frags(1, 500, 0.5, &b, 50, 2),
        ];
        let cfg = cfg(dir.path()).with_missing_guard(MissingGuard::from_config("warn", 0.0));
        let out = merge_group(
            &cfg,
            &parts,
            &dir.path().join("archive/o.mp4"),
            &dir.path().join("w"),
        )
        .unwrap();
        assert!(
            matches!(out, MergeOutcome::Merged { .. }),
            "warn 不该阻断合并：{out:?}"
        );
    }

    /// `off`：有缺口也完全不检查（引入守卫前的行为）。
    #[test]
    fn missing_guard_off_merges_despite_shortfall() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        write_playable_mp4(&a);
        write_playable_mp4(&b);
        let parts = vec![
            part_with_frags(0, 0, 0.5, &a, 50, 40),
            part_with_frags(1, 500, 0.5, &b, 50, 40),
        ];
        let cfg = cfg(dir.path()).with_missing_guard(MissingGuard::from_config("off", 0.0));
        let out = merge_group(
            &cfg,
            &parts,
            &dir.path().join("archive/o.mp4"),
            &dir.path().join("w"),
        )
        .unwrap();
        assert!(
            matches!(out, MergeOutcome::Merged { .. }),
            "off 不该被缺口拦下：{out:?}"
        );
    }

    /// 单片组只是搬运原件：守卫不参与（阻断只会让单片永远卡在 sta）。
    #[test]
    fn missing_guard_ignores_single_part() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        write_playable_mp4(&a);
        let parts = vec![part_with_frags(0, 0, 0.5, &a, 100, 90)];
        let cfg = cfg(dir.path()).with_missing_guard(MissingGuard::from_config("block", 0.0));
        let out = merge_group(
            &cfg,
            &parts,
            &dir.path().join("archive/o.mp4"),
            &dir.path().join("w"),
        )
        .unwrap();
        assert!(
            matches!(out, MergeOutcome::Single { .. }),
            "单片组应直接搬运：{out:?}"
        );
    }

    /// 空片跳过规则不回归：0 字节片既不参与对账、也不阻断合并。
    #[test]
    fn missing_guard_does_not_change_empty_part_skipping() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let empty = dir.path().join("b.mp4");
        write_playable_mp4(&a);
        std::fs::write(&empty, b"").unwrap();
        let parts = vec![part(0, 0, 0.5, &a), part(1, 500, 0.0, &empty)];
        let cfg = cfg(dir.path()).with_missing_guard(MissingGuard::from_config("block", 0.0));
        let out = merge_group(
            &cfg,
            &parts,
            &dir.path().join("archive/o.mp4"),
            &dir.path().join("w"),
        )
        .unwrap();
        assert!(
            matches!(out, MergeOutcome::Single { .. }),
            "跳过 0 字节片后只剩一片：{out:?}"
        );
        assert!(!empty.exists(), "0 字节空片按既有规则清掉");
    }

    #[test]
    fn part_matches_archive_rejects_unknown() {
        use vigilrec_media::ContainerKind;
        assert!(part_matches_archive(ContainerKind::Mp4, "mp4"));
        assert!(!part_matches_archive(ContainerKind::Flv, "mp4"));
        assert!(!part_matches_archive(ContainerKind::Ts, "mp4"));
        // 认不出来的必须重做，不能靠 rename 冒充 mp4
        assert!(!part_matches_archive(ContainerKind::Unknown, "mp4"));
    }

    #[test]
    fn empty_group_is_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let out =
            merge_group(&cfg(dir.path()), &[], &dir.path().join("o.mp4"), dir.path()).unwrap();
        assert!(matches!(out, MergeOutcome::Nothing));
    }

    #[test]
    fn single_mp4_is_moved_not_concatenated() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("a.mp4");
        write_playable_mp4(&media);
        std::fs::write(dir.path().join("a.idx"), b"{}\n").unwrap();
        let parts = vec![part(0, 0, 10.0, &media)];
        let dest = dir.path().join("archive/out.mp4");
        let out = merge_group(&cfg(dir.path()), &parts, &dest, &dir.path().join("work")).unwrap();
        match out {
            MergeOutcome::Single {
                artifact,
                bytes,
                suspect,
                ..
            } => {
                assert_eq!(artifact, dest);
                assert!(bytes > 0, "搬运出来的成品不能是 0 字节");
                assert!(!suspect, "有音轨单片不应标可疑");
            }
            other => panic!("期望 Single，得到 {other:?}"),
        }
        assert!(!media.exists(), "单片搬运后源应消失");
        assert!(!dir.path().join("a.idx").exists(), "索引应一起清掉");
    }

    #[test]
    fn single_non_mp4_requires_ffmpeg() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("a.flv");
        std::fs::write(&media, b"flv").unwrap();
        let parts = vec![part(0, 0, 10.0, &media)];
        let cfg = MergeConfig {
            ffmpeg: "/nonexistent/ffmpeg".into(),
            ..cfg(dir.path())
        };
        let err = merge_group(
            &cfg,
            &parts,
            &dir.path().join("o.mp4"),
            &dir.path().join("w"),
        )
        .unwrap_err();
        assert!(matches!(err, MergeError::Concat(_)));
        assert!(media.exists(), "失败时源必须还在");
    }

    #[test]
    fn single_ts_without_ffmpeg_keeps_raw_ts_via_rust_demux() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("a.ts");
        let ts = vigilrec_capture_core::ts_probe::fixture_playable_ts();
        let ts_len = ts.len() as u64;
        std::fs::write(&media, &ts).unwrap();
        std::fs::write(dir.path().join("a.idx"), b"{}\n").unwrap();
        let parts = vec![part(0, 0, 10.0, &media)];
        let cfg = MergeConfig {
            ffmpeg: "/nonexistent/ffmpeg".into(),
            ..cfg(dir.path())
        };
        let dest = dir.path().join("archive/out.mp4");
        let out = merge_group(&cfg, &parts, &dest, &dir.path().join("w")).unwrap();
        match out {
            MergeOutcome::Single {
                artifact, bytes, ..
            } => {
                assert_eq!(artifact, dir.path().join("archive/out.ts"));
                assert_eq!(bytes, ts_len);
                assert_eq!(std::fs::read(&artifact).unwrap(), ts, "原样保留 TS，零转码");
            }
            other => panic!("期望 TS 兜底 Single，得到 {other:?}"),
        }
        assert!(!media.exists(), "搬运后源应消失");
        assert!(!dir.path().join("a.idx").exists(), "索引应一起清掉");
    }

    #[test]
    fn multi_part_without_ffmpeg_keeps_parts() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        // 两片必须同签名（同编码/分辨率/帧率），否则在归零之前就会被
        // `FormatMismatch` 拦掉——那是另一条判据，不该混进这个用例。
        write_playable_mp4(&a);
        write_playable_mp4(&b);
        let parts = vec![part(0, 0, 10.0, &a), part(1, 10_000, 10.0, &b)];
        let cfg = MergeConfig {
            ffmpeg: "/nonexistent/ffmpeg".into(),
            ffprobe: "/nonexistent/ffprobe".into(),
            ..cfg(dir.path())
        };
        let err = merge_group(
            &cfg,
            &parts,
            &dir.path().join("o.mp4"),
            &dir.path().join("w"),
        )
        .unwrap_err();
        assert!(
            matches!(err, MergeError::UnplayablePart { .. }),
            "ffprobe 不存在时 playable_duration() 取不到时长，只能按「不可确认可播」处理：{err:?}"
        );
        assert!(a.exists() && b.exists(), "合并失败绝不能删分片");
    }

    #[test]
    fn merge_run_isolates_group_failures() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        write_playable_mp4(&a);
        // 第二组因 gap 被切开，且 ffmpeg 不存在 → 只有它失败
        let b = dir.path().join("b.flv");
        std::fs::write(&b, b"b").unwrap();
        let parts = vec![part(0, 0, 10.0, &a), part(1, 999_000, 10.0, &b)];
        let cfg = MergeConfig {
            ffmpeg: "/nonexistent/ffmpeg".into(),
            ffprobe: "/nonexistent/ffprobe".into(),
            ..cfg(dir.path())
        };
        let (ok, errs) = merge_run(&cfg, &parts, false, |_| dir.path().join("out.mp4"));
        assert_eq!(ok.len(), 1, "单片组走搬运，不依赖 ffmpeg");
        assert_eq!(errs.len(), 1, "非 mp4 单片组需要 ffmpeg，应失败");
        assert!(b.exists(), "失败组的分片必须保留");
    }

    #[test]
    fn merge_config_from_values() {
        let c = MergeConfig::new(
            "ffmpeg",
            "ffprobe",
            GroupMode::from_config(0, 0),
            0,
            false,
            "/tmp/w",
        );
        assert_eq!(c.gap_sec, 0.0);
        assert!(!c.delete_parts);
        assert_eq!(c.timeout, Duration::from_secs(CONCAT_TIMEOUT_SECS));
        let c2 = MergeConfig::new("f", "p", GroupMode::from_config(1, 1), 5, true, "/tmp");
        assert_eq!(c2.gap_sec, 5.0);
    }

    #[test]
    fn finalize_concat_copy_failure_keeps_source() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("session.ts");
        std::fs::write(&src, b"payload").unwrap();
        let cfg = MergeConfig {
            ffmpeg: "/nonexistent/ffmpeg".into(),
            ffprobe: "/nonexistent/ffprobe".into(),
            ..cfg(dir.path())
        };
        let dest = dir.path().join("archive.mp4");
        let err = finalize_concat_copy(
            &cfg,
            std::slice::from_ref(&src),
            &dest,
            &dir.path().join("w"),
        )
        .unwrap_err();
        assert!(matches!(err, MergeError::Concat(_)));
        assert!(src.exists(), "零转码合并失败必须保留原分片");
        assert_eq!(std::fs::read(&src).unwrap(), b"payload");
        assert!(!dest.exists(), "失败不该落半成品到 archive");
    }

    #[test]
    fn merge_error_display_is_actionable() {
        let e = MergeError::FormatMismatch { index: 2 };
        assert!(e.to_string().contains("第 2 片"));
        let e = MergeError::Verify {
            expected: 100.0,
            outcome: VerifyOutcome::TooShort {
                duration: 10.0,
                min: 93.0,
            },
        };
        assert!(e.to_string().contains("校验不通过"));
    }

    #[test]
    fn delete_parts_flag_controls_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("a.mp4");
        write_playable_mp4(&media);
        let parts = vec![part(0, 0, 10.0, &media)];
        let mut c = cfg(dir.path());
        c.delete_parts = false;
        let _ = merge_group(&c, &parts, &dir.path().join("o.mp4"), &dir.path().join("w")).unwrap();
        assert!(media.exists(), "delete_parts=false 时源必须留着");
    }

    /// 组内出现「有数据但丢了 moov」的半截片必须整组拒绝、源片全留——以前这种片
    /// 会被塞进 concat，炸成 `moov atom not found`（退出码 183）。
    #[test]
    fn multi_part_with_unplayable_part_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        write_playable_mp4(&a);
        std::fs::write(&b, b"truncated").unwrap();
        let parts = vec![part(0, 0, 10.0, &a), part(1, 10_000, 10.0, &b)];
        let dest = dir.path().join("archive/out.mp4");
        let err = merge_group(&cfg(dir.path()), &parts, &dest, &dir.path().join("w")).unwrap_err();
        assert!(
            matches!(err, MergeError::UnplayablePart { index: 1 }),
            "应指出第 2 片不可播：{err}"
        );
        assert!(a.exists() && b.exists(), "拒绝合并时源片必须全留");
        assert!(!dest.exists(), "绝不能产出半成品");
    }

    /// 断流瞬间切出的「只有容器头」的残片（几百字节、时长为 0）不该拖垮整组。
    /// 这里只测判定函数：真实 404B FLV 由集成验证覆盖。
    #[test]
    fn header_only_predicate_needs_small_and_zero_duration() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("empty.flv");
        std::fs::write(&f, vec![0u8; 404]).unwrap();
        let p = part(0, 0, 0.0, &f);
        let empty = probe::MediaProbe {
            format_name: Some("flv".into()),
            duration_secs: Some(0.0),
            ..Default::default()
        };
        assert!(
            is_header_only(&empty, &p.media, p.bytes),
            "404B、时长为 0 应判空片"
        );

        // 实测还会出现 215B、伪时长 0.006s 的残片（FLV 头 + script tag）：
        // 它带着 0x0 视频流，必须同样判空片，否则会毒化整组格式签名。
        std::fs::write(&f, vec![0u8; 215]).unwrap();
        let tiny = probe::MediaProbe {
            format_name: Some("flv".into()),
            duration_secs: Some(0.006),
            streams: vec![probe::StreamInfo {
                codec_type: "video".into(),
                codec_name: Some("h264".into()),
                width: Some(0),
                height: Some(0),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(
            is_header_only(&tiny, &p.media, p.bytes),
            "215B、0.006s 的伪时长残片应判空片"
        );

        // 同样的探测结果，但文件很大 → 不是空片（可能含可恢复数据）
        std::fs::write(&f, vec![0u8; (EMPTY_PART_MAX_BYTES + 1) as usize]).unwrap();
        assert!(
            !is_header_only(&empty, &p.media, p.bytes),
            "超过阈值的残片必须保守拒绝，不能当空片丢"
        );

        // 可播片（有时长）永远不是空片
        std::fs::write(&f, vec![0u8; 404]).unwrap();
        let playable = probe::MediaProbe {
            format_name: Some("flv".into()),
            duration_secs: Some(3.0),
            ..Default::default()
        };
        assert!(!is_header_only(&playable, &p.media, p.bytes));
    }

    #[test]
    fn classify_media_splits_playable_empty_and_broken() {
        let d = tempfile::tempdir().unwrap();

        // 0 字节：空片（不是损坏），不进合并但可按 delete_parts 清理。
        let zero = d.path().join("zero.mp4");
        std::fs::write(&zero, b"").unwrap();
        assert_eq!(
            classify_media("ffprobe", &zero, 0).0,
            PartPlayability::Empty
        );

        // 可播片：正常进组合并，且带回媒体时长。
        let good = d.path().join("good.mp4");
        write_playable_mp4(&good);
        let (kind, dur) = classify_media("ffprobe", &good, 4096);
        assert_eq!(kind, PartPlayability::Playable);
        assert!(dur.unwrap_or(0.0) > 0.0, "可播片必须能探出时长");

        // 半截片（moov 被截掉）：必须判 Broken，交给归档侧判 failed 剔除，
        // 不能让它在合并时把整组拖死、每次启动重试一遍。
        let broken = d.path().join("broken.mp4");
        let data = std::fs::read(&good).unwrap();
        let cut = data.len() / 4;
        std::fs::write(&broken, &data[..cut]).unwrap();
        let kind = classify_media("ffprobe", &broken, cut as u64).0;
        assert_eq!(
            kind,
            PartPlayability::Broken,
            "截断到 {cut} 字节的片必须判损坏"
        );
    }

    #[test]
    fn group_mode_unlimited_keeps_one_group() {
        let dir = tempfile::tempdir().unwrap();
        let mut parts = Vec::new();
        for i in 0..5u32 {
            let p = dir.path().join(format!("p{i}.mp4"));
            std::fs::write(&p, b"x").unwrap();
            parts.push(part(i, i as i64 * 10_000, 10.0, &p));
        }
        let groups = group_parts(&parts, GroupMode::from_config(0, 0), 5.0, false);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 5);
    }

    #[test]
    fn min_archive_bytes_constant_sanity() {
        const { assert!(MB == 1_048_576) };
    }

    #[test]
    fn orientation_only_compares_landscape_vs_portrait() {
        assert_eq!(orientation(Some(720), Some(1280)), Some(true));
        assert_eq!(orientation(Some(540), Some(960)), Some(true));
        assert_eq!(orientation(Some(1280), Some(720)), Some(false));
        // 宽高缺失/为 0 时无法判定，不参与比较。
        assert_eq!(orientation(None, Some(720)), None);
        assert_eq!(orientation(Some(0), Some(0)), None);
    }

    // ── 时间轴口径（`output.archive_merge_timeline`，docs/03 §4.0） ──────────

    #[test]
    fn timeline_mode_defaults_to_preserved_and_parses_compressed() {
        assert_eq!(
            MergeConfig::new("f", "p", GroupMode::from_config(3, 0), 5, true, "/tmp").timeline,
            TimelineMode::Preserved,
            "MergeConfig 默认与 config 默认一致：preserved"
        );
        assert_eq!(
            TimelineMode::from_config("preserved"),
            TimelineMode::Preserved
        );
        assert_eq!(
            TimelineMode::from_config(" COMPRESSED "),
            TimelineMode::Compressed,
            "大小写/空白不敏感"
        );
        // 空串与非法值都按默认 preserved（validate 已拦截非法值，这里只保证不 panic）。
        assert_eq!(TimelineMode::from_config(""), TimelineMode::Preserved);
        assert_eq!(TimelineMode::from_config("bogus"), TimelineMode::Preserved);
    }

    #[test]
    fn plan_preserved_accumulates_offsets_including_gaps() {
        // 三片，每片 20s；第 2 片晚 25s 起（5s 空洞），第 3 片紧接着第 2 片（无空洞）。
        let starts = [Some(0i64), Some(25_000), Some(45_000)];
        let media = [Some(20.0f64), Some(20.0), Some(20.0)];
        let plan = plan_preserved(&starts, &media);
        assert_eq!(plan.offsets_ms, vec![0, 25_000, 45_000], "偏移=累计跨度");
        assert_eq!(
            plan.durations,
            vec![Some(25.0), Some(20.0), None],
            "concat duration 用跨度推进，最后一片不需要"
        );
        assert_eq!(plan.total_secs, 65.0, "成品时长 = 跨度（含 5s 空洞）");
        assert_eq!(plan.gaps, 1);
        assert_eq!(plan.degraded, 0);
    }

    #[test]
    fn plan_preserved_clamps_backwards_clock() {
        // 第 2 片起始比第 1 片还早（时钟回拨/乱序）：跨度不能是负数，夹回本片时长。
        let starts = [Some(10_000i64), Some(9_000)];
        let media = [Some(20.0f64), Some(20.0)];
        let plan = plan_preserved(&starts, &media);
        assert_eq!(plan.offsets_ms, vec![0, 20_000]);
        assert_eq!(plan.durations[0], Some(20.0), "不许出现负推进/时间轴倒退");
        assert_eq!(plan.total_secs, 40.0);
        assert_eq!(plan.degraded, 1, "退化要记账，调用方据此 WARN");
        assert_eq!(plan.gaps, 0);
    }

    #[test]
    fn plan_preserved_tolerates_small_wall_media_drift() {
        // FLV 多片实录：P01 探测 3599.957s、墙钟跨度 3597s（TS 起始偏移/关键帧切点差 2.5s）。
        // 属正常基准差：取本片时长、不算空洞、不记退化（不能刷 WARN）。
        let starts = [Some(1_000i64), Some(1_000 + 3_597_000)];
        let media = [Some(3_599.957f64), Some(88.638)];
        let plan = plan_preserved(&starts, &media);
        assert_eq!(plan.degraded, 0, "≤5s 基准差不该记退化");
        assert_eq!(plan.gaps, 0, "不该误判成空洞");
        assert_eq!(plan.offsets_ms, vec![0, 3_599_957]);
        assert_eq!(plan.durations[0], Some(3_599.957));
        // 超出 5s 的明显倒挂仍要记退化（时钟回拨）。
        let bad = plan_preserved(
            &[Some(1_000i64), Some(1_001_000)],
            &[Some(3_599.957f64), Some(1.0)],
        );
        assert_eq!(bad.degraded, 1);
    }

    #[test]
    fn build_plan_skips_when_any_part_duration_unknown() {
        // 未知时长会被当成 0，导致下一片偏移不前进、两片落在同一段媒体时间轴上；
        // 这种情况必须整组退回 compressed，而不是硬算 preserved。
        let dir = tempfile::tempdir().unwrap();
        let kept = vec![
            part(1, 1_000, 2.0, &dir.path().join("a.mp4")),
            part(2, 3_000, 2.0, &dir.path().join("b.mp4")),
        ];
        assert!(build_plan(&kept, &[Some(2.0), None]).is_none());
        assert!(build_plan(&kept, &[Some(2.0), Some(0.0)]).is_none());
        assert!(build_plan(&kept, &[Some(2.0), Some(2.0)]).is_some());
    }

    #[test]
    fn plan_preserved_degrades_without_wall_clock() {
        // 旧记录/无台账：起止时刻未知 → 退化为「按相邻片时长累加」，与 compressed 等价。
        let media = [Some(20.0f64), Some(30.0)];
        let plan = plan_preserved(&[None, None], &media);
        assert_eq!(plan.offsets_ms, vec![0, 20_000]);
        assert_eq!(plan.durations, vec![Some(20.0), None]);
        assert_eq!(plan.total_secs, 50.0);
        assert_eq!(
            plan.degraded, 1,
            "只有「有下一片但拿不到起点」的那片算退化，末片不需要墙钟"
        );
        assert_eq!(plan.gaps, 0);
        // 探测不到时长也不能把偏移算成负数/NaN。
        let empty = plan_preserved(&[Some(0), Some(1000)], &[None, None]);
        assert_eq!(empty.offsets_ms, vec![0, 1_000]);
        assert!(empty.total_secs.is_finite() && empty.total_secs >= 1.0);
        let all_unknown = plan_preserved(&[], &[]);
        assert!(all_unknown.offsets_ms.is_empty());
        assert_eq!(all_unknown.total_secs, 0.0);
    }

    /// 长跑不变量：10,000 片的清单累计序列（含随机缺口）→
    /// 偏移严格单调、末片总长误差 ≤ 1ms、同输入重复计算完全一致。
    #[test]
    fn playlist_timeline_long_run_stays_monotonic_and_exact() {
        const N: usize = 10_000;
        let seg_ms: i64 = 2_000;
        // 确定性伪随机（LCG）：不引入 rand 依赖，失败可复现。
        let mut seed: u64 = 0x5DEE_CE66_D1CE_u64;
        let mut next = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) % 4
        };
        let mut positions = Vec::with_capacity(N);
        let mut media = Vec::with_capacity(N);
        let mut cursor = 0i64;
        for _ in 0..N {
            positions.push(Some(cursor as u64));
            media.push(Some(seg_ms as f64 / 1000.0));
            // 每片之间随机缺 0–3 片（按 2s 目标时长补进位置）。
            cursor += seg_ms + (next() as i64) * seg_ms;
        }
        let expected_total_ms = positions[N - 1].unwrap_or(0) as i64 + seg_ms;

        let plan = plan_preserved_by_timeline(&positions, &media).expect("清单口径应可用");
        assert_eq!(plan.offsets_ms.len(), N);
        assert_eq!(plan.offsets_ms[0], 0, "组内首片偏移归零");
        for (i, w) in plan.offsets_ms.windows(2).enumerate() {
            assert!(
                w[0] < w[1],
                "偏移必须严格单调：第 {i} 片 {} → {}",
                w[0],
                w[1]
            );
            assert_eq!(
                w[1] - w[0],
                positions[i + 1].unwrap_or(0) - positions[i].unwrap_or(0),
                "跨度必须等于清单位置差（含缺口）"
            );
        }
        let total_ms = plan.total_secs * 1000.0;
        assert!(
            (total_ms - expected_total_ms as f64).abs() <= 1.0,
            "末片总长误差必须 ≤ 1ms：期望 {expected_total_ms}ms，实得 {total_ms:.3}ms"
        );
        // 相同输入重复计算结果一致（纯函数、无隐藏状态）。
        let again = plan_preserved_by_timeline(&positions, &media).expect("重复计算");
        assert_eq!(plan, again);
    }

    /// 清单口径的补齐与一致性校验：中间片缺位置用「相邻位置 + 本片时长」补，
    /// 不单调则整组回落（返回 `None`，调用方据此走墙钟口径）。
    #[test]
    fn playlist_timeline_fills_holes_and_rejects_backwards_positions() {
        let media = [Some(2.0f64), Some(2.0), Some(2.0)];
        // 第 2 片缺位置：用第 1 片位置 + 2s 补齐。
        let plan = plan_preserved_by_timeline(&[Some(0), None, Some(7_000)], &media).unwrap();
        assert_eq!(plan.offsets_ms, vec![0, 2_000, 7_000]);
        assert_eq!(plan.durations, vec![Some(2.0), Some(5.0), None]);
        // 首片缺位置：向回倒推（仍单调），组内首片偏移仍归零。
        let back = plan_preserved_by_timeline(&[None, Some(3_000), Some(5_000)], &media).unwrap();
        assert_eq!(back.offsets_ms, vec![0, 2_000, 4_000]);
        // 不单调 → 整组回落。
        assert!(
            plan_preserved_by_timeline(&[Some(5_000), Some(1_000), Some(7_000)], &media).is_none(),
            "清单累计位置不单调必须整组回落，不得产出倒退时间轴"
        );
        // 与片时长明显矛盾（下一片起点比本片终点早 >0.5s）→ 整组回落。
        assert!(
            plan_preserved_by_timeline(&[Some(0), Some(1_000), Some(9_000)], &media).is_none(),
            "下一片起点比本片终点早 >0.5s 说明台账异常，必须回落"
        );
        // 全组都没有清单位置 → 不参与本口径。
        assert!(plan_preserved_by_timeline(&[None, None, None], &media).is_none());
    }

    /// 三种优先级各被选中一次；旧台账（`None`）走墙钟。
    #[test]
    fn build_plan_prefers_playlist_then_wall_clock_then_accumulation() {
        let dir = tempfile::tempdir().unwrap();
        let path = |n: &str| dir.path().join(n);
        let durs = [Some(2.0f64), Some(2.0)];

        // ① 清单口径：清单位置 0 / 5s（中间缺 3s），墙钟跨度是 1s（时钟漂移）。
        let playlist = vec![
            part_at(1, 1_000, 2.0, 0, &path("a.mp4")),
            part_at(2, 2_000, 2.0, 5_000, &path("b.mp4")),
        ];
        let plan = build_plan(&playlist, &durs).expect("清单口径应可用");
        assert_eq!(plan.offsets_ms, vec![0, 5_000], "清单累计位置优先");
        assert_eq!(plan.gaps, 1, "缺口由清单位置差体面地留了出来");
        assert_eq!(plan.total_secs, 7.0);

        // ② 旧台账（无清单位置）→ 墙钟跨度。
        let wall = vec![
            part(1, 1_000, 2.0, &path("c.mp4")),
            part(2, 4_000, 2.0, &path("d.mp4")),
        ];
        let plan = build_plan(&wall, &durs).expect("墙钟口径应可用");
        assert_eq!(plan.offsets_ms, vec![0, 3_000], "旧台账走墙钟跨度");
        assert_eq!(plan.degraded, 0);

        // ③ 墙钟也不可用（`started_ms <= 0`）→ 按片时长累加并记账退化。
        let accum = vec![
            part(1, 0, 2.0, &path("e.mp4")),
            part(2, 0, 2.0, &path("f.mp4")),
        ];
        let plan = build_plan(&accum, &durs).expect("退化口径仍应给出计划");
        assert_eq!(plan.offsets_ms, vec![0, 2_000], "末路退化：按片时长累加");
        assert_eq!(plan.degraded, 1, "退化必须记账（调用方据此 WARN）");
    }

    #[test]
    fn build_plan_derives_missing_wall_clock_from_ended_or_neighbor() {
        let dir = tempfile::tempdir().unwrap();
        let path = |n: &str| dir.path().join(n);
        let durs = [Some(2.0f64), Some(2.0)];

        // 第二片缺起点、但有 ended_ms：反推起点，不再退化。
        let mut second = part(2, 0, 2.0, &path("b.mp4"));
        second.ended_ms = Some(9_000);
        let plan =
            build_plan(&[part(1, 4_000, 2.0, &path("a.mp4")), second], &durs).expect("应给出计划");
        assert_eq!(plan.offsets_ms, vec![0, 3_000]);
        assert_eq!(plan.degraded, 0, "ended_ms 反推成功不应再判退化");

        // 首片缺起止、下一片起点已知：用下一片起点倒推。
        let first = part(1, 0, 2.0, &path("c.mp4"));
        let plan =
            build_plan(&[first, part(2, 4_000, 2.0, &path("d.mp4"))], &durs).expect("应给出计划");
        assert_eq!(plan.offsets_ms, vec![0, 2_000]);
        assert_eq!(plan.degraded, 0, "邻居倒推成功不应再判退化");
    }

    /// 清单回退（人为插入不单调值）→ 整组回落墙钟口径，绝不产出倒退时间轴。
    #[test]
    fn build_plan_falls_back_to_wall_clock_on_backwards_timeline() {
        let dir = tempfile::tempdir().unwrap();
        let path = |n: &str| dir.path().join(n);
        // 清单位置第 2 片比第 1 片还小（源侧重编号/台账写错）。
        let parts = vec![
            part_at(1, 1_000, 2.0, 8_000, &path("a.mp4")),
            part_at(2, 4_000, 2.0, 3_000, &path("b.mp4")),
        ];
        let plan = build_plan(&parts, &[Some(2.0), Some(2.0)]).expect("应回落而不是放弃");
        assert_eq!(
            plan.offsets_ms,
            vec![0, 3_000],
            "清单不单调 → 回落墙钟跨度（1s→4s = 3s），且偏移不倒退"
        );
        assert_eq!(plan.degraded, 0, "回落墙钟后不再算退化");
        assert_eq!(plan.gaps, 1, "墙钟口径下 1s 空洞照旧保留");
    }

    #[test]
    fn timeline_shift_failure_only_falls_back_when_preserved_attempted() {
        let shift_err = MergeError::TimelineShift {
            index: 1,
            detail: "分片里没有任何 tfdt".into(),
        };
        assert!(should_fall_back_to_compressed(&shift_err, true, false));
        // 没按 preserved 口径尝试过（无 plan）→ 不降级，维持原错误。
        assert!(!should_fall_back_to_compressed(&shift_err, false, false));
        // 已走重编码保底 → 再降级没有意义。
        assert!(!should_fall_back_to_compressed(&shift_err, true, true));
        // 其它失败不许被这条策略吞掉。
        let other = MergeError::FormatMismatch { index: 1 };
        assert!(!should_fall_back_to_compressed(&other, true, false));
        let msg = shift_err.to_string();
        assert!(
            msg.contains("preserved") && msg.contains("第 2 片"),
            "{msg}"
        );
    }

    /// `preserved` 与 `compressed` 的**成品时长差异**（真实 ffmpeg，零转码）：
    /// 两片各 0.6s、起始相隔 10s（约 9.4s 空洞）。
    /// - `preserved`：成品 ≈ 10.6s（≈ 直播跨度），空洞保留；
    /// - `compressed`：成品 ≈ 1.2s（≈ 可播时长之和），空洞被压掉。
    #[test]
    fn preserved_keeps_stream_gap_while_compressed_compresses_it() {
        let dir = tempfile::tempdir().unwrap();

        // 每种口径都要各自一份源片：成功合并会删源片，复用文件会让第二种口径探不到片。
        let run = |timeline: TimelineMode, tag: &str| -> f64 {
            let a = dir.path().join(format!("a_{tag}.mp4"));
            let b = dir.path().join(format!("b_{tag}.mp4"));
            write_playable_mp4(&a);
            write_playable_mp4(&b);
            let parts = vec![part(0, 1_000, 0.6, &a), part(1, 11_000, 0.6, &b)];
            let cfg = cfg(dir.path())
                .with_timeline(timeline)
                .with_archive_container("mp4");
            let work = dir.path().join(format!("work_{tag}"));
            let dest = dir.path().join(format!("arch_{tag}.mp4"));
            match merge_group(&cfg, &parts, &dest, &work).unwrap() {
                MergeOutcome::Merged {
                    duration_sec,
                    reencoded,
                    ..
                } => {
                    assert!(!reencoded, "两种口径都必须零转码（实际 {tag} 走了重编码）");
                    duration_sec
                }
                other => panic!("期望 Merged，实得 {other:?}"),
            }
        };

        let preserved = run(TimelineMode::Preserved, "preserved");
        let compressed = run(TimelineMode::Compressed, "compressed");
        assert!(
            (preserved - 10.6).abs() < 0.6,
            "preserved 成品应≈直播跨度 10.6s，实得 {preserved:.3}s"
        );
        assert!(
            (compressed - 1.2).abs() < 0.6,
            "compressed 成品应≈可播时长之和 1.2s，实得 {compressed:.3}s"
        );
        assert!(
            preserved > compressed + 5.0,
            "preserved 必须保留空洞：{preserved:.3}s vs {compressed:.3}s"
        );
    }

    /// `preserved` + 重编码保底（`archive_merge_copy=false`）时，concat filter 会把
    /// 断流空洞压掉：校验期望必须按可播时长之和算，不能按直播跨度，否则永远 TooShort。
    #[test]
    fn preserved_with_reencode_validates_against_compressed_duration() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        write_playable_mp4(&a);
        write_playable_mp4(&b);
        let parts = vec![part(0, 1_000, 0.6, &a), part(1, 11_000, 0.6, &b)];
        let cfg = cfg(dir.path())
            .with_timeline(TimelineMode::Preserved)
            .with_copy(false)
            .with_archive_container("mp4");
        let out = merge_group(
            &cfg,
            &parts,
            &dir.path().join("arch.mp4"),
            &dir.path().join("work"),
        )
        .expect("preserved+重编码应按空洞压缩后的时长通过校验");
        match out {
            MergeOutcome::Merged {
                duration_sec,
                reencoded,
                ..
            } => {
                assert!(reencoded, "archive_merge_copy=false 应走重编码");
                assert!(
                    (duration_sec - 1.2).abs() < 0.8,
                    "重编码压缩空洞后成品应≈1.2s，实得 {duration_sec:.3}s"
                );
            }
            other => panic!("期望 Merged，实得 {other:?}"),
        }
    }
}
