//! Agora 原生 WebRTC 收流驱动（`docs/2-分层设计/11-媒体面.md` §6.5）。
//!
//! 这是 `StreamPlan::WebRtc` 的唯一实现路径：AP 选路 → 连 edge → join_v3 →
//! 服务端 offer / 本地 answerer → `on_add_*` 订阅 → RTP 收流 → 会话内切分 →
//! 收尾封装。协议报文构造、RTP 重组、分片规划、ffmpeg 收尾全部在
//! `crates/agora`（纯逻辑、可离线单测），这里只做**编排与 IO**。
//!
//! ## 为什么必须按职责拆开
//!
//! 它同时握着三样东西：一条长连 WS（心跳与订阅）、一个 `PeerConnection`
//! （DTLS/SRTP 会话）、两个文件写入器（裸流 + Ogg）。三者生命周期不同——
//! WS 断了 PC 还可以继续收几百毫秒的包，PC 挂了 WS 也还活着（可以 rejoin）。
//! 混进 `engine.rs` 会让「录制失败」这一个错误码背后藏着三种完全不同的故障，
//! 排障时只能看日志猜。
//!
//! 本目录按「信令 / 收流 / 换轨 / 切片」拆分：
//!
//! - `signal`：AP 选路与票据、WS join、ORTC/SDP offer-answer、Live/Warm 会话。
//! - `recv`：RTP 轮询、视频/音频 sink、part 统计与初始 on_add 收集。
//! - `split`：part 命名与上报、切片封口与 ffmpeg 收尾封装。
//! - `run`：`record` 主循环（含重连与换轨判定）。
//!
//! ## 与 HLS/FLV 路径的三处结构性差异
//!
//! 1. **没有分片清单**。RTP 是连续流，切分点由我们自己按「时长/体积」决定，
//!    而且必须落在 IDR 上（`crates/agora/src/segment.rs` 的 `SegmentPlanner`）。
//! 2. **实时单一可见文件**。引擎流式录制（`on_part`）把 H.264 Annex-B 与 Opus
//!    直接同片封成 MPEG-TS（`.ts`），从首个关键帧起文件同时含音视频；归档时按
//!    `output.container` 走既有 ffmpeg `-c copy` 换封装，不做任何重编码。
//!    非流式旧路径仍保留裸流 + Ogg 再 mux 的形态。
//! 3. **首帧才算开录**。PC 建好只代表 DTLS 握手完成，主播可能还没推流；
//!    把「握手成功」当开录会在面板上看到「录制中」而文件一直是 0 字节。
//!
//! ## 三条从参考实现照搬的时序约束
//!
//! 1. **必须等真实 `ssrcId` 再订阅**（`pionrec.go:570-600`）。`on_add_video_stream`
//!    先到、SSRC 后到是常态，用 `stream_id` 顶替 `ssrcId` 会让 SFU 找不到流。
//! 2. **只收主播那一路**（`pionrec.go:566`）。频道名是纯数字时它就是主播 uid，
//!    连麦的其他人也会触发 `on_add_*`，全收会把别人的画面混进录制。
//! 3. **换轨 / 短时静默重进房不换分片**（2026-12-20 起）。`vendor/rtc` 补丁让
//!    同一连接按 payload type 动态绑定新 SSRC；旧轨停了或静默重连时只调用
//!    `reset_for_switch()` 复位解包器/重排器并记暂停，继续写同一个 part，直到
//!    `max_duration` / `max_size_mb` 阈值才切分。只有连续重进房超预算才结束本场。
//!
//! > 拆分为纯移动：对外仍是 `vigilrec_agora::session::*`，行为不变。真实 Agora
//! > 环境回归仍需在具备可用频道凭据的机器上执行（见台账 C-04）。

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use vigilrec_contract::{MediaEnd, PartBoundary, PartRef, SplitReason, StreamEnd};
use vigilrec_media::CancelFlag;
use vigilrec_net::HttpClient;

use crate::finalize::{AudioMode, DRAIN_TIMEOUT_SECS};
use crate::segment::SegmentLimits;

mod recv;
mod run;
mod signal;
mod split;
mod ts;

#[cfg(test)]
mod tests;

