//! 后处理 DAG 的两个通知节点（`18§6` / N-6）。
//!
//! ## 为什么它们不是普通模块
//!
//! `gen_srt`/`extract_cover`/`audio_convert` 是纯本地变换：输入文件、输出文件。
//! 通知节点要**发网络请求**，因此需要渠道配置与 HTTP 客户端——那是 `notify`
//! crate 的职责。但 `post` 不能依赖 `notify`（依赖方向是 `app → notify` 与
//! `app → post` 并列，横向依赖会成环）。
//!
//! 解法：**节点只做数据准备，投递交给注入的接缝**。
//! [`NodeContext`] 带一个 `Option<Arc<dyn Notifier>>`，由装配层
//! （`vigilrec_app`）把 `notify::NotifyHub` 适配进来。这样：
//! - `post` 不需要知道 `notify` 的类型；
//! - 单测可以注入记录型 `Notifier`，不碰网络；
//! - 没配通知（CLI 模式）时节点退化成 `Skipped`，不报错。
//!
//! ## 封面压缩
//!
//! Discord 附件上限 10 MiB。封面通常只有几十 KB，但 4K 源抽出的 PNG 能到
//! 8~15 MiB。`18§6.2` 要求「用 ffmpeg 逐级降质 `-q:v 5..31` 压到 10MB 内」：
//! 从 5 开始每次 +6（5→11→17→23→29→31），**任一级达标即停**。
//! 不直接取 31 是因为 q=31 的画面糊到看不出内容，而多数 4K 封面在 q=11
//! 就能压到 2MB 以内。

use std::path::{Path, PathBuf};

use vigilrec_media_ffmpeg::proc::run_with_timeout;
use vigilrec_state::PpExecCode;

use crate::module::{ModuleInfo, ParamDef, PortType};
use crate::nodes::{exists_on_disk, NodeContext, NodeOutcome};

/// 发送 Discord 成品通知。
pub const NODE_NOTIFY_DISCORD: &str = "notify_discord";
/// 发送 Telegram 成品通知。
pub const NODE_NOTIFY_TELEGRAM: &str = "notify_telegram";

/// 封面压缩起始质量（`18§6.2`）。
pub const JPEG_Q_START: u32 = 5;
/// 封面压缩质量步长。
pub const JPEG_Q_STEP: u32 = 6;
/// 封面压缩质量上限。
pub const JPEG_Q_END: u32 = 31;
/// Discord 附件上限（10 MiB）。
pub const DISCORD_LIMIT_BYTES: u64 = 10 * 1024 * 1024;
/// Telegram Bot API 上限（2 GiB）。
pub const TELEGRAM_LIMIT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// 压缩封面时的 ffmpeg 超时。
pub const COMPRESS_TIMEOUT_SECS: u64 = 60;
/// 封面文件名后缀。
pub const COVER_SUFFIX: &str = ".cover";

/// 一次成品通知的内容（节点产出、装配层投递）。
#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactNotice {
    /// 目标平台（`discord` / `telegram`）。
    pub target: &'static str,
    /// 视频路径。
    pub video: String,
    /// 封面路径（已压到平台上限内，或 `None`）。
    pub cover: Option<String>,
    /// 视频字节数。
    pub size_bytes: u64,
    /// 时长（秒，`None` = 没探到）。
    pub duration_secs: Option<f64>,
    /// 分辨率字符串（如 `1920x1080`）。
    pub resolution: Option<String>,
    /// 主播/房间名。
    pub username: String,
    /// 房间标题。
    pub room_name: String,
}

/// 投递接缝。
///
/// 返回 `Err` 让节点判失败（这样 DAG 的 `pp_execution` 会记下原因，
/// 用户能在列表里看到「通知没发出去」而不是静默成功）。
#[async_trait::async_trait]
pub trait Notifier: Send + Sync {
    /// 投递一条成品通知。
    async fn notify_artifact(&self, notice: &ArtifactNotice) -> Result<(), String>;
}

/// 未配置通知时的空实现（节点退化为 `Skipped`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoNotifier;

#[async_trait::async_trait]
impl Notifier for NoNotifier {
    async fn notify_artifact(&self, _notice: &ArtifactNotice) -> Result<(), String> {
        Err("未配置通知渠道".to_string())
    }
}

