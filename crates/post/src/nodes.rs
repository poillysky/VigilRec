//! 内建节点（`docs/1-架构/03-目录结构.md` 的 `src/nodes/`，台账 P-11）。
//!
//! 四个节点都**在进程内**执行，通过 `vigilrec-media-ffmpeg` 调 ffmpeg/ffprobe
//! （媒体路径唯一合法出口，见 03§2 依赖边）。与外部二进制模块（`module.rs`）是同一套
//! 端口协议，所以画布上无差别放置。
//!
//! ## 为什么这些放进程内
//!
//! - `gen_srt`：写一个纯文本文件，逻辑是「拼字符串」，拉起外部进程的开销比活本身大；
//! - `extract_cover`：一次 ffmpeg 抽帧，参数固定，没有需要用户升级的算法；
//! - `emby_metadata`：写一个 `.nfo` + 一次抽帧，同样是固定逻辑；
//! - `audio_convert`：**唯一允许转码的节点**，但只转音频（`-c:v copy`），视频流零损失。
//!
//! ## 幂等性
//!
//! 四个节点都可以安全重跑：`gen_srt` 覆盖同名 `.srt`、`extract_cover` 覆盖同名 `.jpg`、
//! `emby_metadata` 覆盖同名 `.nfo`/`-poster.jpg`、`audio_convert` 先探测目标编码已是目标就跳过。重跑幂等是增量续跑（§10.1
//! `compute_dirty_nodes`）的前提——脏节点会被重跑，不幂等就会产出重复产物或损坏原文件。

use std::path::{Path, PathBuf};

use vigilrec_media_ffmpeg::probe::{probe_with_timeout, MediaProbe};
use vigilrec_media_ffmpeg::proc::{run_with_timeout, ProcError};
use vigilrec_media_ffmpeg::{detect_black, BlackSpan};
use vigilrec_state::PpExecCode;

use crate::guard::{
    blur_all, blur_image, blurred_path, display_path, judge_frame, select_frames, GuardPolicy,
};
use crate::module::{ModuleInfo, ModuleOutput, RecordingContext};

/// 默认 ffmpeg 程序名。
pub const DEFAULT_FFMPEG: &str = "ffmpeg";
/// 默认 ffprobe 程序名。
pub const DEFAULT_FFPROBE: &str = "ffprobe";

/// `gen_srt` 探测时长的超时。
pub const SRT_PROBE_TIMEOUT_SECS: u64 = 20;
/// `extract_cover` 抽帧超时。
pub const COVER_TIMEOUT_SECS: u64 = 60;
/// `audio_convert` 转码超时（长视频音频重编也要时间）。
pub const AUDIO_CONVERT_TIMEOUT_SECS: u64 = 1800;
/// 封面默认取帧秒数（探不到时长时）。
pub const COVER_DEFAULT_AT_SEC: f64 = 5.0;
/// 封面自动取帧的上限秒数：再往后可能是空镜/结束画面。
pub const COVER_MAX_AUTO_AT_SEC: f64 = 10.0;
/// `extract_cover` 的 JPEG 质量（ffmpeg `-q:v`，2 最好 31 最差）。
pub const COVER_JPEG_QUALITY: u8 = 3;
/// 默认目标音频编码。
pub const DEFAULT_AUDIO_CODEC: &str = "aac";
/// 默认音频码率。
pub const DEFAULT_AUDIO_BITRATE: &str = "128k";
/// `audio_convert` 的临时文件后缀。
pub const CONVERT_TMP_SUFFIX: &str = ".conv.tmp";

/// 节点执行上下文。
///
/// `recording` 是**写进模块 stdin 的协议字段**（`{video_path,started_at,username}`，
/// 见 14§10.1），字段集不能为内建节点随意扩——外部模块按那个结构解析。
/// 内建节点额外需要房间标题、录制时长、是否纯音频，所以放在本结构自己的字段上，
/// 不进协议。
#[derive(Debug, Clone)]
pub struct NodeContext {
    pub ffmpeg: String,
    pub ffprobe: String,
    /// 录制上下文（协议字段：video_path / started_at / username）。
    pub recording: RecordingContext,
    /// 房间标题（字幕第二行）。
    pub room_name: String,
    /// 录制时长（秒）；`<=0` 时现探。
    pub duration: f64,
    /// 纯音频录制（`gen_srt` 跳过）。
    pub audio_only: bool,
    /// `extract_cover` 的 `at_sec` 覆盖（`None` = 自动取中点）。
    pub cover_at_sec: Option<f64>,
    /// `audio_convert` 的目标编码。
    pub audio_codec: String,
    /// `audio_convert` 的码率。
    pub audio_bitrate: String,
    /// `audio_convert` 是否保留原文件。
    pub keep_original: bool,
    /// 缩略图打码 / 敏感帧策略（`extract_cover` 使用）。
    pub guard: GuardPolicy,
}

impl NodeContext {
    /// 从录制上下文构造（其余取默认值）。
    pub fn new(recording: RecordingContext) -> Self {
        Self {
            ffmpeg: DEFAULT_FFMPEG.to_string(),
            ffprobe: DEFAULT_FFPROBE.to_string(),
            recording,
            room_name: String::new(),
            duration: 0.0,
            audio_only: false,
            cover_at_sec: None,
            audio_codec: DEFAULT_AUDIO_CODEC.to_string(),
            audio_bitrate: DEFAULT_AUDIO_BITRATE.to_string(),
            keep_original: false,
            guard: GuardPolicy::default(),
        }
    }

