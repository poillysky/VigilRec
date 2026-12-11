//! NSFW 敏感内容守卫（`docs/2-分层设计/14-L5后处理层.md` §10.5，台账 P-9）。
//!
//! # 为什么这是「守卫」而不是「过滤器」
//!
//! 管理面板、通知推送、SSE 事件里出现裸露缩略图既不专业也易泄露——但它同时是
//! **用户自己的数据**。所以这里的定位是：默认不主动展示、需要显式确认才放行，
//! 而不是删掉或永久隐藏。守卫做三件事：
//!
//! 1. **打码**：`extract_cover` / `contact_sheet` 产物过一遍 `boxblur`，
//!    前端只在用户点「显示原图」时请求未打码版。
//! 2. **跳帧**：抽缩略图时跳过纯黑帧（黑屏没有信息量，占了采样名额）与
//!    高肤色占比帧（可选，默认关）。
//! 3. **标记**：成品打 `nsfw=true`，前端默认折叠。
//!
//! # 只对 NSFW 域启用
//!
//! 07§4 要求「不得出现 `if 成人` 这类散落分支」，所以开关来自
//! [`vigilrec_config::NsfwGuardConfig`]（挂在 profile 上），由调用方把
//! `ResolvedProfile.nsfw_guard` 传进来。**本模块自己不看 `DomainKind`**——
//! 看一眼就够构成一处散落分支。

use std::path::{Path, PathBuf};
use std::time::Duration;

use vigilrec_config::NsfwGuardConfig;
use vigilrec_media_ffmpeg::proc::{run_with_timeout, NoWindowExt};

/// 默认 `boxblur` 半径（像素）。复用 `config` 的同一默认值（打码半径是同一
/// 业务事实，config 存 `i64`、这里用 `u32`，值必须一致，统一到 config）。
pub const DEFAULT_BLUR_RADIUS: u32 = vigilrec_config::profile::DEFAULT_BLUR_RADIUS as u32;
/// 打码超时。
pub const BLUR_TIMEOUT_SECS: u64 = 120;
/// 打码产物后缀（`{stem}.blurred.{ext}`）。
pub const BLURRED_TAG: &str = "blurred";
/// 判「纯黑」的亮度阈值（0~255）：平均亮度低于它即视为黑屏。
pub const BLACK_LUMA_THRESHOLD: f64 = 16.0;
/// 判「肤色占比过高」的阈值（0.0~1.0）。
pub const SKIN_RATIO_THRESHOLD: f64 = 0.55;

/// 守卫错误。
#[derive(Debug, thiserror::Error)]
pub enum GuardError {
    #[error("输入文件不存在：{0}")]
    Missing(String),
    #[error("打码失败：{0}")]
    Blur(String),
    #[error("文件操作失败（{path}）：{detail}")]
    Io { path: String, detail: String },
}

/// 生效的守卫策略（已把 `Option<bool>` 展开成确定值）。
///
/// 展开点只有 [`GuardPolicy::from_config`] 一处，下游不再判 `Option`——
/// `Option<bool>` 在三个调用点各判一次，必然出现「一处当 true、一处当 false」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuardPolicy {
    /// 打码缩略图。
    pub blur_thumbnails: bool,
    /// 跳过敏感帧。
    pub skip_sensitive_frames: bool,
    /// `boxblur` 半径。
    pub blur_radius: u32,
    /// 前端需二次确认才展示原图。
    pub require_confirm: bool,
}

impl Default for GuardPolicy {
    /// 默认**关闭**（FSW 域的行为）。
    fn default() -> Self {
        Self {
            blur_thumbnails: false,
            skip_sensitive_frames: false,
            blur_radius: DEFAULT_BLUR_RADIUS,
            require_confirm: false,
        }
    }
}

impl GuardPolicy {
    /// 从配置展开。
    ///
    /// `blur_thumbnails` 与 `require_confirm` 的 `None` 都按 **true** 处理：
    /// 这两个字段的 `None` 语义是「没配，按域默认」，而挂在 NSFW profile 上的
    /// 守卫没配就该打码——漏打码的代价（泄露）远大于多打一次码的代价（糊一点）。
    /// `skip_sensitive_frames` 的 `None` 按 **false**：肤色检测是启发式的，
    /// 默认开启会静默丢掉正常帧。
    pub fn from_config(cfg: &NsfwGuardConfig) -> Self {
        Self {
            blur_thumbnails: cfg.blur_thumbnails.unwrap_or(true),
            skip_sensitive_frames: cfg.skip_sensitive_frames.unwrap_or(false),
            blur_radius: if cfg.blur_radius > 0 {
                cfg.blur_radius.min(200) as u32
            } else {
                DEFAULT_BLUR_RADIUS
            },
            require_confirm: cfg.require_confirm.unwrap_or(true),
        }
    }

