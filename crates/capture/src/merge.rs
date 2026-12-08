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
//! # 归零失败不要硬拼
//!
//! `-c copy` 归零失败（源容器时间戳乱到 ffmpeg 都归不了零）时直接走重编码
//! 保底，而不是「跳过归零继续直拼」。跳过归零的直拼产出会「边播边停」，
//! 校验能过（时长对得上）但观感全毁——这种问题用户会当成录制器坏了。

use std::path::{Path, PathBuf};
use std::time::Duration;

use vigilrec_media_ffmpeg::concat::{
    concat_copy_with_durations, concat_reencode, concat_reencode_with_audio, normalize_all,
    pad_audio_silence, remux, trim_to_shortest, ConcatError, CONCAT_TIMEOUT_SECS,
};
use vigilrec_media_ffmpeg::probe::{self, VerifyOutcome};
use vigilrec_media_ffmpeg::quality::{self, CheckVerdict, QualityConfig};

use crate::finalize::{copy_to, place, remove_session, PlaceError};
use crate::run::{expected_total_secs, group_parts, FormatSignature, Group, GroupMode, PartFile};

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
fn is_header_only(pb: &probe::MediaProbe, part: &PartFile) -> bool {
    let bytes = std::fs::metadata(&part.media)
        .map(|m| m.len())
        .unwrap_or(part.bytes);
    if bytes > EMPTY_PART_MAX_BYTES {
        return false;
    }
    match pb.playable_duration() {
        None => true,
        Some(d) => d < probe::MIN_PLAYABLE_SECS,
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
        /// 是否走了重编码保底。
        reencoded: bool,
        /// 质量检查是否判可疑（`docs/2-分层设计/10-L3录制核心.md` §7.8）。
        ///
        /// **判可疑不等于删**：成品留在 archive、分片也留着，只标记待人工复核。
        suspect: bool,
        /// 质量检查的失败/告警原因（空表示全通过）。
        quality_reasons: Vec<String>,
    },
    /// 单片组：直接搬运，没拼。
    Single {
        /// 成品路径。
        artifact: PathBuf,
        /// 字节数。
        bytes: u64,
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
    /// `true` 先归零 + `-c copy` 直拼（失败降级重编码）；`false` 直接重编码。
    /// 对齐 girlscam `archive_merge_copy`（默认 `true`）。
    pub copy: bool,
    /// 单次 ffmpeg 调用超时。
    pub timeout: Duration,
    /// 工作目录（放 list 与归零中间产物）。
    pub work_dir: PathBuf,
    /// 质量检查配置；`None` 只做时长校验，不做解码抽检/黑屏静音。
    pub quality: Option<QualityConfig>,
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
        }
    }

    /// 成品容器（`output.container`）。单片搬运、换封装、重编码三条路径都用它。
    pub fn with_archive_container(mut self, container: impl Into<String>) -> Self {
        self.archive_container = container.into();
        self
    }

    /// 设置直拼开关（对齐 girlscam `archive_merge_copy`）：`false` 时跳过归零 +
    /// `-c copy`，直接走 concat filter 重编码保底通路。
    pub fn with_copy(mut self, copy: bool) -> Self {
        self.copy = copy;
        self
    }

    /// 挂上质量检查（`docs/2-分层设计/10-L3录制核心.md` §7.8）。
    pub fn with_quality(mut self, quality: QualityConfig) -> Self {
        self.quality = Some(quality);
        self
    }
}