pub use run::record;
pub use signal::{connect_and_join, probe_cloud_proxy, select_ap};

use recv::PartStat;

#[derive(Debug, Clone, Default)]
pub struct SessionPlan {
    pub app_id: String,
    pub channel: String,
    pub token: String,
    pub uid: u64,
    pub uid_str: String,
    pub string_uid: bool,
}

/// 首帧等待上限（秒）。
///
/// 进房成功但主播没推流是常见状态（刚开播、断流重连）。归档设计与参考
/// `girlcams recorder.go:30 videoStartSec=120` 都要求放宽到 120s：主播视频可能
/// 晚来/断续（切后台、暂关摄像头），过早判失败会漏录开播初期。
/// 「频道里完全没人推流」由更短的 [`NO_PUBLISHER_TIMEOUT_SECS`] 单独判。
pub const FIRST_FRAME_TIMEOUT_SECS: u64 = 120;
/// 「频道内无发布者」判定上限（秒）。
///
/// 只有连一路 `on_add_video_stream` 都没收到时才用：这是主播未开播/已下播的
/// 正常情况，应尽快退场，不该陪着首帧等满 120s 占着并发槽位。
pub const NO_PUBLISHER_TIMEOUT_SECS: u64 = 15;
/// 视频轨静默多久判定断流（秒）。
///
/// 复用 `params::VIDEO_STALL_SEC`（唯一真相源，f64 秒）；下方用 `as_secs_f64`
/// 比较，避免本文件再存一份整数导致两处漂移。Agora 在主播暂停时会停发 RTP 但
/// 不断 WS，只靠 WS 存活判断会让文件尾部挂一段静止画面。
pub const VIDEO_STALL_SEC: f64 = crate::params::VIDEO_STALL_SEC;
/// 断流后请求重订阅的间隔（秒）。
pub const STALL_RESUB_GAP_SEC: u64 = 8;
/// 单次会话内最多重订阅次数（防止对已下播的频道无限请求）。
pub const MAX_STALL_RESUB: u32 = 12;
/// 单场录制最多重进房次数（静默/连接故障恢复）。超过仍无画面才判失败，
/// 防止主播反复上下麦时无限重连。
pub const MAX_REJOIN: u32 = 12;
/// 每个视频轨每 3 秒发一次 PLI（`pionrec.go:706`）。
pub const PLI_INTERVAL_SECS: u64 = 3;
/// 主动 NACK 的发送间隔（毫秒）。
pub const NACK_INTERVAL_MS: u64 = crate::params::NACK_INTERVAL_MS;
/// 丢洞后一直等不到 IDR 的升级阈值（秒）：见洞 + PLI 狂发这么久之无 IDR，
/// 重订阅一次视频流；再这么久还是没 IDR，就 `RoundEnd::Rejoin` 换连接。
///
/// 实测（2026-12-15）网关不回 RTX，洞只能靠 PLI 催 IDR 填——正常 1–3s 就
/// 来（GOP 上限十几秒）；超过这个数就是「PLI 也没人理」，别再干等。
pub const IDR_WAIT_ESCALATE_SECS: u64 = 5;
/// 单个 RTCP NACK 报文最多携带的序号对数。
pub const NACK_MAX_PAIRS: usize = crate::params::NACK_MAX_PAIRS;
/// 平台新 token 在 AP 侧生效前的换 ticket 重试窗口（秒）。
///
/// Swag 实测新 token 约 14~36s 后才被 AP 接受（提前换 ticket 回 `2010009`），
/// 而旧 token 还有约 30s 有效期，因此在这段窗口内按 1s 节拍重试即可无感续期。
pub const TICKET_RETRY_WINDOW_SECS: u64 = 35;
/// 进房后多久就提前刷新 token（秒）。
///
/// 这是**兜底节奏**，不是 token 的真实寿命：2026-12-07 的交接记录里出现过
/// 「某平台 token 约 60s、网关提前 30s 发 `will_expire`」，但当前线上 kiwi
/// 签发的 007e token 实测是 24h（缓存 `expire=签发+24h`；59 分钟连续录制期间
/// 网关一次 `will_expire` 都没发）。所以实际是否安排这次刷新由
/// `run.rs::early_refresh_deadline` 按 token 剩余寿命决定：>5 分钟不安排。
pub const EARLY_REFRESH_SECS: u64 = 35;
/// 收尾时等收流协程退出的上限（秒）。
pub const DRAIN_TIMEOUT_SECS_U64: u64 = DRAIN_TIMEOUT_SECS;