    /// 全关（FSW 域）。
    pub fn disabled() -> Self {
        Self::default()
    }

    /// 是否完全不做事（三个开关都关时调用方可整段跳过）。
    pub fn is_noop(&self) -> bool {
        !self.blur_thumbnails && !self.skip_sensitive_frames && !self.require_confirm
    }
}

/// 一帧的采样判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameVerdict {
    /// 可用。
    Usable,
    /// 纯黑，跳过。
    TooDark,
    /// 肤色占比过高，跳过。
    TooMuchSkin,
}

impl FrameVerdict {
    pub fn is_usable(self) -> bool {
        matches!(self, Self::Usable)
    }
}

/// 判一帧是否可用。
///
/// `luma` 是平均亮度（0~255），`skin_ratio` 是肤色像素占比（0~1）。
/// **`skip_sensitive_frames` 关掉时只判黑屏**：黑屏判定与内容无关（画面本来就
/// 没东西），任何域都该跳；肤色判定才是有争议的那一半。
pub fn judge_frame(luma: f64, skin_ratio: f64, policy: GuardPolicy) -> FrameVerdict {
    if luma.is_finite() && luma < BLACK_LUMA_THRESHOLD {
        return FrameVerdict::TooDark;
    }
    if policy.skip_sensitive_frames && skin_ratio.is_finite() && skin_ratio >= SKIN_RATIO_THRESHOLD
    {
        return FrameVerdict::TooMuchSkin;
    }
    FrameVerdict::Usable
}

/// 打码产物的路径（`{stem}.blurred{ext}`）。
///
/// 用 `with_file_name` 而不是 `with_extension`：`a.b.c.mp4` 用 `with_extension`
/// 会得到 `a.b.blurred`，把 `.c` 吃掉。
pub fn blurred_path(src: &Path) -> PathBuf {
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "out".into());
    let ext = src
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "jpg".into());
    src.with_file_name(format!("{stem}.{BLURRED_TAG}.{ext}"))
}

/// 给图片打码（`ffmpeg -vf boxblur`）。
///
/// 幂等：目标已存在直接返回（重跑后处理不该重复解码同一张图）。
pub fn blur_image(
    ffmpeg: &str,
    src: &Path,
    policy: GuardPolicy,
) -> Result<Option<PathBuf>, GuardError> {
    if !policy.blur_thumbnails {
        return Ok(None);
    }
    if !src.is_file() {
        return Err(GuardError::Missing(src.to_string_lossy().to_string()));
    }
    let dest = blurred_path(src);
    if dest.is_file() {
        return Ok(Some(dest));
    }
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| GuardError::Io {
            path: dir.to_string_lossy().to_string(),
            detail: e.to_string(),
        })?;
    }
    // `boxblur=luma_radius:luma_power`——半径过大 ffmpeg 会自己钳到图像尺寸，
    // 不需要我们先探测分辨率。
    let radius = policy.blur_radius.max(1);
    let vf = format!("boxblur={radius}:2");
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        &src.to_string_lossy(),
        "-vf",
        &vf,
        "-y",
        &dest.to_string_lossy(),
    ]);
    cmd.no_window();
    run_with_timeout(cmd, Duration::from_secs(BLUR_TIMEOUT_SECS))
        .map_err(|e| GuardError::Blur(e.to_string()))?;
    if !dest.is_file() {
        return Err(GuardError::Blur("打码未产出文件".into()));
    }
    Ok(Some(dest))
}

/// 批量打码，返回 `(原图, 打码图)` 对。
///
/// 单张失败只记日志不中断：一张封面打不出来不该让整条后处理链失败——成品视频
/// 才是主体。
pub fn blur_all(ffmpeg: &str, images: &[PathBuf], policy: GuardPolicy) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    if !policy.blur_thumbnails {
        return out;
    }
    for img in images {
        match blur_image(ffmpeg, img, policy) {
            Ok(Some(b)) => out.push((img.clone(), b)),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(image = %img.display(), error = %e, "缩略图打码失败（跳过该张）");
            }
        }
    }
    out
}

/// 挑选一个「预览该用哪张」的路径。
///
/// 打码版存在就优先用它——这是守卫的核心：**默认路径返回打码版**，
/// 未打码版只在前端显式要「原图」且通过 `require_confirm` 后才给。
pub fn display_path(original: &Path, policy: GuardPolicy) -> PathBuf {
    if !policy.blur_thumbnails {
        return original.to_path_buf();
    }
    let b = blurred_path(original);
    if b.is_file() {
        b
    } else {
        // 打码版还没生成：**返回打码版的预期路径而不是原图**。
        // 返回原图会让前端在生成前就把敏感图推出去，这正是要防的。
        b
    }
}