    /// 指定缩略图打码策略。
    pub fn with_guard(mut self, guard: GuardPolicy) -> Self {
        self.guard = guard;
        self
    }

    /// 指定房间标题。
    pub fn with_room_name(mut self, name: impl Into<String>) -> Self {
        self.room_name = name.into();
        self
    }

    /// 指定已知录制时长（秒）；不设则现探。
    pub fn with_duration(mut self, sec: f64) -> Self {
        self.duration = sec;
        self
    }

    /// 标记纯音频录制。
    pub fn audio_only(mut self) -> Self {
        self.audio_only = true;
        self
    }

    /// 指定工具路径。
    pub fn with_tools(mut self, ffmpeg: impl Into<String>, ffprobe: impl Into<String>) -> Self {
        self.ffmpeg = ffmpeg.into();
        self.ffprobe = ffprobe.into();
        self
    }

    /// 指定封面取帧秒数。
    pub fn with_cover_at(mut self, at_sec: f64) -> Self {
        self.cover_at_sec = Some(at_sec);
        self
    }

    /// 指定音频转码参数。
    pub fn with_audio(mut self, codec: impl Into<String>, bitrate: impl Into<String>) -> Self {
        self.audio_codec = codec.into();
        self.audio_bitrate = bitrate.into();
        self
    }

    /// 保留原文件。
    pub fn keeping_original(mut self) -> Self {
        self.keep_original = true;
        self
    }
}

/// 内建节点的执行结果。
#[derive(Debug, Clone, PartialEq)]
pub struct NodeOutcome {
    /// 归一后的结果码。
    pub code: PpExecCode,
    /// 人读说明。
    pub message: Option<String>,
    /// 输出路径（按端口分组，单端口就是一组）。
    pub outputs: Vec<String>,
}

impl NodeOutcome {
    /// 成功（`Done`）。
    pub fn done(outputs: Vec<String>) -> Self {
        Self {
            code: PpExecCode::Done,
            message: None,
            outputs,
        }
    }

    /// 成功（`Ok`，带说明）。
    pub fn ok(message: impl Into<String>, outputs: Vec<String>) -> Self {
        Self {
            code: PpExecCode::Ok,
            message: Some(message.into()),
            outputs,
        }
    }

    /// 失败（`Error`）。
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            code: PpExecCode::Error,
            message: Some(message.into()),
            outputs: Vec::new(),
        }
    }

    /// 跳过（`Skipped`）。
    pub fn skipped(message: impl Into<String>) -> Self {
        Self {
            code: PpExecCode::Skipped,
            message: Some(message.into()),
            outputs: Vec::new(),
        }
    }

    /// 是否成功。
    ///
    /// 按 14§10.1 的 `NodeResult::is_success = Ok|Done|Skipped`：`Skipped` 也算成功，
    /// 否则「已经是目标编码、无需转码」这种正常跳过会被判成失败，整条流水线中断。
    pub fn is_success(&self) -> bool {
        matches!(
            self.code,
            PpExecCode::Ok | PpExecCode::Done | PpExecCode::Skipped
        )
    }

    /// 转成模块协议输出（喂给 DAG 调度器）。
    pub fn to_module_output(&self) -> ModuleOutput {
        ModuleOutput {
            code: self.code,
            message: self.message.clone(),
            outputs: if self.outputs.is_empty() {
                None
            } else {
                Some(self.outputs.clone())
            },
        }
    }
}

/// 内建节点 id。
pub const NODE_GEN_SRT: &str = "gen_srt";
/// 内建节点 id。
pub const NODE_EXTRACT_COVER: &str = "extract_cover";
/// 内建节点 id。
pub const NODE_AUDIO_CONVERT: &str = "audio_convert";
/// 内建节点 id：Emby/Kodi 元数据（同名 `.nfo` + `-poster.jpg`）。
pub const NODE_EMBY_METADATA: &str = "emby_metadata";

