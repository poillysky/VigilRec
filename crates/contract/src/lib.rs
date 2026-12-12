//! 跨层事件契约（`docs/架构改造-分层解耦与故障隔离.md` §4）。
//!
//! 这一层只放**数据形状**，不放行为：没有平台名、没有落盘路径模板、没有
//! 配置读取。L1/L2/L3/L4 各自实现自己的订阅者，谁也不 import 谁。
//!
//! 依赖方向是单向的：所有层 → `contract`，`contract` → 无。

use std::collections::BTreeMap;
use std::path::PathBuf;

pub mod stream_end;
pub mod streams;

pub use stream_end::{MediaEnd, StreamEnd};
pub use streams::{CdnCandidateFn, KeyDecoder, RoundOutcome};

/// 切分动因（L2 产生，L3/L4 消费）。
///
/// 三种切分里只有 [`SplitReason::Discontinuity`] 必须切断合并组：阈值切分的
/// 两个 part 时间轴连续，直拼无碍；流不连续/断流直拼会「边播边停」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitReason {
    /// 时长/体积到阈值（流仍连续）。
    Threshold,
    /// 流不连续（`EXT-X-DISCONTINUITY` / `EXT-X-MAP` 变化 / 换轨）。
    Discontinuity,
    /// 断流/停止/用户停止（run 结束）。
    Interrupted,
}

impl SplitReason {
    /// 字符串名（事件/日志/台账用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Threshold => "threshold",
            Self::Discontinuity => "discontinuity",
            Self::Interrupted => "interrupted",
        }
    }

    /// 从台账字符串还原；未知值按 [`SplitReason::Threshold`] 处理。
    ///
    /// 未知值不 panic：历史库里的 `split_reason` 可能来自旧版本，读侧必须
    /// 容错，否则一次升级就让所有老会话读失败。
    pub fn parse(raw: &str) -> Self {
        match raw {
            "discontinuity" => Self::Discontinuity,
            "interrupted" => Self::Interrupted,
            _ => Self::Threshold,
        }
    }

    /// 是否只封 part、run 继续。
    pub fn keeps_run_open(self) -> bool {
        matches!(self, Self::Threshold | Self::Discontinuity)
    }

    /// 是否强制切断合并组。
    pub fn breaks_merge_group(self) -> bool {
        matches!(self, Self::Discontinuity | Self::Interrupted)
    }

    /// 是否属于「流不连续」语义（对应历史字段 `rollover`）。
    pub fn is_rollover(self) -> bool {
        self == Self::Discontinuity
    }
}

/// 一个已封口 part 的完整事件（L2 → L3a/L3b）。
///
/// L2 只发这个事件：不拼归档路径、不删源、不决定合并组。L3a 登记台账，
/// L3b 收到后决定何时合并。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartSealed {
    /// run 标识（同一次续录内不变；未知时由消费方补）。
    pub run_id: u64,
    /// part 序号（同一 run 内 0 起）。
    pub part_no: u32,
    /// 媒体文件路径。
    pub media_path: PathBuf,
    /// 索引文件路径。
    pub index_path: PathBuf,
    /// 本片开录墙钟毫秒。
    pub started_ms: i64,
    /// 本片封口墙钟毫秒。
    pub ended_ms: i64,
    /// 本片字节数。
    pub bytes: u64,
    /// 本片时长毫秒（协议侧给出的安全时长：墙钟或分片累计）。
    pub duration_ms: u64,
    /// 容器（`ts` / `flv` / `mp4` / ...）。
    pub container: String,
    /// 切分动因。
    pub split_reason: SplitReason,
}

impl PartSealed {
    /// 本片时长（秒）。
    pub fn duration_sec(&self) -> f64 {
        self.duration_ms as f64 / 1000.0
    }

    /// 转成合并/归档用的轻量引用。
    pub fn as_part_ref(&self) -> PartRef {
        PartRef {
            run_id: self.run_id,
            part_no: self.part_no,
            media_path: self.media_path.clone(),
            index_path: self.index_path.clone(),
            started_ms: self.started_ms,
            container: self.container.clone(),
        }
    }
}

