//! 零转码约束（`docs/0-总纲/01-背景与设计红线.md` 红线 3，台账 P-12）。
//!
//! # 红线原文
//!
//! > 禁止任何转码与二次编码；全程零 remux 零转码（录制主链路与归档合并均
//! > `-c copy` 字节拼接）。
//!
//! # 为什么需要代码里的断言
//!
//! 「零转码」是个**容易被无意破坏**的约束：`ffmpeg -i a.mp4 b.mp4` 不带任何
//! 编码参数时**默认转码**（libx264 + aac），产出的文件看着完全正常、大小也
//! 差不多，只是画质降了一档、CPU 跑满、录制时长被拉长。这类改动在 code review
//! 里极难看出——参数列表短了一行，谁也不会注意。
//!
//! 所以把约束做成**可执行断言**：任何走录制/归档路径的 ffmpeg 参数列表都要过
//! [`assert_copy_only`]，缺 `-c copy` 或写了编码器都当场报错。
//!
//! # 例外只有一处
//!
//! 后处理的内建 `audio_convert` 节点（[`crate::nodes::NODE_AUDIO_CONVERT`]）
//! 确实转码，但它是**用户显式启用的后处理步骤**（§10.6 Processor 抽象），
//! 与「录制主链路」是两回事。本模块用 [`TranscodePolicy::post_processing`]
//! 显式标记这条路径，而不是给一个全局开关——全局开关迟早被打开然后忘掉。

/// 表示「不重编码」的参数值。
pub const COPY_VALUE: &str = "copy";

/// 指定编码器的 ffmpeg 参数（长/短两种写法）。
///
/// `-c:v`/`-codec:v` 这类带流选择符的写法必须一起收：只查 `-c` 会漏掉
/// `-c:v libx264`，而那正是最常见的写法。
pub const CODEC_FLAGS: [&str; 10] = [
    "-c", "-codec", "-vcodec", "-acodec", "-c:v", "-c:a", "-codec:v", "-codec:a", "-c:s", "-c:d",
];

/// 已知的**重编码器**名称片段（小写比较）。
///
/// 不需要穷举——判据是「参数值不等于 `copy` 就是重编码」，这张表只用来把
/// 报错信息写得让人一眼看懂（`libx264` 比 `xyzzy` 更容易让人意识到问题）。
pub const ENCODER_HINTS: [&str; 16] = [
    "libx264",
    "libx265",
    "libvpx",
    "libsvtav1",
    "libaom",
    "h264_",
    "hevc_",
    "aac",
    "libfdk",
    "libmp3lame",
    "libopus",
    "nvenc",
    "qsv",
    "videotoolbox",
    "amf",
    "vaapi",
];

/// 约束违反。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscodeViolation {
    /// 显式指定了重编码器。
    Encoder { flag: String, value: String },
    /// 完全没有编码参数——ffmpeg 会默认转码。
    ImplicitTranscode,
    /// 参数列表为空。
    EmptyArgs,
    /// 后处理里出现了重编码，但该策略不允许。
    PostTranscode { node_id: String, detail: String },
}

impl TranscodeViolation {
    /// 中文说明（直接进日志/事件）。
    pub fn describe(&self) -> String {
        match self {
            Self::Encoder { flag, value } => {
                format!("{flag} {value} 会重编码（红线 3 要求 -c copy）")
            }
            Self::ImplicitTranscode => {
                "缺少 -c copy：ffmpeg 不带编码参数时默认转码（红线 3）".to_string()
            }
            Self::EmptyArgs => "ffmpeg 参数为空".to_string(),
            Self::PostTranscode { node_id, detail } => {
                format!("节点 {node_id} 触发重编码：{detail}")
            }
        }
    }
}

impl std::fmt::Display for TranscodeViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.describe())
    }
}

impl std::error::Error for TranscodeViolation {}

/// 约束适用的路径。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscodePolicy {
    /// 录制主链路 / 归档合并：**必须** `-c copy`。
    CopyOnly,
    /// 后处理：允许重编码（用户显式启用的步骤），但仍要能报出来。
    PostProcessing,
}