/// `TrackHub` 轨道事件队列容量（生产者：PC 回调；消费者：主循环）。
pub const TRACK_EVENT_CAP: usize = 256;
/// RTP 包队列容量（生产者：每条轨的 poller；消费者：主循环）。
///
/// 满了让收包侧等待，而不是无界堆内存——RTP 是实时流，堆积只会让延迟与内存
/// 一起爆掉。
pub const PKT_CAP: usize = 1024;

/// 驱动器错误：类别 + 原始码 + 人话消息（与其它录制路径同形）。
///
/// 结束类别由每个产生点当场给出（下播/无帧 → `StreamEnded`，空频道 →
/// `NoPublisher`，断流/选路 → `Transient`，协议/封装 → `Fatal`），
/// 编排层不再按原始码反查表。
pub type DriveError = StreamEnd;

/// 信令错误 → 会话结束（层 + 可重试 + 指标码都由产生点给）。
///
/// 分两组，判据是**变体**不是码字符串：
/// - AP/edge 选路失败（`ApUnreachable` / `ApEmptyBody` / `ApBadJson` /
///   `NoEdge` / `JoinTimeout`）：网关临时不给节点，退避重试即可恢复，归 L2
///   协议层、可重试，指标归到 `agora_ap` 一处以控基数；
/// - 其余（网关明拒、读超时）：无归属层，按兜底口径（不可重试、
///   `unclassified`）。
pub(super) fn signal_error_end(e: &crate::signal::SignalError) -> StreamEnd {
    use crate::signal::SignalError as E;
    match e {
        E::ApUnreachable | E::ApEmptyBody | E::ApBadJson(_) | E::NoEdge(_) | E::JoinTimeout(_) => {
            StreamEnd::protocol(MediaEnd::Transient, e.code(), e.to_string())
                .with_metric_code("agora_ap")
        }
        E::JoinRejected { .. } | E::ReadTimeout(_) => {
            StreamEnd::infra(MediaEnd::Transient, e.code(), e.to_string())
        }
    }
}

/// 一次 Agora 录制的产出。
#[derive(Debug, Clone, Default)]
pub struct AgoraResult {
    /// 落盘的分片文件（裸流或成品）。
    pub parts: Vec<PathBuf>,
    /// 最终成品路径（单片时就是那一份，多片时是合并结果）。
    pub output: Option<PathBuf>,
    /// 收尾按 `max_segment_sec` 切出的 mp4 分片；为空表示未切分。
    pub segments: Vec<PartRef>,
    /// 视频字节数（不含音频）。
    pub video_bytes: u64,
    /// 音频字节数。
    pub audio_bytes: u64,
    /// 视频帧数（用于反推帧率）。
    pub frames: u64,
    /// 首帧 RTP 时间戳（90kHz）。
    pub rtp_first: Option<u32>,
    /// 末帧 RTP 时间戳（90kHz）。
    pub rtp_last: Option<u32>,
    /// 墙钟跨度（秒），用于帧率优先判据。
    pub wall_span_sec: f64,
    /// 是否走“分片边封边登记”模式（engine 已通过 `on_part` 逐片收走并合并）。
    pub streamed: bool,
    /// 已封口并登记的分片数（`streamed` 模式下 engine 上报用）。
    pub part_count: u32,
}

impl AgoraResult {
    /// 总字节数。
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.video_bytes + self.audio_bytes
    }
}