/// 一个新 part 的标识（L2 开写即发，L3a 据此尽早建台账）。
///
/// 早建台账有两个硬理由：滚动合并要能按 run 查到这一片；进程崩溃后
/// 恢复扫描要能从台账知道「这个文件属于哪个 run」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartRef {
    /// run 标识（未知时为 0，由消费方补）。
    pub run_id: u64,
    /// part 序号（同一 run 内 0 起）。
    pub part_no: u32,
    /// 媒体文件路径。
    pub media_path: PathBuf,
    /// 索引文件路径。
    pub index_path: PathBuf,
    /// 本片开录墙钟毫秒。
    pub started_ms: i64,
    /// 容器（`ts` / `flv` / `mp4` / ...）。
    pub container: String,
}

/// 一次 part 边界：上一片封口 + 下一片开写。
///
/// 轮转时两者都有；run 收尾时只有 `sealed`（不再开新片）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartBoundary {
    /// 刚封口的 part（run 收尾时是最后一片）。
    pub sealed: Option<PartSealed>,
    /// 刚开写的 part（run 收尾时为 `None`）。
    pub opened: Option<PartRef>,
}

impl PartBoundary {
    /// 轮转：一片封口、一片开写。
    pub fn rotate(sealed: PartSealed, opened: PartRef) -> Self {
        Self {
            sealed: Some(sealed),
            opened: Some(opened),
        }
    }

    /// run 收尾：只有最后一片封口。
    pub fn final_seal(sealed: PartSealed) -> Self {
        Self {
            sealed: Some(sealed),
            opened: None,
        }
    }
}

/// 一个可进入后处理的成品（L3b → L4）。
///
/// L4 只消费这个事件；失败只更新该 artifact 的后处理状态，不影响录制/归档。
#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactReady {
    /// 成品 id（幂等键）。
    pub artifact_id: String,
    /// 房间 id。
    pub room_id: String,
    /// 成品路径。
    pub path: PathBuf,
    /// 容器。
    pub container: String,
    /// 时长（秒）。
    pub duration_sec: f64,
    /// 字节数。
    pub bytes: u64,
    /// 内容开始墙钟毫秒。
    pub started_at: i64,
    /// 内容结束墙钟毫秒。
    pub ended_at: i64,
    /// 组成该成品的 part 引用。
    pub parts: Vec<PartRef>,
    /// 附带元数据（host / room_name / suspect 等），消费方按需取用。
    pub meta: BTreeMap<String, String>,
}

impl ArtifactReady {
    /// 取附加元数据。
    pub fn meta(&self, key: &str) -> Option<&str> {
        self.meta.get(key).map(String::as_str)
    }
}

/// 后处理结果状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostStatus {
    /// 完成。
    Completed,
    /// 流水线为空/未启用，主动跳过（不是失败）。
    Skipped,
    /// 失败（需重试或告警）。
    Failed,
}

impl PostStatus {
    /// 字符串名（事件/日志/任务表用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

/// 后处理结果（L4 → L3a/L5）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostOutcome {
    /// 对应成品 id。
    pub artifact_id: String,
    /// 结果状态。
    pub status: PostStatus,
    /// 失败原因（成功/跳过时为 `None`）。
    pub error: Option<String>,
}

impl PostOutcome {
    /// 完成。
    pub fn completed(artifact_id: impl Into<String>) -> Self {
        Self {
            artifact_id: artifact_id.into(),
            status: PostStatus::Completed,
            error: None,
        }
    }

    /// 跳过。
    pub fn skipped(artifact_id: impl Into<String>) -> Self {
        Self {
            artifact_id: artifact_id.into(),
            status: PostStatus::Skipped,
            error: None,
        }
    }

    /// 失败。
    pub fn failed(artifact_id: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            artifact_id: artifact_id.into(),
            status: PostStatus::Failed,
            error: Some(error.into()),
        }
    }

    /// 是否成功（含主动跳过）。
    pub fn is_ok(&self) -> bool {
        matches!(self.status, PostStatus::Completed | PostStatus::Skipped)
    }
}