/// 两个通知节点的自描述。
pub fn node_infos() -> Vec<ModuleInfo> {
    vec![
        ModuleInfo {
            id: NODE_NOTIFY_DISCORD.to_string(),
            name: "通知 Discord".to_string(),
            version: String::new(),
            description: "把成品信息（含封面）发到 Discord Webhook".to_string(),
            input_types: vec![PortType::VideoFile, PortType::ImageFile],
            output_types: vec![PortType::VideoFile],
            params: Vec::new(),
            i18n: Default::default(),
            official: true,
            // 同一场录制只该通知一次，不允许重复放置。
            reusable: false,
        },
        ModuleInfo {
            id: NODE_NOTIFY_TELEGRAM.to_string(),
            name: "通知 Telegram".to_string(),
            version: String::new(),
            description: "把成品信息（含封面与视频）发到 Telegram".to_string(),
            input_types: vec![PortType::VideoFile, PortType::ImageFile],
            output_types: vec![PortType::VideoFile],
            params: vec![ParamDef {
                key: "send_video".to_string(),
                label: "附带视频文件".to_string(),
                kind: "bool".to_string(),
                default: serde_json::Value::Bool(true),
                options: Vec::new(),
                min: None,
                max: None,
            }],
            i18n: Default::default(),
            official: true,
            reusable: false,
        },
    ]
}

/// 逐级降质压到上限内。
///
/// 返回压好的临时文件路径。原图不动：它可能被别的节点（雪碧图、封面展示）
/// 继续使用，就地覆盖会让下游拿到糊图。
pub fn compress_cover(
    ffmpeg: &str,
    source: &Path,
    limit: u64,
    work_dir: &Path,
) -> Result<Option<PathBuf>, String> {
    let src_size = std::fs::metadata(source)
        .map_err(|e| format!("读封面失败：{e}"))?
        .len();
    if src_size <= limit {
        return Ok(Some(source.to_path_buf()));
    }
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "cover".to_string());
    let mut q = JPEG_Q_START;
    loop {
        let out = work_dir.join(format!("{stem}{COVER_SUFFIX}-q{q}.jpg"));
        let mut cmd = std::process::Command::new(ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-i")
            .arg(source)
            .arg("-frames:v")
            .arg("1")
            .arg("-q:v")
            .arg(q.to_string())
            .arg("-y")
            .arg(&out);
        // `run_with_timeout` 把非零退出也归成 `Err(ProcError::Exit)`，
        // 所以 `Ok` 就等于「ffmpeg 退出码 0」。
        if let Err(e) = run_with_timeout(cmd, std::time::Duration::from_secs(COMPRESS_TIMEOUT_SECS))
        {
            return Err(format!("压缩封面失败（q={q}）：{e}"));
        }
        let got = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        if got > 0 && got <= limit {
            return Ok(Some(out));
        }
        // 这一级不够小，删掉再试下一级。
        let _ = std::fs::remove_file(&out);
        if q >= JPEG_Q_END {
            return Ok(None);
        }
        q = (q + JPEG_Q_STEP).min(JPEG_Q_END);
    }
}

/// 从输入里挑出视频与封面。
///
/// 判据是扩展名而不是 `input_types` 的端口号：用户接线时可能把封面接在
/// port0、视频接在 port1，按端口号取会搞反。扩展名是内容自身的属性，
/// 不会因为画布拖拽顺序而变。
pub fn split_inputs(inputs: &[String]) -> (Vec<String>, Vec<String>) {
    let mut videos = Vec::new();
    let mut images = Vec::new();
    for p in inputs {
        let ext = Path::new(p)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "jpg" | "jpeg" | "png" | "webp" => images.push(p.clone()),
            _ => videos.push(p.clone()),
        }
    }
    (videos, images)
}

/// 构造通知内容（两个节点共用）。
pub fn build_notice(
    target: &'static str,
    ctx: &NodeContext,
    video: &str,
    cover: Option<String>,
) -> ArtifactNotice {
    let path = Path::new(video);
    let size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let duration_secs = if ctx.duration > 0.0 {
        Some(ctx.duration)
    } else {
        None
    };
    ArtifactNotice {
        target,
        video: video.to_string(),
        cover,
        size_bytes,
        duration_secs,
        resolution: None,
        username: ctx.recording.username.clone(),
        room_name: ctx.room_name.clone(),
    }
}