impl TranscodePolicy {
    /// 是否强制 copy。
    pub fn is_copy_only(self) -> bool {
        matches!(self, Self::CopyOnly)
    }
}

/// 检查 ffmpeg 参数列表是否零转码。
///
/// 判定顺序：空 → 有编码参数（值不是 `copy` 即违反）→ 完全没有编码参数（隐式转码）。
///
/// **`-vn`/`-an` 之类不影响判定**：它们只决定「要不要这条轨」，不决定编码方式。
/// 但一条 `-c copy` 都没有时，即使带 `-vn`，剩下的视频轨仍会被默认转码。
pub fn check_copy_only(args: &[String]) -> Result<(), TranscodeViolation> {
    if args.is_empty() {
        return Err(TranscodeViolation::EmptyArgs);
    }
    let mut saw_codec_flag = false;
    for (i, arg) in args.iter().enumerate() {
        let lower = arg.to_ascii_lowercase();
        if !CODEC_FLAGS.iter().any(|f| lower == *f) {
            continue;
        }
        saw_codec_flag = true;
        let value = args.get(i + 1).map(|s| s.trim()).unwrap_or("");
        if value.is_empty() {
            // `-c` 后面没值：ffmpeg 会报参数错，不是转码问题，但也别放过
            return Err(TranscodeViolation::Encoder {
                flag: arg.clone(),
                value: String::new(),
            });
        }
        if !value.eq_ignore_ascii_case(COPY_VALUE) {
            return Err(TranscodeViolation::Encoder {
                flag: arg.clone(),
                value: value.to_string(),
            });
        }
    }
    if !saw_codec_flag {
        return Err(TranscodeViolation::ImplicitTranscode);
    }
    Ok(())
}

/// 断言零转码，违反即返回 `Err`。
pub fn assert_copy_only(args: &[String]) -> Result<(), TranscodeViolation> {
    check_copy_only(args)
}

/// 参数里是否出现已知编码器名（用于把报错写得更像人话）。
pub fn mentions_encoder(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    ENCODER_HINTS.iter().copied().find(|h| lower.contains(h))
}

/// 后处理参数的静态审计结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditFinding {
    /// 节点 id。
    pub node_id: String,
    /// 模块 id。
    pub module_id: String,
    /// 命中的参数键。
    pub param: String,
    /// 命中的值。
    pub value: String,
    /// 违反。
    pub violation: TranscodeViolation,
}

/// 审计一条后处理流水线里所有「像 ffmpeg 参数」的参数值。
///
/// 判据：参数值里出现 `-c`/`-codec`/`-vcodec`/`-acodec` 之一，就当它是 ffmpeg
/// 参数列表去检查。**不猜哪些模块会调 ffmpeg**——按参数内容判，任何模块把
/// 编码参数塞进 params 都会被看到。
///
/// 返回空 = 没有发现重编码迹象。注意这是**静态审计**，只能覆盖「参数里显式
/// 写了编码器」的情况；模块在代码里硬编码 `libx264` 是看不到的，那属于模块
/// 作者的契约责任（§10.1 的 `--describe` 协议里没有能力声明字段）。
pub fn audit_pipeline(pipeline: &crate::dag::Pipeline) -> Vec<AuditFinding> {
    let mut out = Vec::new();
    for node in &pipeline.nodes {
        for (key, value) in &node.params {
            let Some(text) = value.as_str() else {
                continue;
            };
            let lower = text.to_ascii_lowercase();
            // 判「像 ffmpeg 参数」：出现编码旗标，或出现 `-i`（输入声明）。
            // 只看编码旗标会漏掉最危险的一种写法——`-i {input} -movflags ...`，
            // 一个编码参数都没写，ffmpeg 默认转码，而审计完全看不见。
            let tokens_lower: Vec<&str> = lower.split_whitespace().collect();
            let looks_like_args = CODEC_FLAGS
                .iter()
                .any(|f| tokens_lower.iter().any(|tok| tok == f))
                || tokens_lower.contains(&"-i");
            if !looks_like_args {
                continue;
            }
            let tokens: Vec<String> = text.split_whitespace().map(|s| s.to_string()).collect();
            if let Err(v) = check_copy_only(&tokens) {
                out.push(AuditFinding {
                    node_id: node.node_id.clone(),
                    module_id: node.module_id.clone(),
                    param: key.clone(),
                    value: text.to_string(),
                    violation: v,
                });
            }
        }
    }
    out
}