/// 架构分层（`docs/架构改造-分层解耦与故障隔离.md` §3.1 / §4.6）。
///
/// 错误、指标、日志都带这个维度：一旦故障发生，必须能直接回答「是哪一层
/// 出的问题」，而不是从一行中文里猜。层名是稳定契约，不许改名。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layer {
    /// L1 接入适配：探测、签名、解析播放信息、平台私有密钥还原。
    L1Sources,
    /// L2 协议取流：HLS/DASH/FLV/RTMP/Agora 与安全切点。
    L2Protocol,
    /// L3a 热落盘：命名、Writer、part 台账、封口。
    L3aStorage,
    /// L3b 冷归档：分组、合并、校验、转移、清理。
    L3bArchive,
    /// L4 后处理：元数据、封面、上传、通知、重试。
    L4Post,
    /// L5 控制面：配置快照、调度、平台分桶、熔断、观测。
    L5Control,
    /// Infra 共享内核：网络、状态库、媒体、通知通道。
    Infra,
}

impl Layer {
    /// 稳定字符串（日志 / 事件 / 指标标签）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::L1Sources => "l1_sources",
            Self::L2Protocol => "l2_protocol",
            Self::L3aStorage => "l3a_storage",
            Self::L3bArchive => "l3b_archive",
            Self::L4Post => "l4_post",
            Self::L5Control => "l5_control",
            Self::Infra => "infra",
        }
    }

    /// 全部层（测试 / 文档自检遍历用）。
    pub fn all() -> &'static [Layer] {
        &[
            Layer::L1Sources,
            Layer::L2Protocol,
            Layer::L3aStorage,
            Layer::L3bArchive,
            Layer::L4Post,
            Layer::L5Control,
            Layer::Infra,
        ]
    }
}

/// 带层标签的结构化错误（跨层传递统一形状）。
///
/// 取代裸 `(String, String)`：`code` 是稳定标识，`retryable` 决定重试策略，
/// `context` 只给人看。层内可以继续用自己的错误类型，只在**跨层边界**折成它。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerError {
    /// 出错的层。
    pub layer: Layer,
    /// 稳定错误码（进日志 / 指标标签，不许改名）。
    pub code: &'static str,
    /// 是否值得在稍后重试。
    pub retryable: bool,
    /// 可读上下文（脱敏后）。
    pub context: String,
}

impl LayerError {
    /// 新建。
    pub fn new(
        layer: Layer,
        code: &'static str,
        retryable: bool,
        context: impl Into<String>,
    ) -> Self {
        Self {
            layer,
            code,
            retryable,
            context: context.into(),
        }
    }

    /// 可重试错误。
    pub fn retryable(layer: Layer, code: &'static str, context: impl Into<String>) -> Self {
        Self::new(layer, code, true, context)
    }