/// 跑一个通知节点。
///
/// 返回 `None` 表示「不是我的节点」（交给 `nodes::run_node` 的分派器判断）。
/// 返回 `Some(outcome)` 时：
/// - 没配通知 → `Skipped`（不算失败，流水线继续）；
/// - 没有视频输入 → `Skipped`；
/// - 投递失败 → `Error`（`pp_execution` 里能看到原因）。
pub fn run_notify_node(
    id: &str,
    ctx: &NodeContext,
    inputs: &[String],
    notifier: Option<&dyn Notifier>,
) -> Option<NodeOutcome> {
    let target = match id {
        NODE_NOTIFY_DISCORD => "discord",
        NODE_NOTIFY_TELEGRAM => "telegram",
        _ => return None,
    };
    let limit = if target == "discord" {
        DISCORD_LIMIT_BYTES
    } else {
        TELEGRAM_LIMIT_BYTES
    };
    let (videos, images) = split_inputs(inputs);
    if videos.is_empty() {
        return Some(NodeOutcome::skipped("没有视频输入"));
    }
    let Some(notifier) = notifier else {
        return Some(NodeOutcome::skipped("未配置通知渠道"));
    };
    // 通知节点是**旁路**：输入原样透传给下游，不产生新的视频文件。
    // 否则下游拿到的路径会变成通知节点的产物，链路就断了。
    let mut outputs = inputs.to_vec();

    let work_dir = Path::new(&videos[0])
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut sent = 0usize;
    let mut errors: Vec<String> = Vec::new();
    for video in &videos {
        if !exists_on_disk(video) {
            continue;
        }
        let cover = images.first().and_then(|img| {
            match compress_cover(&ctx.ffmpeg, Path::new(img), limit, &work_dir) {
                Ok(p) => p.map(|p| p.to_string_lossy().to_string()),
                Err(e) => {
                    // 封面压不下去不该让整条通知失败——文字信息仍有价值。
                    tracing::warn!("封面压缩失败，改发纯文本：{e}");
                    None
                }
            }
        });
        let notice = build_notice(target, ctx, video, cover);
        match block_on(notifier.notify_artifact(&notice)) {
            Ok(()) => sent += 1,
            Err(e) => errors.push(format!("{video}：{e}")),
        }
    }

    if sent == 0 && !errors.is_empty() {
        return Some(NodeOutcome::error(format!(
            "通知全部失败：{}",
            errors.join("；")
        )));
    }
    if sent == 0 {
        return Some(NodeOutcome::skipped("没有可通知的成品"));
    }
    // 透传：输出保持输入（下游继续拿视频/封面）。
    outputs.retain(|p| exists_on_disk(p));
    Some(NodeOutcome {
        code: PpExecCode::Ok,
        message: Some(format!("已通知 {sent} 条")),
        outputs,
    })
}