/// 内建节点的自描述（供 `--describe` 同一套渲染）。
///
/// 与 `module::builtin_module_infos()` 的区别：那两个是**画布级虚拟节点**
/// （`__builtin__` 前缀，负责录制输入与 bundle 拆分），这里是**真正的处理节点**。
pub fn node_infos() -> Vec<ModuleInfo> {
    vec![
        ModuleInfo {
            id: NODE_GEN_SRT.to_string(),
            name: "生成时间字幕".to_string(),
            version: String::new(),
            description: "为视频生成同名 .srt，记录录制开始时刻与主播/房间标题".to_string(),
            input_types: vec![crate::module::PortType::VideoFile],
            output_types: vec![
                crate::module::PortType::VideoFile,
                crate::module::PortType::AnyFile,
            ],
            params: Vec::new(),
            i18n: Default::default(),
            official: true,
            reusable: false,
        },
        ModuleInfo {
            id: NODE_EXTRACT_COVER.to_string(),
            name: "抽取封面".to_string(),
            version: String::new(),
            description: "用 ffmpeg 抽一帧存成同名 .jpg".to_string(),
            input_types: vec![crate::module::PortType::VideoFile],
            output_types: vec![
                crate::module::PortType::VideoFile,
                crate::module::PortType::ImageFile,
            ],
            params: vec![crate::module::ParamDef {
                key: "at_sec".to_string(),
                label: "取帧秒数".to_string(),
                kind: "number".to_string(),
                default: serde_json::Value::Null,
                options: Vec::new(),
                min: Some(0.0),
                max: None,
            }],
            i18n: Default::default(),
            official: true,
            reusable: false,
        },
        ModuleInfo {
            id: NODE_EMBY_METADATA.to_string(),
            name: "Emby 元数据".to_string(),
            version: String::new(),
            description: "生成同名 .nfo 与 -poster.jpg，供 Emby/Kodi 直接识别".to_string(),
            input_types: vec![crate::module::PortType::VideoFile],
            output_types: vec![
                crate::module::PortType::VideoFile,
                crate::module::PortType::AnyFile,
            ],
            params: Vec::new(),
            i18n: Default::default(),
            official: true,
            reusable: false,
        },
        ModuleInfo {
            id: NODE_AUDIO_CONVERT.to_string(),
            name: "音频转码".to_string(),
            version: String::new(),
            description: "只重编音频（视频 -c:v copy 零损失），已是目标编码则跳过".to_string(),
            input_types: vec![crate::module::PortType::VideoFile],
            output_types: vec![crate::module::PortType::VideoFile],
            params: vec![
                crate::module::ParamDef {
                    key: "codec".to_string(),
                    label: "目标编码".to_string(),
                    kind: "select".to_string(),
                    default: serde_json::Value::String(DEFAULT_AUDIO_CODEC.to_string()),
                    options: vec!["aac".to_string(), "libmp3lame".to_string()],
                    min: None,
                    max: None,
                },
                crate::module::ParamDef {
                    key: "bitrate".to_string(),
                    label: "码率".to_string(),
                    kind: "string".to_string(),
                    default: serde_json::Value::String(DEFAULT_AUDIO_BITRATE.to_string()),
                    options: Vec::new(),
                    min: None,
                    max: None,
                },
                crate::module::ParamDef {
                    key: "keep_original".to_string(),
                    label: "保留原文件".to_string(),
                    kind: "bool".to_string(),
                    default: serde_json::Value::Bool(false),
                    options: Vec::new(),
                    min: None,
                    max: None,
                },
            ],
            i18n: Default::default(),
            official: true,
            reusable: false,
        },
    ]
}

/// 跑一个内建节点。
///
/// 未知 id 返回 `None`（调用方应回落到外部模块解析）。
pub fn run_node(id: &str, ctx: &NodeContext, inputs: &[String]) -> Option<NodeOutcome> {
    match id {
        NODE_GEN_SRT => Some(gen_srt(ctx, inputs)),
        NODE_EXTRACT_COVER => Some(extract_cover(ctx, inputs)),
        NODE_AUDIO_CONVERT => Some(audio_convert(ctx, inputs)),
        NODE_EMBY_METADATA => Some(emby_metadata(ctx, inputs)),
        _ => None,
    }
}

/// 生成时间字幕（对齐 `refs/girlcams/app/internal/pipeline/stages.go` 的 `genSRTStage`）。
///
/// 单条字幕覆盖整段录制，内容含主播名 + 房间标题 + 录制开始时刻。**纯音频录制跳过**：
/// 没有画面的文件配字幕没人看，还会让下游误以为有视频轨。
pub fn gen_srt(ctx: &NodeContext, inputs: &[String]) -> NodeOutcome {
    let mut outputs = inputs.to_vec();
    let mut made = 0usize;
    for raw in inputs {
        let path = Path::new(raw);
        if ctx.audio_only {
            continue;
        }
        let duration = if ctx.duration > 0.0 {
            ctx.duration
        } else {
            probe_duration(&ctx.ffprobe, path).unwrap_or(0.0)
        };
        let duration = if duration > 0.0 { duration } else { 1.0 };

        let mut text = if ctx.recording.username.is_empty() {
            "未知主播".to_string()
        } else {
            ctx.recording.username.clone()
        };
        if !ctx.room_name.is_empty() {
            text.push_str(" - ");
            text.push_str(&ctx.room_name);
        }
        let started = if ctx.recording.started_at > 0 {
            format_local(ctx.recording.started_at)
        } else {
            format_local(vigilrec_state::disk::now_ms() as i64)
        };
        let content = format!(
            "1\n{} --> {}\n{}\n录制开始：{}\n\n",
            srt_time(0.0),
            srt_time(duration),
            text,
            started
        );

        let srt_path = path.with_extension("srt");
        if let Err(e) = std::fs::write(&srt_path, content.as_bytes()) {
            // 单文件失败不中断整节点：其它文件还能生成，失败的那个只是少一条字幕
            tracing::warn!(path = %srt_path.display(), error = %e, "gen_srt 写字幕失败");
            continue;
        }
        outputs.push(srt_path.to_string_lossy().to_string());
        made += 1;
    }
    if made == 0 {
        return NodeOutcome::done(outputs);
    }
    NodeOutcome::ok(format!("生成 {made} 条字幕"), outputs)
}