/// 一次 Agora 录制的输入。
pub struct AgoraJob {
    /// 取流凭据与出口腿。
    pub plan: SessionPlan,
    /// 会话工作目录（非流式旧路径的裸流/Ogg 与封装临时文件；流式实时 TS
    /// 直接按 `part0` 落在用户可见 staging 日期目录）。
    pub work_dir: PathBuf,
    /// 主机名（用于分片文件名）。
    pub host: String,
    /// part0 的最终路径（engine 的 `paths.media`）；分段输出按它命名。
    pub part0: PathBuf,
    /// part0 开录墙钟毫秒。
    pub started_ms: i64,
    /// 单片最长时长（秒），0 表示不限。
    pub max_segment_sec: u64,
    /// 单片最大体积（MiB），0 表示不限。
    pub max_segment_mb: u64,
    /// HTTP 客户端（AP 选路用）。
    pub http: Arc<dyn HttpClient>,
    /// 取消信号。
    pub cancel: CancelFlag,
    /// ffmpeg 可执行路径（收尾换封装用）。
    pub ffmpeg: String,
    /// ffprobe 可执行路径（成品校验用）。
    pub ffprobe: String,
    /// 音频处理方式（配置 `agora.audio_mode`；默认 `Copy` 零转码，显式 `aac` 才转码）。
    ///
    /// 放在 job 上而不是在 `finalize_media` 里写死：config 必须能选到这一层，
    /// 否则 `agora.audio_mode` 在生产路径就是个死字段。
    pub audio_mode: AudioMode,
    /// 分片封口/开写回调（engine 用它当场登记台账并触发滚动合并）。
    ///
    /// 不传时退化为“整场收尾再封装”；传了则每切出一片就立刻 mux 成 mp4、
    /// 调回调登记，`record()` 只负责收尾。这是“每 N 片自动合并转移”的前提：
    /// 若等整场结束才登记，staging 会一直堆到主播下播。
    pub on_part: Option<PartHook>,
    /// 平台 token 续期钩子（收到 `on_token_privilege_will_expire` 时调用）。
    pub token_refresh: Option<TokenRefresh>,
    /// 当前正在写的视频裸流路径（供面板「正在录制」实时采样）。
    ///
    /// 不能由调用方自己拼文件名：裸流用的是 `record()` 里的 `now_wall_ms()`，
    /// 与调用方的 `started_ms` 可能差一秒，拼错就永远采不到文件。
    /// 落盘器每开一片就把真实路径写进来。
    pub progress_path: Option<Arc<std::sync::Mutex<PathBuf>>>,
    /// 云代理可用性探测开关（config `agora.cloud_proxy`，docs/02 §1.2 表 16）。
    pub cloud_proxy: bool,
    /// 直播转推旁路：视频 Annex-B 字节直发（不落文件）。
    pub live_video_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    /// 直播转推旁路：音频 Ogg Opus 字节直发（不落文件）。
    pub live_audio_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    /// 直播转推旁路：实时帧率提示（fps × 1000，供 ffmpeg raw h264 输入定标）。
    pub live_fps_hint: Option<Arc<std::sync::atomic::AtomicU64>>,
}

/// 分片边界回调（同步调用，实现方只做一次库写入 + 拉起合并 worker）。
pub type PartHook = Box<dyn Fn(&PartBoundary) + Send + Sync>;

/// 平台 token 刷新钩子：重新解析房间，返回一枚**新签发**的 Agora 计划。
///
/// 平台 token 有效期约 60 秒（网关到期前 30s 发 `on_token_privilege_will_expire`），
/// 到期后继续用旧 token 重进会被立刻再提醒/拒绝。必须让 engine 重新解析房间
/// 拿一枚新 token（capture 不认识平台适配器）。
///
/// **必须返回整个 [`SessionPlan`] 而不是只返回 token**：Swag(475) 每次刷新会同时
/// 换一枚新的匿名身份 uid，token 绑定的是新 uid；只换 token 不换 uid，AP 会以
/// `code=2010009`（token 内 uid 与请求 uid 不匹配）拒绝换 ticket 与选路。
pub type TokenRefresh = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<SessionPlan, String>> + Send>> + Send + Sync,
>;

/// 一个已封口、待交给 engine 的 mp4 分片。
pub(super) struct ReadyPart {
    pub(super) part_no: u32,
    pub(super) path: PathBuf,
    pub(super) started_ms: i64,
    pub(super) ended_ms: i64,
    pub(super) bytes: u64,
    pub(super) stat: PartStat,
    /// 该片为什么封口（落台账/决定合并分组）。
    pub(super) split_reason: SplitReason,
}