/// 前端展示前是否需要二次确认。
pub fn needs_confirm(policy: GuardPolicy) -> bool {
    policy.require_confirm
}

/// 成品要写入 meta 的标签（§10.5「元数据标记」）。
///
/// 返回 `None` 表示不该打标（FSW 域）；调用方按 `Some(true)` 写 `nsfw` 字段。
pub fn nsfw_tag(policy: GuardPolicy, domain_is_nsfw: bool) -> Option<bool> {
    if domain_is_nsfw {
        Some(true)
    } else {
        let _ = policy;
        None
    }
}

/// 采样时该跳过的帧数上限（防止全片黑屏时一帧都选不出来）。
pub const MAX_CONSECUTIVE_SKIPS: usize = 8;

/// 在一串候选帧里挑出可用的。
///
/// `samples` 是 `(时间点秒, 亮度, 肤色占比)`。返回 `(选中的时间点, 跳过的数量)`。
/// **全部不可用时退回第一帧**：一个黑屏封面也好过一个「没有封面」的空位，
/// 至少能让人知道这条录制存在。
pub fn select_frames(samples: &[(f64, f64, f64)], policy: GuardPolicy) -> (Vec<f64>, usize) {
    let mut picked = Vec::new();
    let mut skipped = 0usize;
    let mut consecutive = 0usize;
    for (t, luma, skin) in samples {
        if consecutive >= MAX_CONSECUTIVE_SKIPS {
            // 连续跳过太多说明整片都是黑的/敏感的，继续筛只会一无所获
            break;
        }
        match judge_frame(*luma, *skin, policy) {
            FrameVerdict::Usable => {
                picked.push(*t);
                consecutive = 0;
            }
            _ => {
                skipped += 1;
                consecutive += 1;
            }
        }
    }
    if picked.is_empty() {
        if let Some((t, _, _)) = samples.first() {
            picked.push(*t);
        }
    }
    (picked, skipped)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn nsfw_cfg() -> NsfwGuardConfig {
        NsfwGuardConfig {
            blur_thumbnails: Some(true),
            skip_sensitive_frames: Some(true),
            blur_radius: 16,
            require_confirm: Some(true),
        }
    }

    #[test]
    fn default_policy_is_off() {
        let p = GuardPolicy::default();
        assert!(!p.blur_thumbnails);
        assert!(!p.require_confirm);
        assert!(p.is_noop());
    }

    #[test]
    fn config_none_defaults_to_blurring() {
        let cfg = NsfwGuardConfig {
            blur_thumbnails: None,
            skip_sensitive_frames: None,
            blur_radius: 0,
            require_confirm: None,
        };
        let p = GuardPolicy::from_config(&cfg);
        assert!(p.blur_thumbnails, "NSFW 域没配也该打码");
        assert!(p.require_confirm);
        assert!(!p.skip_sensitive_frames, "肤色检测默认关");
        assert_eq!(p.blur_radius, DEFAULT_BLUR_RADIUS);
    }

    #[test]
    fn config_explicit_false_is_respected() {
        let cfg = NsfwGuardConfig {
            blur_thumbnails: Some(false),
            skip_sensitive_frames: Some(false),
            blur_radius: 4,
            require_confirm: Some(false),
        };
        let p = GuardPolicy::from_config(&cfg);
        assert!(!p.blur_thumbnails);
        assert!(!p.require_confirm);
        assert_eq!(p.blur_radius, 4);
        assert!(p.is_noop());
    }

    #[test]
    fn blur_radius_is_clamped() {
        let cfg = NsfwGuardConfig {
            blur_radius: 9999,
            ..nsfw_cfg()
        };
        assert_eq!(GuardPolicy::from_config(&cfg).blur_radius, 200);
        let cfg2 = NsfwGuardConfig {
            blur_radius: -5,
            ..nsfw_cfg()
        };
        assert_eq!(
            GuardPolicy::from_config(&cfg2).blur_radius,
            DEFAULT_BLUR_RADIUS
        );
    }

    #[test]
    fn dark_frames_are_skipped_even_without_sensitive_check() {
        let p = GuardPolicy::disabled();
        assert_eq!(judge_frame(2.0, 0.0, p), FrameVerdict::TooDark);
        assert_eq!(judge_frame(100.0, 0.9, p), FrameVerdict::Usable);
    }

    #[test]
    fn skin_check_only_when_enabled() {
        let p = GuardPolicy {
            skip_sensitive_frames: true,
            ..GuardPolicy::disabled()
        };
        assert_eq!(judge_frame(100.0, 0.8, p), FrameVerdict::TooMuchSkin);
        assert_eq!(judge_frame(100.0, 0.2, p), FrameVerdict::Usable);
    }

    #[test]
    fn non_finite_samples_are_usable() {
        let p = GuardPolicy {
            skip_sensitive_frames: true,
            ..GuardPolicy::disabled()
        };
        assert_eq!(judge_frame(f64::NAN, f64::NAN, p), FrameVerdict::Usable);
    }

    #[test]
    fn blurred_path_keeps_multi_dot_stem() {
        let p = blurred_path(Path::new("/a/x.y.z.mp4"));
        assert_eq!(p, PathBuf::from("/a/x.y.z.blurred.mp4"));
    }

    #[test]
    fn blurred_path_defaults_extension_to_jpg() {
        assert_eq!(
            blurred_path(Path::new("/a/cover")),
            PathBuf::from("/a/cover.blurred.jpg")
        );
    }

    #[test]
    fn blur_skips_when_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("c.jpg");
        std::fs::write(&img, b"x").unwrap();
        let r = blur_image("ffmpeg", &img, GuardPolicy::disabled()).unwrap();
        assert!(r.is_none());
    }

    #[test]
    fn blur_rejects_missing_input() {
        let dir = tempfile::tempdir().unwrap();
        let err = blur_image("ffmpeg", &dir.path().join("nope.jpg"), nsfw_policy()).unwrap_err();
        assert!(matches!(err, GuardError::Missing(_)));
    }

    fn nsfw_policy() -> GuardPolicy {
        GuardPolicy::from_config(&nsfw_cfg())
    }

    #[test]
    fn blur_all_returns_empty_when_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("c.jpg");
        std::fs::write(&img, b"x").unwrap();
        assert!(blur_all("ffmpeg", &[img], GuardPolicy::disabled()).is_empty());
    }

    #[test]
    fn display_path_prefers_blurred_even_before_it_exists() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("c.jpg");
        std::fs::write(&orig, b"x").unwrap();
        let p = nsfw_policy();
        // 还没生成打码版 → 返回预期路径，**不是原图**
        let d = display_path(&orig, p);
        assert_eq!(d, blurred_path(&orig));
        assert_ne!(d, orig);
        // 生成后返回同一个路径
        std::fs::write(&d, b"b").unwrap();
        assert_eq!(display_path(&orig, p), d);
    }

    #[test]
    fn display_path_is_original_when_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("c.jpg");
        std::fs::write(&orig, b"x").unwrap();
        assert_eq!(display_path(&orig, GuardPolicy::disabled()), orig);
    }

    #[test]
    fn nsfw_tag_only_for_nsfw_domain() {
        let p = nsfw_policy();
        assert_eq!(nsfw_tag(p, true), Some(true));
        assert_eq!(nsfw_tag(p, false), None);
        assert_eq!(nsfw_tag(GuardPolicy::disabled(), false), None);
    }

    #[test]
    fn needs_confirm_follows_policy() {
        assert!(needs_confirm(nsfw_policy()));
        assert!(!needs_confirm(GuardPolicy::disabled()));
    }

    #[test]
    fn select_frames_skips_dark_and_picks_usable() {
        let samples = vec![(0.0, 3.0, 0.0), (5.0, 100.0, 0.1), (10.0, 120.0, 0.2)];
        let (picked, skipped) = select_frames(&samples, GuardPolicy::disabled());
        assert_eq!(picked, vec![5.0, 10.0]);
        assert_eq!(skipped, 1);
    }

    #[test]
    fn select_frames_gives_up_after_too_many_skips() {
        let mut samples = Vec::new();
        for i in 0..20 {
            samples.push((i as f64, 1.0, 0.0));
        }
        samples.push((99.0, 200.0, 0.0));
        let (picked, skipped) = select_frames(&samples, GuardPolicy::disabled());
        assert_eq!(skipped, MAX_CONSECUTIVE_SKIPS, "连续跳过到上限就停");
        // 全黑时退回第一帧，至少有个封面
        assert_eq!(picked, vec![0.0]);
    }

    #[test]
    fn select_frames_falls_back_to_first_when_all_bad() {
        let samples = vec![(1.0, 0.0, 0.9), (2.0, 0.0, 0.9)];
        let p = GuardPolicy {
            skip_sensitive_frames: true,
            ..GuardPolicy::disabled()
        };
        let (picked, _) = select_frames(&samples, p);
        assert_eq!(picked, vec![1.0], "宁可给个黑封面也不给空位");
    }

    #[test]
    fn select_frames_on_empty_input() {
        let (picked, skipped) = select_frames(&[], GuardPolicy::disabled());
        assert!(picked.is_empty());
        assert_eq!(skipped, 0);
    }

    #[test]
    fn constants_match_doc() {
        const { assert!(DEFAULT_BLUR_RADIUS > 0) };
        const { assert!(SKIN_RATIO_THRESHOLD > 0.0 && SKIN_RATIO_THRESHOLD < 1.0) };
        const { assert!(BLACK_LUMA_THRESHOLD > 0.0) };
    }
}