/// 同步跑一个 future。
///
/// DAG 节点的执行是同步的（`nodes::run_node` 是 `fn` 不是 `async fn`），
/// 而投递要走 async HTTP。三种处境：
///
/// 1. **无 runtime**（命令行直跑）：新建单线程 runtime 跑完即弃。
/// 2. **多线程 runtime 的 worker 上**：`block_in_place` 把当前 worker
///    让给别的任务，再在本线程 `block_on`。直接 `block_on` 会 panic
///    「Cannot start a runtime from within a runtime」。
/// 3. **单线程 runtime**：`block_in_place` 会 panic（没有别的 worker 可让）。
///    这种装配是错的——后处理要跑外部进程与网络 IO，必须在多线程 runtime
///    上。这里选择让 `block_on` 直接 panic 而不是静默降级，因为静默降级
///    会表现为「通知偶尔发不出去」，比启动就炸难查得多。
fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| h.block_on(fut))
        }
        Ok(h) => h.block_on(fut),
        Err(_) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("通知节点需要 tokio runtime");
            rt.block_on(fut)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::module::RecordingContext;
    use std::sync::Mutex;

    struct RecordingNotifier {
        seen: Mutex<Vec<ArtifactNotice>>,
        fail: bool,
    }

    impl RecordingNotifier {
        fn new(fail: bool) -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
                fail,
            }
        }
    }

    #[async_trait::async_trait]
    impl Notifier for RecordingNotifier {
        async fn notify_artifact(&self, notice: &ArtifactNotice) -> Result<(), String> {
            self.seen.lock().unwrap().push(notice.clone());
            if self.fail {
                Err("webhook 404".to_string())
            } else {
                Ok(())
            }
        }
    }

    fn ctx(dir: &Path) -> NodeContext {
        NodeContext::new(RecordingContext {
            video_path: dir.join("a.mp4").to_string_lossy().to_string(),
            started_at: 1_700_000_000_000,
            username: "alice".to_string(),
        })
        .with_room_name("房间标题")
        .with_duration(120.0)
    }

    fn touch(dir: &Path, name: &str, bytes: usize) -> String {
        let p = dir.join(name);
        std::fs::write(&p, vec![0u8; bytes]).unwrap();
        p.to_string_lossy().to_string()
    }

    #[test]
    fn node_infos_declare_both_targets() {
        let infos = node_infos();
        assert_eq!(infos.len(), 2);
        let ids: Vec<&str> = infos.iter().map(|i| i.id.as_str()).collect();
        assert!(ids.contains(&NODE_NOTIFY_DISCORD));
        assert!(ids.contains(&NODE_NOTIFY_TELEGRAM));
        for i in &infos {
            assert!(i.official);
            assert!(!i.reusable, "通知节点不该允许重复放置");
        }
    }

    #[test]
    fn split_inputs_uses_extension_not_port_order() {
        let (v, i) = split_inputs(&[
            "cover.jpg".to_string(),
            "movie.mp4".to_string(),
            "shot.PNG".to_string(),
        ]);
        assert_eq!(v, vec!["movie.mp4"]);
        assert_eq!(i, vec!["cover.jpg", "shot.PNG"]);
    }

    #[test]
    fn unknown_node_is_not_handled() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        assert!(run_notify_node("gen_srt", &c, &[], None).is_none());
    }

    #[test]
    fn missing_video_input_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let n = RecordingNotifier::new(false);
        let out = run_notify_node(NODE_NOTIFY_DISCORD, &c, &[], Some(&n)).unwrap();
        assert_eq!(out.code, PpExecCode::Skipped);
        assert!(n.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn no_notifier_is_skipped_not_failed() {
        let dir = tempfile::tempdir().unwrap();
        let video = touch(dir.path(), "a.mp4", 100);
        let c = ctx(dir.path());
        let out = run_notify_node(NODE_NOTIFY_DISCORD, &c, &[video], None).unwrap();
        assert_eq!(out.code, PpExecCode::Skipped);
        assert!(out.is_success(), "未配通知不该判失败");
    }

    #[test]
    fn success_passes_inputs_through() {
        let dir = tempfile::tempdir().unwrap();
        let video = touch(dir.path(), "a.mp4", 100);
        let c = ctx(dir.path());
        let n = RecordingNotifier::new(false);
        let out = run_notify_node(
            NODE_NOTIFY_TELEGRAM,
            &c,
            std::slice::from_ref(&video),
            Some(&n),
        )
        .unwrap();
        assert_eq!(out.code, PpExecCode::Ok);
        assert_eq!(out.outputs, vec![video], "通知节点必须透传输入");
        let seen = n.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].target, "telegram");
        assert_eq!(seen[0].username, "alice");
        assert_eq!(seen[0].room_name, "房间标题");
        assert_eq!(seen[0].duration_secs, Some(120.0));
    }

    #[test]
    fn missing_file_is_not_notified() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let ghost = dir.path().join("ghost.mp4").to_string_lossy().to_string();
        let n = RecordingNotifier::new(false);
        let out = run_notify_node(NODE_NOTIFY_DISCORD, &c, &[ghost], Some(&n)).unwrap();
        assert_eq!(out.code, PpExecCode::Skipped);
        assert!(n.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn delivery_failure_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let video = touch(dir.path(), "a.mp4", 100);
        let c = ctx(dir.path());
        let n = RecordingNotifier::new(true);
        let out = run_notify_node(NODE_NOTIFY_DISCORD, &c, &[video], Some(&n)).unwrap();
        assert_eq!(out.code, PpExecCode::Error);
        assert!(!out.is_success());
        let msg = out.message.unwrap();
        assert!(msg.contains("webhook 404"), "{msg}");
    }

    #[test]
    fn notice_carries_size_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let video = touch(dir.path(), "a.mp4", 4096);
        let c = ctx(dir.path());
        let notice = build_notice("discord", &c, &video, None);
        assert_eq!(notice.size_bytes, 4096);
        assert!(notice.cover.is_none());
    }

    #[test]
    fn small_cover_is_used_as_is() {
        let dir = tempfile::tempdir().unwrap();
        let cover = dir.path().join("c.jpg");
        std::fs::write(&cover, vec![0u8; 1024]).unwrap();
        let got = compress_cover(
            "/nonexistent/ffmpeg",
            &cover,
            DISCORD_LIMIT_BYTES,
            dir.path(),
        );
        // 未超限：不调 ffmpeg，直接返回原路径。
        assert_eq!(got.unwrap(), Some(cover));
    }

    #[test]
    fn constants_match_doc() {
        assert_eq!(JPEG_Q_START, 5);
        assert_eq!(JPEG_Q_END, 31);
        assert_eq!(DISCORD_LIMIT_BYTES, 10 * 1024 * 1024);
        assert_eq!(TELEGRAM_LIMIT_BYTES, 2 * 1024 * 1024 * 1024);
        // 步长必须能走到终点（否则会死循环）。
        let mut q = JPEG_Q_START;
        let mut steps = 0;
        while q < JPEG_Q_END {
            q = (q + JPEG_Q_STEP).min(JPEG_Q_END);
            steps += 1;
            assert!(steps < 20, "步长导致步数异常");
        }
        assert_eq!(q, JPEG_Q_END);
    }
}
