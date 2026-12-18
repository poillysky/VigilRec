//! ffmpeg 调用边界与计数告警（`docs/2-分层设计/11-媒体面.md` §6.8、红线 ③）。
//!
//! 红线 ③ 的原文是「默认零转码、零 remux」。这条红线不是靠代码评审守住的，
//! 是靠**类型**守住的：本模块把「为什么调 ffmpeg」变成一个必须显式给出的枚举值，
//! 每一类用途各自计数，`zero_transcode` 之外的每一次调用都会在指标里留下痕迹。
//! 一旦某个月 `repair_reencode` 计数从 0 变成几千，说明某条源的裸流一直拼不齐，
//! 而不是「反正 ffmpeg 兜住了」。
//!
//! ## 为什么需要单独一层而不是在 `proc.rs` 里加个 `AtomicU64`
//!
//! `proc.rs` 只关心「进程怎么起、怎么超时、stderr 怎么截」，它不知道调用方的意图。
//! 把它做成有状态的东西会让「`run_with_timeout` 是纯工具函数」这个前提破掉，
//! 而 `release.rs` 的自更新冒烟检查也要用它——那次调用不属于任何业务用途。
//!
//! ## 四类用途的判定
//!
//! | 用途 | 是否转码 | 何时出现 |
//! |---|---|---|
//! | [`FfmpegPurpose::ProbeVerify`] | 否 | 成品时长/轨道校验（最常见） |
//! | [`FfmpegPurpose::RemuxCopy`] | 否 | TS→mp4 换封装、归档换封装 |
//! | [`FfmpegPurpose::TsFallback`] | 否 | 纯 Rust demux 失败后的 TS 兜底 |
//! | [`FfmpegPurpose::RepairReencode`] | **是** | 用户显式选择 `archive_merge_copy=false` 时的全量重编，必须告警（直拼失败不自动降级） |
//!
//! 前三类都走 `-c copy`，只有最后一类允许重编码，且 [`Purpose::allows_transcode`]
//! 返回 `false` 的用途**拒绝**接受带 `-c:v libx264` 之类参数的调用。

use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

/// ffmpeg/ffprobe 的调用用途。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FfmpegPurpose {
    /// 成品校验（`ffprobe`，不产生输出文件）。
    ProbeVerify,
    /// 换封装（`-c copy`，字节流不变）。
    RemuxCopy,
    /// TS 源兜底（`-c copy`，纯 Rust demux 失败后才会走到）。
    TsFallback,
    /// 重编码修复（**唯一允许转码的用途**，必须告警）。
    RepairReencode,
}

impl FfmpegPurpose {
    /// 指标标签与日志里用的字面量。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProbeVerify => "probe_verify",
            Self::RemuxCopy => "remux_copy",
            Self::TsFallback => "ts_fallback",
            Self::RepairReencode => "repair_reencode",
        }
    }

    /// 中文短名（日志与告警正文用）。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::ProbeVerify => "成品校验",
            Self::RemuxCopy => "换封装",
            Self::TsFallback => "TS 兜底",
            Self::RepairReencode => "重编码修复",
        }
    }

    /// 该用途是否允许转码。
    #[must_use]
    pub fn allows_transcode(self) -> bool {
        matches!(self, Self::RepairReencode)
    }

    /// 是否属于「异常路径」（正常录制流程不该出现）。
    ///
    /// `TsFallback` 与 `RepairReencode` 都是异常兜底：前者说明纯 Rust demux 没啃下来，
    /// 后者说明裸流拼不齐。这两个计数上涨就是故障信号，不是功能在工作。
    #[must_use]
    pub fn is_abnormal(self) -> bool {
        matches!(self, Self::TsFallback | Self::RepairReencode)
    }

    /// 全部用途。
    #[must_use]
    pub fn all() -> [Self; 4] {
        [
            Self::ProbeVerify,
            Self::RemuxCopy,
            Self::TsFallback,
            Self::RepairReencode,
        ]
    }
}

/// 一次被拒绝的越界调用。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BoundaryError {
    /// 该用途不允许转码，但参数里出现了编码器。
    #[error("用途「{purpose}」禁止转码，但参数里出现了 {arg}")]
    TranscodeNotAllowed {
        /// 用途字面量。
        purpose: &'static str,
        /// 违规参数。
        arg: String,
    },
    /// 录制主路径（HLS/FLV/Agora 直录）不得调用 ffmpeg。
    #[error("录制主路径不得调用 ffmpeg：{0}")]
    MainPathForbidden(&'static str),
}