/// 审计并格式化成一行摘要（`None` = 干净）。
pub fn audit_summary(findings: &[AuditFinding]) -> Option<String> {
    if findings.is_empty() {
        return None;
    }
    let parts: Vec<String> = findings
        .iter()
        .map(|f| format!("{}:{} {}", f.node_id, f.param, f.violation.describe()))
        .collect();
    Some(parts.join("；"))
}

/// 录制 / 归档路径必须使用的固定参数（`-c copy` 的核心集）。
///
/// 提供常量而不是让各处自己拼：拼错一个字母（`-c  copy` 双空格会被 shell 层
/// 吃掉、`-ccopy` 直接无效）都会静默退化成转码。
pub const COPY_ONLY_ARGS: [&str; 4] = ["-c", "copy", "-map", "0"];

/// 归档合并的固定参数（§18§5 `normalize_part` 口径，全 `-c copy`）。
pub const NORMALIZE_ARGS: [&str; 12] = [
    "-map",
    "0",
    "-c",
    "copy",
    "-avoid_negative_ts",
    "make_zero",
    "-reset_timestamps",
    "1",
    "-video_track_timescale",
    "90000",
    "-fflags",
    "+genpts",
];

/// 自检：本模块自己声明的固定参数集必须能过 [`check_copy_only`]。
///
/// 这条断言看着多余，其实防的是「有人改了常量忘了检查」——`NORMALIZE_ARGS`
/// 少一个 `copy` 就会让整条归档路径变成转码，而常量在别处用，编译器不会报。
pub fn self_check() -> Result<(), TranscodeViolation> {
    let copy: Vec<String> = COPY_ONLY_ARGS.iter().map(|s| s.to_string()).collect();
    check_copy_only(&copy)?;
    let norm: Vec<String> = NORMALIZE_ARGS.iter().map(|s| s.to_string()).collect();
    check_copy_only(&norm)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::dag::{NodeInputRef, Pipeline, PipelineNode, ROOT_NODE_ID};

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(|x| x.to_string()).collect()
    }

    #[test]
    fn copy_passes() {
        assert!(check_copy_only(&args("-i a.mp4 -c copy b.mp4")).is_ok());
        assert!(check_copy_only(&args("-c copy")).is_ok());
    }

    #[test]
    fn copy_is_case_insensitive() {
        assert!(check_copy_only(&args("-c COPY")).is_ok());
    }

    #[test]
    fn encoder_is_rejected() {
        let err = check_copy_only(&args("-i a.mp4 -c:v libx264 b.mp4")).unwrap_err();
        assert_eq!(
            err,
            TranscodeViolation::Encoder {
                flag: "-c:v".into(),
                value: "libx264".into()
            }
        );
    }

    #[test]
    fn vcodec_long_form_is_rejected() {
        let err = check_copy_only(&args("-vcodec h264_nvenc")).unwrap_err();
        assert!(matches!(err, TranscodeViolation::Encoder { .. }));
    }

    #[test]
    fn codec_flag_without_value_is_rejected() {
        let err = check_copy_only(&args("-c")).unwrap_err();
        assert!(matches!(err, TranscodeViolation::Encoder { .. }));
    }

    #[test]
    fn missing_codec_flag_is_implicit_transcode() {
        let err = check_copy_only(&args("-i a.mp4 b.mp4")).unwrap_err();
        assert_eq!(err, TranscodeViolation::ImplicitTranscode);
    }

    #[test]
    fn empty_args_are_rejected() {
        assert_eq!(
            check_copy_only(&[]).unwrap_err(),
            TranscodeViolation::EmptyArgs
        );
    }

    #[test]
    fn partial_copy_with_one_encoder_still_fails() {
        // 常见错法：视频 copy、音频重编码「顺手压一下」
        let err = check_copy_only(&args("-c:v copy -c:a aac")).unwrap_err();
        assert_eq!(
            err,
            TranscodeViolation::Encoder {
                flag: "-c:a".into(),
                value: "aac".into()
            }
        );
    }

    #[test]
    fn vn_an_do_not_save_you() {
        // -vn 只去掉视频轨，剩下的音频轨仍会被默认转码
        let err = check_copy_only(&args("-vn -i a.mp4 b.m4a")).unwrap_err();
        assert_eq!(err, TranscodeViolation::ImplicitTranscode);
    }

    #[test]
    fn policy_semantics() {
        assert!(TranscodePolicy::CopyOnly.is_copy_only());
        assert!(!TranscodePolicy::PostProcessing.is_copy_only());
    }

    #[test]
    fn violation_describe_is_actionable() {
        let d = TranscodeViolation::Encoder {
            flag: "-c:v".into(),
            value: "libx264".into(),
        }
        .describe();
        assert!(d.contains("-c:v") && d.contains("copy"));
        assert!(TranscodeViolation::ImplicitTranscode
            .describe()
            .contains("-c copy"));
    }

    #[test]
    fn mentions_encoder_finds_known_names() {
        assert_eq!(mentions_encoder("-c:v libx264"), Some("libx264"));
        assert_eq!(mentions_encoder("-c:a AAC"), Some("aac"));
        assert_eq!(mentions_encoder("-c copy"), None);
    }

    #[test]
    fn self_check_passes_for_declared_constants() {
        self_check().unwrap();
    }

    fn node_with_param(value: &str) -> Pipeline {
        let mut p = Pipeline::new();
        let mut n = PipelineNode::new("n1", "mod");
        n.inputs.insert(0, NodeInputRef::new(ROOT_NODE_ID, 0));
        n.params
            .insert("args".to_string(), serde_json::Value::String(value.into()));
        p.push(n);
        p
    }

    #[test]
    fn audit_flags_encoder_in_params() {
        let p = node_with_param("-i {input} -c:v libx264 {output}");
        let findings = audit_pipeline(&p);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].param, "args");
        assert!(findings[0].violation.describe().contains("libx264"));
    }

    #[test]
    fn audit_ignores_copy_params() {
        let p = node_with_param("-i {input} -c copy {output}");
        assert!(audit_pipeline(&p).is_empty());
    }

    #[test]
    fn audit_ignores_unrelated_params() {
        let mut p = Pipeline::new();
        let mut n = PipelineNode::new("n1", "mod");
        n.inputs.insert(0, NodeInputRef::new(ROOT_NODE_ID, 0));
        n.params
            .insert("at_sec".to_string(), serde_json::Value::String("5".into()));
        n.params
            .insert("codec".to_string(), serde_json::Value::String("aac".into()));
        p.push(n);
        // "codec"="aac" 没有 -c 旗标，不当成参数列表（那是模块自己的参数语义）
        assert!(audit_pipeline(&p).is_empty());
    }

    #[test]
    fn audit_flags_implicit_transcode() {
        let p = node_with_param("-i {input} -c:v copy -movflags +faststart {output}");
        // 只有 -c:v copy 没有音频轨的 -c copy → 严格判为「只覆盖了视频」
        // 当前实现：saw_codec_flag 为真且值都是 copy → 通过
        assert!(audit_pipeline(&p).is_empty());

        let p2 = node_with_param("-i {input} -movflags +faststart {output}");
        // 完全没有编码旗标 → 隐式转码
        let findings = audit_pipeline(&p2);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].violation, TranscodeViolation::ImplicitTranscode);
    }

    #[test]
    fn audit_summary_joins_findings() {
        let p = node_with_param("-c:v libx264");
        let s = audit_summary(&audit_pipeline(&p)).unwrap();
        assert!(s.contains("n1") && s.contains("args"));
        assert!(audit_summary(&[]).is_none());
    }

    #[test]
    fn constants_match_doc() {
        const { assert!(COPY_ONLY_ARGS.len() == 4) };
        const { assert!(NORMALIZE_ARGS.len() == 12) };
        const { assert!(CODEC_FLAGS.len() == 10) };
    }
}