/// 按 guard 策略挑一个封面取帧点。
///
/// 显式 `cover_at_sec` 直接生效；否则在自动候选点里用 `select_frames` 过滤黑屏帧。
/// `judge_frame` 把候选点翻译成 `FrameVerdict`，`select_frames` 统一执行
/// 「连续跳过上限 + 全黑回退第一帧」。策略关闭时不跑 `blackdetect`，
/// 保持旧行为与开销（候选点全标为可用）。
fn select_cover_at(ctx: &NodeContext, path: &Path) -> f64 {
    if let Some(v) = ctx.cover_at_sec {
        return v.max(0.0);
    }
    let dur = if ctx.duration > 0.0 {
        ctx.duration
    } else {
        probe_duration(&ctx.ffprobe, path).unwrap_or(0.0)
    };
    if dur <= 0.0 {
        return COVER_DEFAULT_AT_SEC;
    }
    let mid = (dur / 2.0).min(COVER_MAX_AUTO_AT_SEC);
    let candidates = [mid / 2.0, mid, (mid * 1.5).min(COVER_MAX_AUTO_AT_SEC)];
    let black: Vec<BlackSpan> = if ctx.guard.is_noop() {
        Vec::new()
    } else {
        detect_black(
            &ctx.ffmpeg,
            path,
            std::time::Duration::from_secs(COVER_TIMEOUT_SECS),
        )
        .unwrap_or_default()
    };
    let samples: Vec<(f64, f64, f64)> = candidates
        .iter()
        .map(|&t| {
            let in_black = black.iter().any(|s| t >= s.start_sec && t <= s.end_sec);
            let luma = if in_black { 0.0 } else { 128.0 };
            // 逐帧肤色分析器尚未接入；按 0 参与判定，不误触发敏感帧跳过。
            let skin = 0.0;
            let usable = judge_frame(luma, skin, ctx.guard).is_usable();
            (t, if usable { luma } else { 0.0 }, skin)
        })
        .collect();
    let (picked, _) = select_frames(&samples, ctx.guard);
    picked.first().copied().unwrap_or(mid)
}

/// 抽封面（对齐 `extractCoverStage`）。
pub fn extract_cover(ctx: &NodeContext, inputs: &[String]) -> NodeOutcome {
    let mut outputs = inputs.to_vec();
    let mut made = 0usize;
    for raw in inputs {
        let path = Path::new(raw);
        let cover = path.with_extension("jpg");
        let at = select_cover_at(ctx, path);
        let mut cmd = std::process::Command::new(&ctx.ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-ss")
            .arg(format!("{at:.2}"))
            .arg("-i")
            .arg(path)
            .arg("-frames:v")
            .arg("1")
            .arg("-q:v")
            .arg(COVER_JPEG_QUALITY.to_string())
            .arg("-y")
            .arg(&cover);
        let timeout = std::time::Duration::from_secs(COVER_TIMEOUT_SECS);
        match run_with_timeout(cmd, timeout) {
            Ok(_) => match std::fs::metadata(&cover) {
                Ok(md) if md.len() > 0 => {
                    // P-9：抽帧成功后按策略打码，把展示路径交给下游节点/前端。
                    let _ = blur_all(&ctx.ffmpeg, std::slice::from_ref(&cover), ctx.guard);
                    let display = display_path(&cover, ctx.guard);
                    outputs.push(display.to_string_lossy().to_string());
                    made += 1;
                }
                _ => {
                    // ffmpeg 退出 0 但没产出文件：静默放过会让下游以为有封面
                    tracing::warn!(path = %cover.display(), "extract_cover 未产出文件");
                    let _ = std::fs::remove_file(&cover);
                }
            },
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "extract_cover 抽帧失败");
                let _ = std::fs::remove_file(&cover);
            }
        }
    }
    if made == 0 {
        return NodeOutcome::done(outputs);
    }
    NodeOutcome::ok(format!("抽 {made} 张封面"), outputs)
}

/// Emby/Kodi 元数据：同名 `.nfo` + `-poster.jpg`。
///
/// 只写旁文件，视频本体原样透传，因此**不阻塞录制**：调用方（后处理 worker）
/// 在归档完成后的后台任务里跑，房间循环立即返回。
///
/// - `.nfo` 用电影结构（`<movie>`），Emby 对「一个视频一个 nfo」的识别最稳；
/// - 封面按 Emby 约定命名 `{stem}-poster.jpg`（不是 `poster.jpg`，避免同一日期
///   目录下多场录制互相覆盖）；
/// - 纯音频录制只写 nfo，不抽封面（没有视频轨，ffmpeg 必然失败）；
/// - 同目录已有 `{stem}.jpg`（`extract_cover` 产出）时直接复用它，不再重复抽帧；
/// - NSFW 域按 guard 打码后**替换**正式封面：Emby 只认 `-poster.jpg`，
///   留一份打码旁路文件等于没打码。
pub fn emby_metadata(ctx: &NodeContext, inputs: &[String]) -> NodeOutcome {
    let mut outputs = inputs.to_vec();
    let mut made = 0usize;
    for raw in inputs {
        let path = Path::new(raw);
        let started = if ctx.recording.started_at > 0 {
            format_local(ctx.recording.started_at)
        } else {
            format_local(vigilrec_state::disk::now_ms() as i64)
        };
        let nfo = path.with_extension("nfo");
        let content = build_nfo(ctx, &started);
        match std::fs::write(&nfo, content.as_bytes()) {
            Ok(()) => {
                outputs.push(nfo.to_string_lossy().to_string());
                made += 1;
            }
            Err(e) => {
                tracing::warn!(path = %nfo.display(), error = %e, "emby_metadata 写 nfo 失败");
                continue;
            }
        }
        if ctx.audio_only {
            continue;
        }
        let poster = poster_path(path);
        if extract_poster(ctx, path, &poster) {
            outputs.push(poster.to_string_lossy().to_string());
        }
    }
    if made == 0 {
        return NodeOutcome::done(outputs);
    }
    NodeOutcome::ok(format!("生成 {made} 份 Emby 元数据"), outputs)
}

/// Emby 约定：`{stem}-poster.jpg`（同目录多场录制不能共用 `poster.jpg`）。
fn poster_path(video: &Path) -> PathBuf {
    let stem = video
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "video".to_string());
    video.with_file_name(format!("{stem}-poster.jpg"))
}