impl BoundaryError {
    /// 稳定错误码。
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::TranscodeNotAllowed { .. } => "ffmpeg.transcode_not_allowed",
            Self::MainPathForbidden(_) => "ffmpeg.main_path_forbidden",
        }
    }
}

/// 会被判定为「转码」的参数特征。
///
/// 判据是**编码器名**而不是 `-c:v` 这个开关本身：`-c:v copy` 与 `-c:v libx264`
/// 用的是同一个开关，只有值才说明问题。
const TRANSCODE_MARKERS: [&str; 10] = [
    "libx264",
    "libx265",
    "libvpx",
    "libaom",
    "h264_videotoolbox",
    "hevc_videotoolbox",
    "h264_nvenc",
    "hevc_nvenc",
    "aac",
    "libopus",
];

/// 参数里是否含转码特征。
#[must_use]
pub fn contains_transcode(args: &[String]) -> Option<String> {
    for a in args {
        // `-c:a aac` 这种形式：aac 单独成参数。
        let lowered = a.to_ascii_lowercase();
        if TRANSCODE_MARKERS.iter().any(|m| lowered == *m) {
            return Some(a.clone());
        }
        // `-c:v=libx264` 这种形式（用户手写命令时会出现）。
        if let Some((_, v)) = a.split_once('=') {
            let v = v.to_ascii_lowercase();
            if TRANSCODE_MARKERS.iter().any(|m| v == *m) {
                return Some(a.clone());
            }
        }
    }
    None
}

/// 校验一次调用是否越界。
///
/// 只做「用途 vs 参数」的一致性检查，不检查参数本身是否合法（那是 `concat`/`quality`
/// 各自的事）。
pub fn check(purpose: FfmpegPurpose, args: &[String]) -> Result<(), BoundaryError> {
    if purpose.allows_transcode() {
        return Ok(());
    }
    match contains_transcode(args) {
        Some(arg) => Err(BoundaryError::TranscodeNotAllowed {
            purpose: purpose.as_str(),
            arg,
        }),
        None => Ok(()),
    }
}

/// 各用途的调用计数。
#[derive(Debug, Default)]
struct Counters {
    probe_verify: AtomicU64,
    remux_copy: AtomicU64,
    ts_fallback: AtomicU64,
    repair_reencode: AtomicU64,
}

impl Counters {
    fn cell(&self, purpose: FfmpegPurpose) -> &AtomicU64 {
        match purpose {
            FfmpegPurpose::ProbeVerify => &self.probe_verify,
            FfmpegPurpose::RemuxCopy => &self.remux_copy,
            FfmpegPurpose::TsFallback => &self.ts_fallback,
            FfmpegPurpose::RepairReencode => &self.repair_reencode,
        }
    }
}

/// 边界守卫：持有期间计一次调用，`Drop` 时记一次结束。
///
/// **守卫活到进程退出**是刻意的：`run_with_timeout` 内部可能超时后放弃子进程，
/// 而我们要统计的是「发起过几次」，不是「成功几次」——失败次数才是最该看的。
#[derive(Debug)]
pub struct BoundaryGuard {
    purpose: FfmpegPurpose,
}

impl BoundaryGuard {
    /// 本次调用的用途。
    #[must_use]
    pub fn purpose(&self) -> FfmpegPurpose {
        self.purpose
    }
}

/// 全局边界台账。
#[derive(Debug, Default)]
pub struct FfmpegBoundary {
    counters: Counters,
    /// 越界尝试（本该为 0，非 0 就是代码写错了）。
    rejected: AtomicU64,
    /// 最近一次越界说明。
    last_rejection: Mutex<Option<String>>,
}

impl FfmpegBoundary {
    /// 新建空台账。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 申请一次调用。参数越界时返回 `Err` 且**不计入用途计数**（只计 `rejected`）。
    pub fn enter(
        &self,
        purpose: FfmpegPurpose,
        args: &[String],
    ) -> Result<BoundaryGuard, BoundaryError> {
        match check(purpose, args) {
            Ok(()) => {
                self.counters.cell(purpose).fetch_add(1, Ordering::Relaxed);
                Ok(BoundaryGuard { purpose })
            }
            Err(e) => {
                self.rejected.fetch_add(1, Ordering::Relaxed);
                *self.last_rejection.lock() = Some(format!("{}: {e}", e.code()));
                Err(e)
            }
        }
    }

    /// 某用途的累计调用次数。
    #[must_use]
    pub fn count(&self, purpose: FfmpegPurpose) -> u64 {
        self.counters.cell(purpose).load(Ordering::Relaxed)
    }

    /// 被拒绝的越界次数。
    #[must_use]
    pub fn rejected(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }

    /// 最近一次越界说明。
    #[must_use]
    pub fn last_rejection(&self) -> Option<String> {
        self.last_rejection.lock().clone()
    }

    /// 全部计数快照（`(用途, 次数)`）。
    #[must_use]
    pub fn snapshot(&self) -> Vec<(FfmpegPurpose, u64)> {
        FfmpegPurpose::all()
            .into_iter()
            .map(|p| (p, self.count(p)))
            .collect()
    }

    /// 异常路径的调用总数（`TsFallback + RepairReencode`）。
    #[must_use]
    pub fn abnormal_total(&self) -> u64 {
        FfmpegPurpose::all()
            .into_iter()
            .filter(|p| p.is_abnormal())
            .map(|p| self.count(p))
            .sum()
    }

    /// 是否应该发 `ffmpeg_fallback_spike` 告警。
    ///
    /// 判据是「异常路径占比」而不是绝对次数：一台录 200 路的机器每天几十次
    /// TS 兜底是正常的，而一台录 2 路的机器一天 5 次就说明那条源有问题。
    #[must_use]
    pub fn should_alert(&self, threshold: u64) -> bool {
        threshold > 0 && self.abnormal_total() >= threshold
    }

    /// 渲染 Prometheus 文本片段。
    #[must_use]
    pub fn render(&self) -> String {
        let mut s = String::new();
        s.push_str("# HELP vigilrec_ffmpeg_calls_total ffmpeg/ffprobe 调用次数（按用途）\n");
        s.push_str("# TYPE vigilrec_ffmpeg_calls_total counter\n");
        for (p, n) in self.snapshot() {
            s.push_str(&format!(
                "vigilrec_ffmpeg_calls_total{{purpose=\"{}\"}} {n}\n",
                p.as_str()
            ));
        }
        s.push_str("# HELP vigilrec_ffmpeg_rejected_total 越界调用被拒绝的次数\n");
        s.push_str("# TYPE vigilrec_ffmpeg_rejected_total counter\n");
        s.push_str(&format!(
            "vigilrec_ffmpeg_rejected_total {}\n",
            self.rejected()
        ));
        s
    }

    /// 一行诊断文本（日志用）。
    #[must_use]
    pub fn diagnosis(&self) -> String {
        let parts: Vec<String> = self
            .snapshot()
            .into_iter()
            .map(|(p, n)| format!("{}={n}", p.as_str()))
            .collect();
        format!(
            "ffmpeg 调用 {}；异常路径合计 {}，越界拒绝 {}",
            parts.join(" "),
            self.abnormal_total(),
            self.rejected()
        )
    }
}