impl AgoraJob {
    /// 由取流计划与工作目录构造。
    #[must_use]
    pub fn new(plan: SessionPlan, work_dir: impl Into<PathBuf>, host: impl Into<String>) -> Self {
        Self {
            plan,
            work_dir: work_dir.into(),
            host: host.into(),
            part0: PathBuf::new(),
            started_ms: 0,
            max_segment_sec: 0,
            max_segment_mb: 0,
            http: vigilrec_net::PlainClient::new(),
            cancel: CancelFlag::new(),
            ffmpeg: "ffmpeg".to_string(),
            ffprobe: "ffprobe".to_string(),
            audio_mode: AudioMode::Copy,
            on_part: None,
            token_refresh: None,
            progress_path: None,
            cloud_proxy: false,
            live_video_tx: None,
            live_audio_tx: None,
            live_fps_hint: None,
        }
    }

    /// 挂直播转推旁路：视频字节不落盘，直接发给转推 worker。
    ///
    /// 暂不旁路音频：Ogg 直播页与实时 FLV 混流会被 ffmpeg 解复用/交错缓冲
    /// 卡住（必须等 EOS 才吐）、FLV 时间戳也会卡死；先保证视频可播。
    #[must_use]
    pub fn with_live_output(
        mut self,
        video_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        fps_hint: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        self.live_video_tx = Some(video_tx);
        self.live_audio_tx = None;
        self.live_fps_hint = Some(fps_hint);
        self
    }

    /// 是否处于直播旁路模式（不落盘）。
    #[must_use]
    pub fn is_live(&self) -> bool {
        self.live_video_tx.is_some()
    }

    /// 挂云代理可用性探测开关（config `agora.cloud_proxy`）。
    #[must_use]
    pub fn with_cloud_proxy(mut self, enabled: bool) -> Self {
        self.cloud_proxy = enabled;
        self
    }

    /// 挂当前裸流路径（engine 用它采样「正在录制」字节数）。
    #[must_use]
    pub fn with_progress_path(mut self, path: Arc<std::sync::Mutex<PathBuf>>) -> Self {
        self.progress_path = Some(path);
        self
    }

    /// 挂分片边界回调（engine 用它当场登记台账并触发滚动合并）。
    #[must_use]
    pub fn with_part_hook(mut self, hook: PartHook) -> Self {
        self.on_part = Some(hook);
        self
    }

    /// 挂平台 token 刷新钩子（engine 重新解析房间拿新 token）。
    #[must_use]
    pub fn with_token_refresh(mut self, refresh: TokenRefresh) -> Self {
        self.token_refresh = Some(refresh);
        self
    }

    /// 换 ffmpeg/ffprobe 路径。
    #[must_use]
    pub fn with_tools(mut self, ffmpeg: impl Into<String>, ffprobe: impl Into<String>) -> Self {
        self.ffmpeg = ffmpeg.into();
        self.ffprobe = ffprobe.into();
        self
    }

    /// 设置单片限制（0 表示不限）。
    #[must_use]
    pub fn with_segment_limits(mut self, max_sec: u64, max_mb: u64) -> Self {
        self.max_segment_sec = max_sec;
        self.max_segment_mb = max_mb;
        self
    }

    /// 设置最终 part0 路径与开录时刻（收尾分段按它命名）。
    #[must_use]
    pub fn with_output(mut self, part0: impl Into<PathBuf>, started_ms: i64) -> Self {
        self.part0 = part0.into();
        self.started_ms = started_ms;
        self
    }

    /// 换 HTTP 客户端。
    #[must_use]
    pub fn with_http(mut self, http: Arc<dyn HttpClient>) -> Self {
        self.http = http;
        self
    }

    /// 设置取消信号。
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancelFlag) -> Self {
        self.cancel = cancel;
        self
    }

    /// 按配置设置音频处理方式（`AudioMode::Copy` 零转码是默认，显式 `aac` 才转码）。
    #[must_use]
    pub fn with_audio_mode(mut self, mode: AudioMode) -> Self {
        self.audio_mode = mode;
        self
    }

    /// 分片限制。
    #[must_use]
    pub(super) fn limits(&self) -> SegmentLimits {
        SegmentLimits::new(
            self.max_segment_sec,
            vigilrec_config::units::mb_to_bytes(self.max_segment_mb),
        )
    }
}