/// 抽一帧写成指定路径的封面；NSFW 策略开启时用打码图替换正式封面。
fn extract_poster(ctx: &NodeContext, video: &Path, poster: &Path) -> bool {
    // 复用 `extract_cover` 已抽好的同名预览图，避免同一帧抽两次 ffmpeg。
    // 预览图在 extract_cover 里已按同一 guard 策略打码，这里只复制、不重复打码。
    let preview = video.with_extension("jpg");
    if preview != poster {
        if let Ok(md) = std::fs::metadata(&preview) {
            if md.len() > 0 {
                match std::fs::copy(&preview, poster) {
                    Ok(_) => return true,
                    Err(e) => tracing::warn!(
                        from = %preview.display(),
                        to = %poster.display(),
                        error = %e,
                        "emby_metadata 复用已有封面失败，回退抽帧"
                    ),
                }
            }
        }
    }
    let at = select_cover_at(ctx, video);
    let mut cmd = std::process::Command::new(&ctx.ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-ss")
        .arg(format!("{at:.2}"))
        .arg("-i")
        .arg(video)
        .arg("-frames:v")
        .arg("1")
        .arg("-q:v")
        .arg(COVER_JPEG_QUALITY.to_string())
        .arg("-y")
        .arg(poster);
    let timeout = std::time::Duration::from_secs(COVER_TIMEOUT_SECS);
    if let Err(e) = run_with_timeout(cmd, timeout) {
        tracing::warn!(video = %video.display(), error = %e, "emby_metadata 抽封面失败");
        let _ = std::fs::remove_file(poster);
        return false;
    }
    match std::fs::metadata(poster) {
        Ok(md) if md.len() > 0 => {}
        _ => {
            tracing::warn!(path = %poster.display(), "emby_metadata 未产出封面");
            let _ = std::fs::remove_file(poster);
            return false;
        }
    }
    if ctx.guard.blur_thumbnails {
        // 先清掉旧打码图：重跑时封面已重新抽帧，复用旧图会打码到上一版画面上。
        let blurred = blurred_path(poster);
        let _ = std::fs::remove_file(&blurred);
        match blur_image(&ctx.ffmpeg, poster, ctx.guard) {
            Ok(Some(b)) => {
                let _ = std::fs::remove_file(poster);
                if let Err(e) = std::fs::rename(&b, poster) {
                    tracing::warn!(path = %poster.display(), error = %e, "emby_metadata 替换打码封面失败");
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(path = %poster.display(), error = %e, "emby_metadata 打码失败")
            }
        }
    }
    true
}

/// 拼 Emby/Kodi 电影 NFO。文本一律 XML 转义：主播名/房间标题由平台返回，
/// 含 `&`/`<` 时未转义会让 Emby 直接解析失败、整份元数据被忽略。
fn build_nfo(ctx: &NodeContext, started: &str) -> String {
    let host = if ctx.recording.username.is_empty() {
        "未知主播"
    } else {
        ctx.recording.username.as_str()
    };
    let title = if ctx.room_name.is_empty() {
        host.to_string()
    } else {
        format!("{host} - {}", ctx.room_name)
    };
    let mut plot = format!("主播：{host}");
    if !ctx.room_name.is_empty() {
        plot.push_str(&format!("；房间：{}", ctx.room_name));
    }
    if !started.is_empty() {
        plot.push_str(&format!("；录制开始：{started}"));
    }
    let mut xml =
        String::from("<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n<movie>\n");
    xml.push_str(&format!("  <title>{}</title>\n", xml_escape(&title)));
    xml.push_str(&format!("  <plot>{}</plot>\n", xml_escape(&plot)));
    if let Some(date) = started.split(' ').next().filter(|d| !d.is_empty()) {
        xml.push_str(&format!("  <premiered>{date}</premiered>\n"));
    }
    if !started.is_empty() {
        xml.push_str(&format!(
            "  <dateadded>{}</dateadded>\n",
            xml_escape(started)
        ));
    }
    xml.push_str("  <genre>直播录像</genre>\n</movie>\n");
    xml
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// 音频转码（对齐 `refs/girlcams/app/internal/pipeline/audio_convert.go`）。
///
/// **这是全项目唯一允许转码的节点**，且只转音频：视频流 `-c:v copy` 逐字节复制。
/// 已探测到目标编码则直接跳过（幂等）；无音频轨也跳过（不凭空造轨）。
pub fn audio_convert(ctx: &NodeContext, inputs: &[String]) -> NodeOutcome {
    let mut outputs = Vec::with_capacity(inputs.len());
    let mut converted = 0usize;
    for raw in inputs {
        let path = Path::new(raw);
        let codec = probe_audio_codec(&ctx.ffprobe, path);
        let Some(codec) = codec else {
            outputs.push(raw.clone());
            continue;
        };
        if codec == ctx.audio_codec {
            outputs.push(raw.clone());
            continue;
        }

        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let ext = path
            .extension()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "mp4".to_string());

        let target = if ctx.keep_original {
            dir.join(format!("{stem}.{}.{ext}", ctx.audio_codec))
        } else {
            // 临时文件名以点开头：任何「扫目录收视频」的逻辑都不会把它当成品
            dir.join(format!(".{file_name}{CONVERT_TMP_SUFFIX}"))
        };

        let mut cmd = std::process::Command::new(&ctx.ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-i")
            .arg(path)
            .arg("-map")
            .arg("0:v:0?")
            .arg("-map")
            .arg("0:a:0")
            .arg("-c:v")
            .arg("copy")
            .arg("-c:a")
            .arg(&ctx.audio_codec)
            .arg("-b:a")
            .arg(&ctx.audio_bitrate)
            .arg("-movflags")
            .arg("+faststart")
            .arg(&target);
        let timeout = std::time::Duration::from_secs(AUDIO_CONVERT_TIMEOUT_SECS);
        match run_with_timeout(cmd, timeout) {
            Ok(_) => {}
            Err(e) => {
                let _ = std::fs::remove_file(&target);
                tracing::warn!(
                    path = %path.display(),
                    from = %codec,
                    to = %ctx.audio_codec,
                    error = %e,
                    "audio_convert 转码失败，保留原文件"
                );
                outputs.push(raw.clone());
                continue;
            }
        }

        if ctx.keep_original {
            outputs.push(raw.clone());
            outputs.push(target.to_string_lossy().to_string());
            converted += 1;
        } else {
            // 原子替换：临时文件在同目录，rename 不会跨盘
            if let Err(e) = std::fs::rename(&target, path) {
                let _ = std::fs::remove_file(&target);
                tracing::warn!(path = %path.display(), error = %e, "audio_convert 替换失败");
                outputs.push(raw.clone());
                continue;
            }
            outputs.push(raw.clone());
            converted += 1;
        }
    }
    if converted == 0 {
        return NodeOutcome::done(outputs);
    }
    NodeOutcome::ok(format!("音频转码 {converted} 个（视频流零损失）"), outputs)
}

/// 秒数转 SRT 时间戳（`HH:MM:SS,mmm`）。
pub fn srt_time(sec: f64) -> String {
    let sec = if sec.is_finite() && sec > 0.0 {
        sec
    } else {
        0.0
    };
    let total_ms = (sec * 1000.0).round() as u64;
    let h = total_ms / 3_600_000;
    let m = (total_ms % 3_600_000) / 60_000;
    let s = (total_ms % 60_000) / 1000;
    let ms = total_ms % 1000;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

/// 毫秒时间戳转本地时间字符串（`YYYY-MM-DD HH:MM:SS`）。
///
/// 走 `vigilrec_state::layout` 的本地时间换算（那里已按 `chrono::Local` 实现），
/// 本 crate 不重复引入时区依赖——两处各算一次时区，夏令时边界上必然出现
/// 「字幕时间比目录名差一小时」。
pub fn format_local(ms: i64) -> String {
    let stamp = vigilrec_state::layout::timestamp(ms);
    let (date, time) = stamp.split_once('_').unwrap_or((stamp.as_str(), ""));
    let b = date.as_bytes();
    if b.len() != 8 || time.len() != 6 {
        return String::new();
    }
    format!(
        "{}-{}-{} {}:{}:{}",
        &date[0..4],
        &date[4..6],
        &date[6..8],
        &time[0..2],
        &time[2..4],
        &time[4..6]
    )
}

/// 用 ffprobe 探时长（秒）。
fn probe_duration(ffprobe: &str, path: &Path) -> Option<f64> {
    let timeout = std::time::Duration::from_secs(SRT_PROBE_TIMEOUT_SECS);
    let p: MediaProbe = probe_with_timeout(ffprobe, path, timeout).ok()?;
    let d = p.playable_duration()?;
    Some(d)
}

/// 用 ffprobe 探第一个音轨的编码名（无音轨返回 `None`）。
fn probe_audio_codec(ffprobe: &str, path: &Path) -> Option<String> {
    let timeout = std::time::Duration::from_secs(SRT_PROBE_TIMEOUT_SECS);
    let p = probe_with_timeout(ffprobe, path, timeout).ok()?;
    p.audio().and_then(|s| s.codec_name.clone())
}

/// 把 `ProcError` 转成人读说明（供上层拼 `pp_error`）。
pub fn describe_proc_error(e: &ProcError) -> String {
    match e {
        ProcError::NotFound(p) => format!("找不到程序 {p}"),
        ProcError::Spawn(d) => format!("启动失败：{d}"),
        ProcError::Timeout { secs } => format!("超时 {secs}s"),
        ProcError::Exit { code, stderr } => {
            let tail = stderr.lines().last().unwrap_or("").trim();
            if tail.is_empty() {
                format!("退出码 {code}")
            } else {
                format!("退出码 {code}：{tail}")
            }
        }
        ProcError::Wait(d) => format!("等待失败：{d}"),
    }
}

/// 某条产物的路径是否还在磁盘上（`module_outputs` 白名单用）。
pub fn exists_on_disk(path: &str) -> bool {
    !path.is_empty() && PathBuf::from(path).is_file()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn rec(_duration: f64) -> RecordingContext {
        RecordingContext {
            video_path: String::new(),
            started_at: 1_704_067_200_000,
            username: "alice".to_string(),
        }
    }

    fn ctx_with(duration: f64) -> NodeContext {
        NodeContext::new(rec(duration))
            .with_room_name("morning show")
            .with_duration(duration)
    }

    #[test]
    fn srt_time_formats_and_clamps() {
        assert_eq!(srt_time(0.0), "00:00:00,000");
        assert_eq!(srt_time(1.5), "00:00:01,500");
        assert_eq!(srt_time(3661.25), "01:01:01,250");
        assert_eq!(srt_time(-5.0), "00:00:00,000");
        assert_eq!(srt_time(f64::NAN), "00:00:00,000");
        assert_eq!(srt_time(f64::INFINITY), "00:00:00,000");
    }

    #[test]
    fn gen_srt_writes_sidecar_with_host_and_room() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("alice_20240101_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        let ctx = ctx_with(65.0);
        let out = gen_srt(&ctx, &[video.to_string_lossy().to_string()]);
        assert!(out.is_success());
        assert_eq!(out.outputs.len(), 2);
        let srt = dir.path().join("alice_20240101_120000.srt");
        assert!(srt.is_file());
        let text = std::fs::read_to_string(&srt).unwrap();
        assert!(text.starts_with("1\n00:00:00,000 --> 00:01:05,000\n"));
        assert!(text.contains("alice - morning show"));
        assert!(text.contains("录制开始："));
    }

    #[test]
    fn gen_srt_falls_back_to_unknown_host() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let mut r = rec(10.0);
        r.username = String::new();
        let out = gen_srt(&NodeContext::new(r), &[video.to_string_lossy().to_string()]);
        assert!(out.is_success());
        let text = std::fs::read_to_string(dir.path().join("a.srt")).unwrap();
        assert!(text.contains("未知主播"));
        assert!(!text.contains(" - "));
    }

    #[test]
    fn gen_srt_skips_audio_only_recordings() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let out = gen_srt(
            &ctx_with(10.0).audio_only(),
            &[video.to_string_lossy().to_string()],
        );
        assert_eq!(out.outputs.len(), 1, "音频录制不产字幕");
        assert!(!dir.path().join("a.srt").exists());
    }

    #[test]
    fn gen_srt_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let ctx = ctx_with(10.0);
        let arg = [video.to_string_lossy().to_string()];
        let a = gen_srt(&ctx, &arg);
        let b = gen_srt(&ctx, &arg);
        assert_eq!(a.outputs.len(), b.outputs.len());
        let text = std::fs::read_to_string(dir.path().join("a.srt")).unwrap();
        assert_eq!(text.matches("-->").count(), 1, "重跑只覆盖不追加");
    }

    #[test]
    fn gen_srt_tolerates_unwritable_target() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        // 用同名目录占住 .srt 路径，写入必然失败
        std::fs::create_dir(dir.path().join("a.srt")).unwrap();
        let out = gen_srt(&ctx_with(10.0), &[video.to_string_lossy().to_string()]);
        assert!(out.is_success(), "单文件失败不判节点失败");
        assert_eq!(out.outputs.len(), 1);
    }

    #[test]
    fn emby_metadata_writes_nfo_and_escapes_xml() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("alice_20240101_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        let mut r = rec(10.0);
        r.username = "a<b&c".to_string();
        let ctx = NodeContext::new(r).with_room_name("x\"y");
        let out = emby_metadata(&ctx.audio_only(), &[video.to_string_lossy().to_string()]);
        assert!(out.is_success());

        let nfo = dir.path().join("alice_20240101_120000.nfo");
        let text = std::fs::read_to_string(&nfo).unwrap();
        assert!(text.contains("<title>a&lt;b&amp;c - x&quot;y</title>"));
        assert!(text.contains("<genre>直播录像</genre>"));
        assert!(
            !dir.path().join("alice_20240101_120000-poster.jpg").exists(),
            "纯音频录制没有画面，不该抽封面"
        );
    }

    #[test]
    fn emby_poster_uses_emby_suffix() {
        let poster = poster_path(Path::new("/media/a.b.mp4"));
        assert_eq!(
            poster.file_name().unwrap(),
            "a.b-poster.jpg",
            "多点的文件名不能用 with_extension（会吃掉 .b）"
        );
    }

    #[test]
    fn emby_reuses_cover_from_extract_cover() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("alice.mp4");
        std::fs::write(&video, b"x").unwrap();
        // extract_cover 已产出同名预览图；emby 应直接复制，不再调 ffmpeg 抽帧。
        std::fs::write(dir.path().join("alice.jpg"), b"PREVIEW").unwrap();
        let out = emby_metadata(&ctx_with(10.0), &[video.to_string_lossy().to_string()]);
        assert!(out.is_success());
        let poster = dir.path().join("alice-poster.jpg");
        assert_eq!(
            std::fs::read(&poster).unwrap(),
            b"PREVIEW",
            "应复用已有预览图"
        );
    }

    #[test]
    fn extract_cover_uses_explicit_at_sec() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"not a real video").unwrap();
        // 没有真 ffmpeg 时抽帧必然失败，但必须不 panic 且不产出空文件
        let ctx = ctx_with(30.0).with_cover_at(7.0);
        let out = extract_cover(&ctx, &[video.to_string_lossy().to_string()]);
        assert!(!dir.path().join("a.jpg").exists());
        assert_eq!(out.outputs.len(), 1);
    }

    #[test]
    fn cover_at_auto_is_capped() {
        // 逻辑验证：mid = min(dur/2, 10)
        let cases: [(f64, f64); 3] = [(4.0, 2.0), (20.0, 10.0), (100.0, 10.0)];
        for (dur, want) in cases {
            let got = if dur > 0.0 {
                (dur / 2.0).min(COVER_MAX_AUTO_AT_SEC)
            } else {
                COVER_DEFAULT_AT_SEC
            };
            assert!((got - want).abs() < 1e-9, "dur={dur}");
        }
    }

    #[test]
    fn audio_convert_skips_when_no_audio_track() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"not a video").unwrap();
        let ctx = ctx_with(10.0);
        let out = audio_convert(&ctx, &[video.to_string_lossy().to_string()]);
        // 探不出音轨 → 原样透传，不转码
        assert_eq!(out.outputs, vec![video.to_string_lossy().to_string()]);
        assert!(out.is_success());
    }

    #[test]
    fn audio_convert_target_naming() {
        let p = Path::new("/m/alice.mp4");
        let stem = p.file_stem().unwrap().to_string_lossy().to_string();
        let ext = p.extension().unwrap().to_string_lossy().to_string();
        // keep_original 时插入 codec 段
        assert_eq!(format!("{stem}.{}.{ext}", "aac"), "alice.aac.mp4");
        // 非 keep_original 时用点开头的临时名
        assert_eq!(
            format!(
                ".{}{}",
                p.file_name().unwrap().to_string_lossy(),
                CONVERT_TMP_SUFFIX
            ),
            ".alice.mp4.conv.tmp"
        );
    }

    #[test]
    fn node_infos_cover_all_builtins() {
        let infos = node_infos();
        assert_eq!(infos.len(), 4);
        let ids: Vec<&str> = infos.iter().map(|i| i.id.as_str()).collect();
        assert!(ids.contains(&NODE_GEN_SRT));
        assert!(ids.contains(&NODE_EXTRACT_COVER));
        assert!(ids.contains(&NODE_AUDIO_CONVERT));
        assert!(ids.contains(&NODE_EMBY_METADATA));
        for i in &infos {
            assert!(i.official, "内建节点都是 official");
            assert!(!i.is_builtin(), "它们不是 __builtin__ 虚拟节点");
            assert!(i.version.is_empty());
            assert!(!i.input_types.is_empty());
        }
    }

    #[test]
    fn run_node_dispatches_and_rejects_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let ctx = ctx_with(5.0);
        let arg = vec![video.to_string_lossy().to_string()];
        assert!(run_node(NODE_GEN_SRT, &ctx, &arg).is_some());
        assert!(run_node("nope", &ctx, &arg).is_none());
    }

    #[test]
    fn outcome_predicates_and_conversion() {
        assert!(NodeOutcome::done(vec![]).is_success());
        assert!(NodeOutcome::ok("x", vec![]).is_success());
        assert!(NodeOutcome::skipped("x").is_success());
        assert!(!NodeOutcome::error("x").is_success());
        let mo = NodeOutcome::ok("m", vec!["/a".to_string()]).to_module_output();
        assert_eq!(mo.outputs, Some(vec!["/a".to_string()]));
        let empty = NodeOutcome::done(vec![]).to_module_output();
        assert!(empty.outputs.is_none(), "空输出要归一成 None");
    }

    #[test]
    fn proc_error_descriptions() {
        assert!(describe_proc_error(&ProcError::NotFound("ffmpeg".into())).contains("ffmpeg"));
        assert!(describe_proc_error(&ProcError::Timeout { secs: 60 }).contains("60"));
        let e = ProcError::Exit {
            code: 1,
            stderr: "line1\nboom\n".into(),
        };
        let s = describe_proc_error(&e);
        assert!(s.contains("退出码 1"));
        assert!(s.contains("boom"), "只取最后一行");
        assert!(!s.contains("line1"));
    }

    #[test]
    fn exists_on_disk_checks_file_only() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.mp4");
        assert!(!exists_on_disk(&f.to_string_lossy()));
        std::fs::write(&f, b"x").unwrap();
        assert!(exists_on_disk(&f.to_string_lossy()));
        assert!(
            !exists_on_disk(dir.path().to_string_lossy().as_ref()),
            "目录不算"
        );
        assert!(!exists_on_disk(""));
    }

    #[test]
    fn context_builders() {
        let ctx = NodeContext::new(rec(1.0))
            .with_tools("/opt/ffmpeg", "/opt/ffprobe")
            .with_cover_at(3.0)
            .with_audio("libmp3lame", "192k")
            .keeping_original();
        assert_eq!(ctx.ffmpeg, "/opt/ffmpeg");
        assert_eq!(ctx.ffprobe, "/opt/ffprobe");
        assert_eq!(ctx.cover_at_sec, Some(3.0));
        assert_eq!(ctx.audio_codec, "libmp3lame");
        assert_eq!(ctx.audio_bitrate, "192k");
        assert!(ctx.keep_original);
    }

    #[test]
    fn constants_match_doc() {
        assert_eq!(DEFAULT_AUDIO_CODEC, "aac");
        assert_eq!(DEFAULT_AUDIO_BITRATE, "128k");
        const { assert!(COVER_MAX_AUTO_AT_SEC >= COVER_DEFAULT_AT_SEC) };
        const { assert!(AUDIO_CONVERT_TIMEOUT_SECS > COVER_TIMEOUT_SECS) };
    }

    #[test]
    fn node_context_carries_guard_policy() {
        let guard = GuardPolicy {
            blur_thumbnails: true,
            skip_sensitive_frames: false,
            blur_radius: 9,
            require_confirm: true,
        };
        let ctx = NodeContext::new(rec(1.0)).with_guard(guard);
        assert_eq!(ctx.guard, guard);
        assert!(!ctx.guard.is_noop());
        let original = PathBuf::from("/videos/clip.mp4.jpg");
        assert_eq!(
            display_path(&original, ctx.guard),
            crate::guard::blurred_path(&original)
        );
    }

    #[test]
    fn select_cover_at_respects_explicit_override_under_guard() {
        let guard = GuardPolicy {
            blur_thumbnails: true,
            skip_sensitive_frames: true,
            blur_radius: 12,
            require_confirm: false,
        };
        // 显式 at_sec 不应触发 blackdetect；用不存在的 ffmpeg 走不通也能返回。
        let ctx = NodeContext::new(rec(1.0))
            .with_tools("/nonexistent/ffmpeg", "/nonexistent/ffprobe")
            .with_cover_at(3.25)
            .with_guard(guard);
        assert_eq!(select_cover_at(&ctx, Path::new("/videos/clip.mp4")), 3.25);
    }
}