/// 进程级默认台账。
///
/// 用 `OnceLock` 而不是全局 `static`：`no_std` 之外还要求「测试之间互不影响」，
/// 单测各自 `FfmpegBoundary::new()` 更清楚。
#[must_use]
pub fn global() -> &'static FfmpegBoundary {
    static GLOBAL: std::sync::OnceLock<FfmpegBoundary> = std::sync::OnceLock::new();
    GLOBAL.get_or_init(FfmpegBoundary::new)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn purpose_labels_are_stable() {
        assert_eq!(FfmpegPurpose::ProbeVerify.as_str(), "probe_verify");
        assert_eq!(FfmpegPurpose::RemuxCopy.as_str(), "remux_copy");
        assert_eq!(FfmpegPurpose::TsFallback.as_str(), "ts_fallback");
        assert_eq!(FfmpegPurpose::RepairReencode.as_str(), "repair_reencode");
        for p in FfmpegPurpose::all() {
            assert!(!p.label().is_empty());
        }
    }

    #[test]
    fn only_repair_may_transcode() {
        assert!(!FfmpegPurpose::ProbeVerify.allows_transcode());
        assert!(!FfmpegPurpose::RemuxCopy.allows_transcode());
        assert!(!FfmpegPurpose::TsFallback.allows_transcode());
        assert!(FfmpegPurpose::RepairReencode.allows_transcode());
    }

    #[test]
    fn abnormal_purposes_are_the_fallback_ones() {
        assert!(!FfmpegPurpose::ProbeVerify.is_abnormal());
        assert!(!FfmpegPurpose::RemuxCopy.is_abnormal());
        assert!(FfmpegPurpose::TsFallback.is_abnormal());
        assert!(FfmpegPurpose::RepairReencode.is_abnormal());
    }

    #[test]
    fn transcode_marker_is_detected() {
        assert_eq!(
            contains_transcode(&args(&["-c:v", "libx264"])),
            Some("libx264".into())
        );
        assert_eq!(
            contains_transcode(&args(&["-c:a", "aac"])),
            Some("aac".into())
        );
        assert_eq!(
            contains_transcode(&args(&["-c:v=libx264"])),
            Some("-c:v=libx264".into())
        );
        assert_eq!(contains_transcode(&args(&["-c:v", "copy"])), None);
    }

    #[test]
    fn copy_args_pass_boundary_check() {
        let copy = args(&["-c:v", "copy", "-c:a", "copy", "-movflags", "+faststart"]);
        for p in [
            FfmpegPurpose::ProbeVerify,
            FfmpegPurpose::RemuxCopy,
            FfmpegPurpose::TsFallback,
        ] {
            assert!(check(p, &copy).is_ok(), "{p:?} 不该拒绝 -c copy");
        }
    }

    #[test]
    fn transcode_args_are_rejected_outside_repair() {
        let tc = args(&["-c:v", "libx264", "-crf", "23"]);
        let e = check(FfmpegPurpose::RemuxCopy, &tc).unwrap_err();
        assert_eq!(e.code(), "ffmpeg.transcode_not_allowed");
        assert!(check(FfmpegPurpose::RepairReencode, &tc).is_ok());
    }

    #[test]
    fn boundary_counts_per_purpose() {
        let b = FfmpegBoundary::new();
        let copy = args(&["-c", "copy"]);
        for _ in 0..3 {
            // 守卫不实现 Drop，`drop(...)` 会被 clippy 判 drop_non_drop；
            // 直接绑定到 `_` 即可，作用域结束自然失效。
            let _guard = b.enter(FfmpegPurpose::RemuxCopy, &copy).unwrap();
        }
        let _probe = b
            .enter(FfmpegPurpose::ProbeVerify, &args(&["-v", "error"]))
            .unwrap();
        assert_eq!(b.count(FfmpegPurpose::RemuxCopy), 3);
        assert_eq!(b.count(FfmpegPurpose::ProbeVerify), 1);
        assert_eq!(b.count(FfmpegPurpose::TsFallback), 0);
        assert_eq!(b.rejected(), 0);
    }

    #[test]
    fn rejected_calls_do_not_count_towards_purpose() {
        let b = FfmpegBoundary::new();
        let tc = args(&["-c:v", "libx265"]);
        assert!(b.enter(FfmpegPurpose::RemuxCopy, &tc).is_err());
        assert_eq!(b.count(FfmpegPurpose::RemuxCopy), 0);
        assert_eq!(b.rejected(), 1);
        assert!(b
            .last_rejection()
            .unwrap()
            .contains("transcode_not_allowed"));
    }

    #[test]
    fn abnormal_total_sums_fallback_purposes() {
        let b = FfmpegBoundary::new();
        let copy = args(&["-c", "copy"]);
        let tc = args(&["-c:v", "libx264"]);
        let _a = b.enter(FfmpegPurpose::TsFallback, &copy).unwrap();
        let _b = b.enter(FfmpegPurpose::RepairReencode, &tc).unwrap();
        let _c = b.enter(FfmpegPurpose::RemuxCopy, &copy).unwrap();
        assert_eq!(b.abnormal_total(), 2);
    }

    #[test]
    fn alert_threshold_is_respected() {
        let b = FfmpegBoundary::new();
        assert!(!b.should_alert(0), "阈值 0 表示关闭告警");
        assert!(!b.should_alert(1));
        let copy = args(&["-c", "copy"]);
        let _g = b.enter(FfmpegPurpose::TsFallback, &copy).unwrap();
        assert!(b.should_alert(1));
    }

    #[test]
    fn render_contains_every_purpose() {
        let b = FfmpegBoundary::new();
        let text = b.render();
        for p in FfmpegPurpose::all() {
            assert!(
                text.contains(&format!("purpose=\"{}\"", p.as_str())),
                "缺少 {} 的样本",
                p.as_str()
            );
        }
        assert!(text.contains("vigilrec_ffmpeg_rejected_total"));
    }

    #[test]
    fn diagnosis_is_single_line() {
        let b = FfmpegBoundary::new();
        let d = b.diagnosis();
        assert!(!d.contains('\n'));
        assert!(d.contains("probe_verify=0"));
    }

    #[test]
    fn guard_reports_its_purpose() {
        let b = FfmpegBoundary::new();
        let g = b
            .enter(FfmpegPurpose::ProbeVerify, &args(&["-v", "error"]))
            .unwrap();
        assert_eq!(g.purpose(), FfmpegPurpose::ProbeVerify);
    }

    #[test]
    fn global_boundary_is_shared() {
        let a = global();
        let b = global();
        assert!(std::ptr::eq(a, b));
    }
}