/// 这个 part 直接搬进 archive 时，字节是否已经是目标容器。
///
/// `Unknown` **不算匹配**：认不出来的文件不能靠 rename 当成归档成品
/// （半截 mp4 / 空文件都会落到这个分支），必须交给换封装/直拼去处理。
fn part_matches_archive(kind: vigilrec_media::ContainerKind, want: &str) -> bool {
    !matches!(kind, vigilrec_media::ContainerKind::Unknown) && kind.as_str() == want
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
        if probe::probe(&cfg.ffprobe, &p.media).is_ok_and(|pb| is_header_only(&pb, p)) {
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
                    let keepable = crate::ts_probe::is_keepable_raw_ts(&p.media);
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
        });
    }

    // 多片：先确认每片都能播（可播预检），再确认格式一致
    //
    // 可播预检必须在归零/直拼**之前**：切片节点把前一片封口后流立刻断，会留下
    // 一个只有 init、没有 moov/fragment 的半截文件。这种片进 concat 只会得到
    // `moov atom not found`（退出码 183），而且会把整组合并拖失败、源片全留。
    // 单片分支早就做了这件事，多片分支此前只比签名——半截片照样被塞进 concat。
    let mut signatures: Vec<Option<FormatSignature>> = Vec::with_capacity(group.len());
    // 每片是否有音轨：Agora 音视频分轨，个别分片可能没有音频流（音频订阅晚到）。
    let mut has_audio: Vec<bool> = Vec::with_capacity(group.len());
    // 过滤掉「只有容器头、没有任何流」的空片：断流瞬间会切出几百字节的残片，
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
            if probed.as_ref().is_ok_and(|pb| is_header_only(pb, p)) {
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
        has_audio.push(probed.as_ref().is_ok_and(|pb| pb.audio().is_some()));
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
        return Ok(MergeOutcome::Nothing);
    }
    if kept.len() == 1 {
        // 空片被剔除后只剩一片：回到单片路径（搬运/换封装），不为一片走 concat。
        return merge_group(cfg, &kept, dest, work_dir);
    }
    // 编码/分辨率不一致 = 真的不能拼，硬失败；**帧率不一致**只说明源在抖
    // （Agora 实测 9~15fps 波动，Go 参考实现也是直接重编码到 CFR）。
    // 这种情况不能再报“格式不一致”把整组留在 staging，而是跳过直拼、
    // 走重编码保底，接缝才不会卡顿。
    let mut fps_variance = false;
    if let Some(first) = signatures.first().and_then(|s| s.as_ref()) {
        for (i, sig) in signatures.iter().enumerate().skip(1) {
            if let Some(s) = sig {
                if first.vcodec != s.vcodec || first.width != s.width || first.height != s.height {
                    // 回传**原 group 下标**，而非 kept 下标：调用方按原 slice 二分。
                    let orig = kept_orig.get(i).copied().unwrap_or(i);
                    return Err(MergeError::FormatMismatch { index: orig });
                }
                if !first.fps_close(s) {
                    fps_variance = true;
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
    std::fs::create_dir_all(work_dir).map_err(|e| MergeError::Concat(ConcatError::List(e)))?;
    // 缺音轨的分片先补一条静音音轨（视频 copy），否则 concat 的 `:a:0`
    // 会直接报 matches no streams，整组留在 staging 永远合不了。
    let mut padded: Vec<PathBuf> = Vec::new();
    let mut inputs: Vec<PathBuf> = Vec::with_capacity(kept.len());
    for (i, p) in kept.iter().enumerate() {
        if has_audio.get(i).copied().unwrap_or(true) {
            inputs.push(p.media.clone());
        } else {
            let out = work_dir.join(format!("pad_audio_{i}.mp4"));
            pad_audio_silence(&cfg.ffmpeg, &p.media, &out, cfg.timeout)?;
            inputs.push(out.clone());
            padded.push(out);
            tracing::warn!(
                part = %p.media.display(),
                "分片缺音轨，补静音后参与合并（视频仍是 copy）"
            );
        }
    }

    // 1) 归零 + 直拼；`archive_merge_copy=false`、帧率有波动或任何一步失败
    //    都降级重编码（对齐 girlscam merge.rs：帧率不一致直拼会在接缝卡顿）。
    // 补过静音的分片音轨是 AAC，和原始 Opus 拼不到一起，必须走重编码。
    let need_reencode = !cfg.copy || fps_variance || !padded.is_empty();
    let (produced, reencoded, expected) = if need_reencode {
        if fps_variance && cfg.copy {
            tracing::warn!(
                parts = inputs.len(),
                expected_secs = expected,
                "分片帧率波动，跳过直拼，重编码到 CFR 保底"
            );
        }
        let out = work_dir.join(format!("reencoded.{}", cfg.archive_container.as_str()));
        concat_reencode_with_audio(&cfg.ffmpeg, &inputs, &out, true, cfg.timeout)?;
        (out, true, expected)
    } else {
        match try_copy_path(cfg, &inputs, work_dir) {
            Ok((p, normalized_secs)) => {
                // 直拼成品的真实长度 = 归零后可播时长之和（断流空洞已被压掉）。
                let expected = normalized_secs
                    .filter(|secs| secs.is_finite() && *secs > 0.0)
                    .unwrap_or(expected);
                (p, false, expected)
            }
            Err(_) => {
                tracing::warn!(
                    parts = inputs.len(),
                    expected_secs = expected,
                    "零转码直拼失败，降级重编码保底（唯一允许转码的路径）"
                );
                let out = work_dir.join(format!("reencoded.{}", cfg.archive_container.as_str()));
                concat_reencode_with_audio(&cfg.ffmpeg, &inputs, &out, true, cfg.timeout)?;
                (out, true, expected)
            }
        }
    };
    for p in &padded {
        let _ = std::fs::remove_file(p);
    }
    let produced = trim_audio_tail_if_needed(cfg, produced, work_dir);

    // 2) 校验（**必须在删分片之前**）
    //    探测本身失败也按「无法确认」处理：确认不了就绝不能删分片。
    let duration = match probe::verify_output(&cfg.ffprobe, &produced, expected, cfg.timeout) {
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
    };

    // 2.5) 质量完整性校验（§7.8）。判可疑**不删**，只打标。
    //
    //     这里刻意放在落 archive 之前：box 扫描要读整个成品，落盘后再扫要重读一遍；
    //     而且判可疑不删，顺序对结果没影响，少一次 IO 更划算。
    let (suspect, quality_reasons) = match &cfg.quality {
        Some(qc) => {
            let structure = judge_structure_of(&produced);
            let report = quality::inspect(qc, &produced, expected, structure);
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

    // 3) 落 archive（delete_parts=false 时源分片要留，故用 copy）
    let placed = if cfg.delete_parts {
        place(&produced, dest)?
    } else {
        copy_to(&produced, dest)?
    };

    // 3.5) 可疑标记落到成品旁边（§7.8「成品标记 suspect」）。
    //
    //      必须在 `place` 之后：`place` 可能跨盘复制到新路径，在旧路径打标记
    //      会留下一个指向不存在文件的孤儿标记。落标记失败只告警——标记影响的是
    //      janitor 的淘汰顺序，不影响数据完整性，不该让整次合并失败。
    if suspect {
        if let Err(e) = vigilrec_state::suspect::mark(&placed.dest, &quality_reasons) {
            tracing::warn!(
                artifact = %placed.dest.display(),
                error = %e,
                "写可疑标记失败（成品已归档，仅影响淘汰顺序）"
            );
        }
    }

    // 4) 删分片（最后一步，且只在成品已就位后）
    if cfg.delete_parts {
        for p in &kept {
            if let Err(e) = remove_session(&p.media, &p.index) {
                // 成品已经在 archive 里了，源没删掉只是占空间，不该让整次合并失败
                tracing::warn!(
                    media = %p.media.display(),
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
        parts: kept.len(),
        reencoded,
        suspect,
        quality_reasons,
    })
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
) -> Result<(PathBuf, Option<f64>), ConcatError> {
    let normalized = normalize_all(&cfg.ffmpeg, inputs, work_dir, cfg.timeout)?;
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
    let mut normalized_secs = 0.0;
    let mut all_probed = true;
    let durations: Vec<Option<f64>> = (0..normalized.len())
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
        .collect();
    let list = work_dir.join("concat.txt");
    let out = work_dir.join("merged.mp4");
    concat_copy_with_durations(
        &cfg.ffmpeg,
        &normalized,
        &durations,
        &list,
        &out,
        cfg.timeout,
    )?;
    if !out.exists() {
        return Err(ConcatError::NoInput);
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
    let present: Vec<PathBuf> = inputs.iter().filter(|p| p.is_file()).cloned().collect();
    if present.is_empty() {
        return Ok(MergeOutcome::Nothing);
    }

    std::fs::create_dir_all(work_dir).map_err(|e| MergeError::Concat(ConcatError::List(e)))?;

    let expected = expected_finalize_secs(cfg, &present);
    // `archive_merge_copy=false` 直接走 concat filter 重编码（对齐 girlscam
    // `use_copy` 分支）；`true` 走归零 + `-c copy` 直拼，失败仍返回 Err 由调用
    // 方回退原归档路径，不在这里偷偷转码。
    let (produced, reencoded, expected) = if !cfg.copy {
        let out = work_dir.join(format!("reencoded.{}", cfg.archive_container.as_str()));
        concat_reencode(&cfg.ffmpeg, &present, &out, cfg.timeout)?;
        (out, true, expected)
    } else {
        let (p, normalized_secs) = try_copy_path(cfg, &present, work_dir)?;
        let expected = normalized_secs
            .filter(|secs| secs.is_finite() && *secs > 0.0)
            .unwrap_or(expected);
        (p, false, expected)
    };
    let produced = trim_audio_tail_if_needed(cfg, produced, work_dir);

    let duration = if expected > 0.0 {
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

    // 质量完整性校验（10-L3 §7.8）：判可疑**不删**，成品与分片都保留，只打标。
    // finalize 路径与 merge_group 走同一套 quality::inspect，避免两条合并链质量口径分叉。
    let (suspect, quality_reasons) = match &cfg.quality {
        Some(qc) => {
            let structure = judge_structure_of(&produced);
            let report = quality::inspect(qc, &produced, expected, structure);
            if report.is_suspect() || report.has_warnings() {
                tracing::warn!(
                    artifact = %produced.display(),
                    suspect = report.is_suspect(),
                    reasons = ?report.reasons(),
                    "finalize 成品质量检查未全通过（保留源与成品，标记待复核）"
                );
            }
            (report.is_suspect(), report.reasons())
        }
        None => (false, Vec::new()),
    };

    // 落 archive：`delete_parts=true` 时源要删，可直接 move；否则复制保源。
    // 对齐参考实现 `archive_merge_delete_parts`：合并路径的清源只看这个开关。
    let placed = if cfg.delete_parts {
        place(&produced, dest)?
    } else {
        copy_to(&produced, dest)?
    };

    // 删源分片（最后一步，且只在成品已就位后）。失败只告警：成品已归档，
    // 源没删掉只是占空间，不应让整次收尾失败。
    if cfg.delete_parts {
        for p in &present {
            if let Err(e) = remove_session(p, &p.with_extension("idx")) {
                tracing::warn!(
                    media = %p.display(),
                    error = %e,
                    "finalize 合并后清理分片失败（成品已归档，仅残留源文件）"
                );
            }
        }
    }

    // 可疑标记落到成品旁边（§7.8），只影响 janitor 淘汰顺序，失败只告警。
    if suspect {
        if let Err(e) = vigilrec_state::suspect::mark(&placed.dest, &quality_reasons) {
            tracing::warn!(
                artifact = %placed.dest.display(),
                error = %e,
                "finalize 写可疑标记失败（成品已归档，仅影响淘汰顺序）"
            );
        }
    }

    Ok(MergeOutcome::Merged {
        artifact: placed.dest,
        bytes: placed.bytes,
        duration_sec: duration,
        parts: present.len(),
        reencoded,
        suspect,
        quality_reasons,
    })
}

/// 探测各输入的可播时长之和；一个都探不到时返回 0。
fn expected_finalize_secs(cfg: &MergeConfig, inputs: &[PathBuf]) -> f64 {
    inputs
        .iter()
        .filter_map(|p| {
            probe::probe(&cfg.ffprobe, p)
                .ok()
                .and_then(|m| m.video_duration().or_else(|| m.audio_duration()))
                .filter(|d| d.is_finite() && *d > 0.0)
        })
        .sum()
}

/// 音频比视频长出 1 秒以上时，剪掉音频尾巴（`-c copy`，不转码）。
///
/// BIGO 原生断流后音轨常比视频多几秒，直拼会把容器时长拉长；播放器表现为
/// 「画面结束还在响」，质量检查也会把实测帧率误判低 20%+。
fn trim_audio_tail_if_needed(cfg: &MergeConfig, produced: PathBuf, work_dir: &Path) -> PathBuf {
    let Ok(parsed) = probe::probe_with_timeout(&cfg.ffprobe, &produced, cfg.timeout) else {
        return produced;
    };
    let (Some(video), Some(audio)) = (parsed.video_duration(), parsed.audio_duration()) else {
        return produced;
    };
    if !video.is_finite() || !audio.is_finite() || audio <= video + 1.0 {
        return produced;
    }
    let trimmed = work_dir.join(format!("trimmed.{}", cfg.archive_container.as_str()));
    match trim_to_shortest(&cfg.ffmpeg, &produced, &trimmed, cfg.timeout) {
        Ok(_) if trimmed.metadata().map(|m| m.len() > 0).unwrap_or(false) => {
            let _ = std::fs::remove_file(&produced);
            trimmed
        }
        Ok(_) => {
            let _ = std::fs::remove_file(&trimmed);
            produced
        }
        Err(err) => {
            tracing::warn!(error = %err, "剪音频尾巴失败，保留原合并产物");
            let _ = std::fs::remove_file(&trimmed);
            produced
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
    use crate::run::MB;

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
            MergeOutcome::Single { artifact, bytes } => {
                assert_eq!(artifact, dest);
                assert!(bytes > 0, "搬运出来的成品不能是 0 字节");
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
        let ts = crate::ts_probe::fixture_playable_ts();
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
            MergeOutcome::Single { artifact, bytes } => {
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
        assert!(is_header_only(&empty, &p), "404B、时长为 0 应判空片");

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
            is_header_only(&tiny, &p),
            "215B、0.006s 的伪时长残片应判空片"
        );

        // 同样的探测结果，但文件很大 → 不是空片（可能含可恢复数据）
        std::fs::write(&f, vec![0u8; (EMPTY_PART_MAX_BYTES + 1) as usize]).unwrap();
        assert!(
            !is_header_only(&empty, &p),
            "超过阈值的残片必须保守拒绝，不能当空片丢"
        );

        // 可播片（有时长）永远不是空片
        std::fs::write(&f, vec![0u8; 404]).unwrap();
        let playable = probe::MediaProbe {
            format_name: Some("flv".into()),
            duration_secs: Some(3.0),
            ..Default::default()
        };
        assert!(!is_header_only(&playable, &p));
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
}