    /// 不可重试错误。
    pub fn permanent(layer: Layer, code: &'static str, context: impl Into<String>) -> Self {
        Self::new(layer, code, false, context)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn sealed(part_no: u32) -> PartSealed {
        PartSealed {
            run_id: 7,
            part_no,
            media_path: PathBuf::from(format!("/s/p-{part_no}.ts")),
            index_path: PathBuf::from(format!("/s/p-{part_no}.idx")),
            started_ms: 1_000 * i64::from(part_no),
            ended_ms: 2_000 * i64::from(part_no),
            bytes: 10,
            duration_ms: 1_000,
            container: "ts".to_string(),
            split_reason: SplitReason::Threshold,
        }
    }

    #[test]
    fn split_reason_round_trip_and_semantics() {
        for r in [
            SplitReason::Threshold,
            SplitReason::Discontinuity,
            SplitReason::Interrupted,
        ] {
            assert_eq!(SplitReason::parse(r.as_str()), r);
        }
        assert_eq!(
            SplitReason::parse("unknown-from-old-db"),
            SplitReason::Threshold,
            "未知值必须容错成阈值切分"
        );
        assert!(SplitReason::Threshold.keeps_run_open());
        assert!(!SplitReason::Interrupted.keeps_run_open());
        assert!(!SplitReason::Threshold.breaks_merge_group());
        assert!(SplitReason::Discontinuity.breaks_merge_group());
        assert!(SplitReason::Interrupted.breaks_merge_group());
        assert!(SplitReason::Discontinuity.is_rollover());
    }

    #[test]
    fn sealed_converts_to_part_ref() {
        let s = sealed(3);
        let r = s.as_part_ref();
        assert_eq!(r.run_id, s.run_id);
        assert_eq!(r.part_no, s.part_no);
        assert_eq!(r.media_path, s.media_path);
        assert_eq!(r.index_path, s.index_path);
        assert_eq!(r.started_ms, s.started_ms);
        assert_eq!(r.container, s.container);
        assert!((s.duration_sec() - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn boundary_shapes_rotation_and_final() {
        let rotated = PartBoundary::rotate(sealed(0), sealed(1).as_part_ref());
        assert!(rotated.sealed.is_some());
        assert_eq!(rotated.opened.as_ref().map(|p| p.part_no), Some(1));

        let tail = PartBoundary::final_seal(sealed(1));
        assert!(tail.sealed.is_some());
        assert!(tail.opened.is_none(), "收尾不再开新片");
    }

    #[test]
    fn artifact_ready_carries_meta_and_parts() {
        let mut meta = BTreeMap::new();
        meta.insert("host".to_string(), "主播".to_string());
        let a = ArtifactReady {
            artifact_id: "a1".into(),
            room_id: "r1".into(),
            path: PathBuf::from("/arch/a.mp4"),
            container: "mp4".into(),
            duration_sec: 12.5,
            bytes: 999,
            started_at: 0,
            ended_at: 12_500,
            parts: vec![sealed(0).as_part_ref(), sealed(1).as_part_ref()],
            meta,
        };
        assert_eq!(a.meta("host"), Some("主播"));
        assert_eq!(a.meta("missing"), None);
        assert_eq!(a.parts.len(), 2);
    }

    #[test]
    fn post_outcome_status_helpers() {
        let ok = PostOutcome::completed("a1");
        assert!(ok.is_ok());
        assert_eq!(ok.status.as_str(), "completed");

        let skipped = PostOutcome::skipped("a1");
        assert!(skipped.is_ok(), "空流水线跳过不算失败");
        assert_eq!(skipped.status.as_str(), "skipped");

        let failed = PostOutcome::failed("a1", "ffmpeg died");
        assert!(!failed.is_ok());
        assert_eq!(failed.error.as_deref(), Some("ffmpeg died"));
    }

    #[test]
    fn layer_labels_are_stable_and_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for layer in Layer::all() {
            let name = layer.as_str();
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "{name} 不是稳定的小写下划线标签"
            );
            assert!(seen.insert(name), "{name} 重复");
        }
        assert_eq!(Layer::all().len(), 7);
        assert_eq!(Layer::L1Sources.as_str(), "l1_sources");
        assert_eq!(Layer::L2Protocol.as_str(), "l2_protocol");
        assert_eq!(Layer::L3aStorage.as_str(), "l3a_storage");
        assert_eq!(Layer::L3bArchive.as_str(), "l3b_archive");
        assert_eq!(Layer::L4Post.as_str(), "l4_post");
        assert_eq!(Layer::L5Control.as_str(), "l5_control");
        assert_eq!(Layer::Infra.as_str(), "infra");
    }

    #[test]
    fn layer_error_constructors_set_retry_flag() {
        let retry = LayerError::retryable(Layer::L2Protocol, "NET_TIMEOUT", "read timeout");
        assert!(retry.retryable);
        assert_eq!(retry.layer, Layer::L2Protocol);
        assert_eq!(retry.code, "NET_TIMEOUT");

        let permanent = LayerError::permanent(Layer::L3bArchive, "artifact_rejected", "bad");
        assert!(!permanent.retryable);

        let explicit = LayerError::new(Layer::L4Post, "post_failed", true, "upload failed");
        assert_eq!(explicit.context, "upload failed");
        assert!(explicit.retryable);
    }
}
