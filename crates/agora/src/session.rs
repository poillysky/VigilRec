//! Agora 原生 WebRTC 收流驱动（`docs/2-分层设计/11-媒体面.md` §6.5）。
//!
//! 这是 `StreamPlan::WebRtc` 的唯一实现路径：AP 选路 → 连 edge → join_v3 →
//! 服务端 offer / 本地 answerer → `on_add_*` 订阅 → RTP 收流 → 会话内切分 →
//! 收尾封装。协议报文构造、RTP 重组、分片规划、ffmpeg 收尾全部在
//! `crates/agora`（纯逻辑、可离线单测），这里只做**编排与 IO**。
//!
//! ## 为什么这一段必须单独成文件
//!
//! 它同时握着三样东西：一条长连 WS（心跳与订阅）、一个 `PeerConnection`
//! （DTLS/SRTP 会话）、两个文件写入器（裸流 + Ogg）。三者生命周期不同——
//! WS 断了 PC 还可以继续收几百毫秒的包，PC 挂了 WS 也还活着（可以 rejoin）。
//! 混进 `engine.rs` 会让「录制失败」这一个错误码背后藏着三种完全不同的故障，
//! 排障时只能看日志猜。
//!
//! ## 与 HLS/FLV 路径的三处结构性差异
//!
//! 1. **没有分片清单**。RTP 是连续流，切分点由我们自己按「时长/体积」决定，
//!    而且必须落在 IDR 上（`crates/agora/src/segment.rs` 的 `SegmentPlanner`）。
//! 2. **产物不是成品**。视频是 Annex-B 裸流（`.h264`）、音频是 Ogg（`.ogg`），
//!    收尾要用 ffmpeg `-c:v copy` 封成 mp4。这是红线 ③ 允许的唯一 ffmpeg
//!    调用点（`FfmpegPurpose::RemuxCopy`），不做任何重编码。
//! 3. **首帧才算开录**。PC 建好只代表 DTLS 握手完成，主播可能还没推流；
//!    把「握手成功」当开录会在面板上看到「录制中」而文件一直是 0 字节。
//!
//! ## 三条从参考实现照搬的时序约束
//!
//! 1. **必须等真实 `ssrcId` 再订阅**（`pionrec.go:570-600`）。`on_add_video_stream`
//!    先到、SSRC 后到是常态，用 `stream_id` 顶替 `ssrcId` 会让 SFU 找不到流。
//! 2. **只收主播那一路**（`pionrec.go:566`）。频道名是纯数字时它就是主播 uid，
//!    连麦的其他人也会触发 `on_add_*`，全收会把别人的画面混进录制。
//! 3. **换轨必须重新进房**（`pionrec.go:700-750`）。分辨率变化后旧轨的 SPS
//!    与新轨不兼容，继续写会让文件在中途变成花屏且 ffprobe 查不出来。

use std::future::Future;
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::SinkExt;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind};
use rtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use tokio_tungstenite::tungstenite::Message;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    register_default_interceptors, MediaEngine, PeerConnection, PeerConnectionBuilder,
    PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceServer, RTCPeerConnectionState,
    RTCSessionDescription, Registry, SettingEngineBuilder,
};

use crate::finalize::{
    check_streams, segment_fps, single_output_name, AudioMode, StreamCheck, DRAIN_TIMEOUT_SECS,
    MUX_TIMEOUT_SECS,
};
use crate::ortc::{attributes_json, local_ortc};
use crate::rtp::{
    contains_idr, H264Depacketizer, OpusPacket, RtpPacket, RtpReorder, DEFAULT_REORDER_WINDOW,
    START_CODE,
};
use crate::sdp::{
    build_remote_answer, local_dtls_fingerprint, local_ice_credentials, media_mids, IceParameters,
    RemoteMedia,
};
use crate::segment::{segment_name, SegmentLimits, SegmentPlanner, SplitTrigger, SEGMENT_CHECK_MS};
use crate::signal::{
    ap_request_json, ap_response_shape, ap_ticket_json, build_ap_response,
    default_video_stream_json, gen_opid, host_uid_from_channel, is_join_rejection, join_envelope,
    join_message_json, leave_json, parse_ap_response, parse_ap_ticket, parse_signal, ping_json,
    rand_hex, renew_token_json, video_high_stream_json, SignalError, SignalEvent, StreamId,
    SubscribeRequest, UidMode, AP_TIMEOUT_SECS, AP_URLS, BROWSER_UA, EDGE_HANDSHAKE_SECS,
    JOIN_DEADLINE_SECS, PING_INTERVAL_SECS, READ_TIMEOUT_SECS,
};
use vigilrec_contract::{PartBoundary, PartRef, PartSealed, SplitReason};
use vigilrec_media::ogg::OggOpusWriter;
use vigilrec_media::stability::{ParamChange, ParamWatcher};
use vigilrec_media::CancelFlag;
use vigilrec_net::{HttpClient, NetError};
use vigilrec_state::layout::next_part_media_path;

/// Agora 取流凭据（不再跨层传 `sources::WebRtcPlan`）。
///
/// `proxy` 不进本结构：装配层已按出口腿建好 [`HttpClient`] 传入。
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
/// 单场录制最多重进房次数（换轨/静默恢复）。超过仍无画面才判失败，
/// 防止主播反复上下麦时无限重连。
pub const MAX_REJOIN: u32 = 12;
/// 每个视频轨每 3 秒发一次 PLI（`pionrec.go:706`）。
pub const PLI_INTERVAL_SECS: u64 = 3;
/// 平台新 token 在 AP 侧生效前的换 ticket 重试窗口（秒）。
///
/// Swag 实测新 token 约 14~36s 后才被 AP 接受（提前换 ticket 回 `2010009`），
/// 而旧 token 还有约 30s 有效期，因此在这段窗口内按 1s 节拍重试即可无感续期。
pub const TICKET_RETRY_WINDOW_SECS: u64 = 35;
/// 进房后多久就提前刷新 token（秒）。
///
/// 平台 token 寿命约 60s，网关在剩余约 30s 时发 `will_expire`。热备续期要留出
/// 「刷新 + AP 选路 + join + 等首个 IDR」的窗口，提前到剩余约 25s 开始；
/// 拉得太晚会让热备还没就绪旧连接就已经到期。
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

/// 驱动器错误（`(code, message)` 与其它录制路径同形）。
pub type DriveError = (String, String);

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
    /// 会话工作目录（裸流与 Ogg 落这里，收尾后由调用方搬走）。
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
struct ReadyPart {
    part_no: u32,
    path: PathBuf,
    started_ms: i64,
    ended_ms: i64,
    bytes: u64,
    stat: PartStat,
    /// 该片为什么封口（落台账/决定合并分组）。
    split_reason: SplitReason,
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
        }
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
    fn limits(&self) -> SegmentLimits {
        SegmentLimits::new(
            self.max_segment_sec,
            vigilrec_config::units::mb_to_bytes(self.max_segment_mb),
        )
    }
}

/// multipart 边界（AP 请求用）。
const AP_BOUNDARY: &str = "----VigilRecAgoraApBoundary";

/// 构造 AP 请求的 multipart body 与 `Content-Type`。
///
/// 参考实现用 Go 的 `mime/multipart`（`pionrec.go:1678-1682`），Rust 侧手拼：
/// 只有一个字段、没有文件、内容是不含换行的 JSON，手拼比引 `multer` 省一个依赖，
/// 也避免「multipart 库把 JSON 里的换行当边界」这类边界问题。
#[must_use]
pub fn ap_multipart(request_json: &str) -> (Vec<u8>, String) {
    let body = format!(
        "--{AP_BOUNDARY}\r\nContent-Disposition: form-data; name=\"request\"\r\n\r\n{request_json}\r\n--{AP_BOUNDARY}--\r\n"
    );
    (
        body.into_bytes(),
        format!("multipart/form-data; boundary={AP_BOUNDARY}"),
    )
}

/// AP 选路：遍历四个候选域名直到拿到可用 buffer（`pionrec.go:1684-1712`）。
///
/// 返回 `(buffer, detail["502"])`：502 是 AP 给 edge 的调度提示，必须继续
/// 传给 [`connect_and_join`] 写进 `ap_response.detail["502"]`，否则 edge 会
/// 把它当首次调度重新选路。
///
/// # Errors
///
/// 四个域名全部失败时报 [`SignalError::ApUnreachable`]；某一条返回了响应但
/// 结构不对时报该条的具体错误（`ApBadJson` / `ApEmptyBody`）。
pub async fn select_ap(
    http: &dyn HttpClient,
    app_id: &str,
    channel: &str,
    token: &str,
    uid: &UidMode,
    sid: &str,
) -> Result<(crate::signal::ApBuffer, Option<serde_json::Value>), SignalError> {
    let opid = gen_opid();
    let json = ap_request_json(
        app_id,
        channel,
        token,
        uid,
        vigilrec_config::obs::now_wall_ms() as i64,
        opid,
        sid,
    );
    let (body, content_type) = ap_multipart(&json);
    let headers = vec![
        ("Content-Type".to_string(), content_type),
        ("User-Agent".to_string(), BROWSER_UA.to_string()),
    ];
    let mut last_err: Option<SignalError> = None;
    let mut last_shape = String::new();
    for url in AP_URLS {
        let fut = http.post(url, &headers, body.clone());
        let resp = match tokio::time::timeout(Duration::from_secs(AP_TIMEOUT_SECS), fut).await {
            Err(_) => {
                last_err = Some(SignalError::ApUnreachable);
                continue;
            }
            Ok(Err(e)) => {
                tracing::debug!(url, error = %e, "AP 候选域名不可达");
                last_err = Some(SignalError::ApUnreachable);
                continue;
            }
            Ok(Ok(r)) => r,
        };
        if !(200..300).contains(&resp.status) {
            last_shape = resp
                .text()
                .map(|t| ap_response_shape(&t))
                .unwrap_or_default();
            last_err = Some(SignalError::ApBadJson(format!(
                "AP 返回状态 {}",
                resp.status
            )));
            continue;
        }
        let text = match resp.text() {
            Ok(t) => t,
            Err(e) => {
                last_err = Some(SignalError::ApBadJson(format!("AP 响应解码失败：{e}")));
                continue;
            }
        };
        match parse_ap_response(&text) {
            Ok((buf, detail_502)) => {
                tracing::info!(
                    edge = buf.edges.len(),
                    uid = buf.uid,
                    hint = ?detail_502,
                    detail_keys = buf.detail.len(),
                    "AP 选路成功"
                );
                return Ok((buf, detail_502));
            }
            Err(e) => {
                last_shape = ap_response_shape(&text);
                tracing::debug!(url, error = %e, shape = %last_shape, "AP 响应不可用");
                last_err = Some(e);
            }
        }
    }
    let err = last_err.unwrap_or(SignalError::ApUnreachable);
    // 四次都失败时给一条 warn，带最后一条响应的结构摘要：区分「token 被拒」
    // （有 code/msg）和「纯网络失败」（shape 为空），且不打印凭据。
    tracing::warn!(error = %err, shape = %last_shape, "AP 选路失败");
    Err(err)
}

/// 用新 token 向 AP 换续期 ticket（Web SDK `updateTicket` 内部的 `hA`）。
///
/// 续期报文必须带 ticket：只发 token 会被网关以 `error_code=110
/// error to verify token permission` 拒绝。换 ticket 走 SDK 的 `hA`
/// （`uri:28`）：`detail={"1":"", "6":stringUid, "12":"1"}`、`token` 放新
/// token、`service_ids=[11]`、`uid` 用 join 时的 uid、`edges_services` 用
/// 本轮 join 时 AP 返回的 edge 列表、`sid` 复用整场会话的 sid。
struct TicketReq<'a> {
    app_id: &'a str,
    channel: &'a str,
    string_uid: Option<&'a str>,
    new_token: &'a str,
    uid: u64,
    sid: &'a str,
    edges: &'a [(String, u16)],
}

async fn fetch_ap_ticket(http: &dyn HttpClient, req: &TicketReq<'_>) -> Result<String, String> {
    let json = ap_ticket_json(&crate::signal::TicketAp {
        app_id: req.app_id,
        channel: req.channel,
        string_uid: req.string_uid,
        new_token: req.new_token,
        uid: u32::try_from(req.uid).unwrap_or(0),
        client_ts_ms: vigilrec_config::obs::now_wall_ms() as i64,
        opid: gen_opid(),
        sid: req.sid,
        edges: req.edges,
    });
    let (body, content_type) = ap_multipart(&json);
    let headers = vec![
        ("Content-Type".to_string(), content_type),
        ("User-Agent".to_string(), BROWSER_UA.to_string()),
    ];
    let mut last = String::from("没有可用 AP 域名");
    for url in AP_URLS {
        let fut = http.post(url, &headers, body.clone());
        match tokio::time::timeout(Duration::from_secs(AP_TIMEOUT_SECS), fut).await {
            Ok(Ok(resp)) => {
                let status = resp.status;
                match resp.text() {
                    Ok(text) if (200..300).contains(&status) => match parse_ap_ticket(&text) {
                        Ok(ticket) => return Ok(ticket),
                        Err(e) => last = e,
                    },
                    Ok(text) => last = format!("status {status} {}", ap_response_shape(&text)),
                    Err(e) => last = e.to_string(),
                }
            }
            Ok(Err(e)) => last = e.to_string(),
            Err(_) => last = format!("{url} 超时"),
        }
    }
    Err(last)
}

/// 换 ticket 并等新 token 在 AP 侧生效（无感续期的核心）。
///
/// 平台 `token_refresh` 返回的新 token 不是立刻可用：Swag 实测 AP 约 14s 后才
/// 接受，之前换 ticket 会回 `code=2010009`。此时旧 token 仍有约 30s 有效期，
/// 所以在 [`TICKET_RETRY_WINDOW_SECS`] 内按 1s 节拍重试即可原地续期；只有
/// `2010009` 值得重试，HTTP/协议类错误立即失败交给上层兜底。
///
/// 返回 `(结果, 尝试次数)`，尝试次数用于日志确认是否真的等到了生效。
async fn fetch_ap_ticket_with_retry(
    http: &dyn HttpClient,
    req: &TicketReq<'_>,
) -> (Result<String, String>, u32) {
    let deadline = vigilrec_config::clock::mono() + Duration::from_secs(TICKET_RETRY_WINDOW_SECS);
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        // 单次 AP 响应通常 <1s；给 3s 上限，避免慢请求吃掉整个续期窗口。
        let one = tokio::time::timeout(Duration::from_secs(3), fetch_ap_ticket(http, req)).await;
        match one {
            Ok(Ok(ticket)) => return (Ok(ticket), attempt),
            Ok(Err(e))
                if e.contains("code=2010009") && vigilrec_config::clock::mono() < deadline =>
            {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Ok(Err(e)) => return (Err(e), attempt),
            Err(_) => return (Err("换 ticket 超时".to_string()), attempt),
        }
    }
}

/// 建立 edge WS 连接并完成 join_v3 握手。
///
/// `ap_detail_502` 来自 [`select_ap`]，由 [`build_ap_response`] 写成
/// `ap_response.detail["502"]`，不能传 `None` 丢掉 AP 的调度提示。
///
/// 返回 `(WS, 服务端 ortc JSON)`。逐个 edge 尝试，全部失败报
/// [`SignalError::NoEdge`]；握手后 15 秒内没收到 `join_response` 报
/// [`SignalError::JoinTimeout`]；被网关拒绝（`on_user_banned`）立刻报
/// [`SignalError::JoinRejected`]——**不能干等超时**，否则一次被封要卡 15 秒。
///
/// `local_ortc_json` 必须是**本地 PeerConnection 的真实 ortc**（ICE 凭据 + DTLS
/// 指纹）：网关只认 join 里这一份，自己再随机生成一套会让 STUN 校验
/// `ErrMismatchUsername`、媒体永不开始。
pub async fn connect_and_join(
    plan: &SessionPlan,
    ap: &crate::signal::ApBuffer,
    ap_detail_502: Option<&serde_json::Value>,
    uid: &UidMode,
    cancel: &CancelFlag,
    local_ortc_json: &str,
) -> Result<
    (
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        String,
    ),
    SignalError,
> {
    let attributes = attributes_json()?;
    let ap_response = build_ap_response(
        ap,
        &plan.channel,
        ap_detail_502,
        vigilrec_config::obs::now_wall_ms() as i64,
        gen_opid(),
    );
    let message = join_message_json(
        &plan.app_id,
        &plan.channel,
        &plan.token,
        uid,
        &ap_response,
        local_ortc_json,
        &attributes,
        &rand_hex(16),
        &format!(
            "process-00102c87-{}-{}-{}",
            rand_hex(5),
            rand_hex(4),
            rand_hex(4)
        ),
        vigilrec_config::obs::now_wall_ms() as i64,
    );
    let envelope = join_envelope(&message, &rand_hex(3));

    let mut last: Option<SignalError> = None;
    for idx in 0..ap.edges.len() {
        let Some(url) = ap.edge_url(idx) else {
            continue;
        };
        if cancel.is_cancelled() {
            return Err(SignalError::NoEdge(idx));
        }
        let connect = tokio_tungstenite::connect_async(url.clone());
        let ws = match tokio::time::timeout(Duration::from_secs(EDGE_HANDSHAKE_SECS), connect).await
        {
            Err(_) => {
                tracing::debug!(%url, "edge 握手超时");
                last = Some(SignalError::NoEdge(idx + 1));
                continue;
            }
            Ok(Err(e)) => {
                tracing::debug!(%url, error = %e, "edge 连接失败");
                last = Some(SignalError::NoEdge(idx + 1));
                continue;
            }
            Ok(Ok((ws, _resp))) => ws,
        };
        let mut ws = ws;
        if let Err(e) = send_text(&mut ws, &envelope).await {
            tracing::debug!(%url, error = %e, "发送 join_v3 失败");
            last = Some(SignalError::NoEdge(idx + 1));
            continue;
        }
        match wait_join(&mut ws, cancel).await {
            Ok(ortc) => return Ok((ws, ortc)),
            Err(e @ SignalError::JoinRejected { .. }) => return Err(e),
            Err(e) => {
                tracing::debug!(%url, error = %e, "wait_join 失败");
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or(SignalError::NoEdge(ap.edges.len())))
}

/// 等 `join_response`（`pionrec.go:478-520`）。
async fn wait_join(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    cancel: &CancelFlag,
) -> Result<String, SignalError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(JOIN_DEADLINE_SECS);
    loop {
        if cancel.is_cancelled() {
            return Err(SignalError::JoinTimeout(0));
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(SignalError::JoinTimeout(JOIN_DEADLINE_SECS));
        }
        let next = tokio::time::timeout(deadline - now, ws.next_text());
        match next.await {
            Err(_) => return Err(SignalError::JoinTimeout(JOIN_DEADLINE_SECS)),
            Ok(Err(e)) => {
                return Err(SignalError::ApBadJson(format!("join 读失败：{e}")));
            }
            Ok(Ok(None)) => {
                return Err(SignalError::ApBadJson("join 期间 WS 关闭".to_string()));
            }
            Ok(Ok(Some(text))) => {
                tracing::debug!(msg = %&text[..text.len().min(400)], "join 入站报文");
                if is_join_rejection(&text) {
                    let code = crate::signal::extract_error_code(&text).unwrap_or(0);
                    let err = SignalError::JoinRejected { code };
                    if err.is_uid_rejection() {
                        tracing::warn!(code, "Agora join 被判身份不匹配：检查平台适配器的 string_uid 标志与 join 报文 details/string_uid 是否齐全");
                    }
                    return Err(err);
                }
                match parse_signal(&text) {
                    SignalEvent::Joined { ortc } => {
                        // 临时诊断：join 响应里的 peers 携带发布者真实的 uid/uint_id
                        // 与 video_ssrc/audio_ssrc，是判断「订阅哪个身份/哪个 ssrc」的依据。
                        tracing::info!(
                            raw = %text.chars().take(6000).collect::<String>(),
                            "join 响应（诊断）"
                        );
                        return Ok(ortc);
                    }
                    SignalEvent::UserBanned { code } => {
                        let err = SignalError::JoinRejected { code };
                        if err.is_uid_rejection() {
                            tracing::warn!(code, "Agora 在 join 后下发 user_banned：检查 string_uid 标志与 join 报文 details/string_uid");
                        }
                        return Err(err);
                    }
                    _ => continue,
                }
            }
        }
    }
}

/// 发一条文本帧。
async fn send_text(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    text: &str,
) -> Result<(), NetError> {
    ws.send(Message::Text(text.to_string().into()))
        .await
        .map_err(|e| NetError::Request(format!("WS 发送失败：{e}")))
}

/// 订阅视频后锁高流：`switch_video_stream 0` + `set_fallback_option 0`。
///
/// 只发 switch 不够：网关默认会在高流不可用时降级到低流（分辨率更低），
/// 录制中就会出现 720x1280 / 540x960 反复切换。必须同时关闭降级。
async fn send_video_lock(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    stream_id: &StreamId,
) -> Result<(), NetError> {
    for msg in video_high_stream_json(stream_id) {
        tracing::debug!(payload = %msg, "发送锁高流信令");
        send_text(ws, &msg).await?;
    }
    Ok(())
}

/// WS 读一条文本的便捷封装（返回 `None` 表示对端正常关闭）。
trait NextText {
    /// 下一条文本消息。
    fn next_text(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Option<String>, NetError>> + Send;
}

impl<S> NextText for tokio_tungstenite::WebSocketStream<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    async fn next_text(&mut self) -> Result<Option<String>, NetError> {
        use futures_util::StreamExt;
        loop {
            match self.next().await {
                None => return Ok(None),
                Some(Err(e)) => return Err(NetError::Request(format!("WS 读失败：{e}"))),
                Some(Ok(Message::Text(t))) => return Ok(Some(t.to_string())),
                Some(Ok(Message::Binary(_))) => continue,
                Some(Ok(Message::Close(_))) => return Ok(None),
                Some(Ok(_)) => continue,
            }
        }
    }
}

// ─────────────────────── 第二段：PeerConnection 与收流 ───────────────────────

/// 服务端 `ortc` 里 SDP 需要的四项。
///
/// 与 `crates/agora/src/sdp.rs` 的 `IceParameters` 刻意分开：那边是「拼 SDP 的
/// 入参」，这边是「从 JSON 里取出来的原始素材」，中间隔一层解析能保证 JSON 形状
/// 变化时错误信息指向字段名而不是指向 SDP 行号。
#[derive(Debug, Clone)]
struct ServerOrtc {
    ufrag: String,
    pwd: String,
    fingerprint: String,
    algo: String,
    candidates: Vec<(String, u16, u32)>,
}

/// candidate 的缺省优先级（`pionsdp.go:60`）。
///
/// 服务端偶尔不给 `priority`，缺省值必须与参考实现一致：换一个值会让 ICE 排序
/// 变化，表现为「偶尔连不上」，而这种问题在日志里看不出来。
const DEFAULT_CANDIDATE_PRIORITY: u32 = 2_103_266_323;

fn json_str(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn parse_server_ortc(json: &str) -> Result<ServerOrtc, DriveError> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| {
        (
            "agora.ortc".to_string(),
            format!("服务端 ortc 不是合法 JSON：{e}"),
        )
    })?;
    let ice = v.get("iceParameters").ok_or_else(|| {
        (
            "agora.ortc".to_string(),
            "服务端 ortc 缺 iceParameters".to_string(),
        )
    })?;
    let ufrag = json_str(ice, "iceUfrag");
    let pwd = json_str(ice, "icePwd");
    if ufrag.is_empty() || pwd.is_empty() {
        return Err((
            "agora.ortc".to_string(),
            "服务端 ortc 的 iceUfrag/icePwd 为空".to_string(),
        ));
    }
    let mut candidates = Vec::new();
    if let Some(list) = ice.get("candidates").and_then(serde_json::Value::as_array) {
        for c in list {
            let ip = json_str(c, "ip");
            let Some(port) = c.get("port").and_then(serde_json::Value::as_u64) else {
                continue;
            };
            if ip.is_empty() || port == 0 || port > u64::from(u16::MAX) {
                continue;
            }
            let prio = c
                .get("priority")
                .and_then(serde_json::Value::as_u64)
                .and_then(|p| u32::try_from(p).ok())
                .unwrap_or(DEFAULT_CANDIDATE_PRIORITY);
            candidates.push((ip, u16::try_from(port).unwrap_or(0), prio));
        }
    }
    let fp = v
        .get("dtlsParameters")
        .and_then(|d| d.get("fingerprints"))
        .and_then(serde_json::Value::as_array)
        .and_then(|a| a.first());
    let fingerprint = fp.map(|f| json_str(f, "fingerprint")).unwrap_or_default();
    if fingerprint.is_empty() {
        return Err((
            "agora.ortc".to_string(),
            "服务端 ortc 缺 DTLS fingerprint".to_string(),
        ));
    }
    let algo = fp.map(|f| json_str(f, "hashFunction")).unwrap_or_default();
    let algo = if algo.is_empty() {
        "sha-256".to_string()
    } else {
        algo
    };
    Ok(ServerOrtc {
        ufrag,
        pwd,
        fingerprint,
        algo,
        candidates,
    })
}

/// 把 `on_track` 里拿到的轨交给主循环。
///
/// 用 channel 而不是 `Mutex<Vec<..>>`：`on_track` 是 `&self` 的 async 回调，
/// 里面拿锁再 await 会跨越 await 持有 `parking_lot` 守卫（编译不过），而
/// `tokio::sync::Mutex` 又会在回调里引入不必要的等待。容量见 [`TRACK_EVENT_CAP`]。
struct TrackHub {
    tx: tokio::sync::mpsc::Sender<Arc<dyn TrackRemote>>,
    /// PC 是否已进入 `Connected`（ICE+DTLS 完成）。
    ///
    /// 网关只对「已经建立媒体通道」的连接处理 `subscribe`；在 DTLS 完成前发订阅
    /// 会被**静默丢弃**（没有 `_result` 响应），表现为「订阅看上去发了、网关一条
    /// RTP 都不发」。Web SDK 的 `_subscribe` 也要求连接状态为 `CONNECTED`。
    connected: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl PeerConnectionEventHandler for TrackHub {
    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        // 轨道事件偶发且必须及时交给主循环；用 `send().await` 背压而不是无界堆积。
        if self.tx.send(track).await.is_err() {
            tracing::debug!("轨道接收端已关闭，丢弃 on_track");
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        // `Failed`/`Disconnected` **不主动结束**：Agora 在主播短暂卡顿时会先断
        // ICE 再重连，此时 WS 还活着、重连后同一 PC 能继续收包。判定交给主循环
        // 的静默计时（`VIDEO_STALL_SEC`），那条判据才真正反映「有没有画面」。
        if state == RTCPeerConnectionState::Connected {
            self.connected
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        tracing::debug!(?state, "PeerConnection 状态变化");
    }
}

/// 建一个只收的 **offerer** PeerConnection，返回 PC 与本地 offer SDP。
///
/// 为什么必须是 offerer：Agora Web SDK（`AgoraRTC_N-4.20.0.js` 的
/// `REQUEST_P2P_CONNECTION_PARAMS` → `join_v3`）标准流程是客户端先
/// `addTransceiver(recvonly)` + `createOffer`，把本地 offer 的 ICE 凭据、DTLS
/// 指纹写进 join 的 `ortc`；网关 ortc 只当 **answer 素材**。反过来的做法
/// （用服务端 ortc 伪造 offer 再本地 answer）网关拿不到本地真实参数，
/// 实测表现为「ICE/DTLS 都通、订阅 ack 成功，但一条 RTP 都不来」。
async fn build_offerer(
    hub: Arc<TrackHub>,
) -> Result<(Arc<dyn PeerConnection>, String), DriveError> {
    let mut engine = MediaEngine::default();
    // payload type 必须与后续订阅的 pt 一致（111 opus / 102 H264）。我们的本地
    // offer 会把这个 pt 写进 `m=` 段；网关的 answer 也按它回。
    let audio = RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: 2,
            sdp_fmtp_line: String::new(),
            rtcp_feedback: Vec::new(),
        },
        payload_type: 111,
    };
    let video = RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            // `packetization-mode=1` 是 FU-A 分片的前提，缺了服务端只会发单 NAL，
            // 1080p 的关键帧根本装不进一个 MTU。
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"
                .to_owned(),
            rtcp_feedback: Vec::new(),
        },
        payload_type: 102,
    };
    engine
        .register_codec(audio, RtpCodecKind::Audio)
        .map_err(|e| ("agora.codec".to_string(), format!("注册 opus 失败：{e}")))?;
    engine
        .register_codec(video, RtpCodecKind::Video)
        .map_err(|e| ("agora.codec".to_string(), format!("注册 H264 失败：{e}")))?;
    let registry = register_default_interceptors(Registry::new(), &mut engine)
        .map_err(|e| ("agora.codec".to_string(), format!("装配拦截器失败：{e}")))?;

    let config = RTCConfigurationBuilder::new()
        .with_ice_servers(vec![RTCIceServer {
            urls: vec!["stun:stun.l.google.com:19302".to_string()],
            ..Default::default()
        }])
        .build();
    let runtime = webrtc::runtime::default_runtime().ok_or_else(|| {
        (
            "agora.runtime".to_string(),
            "webrtc 未编译任何 async 运行时".to_string(),
        )
    })?;
    // Agora 网关的 DTLS 客户端证书用短 RSA 签名（Pion 走 Go crypto 默认接受），
    // rtc-dtls 默认把它当「不安全签名算法」直接判失败，需显式打开才与 Go 行为一致。
    let setting_engine = SettingEngineBuilder::new()
        .with_allow_insecure_verification_algorithm(true)
        .build();
    let pc = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_media_engine(engine)
        .with_interceptor_registry(registry)
        .with_handler(hub as Arc<dyn PeerConnectionEventHandler>)
        .with_runtime(runtime)
        .with_setting_engine(setting_engine)
        .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
        .build()
        .await
        .map_err(|e| {
            (
                "agora.peer".to_string(),
                format!("建立 PeerConnection 失败：{e}"),
            )
        })?;

    // 只收收发器：顺序决定 offer 的 m= 顺序（audio 在前、video 在后）。
    for kind in [RtpCodecKind::Audio, RtpCodecKind::Video] {
        pc.add_transceiver_from_kind(
            kind,
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                ..Default::default()
            }),
        )
        .await
        .map_err(|e| ("agora.peer".to_string(), format!("添加只收收发器失败：{e}")))?;
    }

    let offer = pc
        .create_offer(None)
        .await
        .map_err(|e| ("agora.sdp".to_string(), format!("生成 offer 失败：{e}")))?;
    pc.set_local_description(offer.clone())
        .await
        .map_err(|e| ("agora.sdp".to_string(), format!("设置本地描述失败：{e}")))?;
    let sdp = pc
        .local_description()
        .await
        .map(|d| d.sdp)
        .unwrap_or(offer.sdp);
    Ok((Arc::new(pc) as Arc<dyn PeerConnection>, sdp))
}

/// 用网关 ortc 合成 answer SDP 并应用到本地 offerer。
///
/// m= 段必须与本地 offer 的 `a=mid:` 一一对应；方向 `sendonly`（本地 recvonly）。
async fn apply_remote_answer(
    pc: &Arc<dyn PeerConnection>,
    server: &ServerOrtc,
    offer_sdp: &str,
    audio_ssrc: Option<u32>,
    video_ssrc: Option<u32>,
    cname: &str,
) -> Result<(), DriveError> {
    let ice = IceParameters {
        ufrag: server.ufrag.clone(),
        pwd: server.pwd.clone(),
        candidates: server.candidates.clone(),
    };
    let mids = media_mids(offer_sdp);
    let audio_mid = mids
        .iter()
        .find(|(kind, _)| kind == "audio")
        .map(|(_, mid)| mid.clone())
        .filter(|m| !m.is_empty())
        .ok_or_else(|| {
            (
                "agora.sdp".to_string(),
                "本地 offer 缺 audio 的 a=mid".to_string(),
            )
        })?;
    let video_mid = mids
        .iter()
        .find(|(kind, _)| kind == "video")
        .map(|(_, mid)| mid.clone())
        .filter(|m| !m.is_empty())
        .ok_or_else(|| {
            (
                "agora.sdp".to_string(),
                "本地 offer 缺 video 的 a=mid".to_string(),
            )
        })?;
    let sdp = build_remote_answer(
        &ice,
        &server.fingerprint,
        Some(&server.algo),
        &audio_mid,
        &video_mid,
        &RemoteMedia {
            audio_ssrc,
            video_ssrc,
            cname: cname.to_string(),
        },
    )
    .map_err(|e| {
        (
            "agora.sdp".to_string(),
            format!("构造服务端 answer SDP 失败：{e}"),
        )
    })?;
    let answer = RTCSessionDescription::answer(sdp).map_err(|e| {
        (
            "agora.sdp".to_string(),
            format!("解析 answer SDP 失败：{e}"),
        )
    })?;
    pc.set_remote_description(answer).await.map_err(|e| {
        (
            "agora.sdp".to_string(),
            format!("设置远端 answer 失败：{e}"),
        )
    })
}

/// 把一条远端轨的 RTP 包转发到主循环。
///
/// 每条轨一个任务：`poll()` 是**串行消费**的，两条轨共用一个任务会让音频被视频
/// 的 NAL 重组拖住（音频一卡就是几百毫秒的空洞，合出来的成品音画不同步）。
fn spawn_poller(
    track: Arc<dyn TrackRemote>,
    is_video: bool,
    tx: tokio::sync::mpsc::Sender<(bool, RtpPacket)>,
    ended: tokio::sync::mpsc::Sender<(bool, u32)>,
) {
    vigilrec_task::TaskSet::process_global().spawn("agora-track-pump", async move {
        let ssrc = track.ssrcs().await.first().copied().unwrap_or(0);
        while let Some(evt) = track.poll().await {
            let TrackRemoteEvent::OnRtpPacket(packet) = evt else {
                continue;
            };
            let converted = RtpPacket {
                sequence: packet.header.sequence_number,
                timestamp: packet.header.timestamp,
                ssrc: packet.header.ssrc,
                marker: packet.header.marker,
                payload: packet.payload.to_vec(),
            };
            // 队列满时让收包侧等：RTP 是实时流，堆内存比短暂背压更危险。
            if tx.send((is_video, converted)).await.is_err() {
                return;
            }
        }
        // 轨读结束了：Go 用 `videoEnded/audioEnded` 标记「这一路停了，但整场未必结束」
        // （`pionrec.go:904-916,1221-1230`），换轨判定需要这个信号。
        // 单值终止信号，满了说明已发过，直接吞 `Full`。
        let _ = ended.try_send((is_video, ssrc));
        tracing::debug!(is_video, ssrc, "远端轨已结束");
    });
}

// ─────────────────────────── 第三段：落盘与切分 ───────────────────────────

/// 单个视频分片的统计（收尾时按片封 mp4 用）。
///
/// Go 的 `segVCount/segVFirstTs/segVLastTs` 是同一目的：每个分片用自己的帧率
/// 封封装。拿全场统计去封单片刻意抬高/压低 `-r` 会让该片时长与音频错位
/// （`pionrec.go:1290-1300`）。
#[derive(Debug, Clone, Copy)]
struct PartStat {
    /// 本片首帧到达时刻。
    start: std::time::Instant,
    /// 本片末帧到达时刻。
    end: std::time::Instant,
    frames: u64,
    rtp_first: u32,
    rtp_last: u32,
}

impl PartStat {
    fn wall_span_secs(&self) -> f64 {
        self.end.duration_since(self.start).as_secs_f64()
    }
}

/// 视频落盘器（Annex-B 裸流，会话内按需切分）。
struct VideoSink {
    dir: PathBuf,
    host: String,
    start_secs: i64,
    /// 当前分片文件名用的开录时刻（epoch 秒）。
    ///
    /// 首片是 `start_secs`，之后每开一片取该片自己的开始时间——否则 p2/p3
    /// 的热落盘文件全挂着首片时间，和收尾后的 `-P02.mp4` 对不上。
    cur_name_secs: i64,
    planner: SegmentPlanner,
    depack: H264Depacketizer,
    reorder: RtpReorder,
    watcher: ParamWatcher,
    out: Option<std::io::BufWriter<std::fs::File>>,
    cur: Option<PathBuf>,
    parts: Vec<PathBuf>,
    /// 当前正在写的 part 序号（与 `planner.index()` 同步）。
    cur_part: u32,
    /// 已封口、还没交给 engine 的分片（`on_part` 模式下由主循环取走）。
    sealed: Vec<ReadyPart>,
    /// 与 `parts` 一一对应的分片统计（下标 = 片序号 - 1）。
    part_stats: Vec<PartStat>,
    /// 当前分片的统计（封片时推进 `part_stats`）。
    cur_start: Option<std::time::Instant>,
    cur_end: Option<std::time::Instant>,
    cur_frames: u64,
    cur_rtp_first: Option<u32>,
    cur_rtp_last: Option<u32>,
    frames: u64,
    bytes: u64,
    rtp_first: Option<u32>,
    rtp_last: Option<u32>,
    wall_first: Option<std::time::Instant>,
    wall_last: Option<std::time::Instant>,
    last_packet_at: Option<std::time::Instant>,
    /// 尚未随帧落盘的非 VCL NAL（AUD/SPS/PPS/SEI）。
    ///
    /// 这些 NAL 不含图像，单独写入会构成一个无图 access unit，ffmpeg 解码时
    /// 报 `missing picture in access unit`。必须挂起到下一帧 VCL 连续写入，
    /// 让 h264 parser 把它们并进同一个 AU；切片/收尾时直接丢弃（新片头会重写）。
    pending: Vec<u8>,
    /// 当前分片是否已写入过至少一个 VCL（图像）NAL。
    ///
    /// 只有片头、没有图像的分片（换轨后新连接没等到 IDR）不能留在成品尾部。
    cur_has_vcl: bool,
    /// 当前裸流路径的对外镜像（面板进度采样用），由 `open_current` 维护。
    progress_path: Option<Arc<std::sync::Mutex<PathBuf>>>,
    /// 上次把缓冲刷到磁盘的时刻（面板按文件大小采样「正在录制」字节）。
    last_flush: Option<std::time::Instant>,
}

impl VideoSink {
    fn new(dir: PathBuf, host: String, start_secs: i64, limits: SegmentLimits) -> Self {
        let mut sink = Self {
            dir,
            host,
            start_secs,
            cur_name_secs: start_secs,
            planner: SegmentPlanner::new(limits),
            depack: H264Depacketizer::new(),
            reorder: RtpReorder::new(DEFAULT_REORDER_WINDOW),
            watcher: ParamWatcher::new(),
            out: None,
            cur: None,
            parts: Vec::new(),
            cur_part: 1,
            sealed: Vec::new(),
            part_stats: Vec::new(),
            cur_start: None,
            cur_end: None,
            cur_frames: 0,
            cur_rtp_first: None,
            cur_rtp_last: None,
            frames: 0,
            bytes: 0,
            rtp_first: None,
            rtp_last: None,
            wall_first: None,
            wall_last: None,
            last_packet_at: None,
            pending: Vec::new(),
            cur_has_vcl: false,
            progress_path: None,
            last_flush: None,
        };
        sink.open_current();
        sink
    }

    fn path_for(&self, index: u32, at_secs: i64) -> PathBuf {
        // 裸流/成品命名统一用本地时间：`segment_name` 内部按 UTC 格式化，
        // 直接传 epoch 会出现裸流 `20261206_164849`、成品 `20261207_004849`
        // 差 8 小时对不上。计时用的 epoch 保持不动。
        let local = at_secs.saturating_add(i64::from(vigilrec_config::obs::local_offset_secs()));
        let mut p = PathBuf::from(segment_name(&self.host, local, index));
        // 裸流是 Annex-B，不是 mp4：名字必须跟着真实字节走，否则收尾时 ffmpeg
        // 会按扩展名选解复用器，把裸流当 mp4 打开直接失败。
        p.set_extension("h264");
        self.dir.join(p)
    }

    /// 当前这一刻对应的开录侧 epoch 秒（首片即 `start_secs`）。
    fn segment_secs(&self) -> i64 {
        let Some(first) = self.wall_first else {
            return self.start_secs;
        };
        let elapsed = i64::try_from(first.elapsed().as_secs()).unwrap_or(i64::MAX);
        self.start_secs.saturating_add(elapsed)
    }

    /// 当前正在写的分片的命名时刻（供音频跟随同一片时间）。
    fn current_name_secs(&self) -> i64 {
        self.cur_name_secs
    }

    fn open_current(&mut self) {
        self.cur_part = self.planner.index();
        self.cur_has_vcl = false;
        self.cur_name_secs = self.segment_secs();
        let path = self.path_for(self.cur_part, self.cur_name_secs);
        match std::fs::File::create(&path) {
            Ok(f) => {
                self.out = Some(std::io::BufWriter::with_capacity(256 * 1024, f));
                self.last_flush = None;
                self.publish_progress(&path);
                self.cur = Some(path);
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "创建视频分片失败");
                self.out = None;
                self.cur = None;
                self.publish_progress(Path::new(""));
            }
        }
    }

    /// 把当前裸流路径写进对外镜像（切片后进度采样要立刻跟上新文件）。
    fn publish_progress(&self, path: &Path) {
        if let Some(pp) = &self.progress_path {
            if let Ok(mut g) = pp.lock() {
                *g = path.to_path_buf();
            }
        }
    }

    fn close_current(&mut self, reason: SplitReason) {
        if let Some(mut w) = self.out.take() {
            if let Err(e) = IoWrite::flush(&mut w) {
                tracing::warn!(error = %e, "刷新视频分片失败");
            }
            if let Err(e) = w.get_ref().sync_all() {
                tracing::debug!(error = %e, "视频分片 fsync 失败");
            }
        }
        if let Some(p) = self.cur.take() {
            let bytes = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            if self.cur_has_vcl && bytes > 0 {
                if let Some(stat) = self.take_part_stat() {
                    self.part_stats.push(stat);
                    let (started_ms, ended_ms) = self.wall_ms(&stat);
                    self.sealed.push(ReadyPart {
                        // 台账里的 part_no 从 0 起；sink 的 `cur_part` 从 1 起。
                        part_no: self.cur_part.saturating_sub(1),
                        path: p.clone(),
                        started_ms,
                        ended_ms,
                        bytes,
                        stat,
                        split_reason: reason,
                    });
                }
                self.parts.push(p);
            } else {
                // 空片（切分刚发生就下播）或只有片头没有图像（换轨后没等到 IDR）
                // 留在目录里会让收尾的 concat 列表指向一个无图/零字节文件。
                let _ = std::fs::remove_file(&p);
                self.reset_part_stat();
            }
            self.cur_has_vcl = false;
        }
    }

    /// 取走当前分片统计（与 `parts` 同序）。
    fn take_part_stat(&mut self) -> Option<PartStat> {
        let stat = match (self.cur_start, self.cur_end) {
            (Some(start), Some(end)) => Some(PartStat {
                start,
                end,
                frames: self.cur_frames,
                rtp_first: self.cur_rtp_first.unwrap_or(0),
                rtp_last: self.cur_rtp_last.unwrap_or(0),
            }),
            _ => None,
        };
        self.reset_part_stat();
        stat
    }

    /// 分片统计的墙钟毫秒（以 job 的开录时刻为基准）。
    fn wall_ms(&self, stat: &PartStat) -> (i64, i64) {
        let base = self.start_secs.saturating_mul(1000);
        let Some(first) = self.wall_first else {
            return (base, base);
        };
        let ms = |t: std::time::Instant| {
            i64::try_from(t.duration_since(first).as_millis()).unwrap_or(i64::MAX)
        };
        (
            base.saturating_add(ms(stat.start)),
            base.saturating_add(ms(stat.end)),
        )
    }

    /// 取走已封口、尚未交给 engine 的分片。
    fn drain_sealed(&mut self) -> Vec<ReadyPart> {
        std::mem::take(&mut self.sealed)
    }

    fn reset_part_stat(&mut self) {
        self.cur_start = None;
        self.cur_end = None;
        self.cur_frames = 0;
        self.cur_rtp_first = None;
        self.cur_rtp_last = None;
    }

    fn write_unit(&mut self, unit: &[u8]) {
        let Some(w) = self.out.as_mut() else {
            return;
        };
        if let Err(e) = w.write_all(unit) {
            tracing::warn!(error = %e, "写视频分片失败");
            self.out = None;
        }
    }

    /// 喂一个视频 RTP 包。返回 `Some` 表示刚刚发生了切分。
    ///
    /// 切分顺序严格对齐 `pionrec.go:1056-1117`：**先**封旧片、开新片并写
    /// `AUD+SPS+PPS`，**再**把本包的 IDR 写进新片。反过来（先写 IDR 再换文件）
    /// 会让新片以 P 帧起头，独立播放或合并都花屏，而 ffprobe 完全看不出来。
    fn push(&mut self, pkt: RtpPacket) -> Option<SplitTrigger> {
        let now = vigilrec_config::clock::mono();
        if self.wall_first.is_none() {
            self.wall_first = Some(now);
        }
        let delta_ms = self
            .wall_last
            .map(|t| u64::try_from(now.duration_since(t).as_millis()).unwrap_or(0))
            .unwrap_or(0);
        self.wall_last = Some(now);
        self.last_packet_at = Some(now);

        let out = self.reorder.push(pkt);
        if out.gap {
            // 顺序铁律：先置修复态再继续喂包，反了会把残缺 FU 帧的续包写进文件。
            self.depack.mark_loss();
        }
        let mut sealed = None;
        let mut first_advance = true;
        for p in out.ready {
            if self.rtp_first.is_none() {
                self.rtp_first = Some(p.timestamp);
            }
            self.rtp_last = Some(p.timestamp);
            if p.marker {
                self.frames = self.frames.saturating_add(1);
            }
            let is_idr = contains_idr(&p.payload);
            // 先解包：切分时片头要带上「本包刚缓存的」最新 SPS/PPS
            // （Go 在切分判断之前调 `scanParamSets`，`pionrec.go:979`）。
            let dep = self.depack.push(&p.payload);
            let written: u64 = dep.units.iter().map(|u| u.len() as u64).sum();
            let d = if first_advance { delta_ms } else { 0 };
            first_advance = false;
            // 到点且本包是 IDR：在写入之前换文件，保证新片以本 IDR 起头。
            if let Some(trigger) = self.planner.advance(d, written, is_idr) {
                // 挂起的非 VCL 不能带进旧片：旧片会以「SPS/PPS/SEI 无图 AU」收尾，
                // ffmpeg 解码时报 missing picture。新片头会重写 AUD+SPS+PPS，直接丢。
                self.pending.clear();
                self.close_current(trigger.split_reason());
                self.open_current();
                // 新片头必须是「AUD+SPS+PPS」，否则后续合片/独立播放缺参数集。
                let header = self.depack.segment_header();
                self.write_unit(&header);
                sealed = Some(trigger);
            }
            let mut wrote_vcl = false;
            for unit in dep.units {
                let nt = unit.get(START_CODE.len()).copied().unwrap_or(0) & 0x1f;
                if (1..=5).contains(&nt) {
                    // 先把挂起的非 VCL 补写出去，让参数集/SEI 与本帧同属一个 AU。
                    if !self.pending.is_empty() {
                        let prefix = std::mem::take(&mut self.pending);
                        self.bytes = self.bytes.saturating_add(prefix.len() as u64);
                        self.write_unit(&prefix);
                    }
                    self.cur_has_vcl = true;
                    self.bytes = self.bytes.saturating_add(unit.len() as u64);
                    self.write_unit(&unit);
                    wrote_vcl = true;
                } else {
                    // 非 VCL（AUD/SPS/PPS/SEI）先挂起，等下一帧一起落盘。
                    self.pending.extend_from_slice(&unit);
                }
            }
            if wrote_vcl {
                // 本包真正落盘，归入当前分片的统计（首包决定 start，末包决定 end）。
                self.cur_start.get_or_insert(now);
                self.cur_end = Some(now);
                self.cur_frames = self.cur_frames.saturating_add(u64::from(p.marker));
                self.cur_rtp_first.get_or_insert(p.timestamp);
                self.cur_rtp_last = Some(p.timestamp);
            }
            if is_idr {
                // 参数变化**不切分片、不重进房**：源头已锁高流（switch+fallback），
                // 这里只观测并告警。旧轨的 SPS 与新轨不兼容时，Annex-B 流里会带
                // 新的 SPS，归档侧按「同编码同画幅 → TS 归一化直拼」处理接缝。
                let (sps, _) = self.depack.param_sets();
                if !sps.is_empty() {
                    let owned = sps.to_vec();
                    if let ParamChange::Resolution { from, to } = self.watcher.observe_sps(&owned) {
                        tracing::warn!(
                            old = ?from,
                            new = ?to,
                            changes = self.watcher.changes(),
                            "视频分辨率变化：继续同片录制（源已锁高流），归档按 TS 归一化直拼"
                        );
                    }
                }
            }
        }
        // 面板的「正在录制」字节数按**当前片文件大小**每秒采样一次
        // （`engine/run.rs` 的 `ProgressMedia::Current`）。256KB 的 BufWriter
        // 在低码率/静止画面时可能几分钟都攒不满，面板会一直显示 0 B——
        // 明明在正常录制。这里按秒把缓冲刷到磁盘（只 flush，不 fsync），
        // 让面板字节数与真实落盘量同步。
        if self
            .last_flush
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1))
        {
            if let Some(w) = self.out.as_mut() {
                if let Err(e) = IoWrite::flush(w) {
                    tracing::debug!(error = %e, "刷新视频分片失败（面板进度）");
                }
            }
            self.last_flush = Some(now);
        }
        sealed
    }

    fn last_seen(&self) -> Option<std::time::Instant> {
        self.last_packet_at
    }

    /// 是否已对齐到首个关键帧（真正开始落盘）。
    ///
    /// Go 把「首帧」定义在拿到首个 IDR 之后（`pionrec.go:1027-1054`），
    /// 进 DTLS 握手成功或来了一堆 P 帧都不算开录。
    fn is_started(&self) -> bool {
        self.depack.is_started()
    }

    /// 换轨重进房时清空「属于上一条连接」的状态。
    ///
    /// Go 每次 rejoin 都是新建一个 recorder，解包器、重排窗口、静默计时全部
    /// 从零开始；这里复用 sink 续 part 序号，但必须把这些状态一并复位：
    /// 否则新连接的首包会被旧的 `got_keyframe` 当成可写，把引用旧 GOP 的
    /// P 帧写进新片（花屏），旧重排序号也会立刻误报丢包。
    fn reset_stream_state(&mut self) {
        self.depack = H264Depacketizer::new();
        self.reorder = RtpReorder::new(DEFAULT_REORDER_WINDOW);
        self.pending.clear();
        // 新连接建立时旧轨时间已无意义：不重置会让静默判定在首个 RTP 到达前
        // 就触发「重新订阅」甚至再次 rejoin。
        self.last_packet_at = Some(vigilrec_config::clock::mono());
    }

    /// 双连接热备切换：换连接但**不换分片**。
    ///
    /// 与 `seal_for_rejoin` 的区别：这里保持同一个裸流文件，只把解包器复位到
    /// 「等待新连接的 IDR」，并保留已缓存的 SPS/PPS。切换点前后仍是同一条
    /// Annex-B 流（新连接的首个 IDR 自带参数集），下游无需感知。
    fn reset_for_switch(&mut self) {
        self.depack.reset_for_new_stream();
        self.reorder = RtpReorder::new(DEFAULT_REORDER_WINDOW);
        self.pending.clear();
        self.last_packet_at = Some(vigilrec_config::clock::mono());
    }

    /// 重进房前把旧轨封片并开新片，返回新片序号。
    ///
    /// 新连接的第一帧是新的 SPS/PPS，绝不能续写旧片——否则同一文件里混入
    /// 两套参数集，播放器会在切换点花屏。音频侧由调用方 `follow` 到新序号。
    fn seal_for_rejoin(&mut self) -> u32 {
        self.planner.request(SplitTrigger::Rejoin);
        let _ = self.planner.force_seal();
        // 旧连接尾巴上的非 VCL 不能落盘，否则旧片以无图 AU 结束。
        self.pending.clear();
        self.close_current(SplitReason::Discontinuity);
        self.open_current();
        self.reset_stream_state();
        self.planner.index()
    }

    fn wall_span(&self) -> f64 {
        match (self.wall_first, self.wall_last) {
            (Some(a), Some(b)) => b.duration_since(a).as_secs_f64(),
            _ => 0.0,
        }
    }

    /// 收尾：封末片并返回全部裸流路径与逐片统计。
    fn finish(mut self) -> FinishedVideo {
        // 末尾挂起的非 VCL 不落盘：文件必须以最后一个图像 AU 结束。
        self.pending.clear();
        // 下播时不会再有 IDR，死等会让末片永远封不掉（`segment.rs` 的
        // `force_seal` 就是为这条路径准备的）。
        if self.planner.pending().is_some() || self.bytes > 0 {
            let _ = self.planner.force_seal();
        }
        self.close_current(SplitReason::Interrupted);
        FinishedVideo {
            parts: std::mem::take(&mut self.parts),
            stats: std::mem::take(&mut self.part_stats),
            sealed: std::mem::take(&mut self.sealed),
            bytes: self.bytes,
            session: SessionStat {
                frames: self.frames,
                rtp_first: self.rtp_first,
                rtp_last: self.rtp_last,
                wall_span: self.wall_span(),
            },
        }
    }
}

/// 视频收尾结果。
struct FinishedVideo {
    parts: Vec<PathBuf>,
    stats: Vec<PartStat>,
    sealed: Vec<ReadyPart>,
    bytes: u64,
    session: SessionStat,
}

/// 全场统计（算回退帧率 + 校验用）。
#[derive(Debug, Clone, Copy, Default)]
struct SessionStat {
    frames: u64,
    rtp_first: Option<u32>,
    rtp_last: Option<u32>,
    wall_span: f64,
}

/// 音频落盘器（Ogg Opus），分片序号跟随视频。
struct AudioSink {
    dir: PathBuf,
    host: String,
    index: u32,
    writer: Option<OggOpusWriter>,
    cur: Option<PathBuf>,
    /// `(片序号, 路径)`：序号必须保留，收尾要按序号和视频片一一配对，
    /// 中途某个空片被删掉后列表下标就对不上了。
    parts: Vec<(u32, PathBuf)>,
    bytes: u64,
    /// 最后一个音频包到达时刻（换轨判定「旧音频轨已停」用，`pionrec.go:729-735`）。
    last_packet_at: Option<std::time::Instant>,
    /// 当前分片已写入的采样数（48kHz），用于热备切换时对齐音画时间轴。
    written_samples: u64,
    /// 当前分片首个音频包的写入时刻（对齐基准）。
    anchor: Option<std::time::Instant>,
    /// 最后一个成功写入的 Opus 负载（热备切换时按负载精确接续）。
    last_payload: Option<Vec<u8>>,
    /// 最后一个成功写入包的采样数。
    last_samples: u64,
    /// 当前片的开录侧 epoch 秒（懒开时用：首个音频包写之前不建文件，避免空壳）。
    cur_name_secs: i64,
    /// 是否已为该 index 建好文件（懒开标记）。
    opened: bool,
}

impl AudioSink {
    fn new(dir: PathBuf, host: String, start_secs: i64) -> Self {
        let sink = Self {
            dir,
            host,
            index: 1,
            writer: None,
            cur: None,
            parts: Vec::new(),
            bytes: 0,
            last_packet_at: None,
            written_samples: 0,
            anchor: None,
            last_payload: None,
            last_samples: 0,
            cur_name_secs: start_secs,
            opened: false,
        };
        // 不在 new 里立刻 open：会话开始时视频首帧 IDR 还没到、音频一帧不能写，
        // 此时建文件必产一只只有 Ogg 头的空壳（rejoin 频繁时越堆越多）。
        // 改懒开：第一个音频包真正要写时才 open（见 push）。
        sink
    }

    fn path_for(&self, index: u32, at_secs: i64) -> PathBuf {
        // 与视频裸流同一规则：命名用本地时间，计时保持 epoch。
        let local = at_secs.saturating_add(i64::from(vigilrec_config::obs::local_offset_secs()));
        let mut p = PathBuf::from(segment_name(&self.host, local, index));
        p.set_extension("ogg");
        self.dir.join(p)
    }

    fn open(&mut self, index: u32, at_secs: i64) {
        self.index = index;
        self.cur_name_secs = at_secs;
        self.opened = false; // 真正建文件推迟到首包（懒开，见 push）
                             // 每个分片独立计时：mp4 封装时音轨从 0 开始，漂移不能跨片累计。
        self.written_samples = 0;
        self.anchor = None;
        self.last_payload = None;
        self.last_samples = 0;
        self.writer = None;
        self.cur = None;
    }

    /// 真正落盘建文件（首个音频包到达时调用）。
    fn materialize(&mut self) {
        if self.opened {
            return;
        }
        self.opened = true;
        let path = self.path_for(self.index, self.cur_name_secs);
        // serial 每个分片不同：Ogg 解复用器靠 serial 区分逻辑流，复用同一个值
        // 会让「切分后拼起来」被当成同一条流的重叠页。
        let serial = 0x5647_0000u32.wrapping_add(self.index);
        match OggOpusWriter::new(&path, 2, 48_000, serial) {
            Ok(w) => {
                self.writer = Some(w);
                self.cur = Some(path);
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "创建音频分片失败");
                self.writer = None;
                self.cur = None;
            }
        }
    }

    // current 片若懒开但未 materialize，则 writer=None；close() 里 take writer 为空什么也不做，
    // 无需处理。这里把 opened 复位，保证下一次 materialize 正常。
    fn close(&mut self) {
        if let Some(mut w) = self.writer.take() {
            // 判据用「本片是否真写过音频样本」，而不是文件字节数：
            // OggOpusWriter::new() 一建就会写 OpusHead/OpusTags/空页（~126B），
            // 即便一帧音频都没采到，metadata().len() 也 >0，用它判会把空壳当成品留下，
            // staging 里堆一堆 126B 的 `_pN.ogg`。written_samples 每片 open() 清零、
            // 每写一包累加，正好反映「这片有没有真实音频」。
            let had_audio = self.written_samples > 0;
            match w.finish() {
                Ok(_) => {
                    if let Some(p) = self.cur.take() {
                        if had_audio && std::fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false)
                        {
                            self.parts.push((self.index, p));
                        } else {
                            let _ = std::fs::remove_file(&p);
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "关闭音频分片失败");
                }
            }
        }
        self.opened = false;
    }

    /// 跟随视频切分（`pionrec.go:1211-1260`）。
    ///
    /// 音频不自己判切分点：音视频分片边界不一致会让每片的音轨都跨到下一片，
    /// 合并后音画逐片累积偏移。
    fn follow(&mut self, video_index: u32, at_secs: i64) {
        if video_index == self.index {
            return;
        }
        self.close();
        self.open(video_index, at_secs);
    }

    fn push(&mut self, pkt: &RtpPacket) {
        let now = vigilrec_config::clock::mono();
        self.last_packet_at = Some(now);
        // 懒开：第一个真正要写的音频包到达时才建文件，避免"开了文件却一帧没写"的空壳。
        if !self.opened {
            self.materialize();
        }
        let Some(w) = self.writer.as_mut() else {
            return;
        };
        let samples = OpusPacket::parse(&pkt.payload).samples_48k();
        if let Err(e) = w.write_packet(&pkt.payload, samples) {
            tracing::warn!(error = %e, "写音频分片失败");
            self.writer = None;
            return;
        }
        self.written_samples = self.written_samples.saturating_add(samples);
        self.anchor.get_or_insert(now);
        self.last_payload = Some(pkt.payload.clone());
        self.last_samples = samples;
        self.bytes = self.bytes.saturating_add(pkt.payload.len() as u64);
    }

    /// 当前分片音轨相对墙钟的偏差（毫秒，正=音频超前，负=落后）。
    fn drift_ms(&self, now: std::time::Instant) -> f64 {
        let Some(anchor) = self.anchor else {
            return 0.0;
        };
        let written_ms = self.written_samples as f64 / 48.0;
        let wall_ms = now.saturating_duration_since(anchor).as_secs_f64() * 1000.0;
        written_ms - wall_ms
    }

    /// 最后一个包的采样数（0 表示还没写过）。
    fn packet_samples(&self) -> u64 {
        self.last_samples
    }

    /// 重复最后一个包，把落后于墙钟的音频时间轴补回来（≤20ms，内容连续）。
    fn pad_last(&mut self) {
        let Some(payload) = self.last_payload.clone() else {
            return;
        };
        let samples = self.last_samples;
        let Some(w) = self.writer.as_mut() else {
            return;
        };
        if w.write_packet(&payload, samples).is_ok() {
            self.written_samples = self.written_samples.saturating_add(samples);
            self.bytes = self.bytes.saturating_add(payload.len() as u64);
        } else {
            self.writer = None;
        }
    }

    /// 最后一个音频包到达时刻。
    fn last_seen(&self) -> Option<std::time::Instant> {
        self.last_packet_at
    }

    /// 取走某片的 Ogg 路径（边封边 mux 模式用）。
    fn take_path_for(&mut self, part_no: u32) -> Option<PathBuf> {
        let idx = self.parts.iter().position(|(n, _)| *n == part_no)?;
        Some(self.parts.remove(idx).1)
    }

    /// 收尾：返回全部 Ogg 分片（换轨/rejoin 会产生多片，必须按序全部进封装）。
    fn finish(mut self) -> (Vec<(u32, PathBuf)>, u64) {
        self.close();
        (std::mem::take(&mut self.parts), self.bytes)
    }
}

/// 按墙钟把音频时间轴夹回 ±30ms。
///
/// 双连接是两条独立 Agora 会话（RTP 基准随机、包边界不对齐），零转码下无法
/// 做到样本级拼缝；这里用「重复最后一个包」补落后、用「跳过后续包」压超前。
/// 死区取 ±30ms：既容忍 SFU 抖动缓冲造成的瞬时相位噪声，又把长场次累积
/// 限制在听感阈值内（修正一次最多 2 个包 = 40ms）。
fn clamp_audio_drift(audio: &mut AudioSink, now: std::time::Instant, skip: &mut u32) {
    let drift = audio.drift_ms(now);
    let pkt_ms = (audio.packet_samples() as f64 / 48.0).max(1.0);
    if drift < -30.0 {
        let need = (((-drift - 30.0) / pkt_ms).ceil() as u32).min(2);
        for _ in 0..need {
            audio.pad_last();
        }
    } else if drift > 30.0 {
        *skip = (((drift - 30.0) / pkt_ms).ceil() as u32).min(2);
    }
}

/// 分片的最终 mp4 路径（与 engine 的 part0 命名规则一致）。
///
/// 流式模式下必须在“封口时”就算出路径，且与之后登记台账用的路径完全相同，
/// 否则 `record_part_boundary` 找不到已打开的会话行。
fn part_dest(job: &AgoraJob, part_no: u32) -> PathBuf {
    if part_no == 0 || job.part0.as_os_str().is_empty() {
        return job.part0.clone();
    }
    let offset_ms = i64::from(part_no)
        .saturating_mul(i64::try_from(job.max_segment_sec).unwrap_or(0))
        .saturating_mul(1000);
    next_part_media_path(
        &job.part0,
        job.started_ms.saturating_add(offset_ms),
        part_no,
    )
}

fn part_ref(job: &AgoraJob, part_no: u32, started_ms: i64) -> PartRef {
    let media_path = part_dest(job, part_no);
    let index_path = media_path.with_extension("idx");
    PartRef {
        run_id: 0,
        part_no,
        media_path,
        index_path,
        started_ms,
        container: "mp4".to_string(),
    }
}

/// 把已封口分片 mux 到最终 mp4 并通知 engine（边录边合并的关键）。
///
/// 只有挂了 `on_part` 才走这条路；没挂时保持整场收尾再封装，便于离线测试。
fn emit_ready_parts(
    job: &AgoraJob,
    raws: Vec<ReadyPart>,
    audio: &mut AudioSink,
    final_seal: bool,
) -> Result<u32, DriveError> {
    let Some(hook) = job.on_part.as_ref() else {
        return Ok(0);
    };
    let total = raws.len();
    let mut done = 0u32;
    for (i, raw) in raws.into_iter().enumerate() {
        // 音频分片按 1 起的视频片号命名，台账 part_no 从 0 起，这里必须 +1，
        // 否则首片取不到 Ogg → 封出无声 P01、且 Ogg 永远删不掉。
        let audio_path = audio.take_path_for(raw.part_no.saturating_add(1));
        // 只有 Ogg 头、没有任何 Opus 包的分片（换轨/重进房后音频订阅晚到时会出这种）
        // 交给 ffmpeg 会直接 "Error opening input: End of file" 并让整场录制失败。
        // 宁可按纯视频封装，也不能因为一条音轨没起来把视频丢了。
        let audio_path = audio_path.filter(|p| {
            let usable = std::fs::metadata(p).is_ok_and(|m| m.len() > 1024);
            if !usable {
                tracing::warn!(path = %p.display(), "音频分片无有效数据，按纯视频封装");
                let _ = std::fs::remove_file(p);
            }
            usable
        });
        let dest = part_dest(job, raw.part_no);
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let fps = segment_fps(
            raw.stat.frames,
            raw.stat.wall_span_secs(),
            raw.stat.rtp_first,
            raw.stat.rtp_last,
        );
        mux_part(job, &raw.path, audio_path.as_ref(), &dest, fps)?;
        // 分片已经封成 mp4 并交给 engine，裸流/临时 Ogg 再留着只会在 sta 里
        // 越堆越多（用户看到的“p1..pN.h264 不删”）。成品校验通过后立刻删。
        let _ = std::fs::remove_file(&raw.path);
        if let Some(a) = &audio_path {
            let _ = std::fs::remove_file(a);
        }
        let sealed = PartSealed {
            run_id: 0,
            part_no: raw.part_no,
            media_path: dest.clone(),
            index_path: dest.with_extension("idx"),
            started_ms: raw.started_ms,
            ended_ms: raw.ended_ms,
            bytes: raw
                .bytes
                .max(std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)),
            duration_ms: u64::try_from(raw.ended_ms.saturating_sub(raw.started_ms)).unwrap_or(0),
            container: "mp4".to_string(),
            split_reason: raw.split_reason,
        };
        if final_seal && i + 1 == total {
            hook(&PartBoundary::final_seal(sealed));
        } else {
            let next_start = raw.ended_ms.saturating_add(1);
            hook(&PartBoundary::rotate(
                sealed,
                part_ref(job, raw.part_no.saturating_add(1), next_start),
            ));
        }
        done = done.saturating_add(1);
    }
    Ok(done)
}

// ─────────────────────────── 第四段：主循环 ───────────────────────────

/// 跑一次完整的 Agora 录制。
///
/// 返回的 [`AgoraResult`] 里 `parts` 是裸流分片、`output` 是封装好的成品。
///
/// # Errors
///
/// 返回 `(code, message)`，`code` 与其它录制路径同形（`agora.*` 前缀）。
#[allow(clippy::too_many_lines)]
/// 首轮 `on_add_*` 收集结果（真实 SSRC 只在网关下行报文里）。
#[derive(Debug, Default)]
struct InitialAdds {
    audio: Option<(StreamId, u32)>,
    video: Option<(StreamId, u32)>,
    cname: Option<String>,
}

/// 一轮连接的结束方式（`record` 的外层重进房循环用它区分）。
#[derive(Debug, Clone, Copy)]
enum RoundEnd {
    /// 用户停止 / 取消。
    Stop,
    /// 换轨或静默未恢复，需要重连并续 part。
    Rejoin,
}

/// join 成功后、应用 answer 前，先等网关下发 `on_add_*` 拿到真实 SSRC。
///
/// webrtc-rs（rtc 0.21）只按 SDP 的 `a=ssrc` 把入站 RTP 绑定到 receiver
/// track（`endpoint.rs::find_track_id`），没有浏览器那套 MID 分发；而 SSRC
/// 只有 `on_add_*` 里才有。answer 不带 `a=ssrc` 时 RTP 全部被
/// `drop rtp packet ssrc = N` 丢掉，表现为「传输层有字节、零轨、零报错」。
async fn collect_initial_adds<W>(
    ws: &mut W,
    host_uid: Option<u64>,
    cancel: &CancelFlag,
) -> Result<InitialAdds, DriveError>
where
    W: NextText + Unpin + Send,
{
    let mut adds = InitialAdds::default();
    // 频道名推不出主播 uid、或主播换 uid 时，严格过滤会一路都收不到。
    // 这里保留第一路候选，首轮结束时若主播匹配为空就回落（对齐 Go 的
    // `hostUID == 0` 分支：频道名非数字时只收第一路音视频）。
    let mut first_video: Option<(StreamId, u32)> = None;
    let mut first_audio: Option<(StreamId, u32)> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut grace: Option<tokio::time::Instant> = None;
    loop {
        if cancel.is_cancelled() {
            return Ok(finish_initial_adds(
                adds,
                first_video,
                first_audio,
                host_uid,
            ));
        }
        let now = tokio::time::Instant::now();
        if now >= grace.unwrap_or(deadline) {
            return Ok(finish_initial_adds(
                adds,
                first_video,
                first_audio,
                host_uid,
            ));
        }
        let text = match tokio::time::timeout_at(deadline, ws.next_text()).await {
            Err(_) => {
                return Ok(finish_initial_adds(
                    adds,
                    first_video,
                    first_audio,
                    host_uid,
                ));
            }
            Ok(Err(e)) => {
                return Err(("agora.ws".to_string(), format!("WS 读失败：{e}")));
            }
            Ok(Ok(None)) => {
                return Err(("agora.ws".to_string(), "edge 主动关闭连接".to_string()));
            }
            Ok(Ok(Some(text))) => text,
        };
        tracing::debug!(msg = %&text[..text.len().min(200)], "首轮 on_add 入站报文");
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        tracing::info!(
            ty = %v.get("_type").and_then(|t| t.as_str()).unwrap_or("?"),
            uid = ?v.get("_message").and_then(|m| m.get("uid")),
            uint_id = ?v.get("_message").and_then(|m| m.get("uint_id")),
            ssrc = ?v.get("_message").and_then(|m| m.get("ssrcId")),
            "首轮入站报文（诊断）"
        );
        if adds.cname.is_none() {
            adds.cname = v
                .get("_message")
                .and_then(|m| m.get("cname"))
                .and_then(|c| c.as_str())
                .map(str::to_string);
        }
        let num = |v: Option<&serde_json::Value>| -> Option<u64> {
            let v = v?;
            // 网关可能把整数序列化成 123.0（serde 记为 f64），as_u64 会返回
            // None，导致 uid/stream_id 变 0。Go 用 float64 断言不受影响。
            v.as_u64()
                .or_else(|| {
                    v.as_f64()
                        .filter(|f| *f >= 0.0 && f.fract() == 0.0)
                        .map(|f| f as u64)
                })
                .or_else(|| v.as_str()?.trim().parse().ok())
        };
        // Swag 的 `uid` 是字符串，数字身份在 `uint_id`；订阅必须用数字 id，
        // 否则网关收到 stream_id=0 不会推流。
        let uid_v = num(v.get("_message").and_then(|m| m.get("uid")))
            .or_else(|| num(v.get("_message").and_then(|m| m.get("uint_id"))))
            .unwrap_or(0);
        let is_host = host_uid.is_none_or(|want| uid_v == want);
        let ssrc = num(v.get("_message").and_then(|m| m.get("ssrcId")))
            .or_else(|| num(v.get("_message").and_then(|m| m.get("ssrc_id"))))
            .unwrap_or(0) as u32;
        // 订阅 id 的优先级与 `parse_signal` 一致：
        // `stream_id`（显式） → `uid` 字符串（Swag 的 UUID） → `uid` 数字
        // （密语 474 原生端：网关直接给 `uid:661151866`） → 0（udp 空串兜底）。
        let stream_id = num(v.get("_message").and_then(|m| m.get("stream_id")))
            .map(StreamId::Num)
            .or_else(|| {
                v.get("_message")
                    .and_then(|m| m.get("uid"))
                    .and_then(|u| u.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(StreamId::from_raw)
            })
            .or_else(|| num(v.get("_message").and_then(|m| m.get("uid"))).map(StreamId::Num))
            .unwrap_or(StreamId::Num(0));
        let ty = v.get("_type").and_then(|t| t.as_str());
        // 不再要求 ssrc != 0：Go 在 on_add 不带 ssrcId 时照样订阅（ssrcId 写 null），
        // SFU 会按 stream_id 绑定；丢掉这类 on_add 正是「有直播流却一直没视频」。
        if ty == Some("on_add_video_stream") {
            tracing::info!(
                uid = uid_v,
                ?stream_id,
                ssrc,
                raw = %text.chars().take(300).collect::<String>(),
                "首轮视频 on_add"
            );
            // 只认第一路（Go 的 videoOwned，`pionrec.go:672-710`）：
            // 大小流会连发多个 on_add，后到的是重复轨，不能覆盖首路。
            if is_host {
                adds.video.get_or_insert((stream_id, ssrc));
                grace = Some(tokio::time::Instant::now() + Duration::from_millis(300));
            } else {
                first_video.get_or_insert((stream_id, ssrc));
            }
        } else if ty == Some("on_add_audio_stream") {
            tracing::info!(uid = uid_v, ?stream_id, ssrc, "首轮音频 on_add");
            if is_host {
                adds.audio.get_or_insert((stream_id, ssrc));
            } else {
                first_audio.get_or_insert((stream_id, ssrc));
            }
        }
        if adds.video.is_some() && adds.audio.is_some() {
            return Ok(adds);
        }
    }
}

/// 首轮结束：主播 uid 一路都没匹配上时回落第一路候选。
///
/// 449 半糖的频道号通常等于主播 Agora uid，但主播重推流后 uid 可能变化；
/// 若仍按频道号过滤，`on_add` 会被全部丢弃，表现就是「进房成功但 15 秒
/// 没有视频帧」、staging 里 h264/ogg 都是 0/几十字节。
fn finish_initial_adds(
    mut adds: InitialAdds,
    first_video: Option<(StreamId, u32)>,
    first_audio: Option<(StreamId, u32)>,
    host_uid: Option<u64>,
) -> InitialAdds {
    if adds.video.is_none() {
        if let Some((stream_id, ssrc)) = first_video {
            tracing::warn!(
                host_uid = ?host_uid,
                ?stream_id,
                ssrc,
                "首轮未匹配主播 uid，回落第一路视频"
            );
            adds.video = Some((stream_id, ssrc));
        } else {
            tracing::warn!(host_uid = ?host_uid, "首轮没有收到任何视频 on_add");
        }
    }
    if adds.audio.is_none() {
        if let Some((stream_id, ssrc)) = first_audio {
            tracing::warn!(
                host_uid = ?host_uid,
                ?stream_id,
                ssrc,
                "首轮未匹配主播 uid，回落第一路音频"
            );
            adds.audio = Some((stream_id, ssrc));
        }
    }
    adds
}

/// edge WebSocket 连接类型。
type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 一条已建立、已订阅的 Agora 长连接。
///
/// 把它从主循环里抽出来是为了**双连接热备**：Swag(475) 每次续期都会换一枚新的
/// 匿名 uid，旧连接上的 token 无法原地续；只能在新连接建好、收到首个关键帧后
/// 瞬时切换。旧连接在切换前一直正常收流，录制空档为零。
struct LiveSession {
    ws: WsStream,
    pc: Arc<dyn PeerConnection>,
    pkt_tx: tokio::sync::mpsc::Sender<(bool, RtpPacket)>,
    pkt_rx: tokio::sync::mpsc::Receiver<(bool, RtpPacket)>,
    track_rx: tokio::sync::mpsc::Receiver<Arc<dyn TrackRemote>>,
    ended_tx: tokio::sync::mpsc::Sender<(bool, u32)>,
    ended_rx: tokio::sync::mpsc::Receiver<(bool, u32)>,
    /// AP 分配的 join uid（换 ticket 要用）。
    join_uid: u64,
    /// 本连接建立时使用的 token（区分「已刷新的新 token」与「已过期 token」）。
    conn_token: String,
    /// 本轮 join 时 AP 返回的 edge 列表（换 ticket 的 `edges_services`）。
    edges: Vec<(String, u16)>,
    /// 当前正在写的主播视频/音频 ssrc。
    current_video_ssrc: Option<u32>,
    current_audio_ssrc: Option<u32>,
    video_track: Option<Arc<dyn TrackRemote>>,
    media_ssrc: u32,
    last_video_stream: Option<StreamId>,
    /// 频道名推出的主播 uid（on_add 过滤用）。
    host_uid: Option<u64>,
}

/// 建好的热备连接 + 切换点前缓冲的视频包（含首个 IDR 及其参数集）。
struct WarmSession {
    sess: LiveSession,
    buffered: Vec<(bool, RtpPacket)>,
}

/// 由取流计划推导 uid 表达方式（数字优先，被拒后回落字符串）。
///
/// **纯数字 uid 必须走数字身份，即使平台把它标成 `string_uid`**：
/// 密语(474) 的 `encrypt_ext.uid = "457275987"` 被适配器标为字符串，走
/// `UidMode::Text` 后 AP 会把它映射成一个随机内部 uid（选路响应里能直接看到
/// 随机数），网关随后下发的 `on_add_*` 只有 `uid:"" + uint_id` 兼容格式，
/// 订阅只回 keepalive、永远收不到 RTP。Web SDK 实测同一 token 用数字
/// `457275987` join：AP 返回 `uid=457275987`，`on_add_video_stream.uid` 直接是
/// 数字 `661151866`，订阅后立刻来流。所以纯数字一律先按数字试。
fn uid_modes_for(plan: &SessionPlan) -> Vec<UidMode> {
    uid_modes_from(plan.uid, &plan.uid_str, plan.string_uid)
}

/// [`uid_modes_for`] 的纯逻辑本体（便于单测）。
fn uid_modes_from(uid: u64, uid_str: &str, string_uid: bool) -> Vec<UidMode> {
    let uid_text = uid_str.trim().to_string();
    if !uid_text.is_empty() {
        if let Ok(n) = uid_text.parse::<u64>() {
            // 纯数字：数字身份优先，字符串身份只作为 join 被拒后的回退。
            return vec![
                UidMode::Numeric(u32::try_from(n).unwrap_or(0)),
                UidMode::Text(uid_text),
            ];
        }
    }
    if string_uid {
        let raw = if uid_text.is_empty() {
            uid.to_string()
        } else {
            uid_text
        };
        vec![UidMode::Text(raw)]
    } else if !uid_text.is_empty() {
        vec![UidMode::Text(uid_text)]
    } else {
        vec![UidMode::Numeric(u32::try_from(uid).unwrap_or(0))]
    }
}

/// AP 选路 → 连 edge → join_v3 → 首轮 on_add → answer → 订阅。
///
/// 返回一条已经可以收包的长连接。首帧判活不在这里做：初始连接由主循环判，
/// 热备连接由 [`warm_pump`] 判。
async fn establish_session(
    plan: &SessionPlan,
    uid: UidMode,
    session_sid: &str,
    http: &Arc<dyn HttpClient>,
    cancel: &CancelFlag,
) -> Result<LiveSession, DriveError> {
    let (ap, ap_detail_502) = select_ap(
        http.as_ref(),
        &plan.app_id,
        &plan.channel,
        &plan.token,
        &uid,
        session_sid,
    )
    .await
    .map_err(|e| (e.code().to_string(), e.to_string()))?;
    tracing::info!(
        edges = ?ap.edges,
        uid = ap.uid,
        hint = ?ap_detail_502,
        "AP 选路完成"
    );
    // 诊断：平台 token 里的身份与最终 join 使用的 uid 表达，和发布者的
    // uid/uint_id 对照，判断是否「用发布者身份进房」导致 SFU 不下发媒体。
    tracing::info!(
        plan_uid = plan.uid,
        plan_uid_str = %plan.uid_str,
        string_uid = plan.string_uid,
        join_mode = ?uid,
        channel = %plan.channel,
        "Agora 身份（诊断）"
    );
    let join_uid = ap.uid;
    let edges = ap.edges.clone();

    // 先建本地 offerer：join_v3 里的 ortc 必须是它的真实 ICE 凭据与 DTLS 指纹。
    let (track_tx, track_rx) = tokio::sync::mpsc::channel(TRACK_EVENT_CAP);
    let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hub = Arc::new(TrackHub {
        tx: track_tx,
        connected: Arc::clone(&connected),
    });
    let (pc, offer_sdp) = build_offerer(hub).await?;
    let (ufrag, pwd) = local_ice_credentials(&offer_sdp).ok_or_else(|| {
        (
            "agora.sdp".to_string(),
            "本地 offer 缺 a=ice-ufrag/a=ice-pwd".to_string(),
        )
    })?;
    let (algo, fingerprint) = local_dtls_fingerprint(&offer_sdp).ok_or_else(|| {
        (
            "agora.sdp".to_string(),
            "本地 offer 缺 a=fingerprint".to_string(),
        )
    })?;
    let local_ortc_json = local_ortc(&ufrag, &pwd, &fingerprint, &algo)
        .map_err(|e| (e.code().to_string(), e.to_string()))?;

    let conn_token = plan.token.clone();
    let (mut ws, server_ortc_json) = connect_and_join(
        plan,
        &ap,
        ap_detail_502.as_ref(),
        &uid,
        cancel,
        &local_ortc_json,
    )
    .await
    .map_err(|e| (e.code().to_string(), e.to_string()))?;
    let server = parse_server_ortc(&server_ortc_json)?;
    // 先收首轮 on_add_*：answer 里要带真实 SSRC，否则 webrtc-rs 无法把 RTP
    // 绑到 receiver track（见 collect_initial_adds 注释）。
    let host_uid = host_uid_from_channel(&plan.channel);
    let adds = collect_initial_adds(&mut ws, host_uid, cancel).await?;
    tracing::debug!(
        local_ufrag = %ufrag,
        remote_ufrag = %server.ufrag,
        video_ssrc = ?adds.video.as_ref().map(|(_, s)| *s),
        audio_ssrc = ?adds.audio.as_ref().map(|(_, s)| *s),
        cname = ?adds.cname,
        "ICE 凭据与首轮 SSRC"
    );
    apply_remote_answer(
        &pc,
        &server,
        &offer_sdp,
        adds.audio.as_ref().map(|(_, s)| *s).filter(|s| *s != 0),
        adds.video.as_ref().map(|(_, s)| *s).filter(|s| *s != 0),
        adds.cname.as_deref().unwrap_or(""),
    )
    .await?;

    // 网关在 ICE/DTLS 建立前会静默丢弃 subscribe（无 `_result`），等 PC 进入
    // Connected 再订阅。最多等 3 秒，超时也继续（后续静默重订阅会再补）。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !connected.load(std::sync::atomic::Ordering::Relaxed)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tracing::debug!(
        connected = connected.load(std::sync::atomic::Ordering::Relaxed),
        "订阅前等待媒体通道"
    );

    let (pkt_tx, pkt_rx) = tokio::sync::mpsc::channel(PKT_CAP);
    let (ended_tx, ended_rx) = tokio::sync::mpsc::channel(1);
    let current_video_ssrc = adds.video.as_ref().map(|(_, s)| *s).filter(|s| *s != 0);
    let current_audio_ssrc = adds.audio.as_ref().map(|(_, s)| *s).filter(|s| *s != 0);
    let mut last_video_stream = None;
    // 首轮 on_add 已被 collect_initial_adds 消费，这里直接补发订阅。
    // 每连接一次：把默认视频档位钉死在高流，避免网关按带宽自适应降档。
    let default_stream = default_video_stream_json(crate::signal::STREAM_TYPE_HIGH);
    tracing::debug!(payload = %default_stream, "发送 default_video_stream（锁高流）");
    send_text(&mut ws, &default_stream)
        .await
        .map_err(|e| ("agora.ws".to_string(), format!("WS 发送失败：{e}")))?;
    if let Some((stream_id, ssrc)) = adds.video.clone() {
        let sub = SubscribeRequest::video(stream_id.clone(), u64::from(ssrc)).to_json();
        tracing::debug!(payload = %sub, "发送视频订阅");
        send_text(&mut ws, &sub)
            .await
            .map_err(|e| ("agora.ws".to_string(), format!("WS 发送失败：{e}")))?;
        send_video_lock(&mut ws, &stream_id)
            .await
            .map_err(|e| ("agora.ws".to_string(), format!("WS 发送失败：{e}")))?;
        // 密语类频道是字符串身份，发布者 on_add 的 uid 为空串、身份只在 uint_id。
        // 参考实现 Pion 在 uid 为空时发的是 `stream_id: 0`；Web SDK 直接订阅
        // `e.uid`（也就是空串）。两种表达都补发一次，让网关按能匹配的那条走：
        // 之前的「字符串化 uint_id」已被网关明确回 2021，不再发送。
        if let StreamId::Num(n) = &stream_id {
            if *n != 0 {
                for alt in [StreamId::Num(0), StreamId::Text(String::new())] {
                    let sub = SubscribeRequest::video(alt.clone(), u64::from(ssrc)).to_json();
                    tracing::debug!(payload = %sub, "发送视频订阅（空 uid 兜底）");
                    send_text(&mut ws, &sub)
                        .await
                        .map_err(|e| ("agora.ws".to_string(), format!("WS 发送失败：{e}")))?;
                    send_video_lock(&mut ws, &alt)
                        .await
                        .map_err(|e| ("agora.ws".to_string(), format!("WS 发送失败：{e}")))?;
                }
            }
        }
        last_video_stream = Some(stream_id);
    }
    if let Some((stream_id, ssrc)) = adds.audio.clone() {
        let sub = SubscribeRequest::audio(stream_id.clone(), u64::from(ssrc)).to_json();
        tracing::debug!(payload = %sub, "发送音频订阅");
        send_text(&mut ws, &sub)
            .await
            .map_err(|e| ("agora.ws".to_string(), format!("WS 发送失败：{e}")))?;
        if let StreamId::Num(n) = &stream_id {
            if *n != 0 {
                for alt in [StreamId::Num(0), StreamId::Text(String::new())] {
                    let sub = SubscribeRequest::audio(alt, u64::from(ssrc)).to_json();
                    tracing::debug!(payload = %sub, "发送音频订阅（空 uid 兜底）");
                    send_text(&mut ws, &sub)
                        .await
                        .map_err(|e| ("agora.ws".to_string(), format!("WS 发送失败：{e}")))?;
                }
            }
        }
    }

    Ok(LiveSession {
        ws,
        pc,
        pkt_tx,
        pkt_rx,
        track_rx,
        ended_tx,
        ended_rx,
        join_uid,
        conn_token,
        edges,
        current_video_ssrc,
        current_audio_ssrc,
        video_track: None,
        media_ssrc: 0,
        last_video_stream,
        host_uid,
    })
}

/// 热备窗口（秒）：从平台换新身份到旧 token 到期之间，必须在这个窗口内建好
/// 第二条连接并收到关键帧；超时就走原来的「到期后重进房」兜底。
pub const HOT_STANDBY_SECS: u64 = 25;

/// 用新身份并行建第二条连接，直到拿到首个关键帧。
async fn warm_connection(
    plan: SessionPlan,
    uid_modes: Vec<UidMode>,
    session_sid: String,
    http: Arc<dyn HttpClient>,
    cancel: CancelFlag,
    deadline: tokio::time::Instant,
) -> Result<WarmSession, DriveError> {
    let mut last_err: Option<DriveError> = None;
    loop {
        for mode in &uid_modes {
            if cancel.is_cancelled() {
                return Err(("agora.cancel".to_string(), "用户取消录制".to_string()));
            }
            match establish_session(&plan, mode.clone(), &session_sid, &http, &cancel).await {
                Ok(sess) => return warm_pump(sess, &cancel, deadline).await,
                Err(e) => {
                    tracing::debug!(code = %e.0, context = %e.1, "热备连接建立失败，重试");
                    last_err = Some(e);
                }
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(last_err.unwrap_or_else(|| {
                (
                    "agora.warm_timeout".to_string(),
                    "热备连接在窗口内未建立".to_string(),
                )
            }));
        }
        tokio::time::sleep(Duration::from_millis(800).min(deadline.saturating_duration_since(now)))
            .await;
    }
}

/// 热备预热：拉起轨道轮询，缓冲视频包，等到首个关键帧后连同连接一起交回主循环。
async fn warm_pump(
    mut sess: LiveSession,
    cancel: &CancelFlag,
    deadline: tokio::time::Instant,
) -> Result<WarmSession, DriveError> {
    // 首个 IDR 之前的视频包也先留着：解包器要看到参数集（SPS/PPS）才能写出
    // 完整片头；解包器会在 IDR 前丢弃 P 帧，所以多缓冲一小段没有副作用。
    let mut buffered: Vec<(bool, RtpPacket)> = Vec::new();
    let mut pli_at = tokio::time::Instant::now();
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(("agora.cancel".to_string(), "用户取消录制".to_string()));
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err((
                    "agora.warm_timeout".to_string(),
                    format!("热备连接 {HOT_STANDBY_SECS} 秒内没有收到关键帧"),
                ));
            }
            t = sess.track_rx.recv() => {
                if let Some(track) = t {
                    let is_video = matches!(track.kind().await, RtpCodecKind::Video);
                    let ssrcs = track.ssrcs().await;
                    tracing::info!(is_video, ssrcs = ?ssrcs, "热备连接收到远端轨道");
                    if is_video && sess.video_track.is_none() {
                        sess.media_ssrc = ssrcs.first().copied().unwrap_or(0);
                        sess.video_track = Some(track.clone());
                        if sess.media_ssrc != 0 {
                            let pli = PictureLossIndication {
                                sender_ssrc: 0,
                                media_ssrc: sess.media_ssrc,
                            };
                            let _ = track.write_rtcp(vec![Box::new(pli)]).await;
                        }
                    }
                    spawn_poller(track, is_video, sess.pkt_tx.clone(), sess.ended_tx.clone());
                }
            }
            text = sess.ws.next_text() => {
                match text {
                    Ok(Some(t)) => warm_handle_signal(&mut sess, &t).await,
                    Ok(None) => {
                        return Err(("agora.ws".to_string(), "热备连接被 edge 关闭".to_string()));
                    }
                    Err(e) => {
                        return Err(("agora.ws".to_string(), format!("热备连接读失败：{e}")));
                    }
                }
            }
            p = sess.pkt_rx.recv() => {
                match p {
                    Some((true, pkt)) => {
                        if sess.current_video_ssrc.is_some()
                            && sess.current_video_ssrc != Some(pkt.ssrc)
                        {
                            continue;
                        }
                        let idr = contains_idr(&pkt.payload);
                        buffered.push((true, pkt));
                        if buffered.len() > 4000 {
                            // 预热拖太久时只保留最近一段，避免无限占内存。
                            buffered.drain(..1000);
                        }
                        if idr {
                            tracing::info!(buffered = buffered.len(), "热备连接已收到关键帧，准备无感切换");
                            return Ok(WarmSession { sess, buffered });
                        }
                    }
                    // 切换点之前的音频直接丢弃：切换后按 RTP 时间戳精确接续。
                    Some((false, _)) => {}
                    None => {
                        return Err(("agora.ws".to_string(), "热备连接收流通道关闭".to_string()));
                    }
                }
            }
            e = sess.ended_rx.recv() => {
                if let Some((true, ssrc)) = e {
                    if sess.current_video_ssrc == Some(ssrc) {
                        return Err(("agora.warm_track".to_string(), "热备连接视频轨结束".to_string()));
                    }
                }
            }
            () = async move { tokio::time::sleep_until(pli_at).await } => {
                pli_at = tokio::time::Instant::now() + Duration::from_millis(500);
                if sess.media_ssrc != 0 {
                    if let Some(track) = sess.video_track.as_ref() {
                        let pli = PictureLossIndication {
                            sender_ssrc: 0,
                            media_ssrc: sess.media_ssrc,
                        };
                        let _ = track.write_rtcp(vec![Box::new(pli)]).await;
                    }
                }
            }
        }
    }
}

/// 热备连接上后续的 `on_add_*`：补发订阅（与主循环同一套过滤规则）。
async fn warm_handle_signal(sess: &mut LiveSession, text: &str) {
    match parse_signal(text) {
        SignalEvent::AddVideo {
            uid,
            stream_id,
            ssrc_id,
        } => {
            if let Some(want) = sess.host_uid {
                if uid != want && sess.current_video_ssrc.is_some() {
                    return;
                }
            }
            let ssrc32 = u32::try_from(ssrc_id).unwrap_or(0);
            if ssrc32 != 0 && sess.current_video_ssrc == Some(ssrc32) {
                return;
            }
            let _ = send_text(
                &mut sess.ws,
                &SubscribeRequest::video(stream_id.clone(), ssrc_id).to_json(),
            )
            .await;
            let _ = send_video_lock(&mut sess.ws, &stream_id).await;
            sess.last_video_stream = Some(stream_id);
            if ssrc32 != 0 && sess.current_video_ssrc.is_none() {
                sess.current_video_ssrc = Some(ssrc32);
            }
        }
        SignalEvent::AddAudio {
            uid,
            stream_id,
            ssrc_id,
        } => {
            if let Some(want) = sess.host_uid {
                if uid != want && sess.current_audio_ssrc.is_some() {
                    return;
                }
            }
            let ssrc32 = u32::try_from(ssrc_id).unwrap_or(0);
            if ssrc32 != 0 && sess.current_audio_ssrc == Some(ssrc32) {
                return;
            }
            let _ = send_text(
                &mut sess.ws,
                &SubscribeRequest::audio(stream_id, ssrc_id).to_json(),
            )
            .await;
            if ssrc32 != 0 && sess.current_audio_ssrc.is_none() {
                sess.current_audio_ssrc = Some(ssrc32);
            }
        }
        _ => {}
    }
}

pub async fn record(job: AgoraJob) -> Result<AgoraResult, DriveError> {
    tokio::fs::create_dir_all(&job.work_dir)
        .await
        .map_err(|e| ("agora.io".to_string(), format!("创建工作目录失败：{e}")))?;
    // Swag(475) 的 uid 可能是 UUID，密语(474) 则把数字 uid 按字符串签名。
    // 对齐 Go（`pionrec.go:327-347`）：数字 uid 先走数字路径，join 被判身份
    // 不匹配（error_code=14）再回退字符串；`string_uid` 直接走字符串。
    let uid_attempts = uid_modes_for(&job.plan);
    let mut uid_i = 0usize;
    let mut uid = uid_attempts[0].clone();

    // 落盘器跨「重进房」复用：换轨时只换连接，已经写出的 part 序号与音轨
    // 序列必须继续，否则同一场直播会被拆成多个 run，归档也拼不回去。
    let start_secs = vigilrec_config::obs::now_wall_ms() as i64 / 1000;
    let mut video = VideoSink::new(
        job.work_dir.clone(),
        job.host.clone(),
        start_secs,
        job.limits(),
    );
    // 首片已在 `VideoSink::new` 里打开；这里补挂进度镜像并立即公布一次，
    // 否则首片要等到第一次切片后面板才有字节数（不切片就永远是 0）。
    video.progress_path = job.progress_path.clone();
    if let Some(cur) = video.cur.clone() {
        video.publish_progress(&cur);
    }
    let mut audio = AudioSink::new(job.work_dir.clone(), job.host.clone(), start_secs);
    let mut rejoin_count = 0u32;

    // 平台 token 会在 `will_expire` 时换成新签发的一枚；后续重连都用最新的。
    let mut plan = job.plan.clone();
    // AP 的 `sid` 必须整场复用：换 ticket 的请求要落在同一个客户端会话上，
    // 每次随机会让 AP 认成新客户端，拿不回 ticket。
    let session_sid = rand_hex(16);
    // 续期用：`(新 token, AP ticket)`。ticket 在后台拉，不阻塞收流。
    let (ticket_tx, mut ticket_rx) =
        tokio::sync::mpsc::channel::<(String, Result<String, String>)>(1);
    let mut ticket_inflight = false;
    // 最近一次 `renew_token` 的 `_id`：网关的响应只回 `_id`，靠它确认续期
    // 是否被接受（被拒时通常带 `error_code`/`_result`，必须打出来才知道）。
    let mut renew_id: Option<String> = None;
    // 刷新节流跨「重进房」轮次保留：拿到的 token 若仍被立刻提醒，不能 1 秒一轮。
    let (refresh_tx, mut refresh_rx) = tokio::sync::mpsc::channel::<Result<SessionPlan, String>>(1);
    let mut refresh_inflight = false;
    let mut last_refresh_at: Option<tokio::time::Instant> = None;
    // 双连接热备：平台换新身份后并行建第二条连接，收到关键帧再瞬时切换。
    let mut warm_inflight = false;
    let mut warm_task: Option<tokio::task::JoinHandle<()>> = None;
    let (warm_tx, mut warm_rx) = tokio::sync::mpsc::channel::<Result<WarmSession, DriveError>>(1);
    let outcome: Result<(), DriveError> = loop {
        let attempt: Result<(), DriveError> = 'rejoin: loop {
            // ── 建连（AP 选路 → join_v3 → 首轮 on_add → answer → 订阅）──
            let mut sess =
                match establish_session(&plan, uid.clone(), &session_sid, &job.http, &job.cancel)
                    .await
                {
                    Ok(s) => s,
                    Err(e) => {
                        if is_transient_connect(&e.0) && !job.cancel.is_cancelled() {
                            rejoin_count = rejoin_count.saturating_add(1);
                            if rejoin_count > MAX_REJOIN {
                                break 'rejoin Err(e);
                            }
                            tracing::warn!(
                                attempt = rejoin_count,
                                code = %e.0,
                                context = %e.1,
                                "建连暂时失败，稍后重试"
                            );
                            tokio::time::sleep(Duration::from_millis(800)).await;
                            continue 'rejoin;
                        }
                        break 'rejoin Err(e);
                    }
                };

            // 当前连接正在写的轨（按 ssrc 归属）。Go 用 `videoOwned/audioOwned`
            // 保证同一场只写第一路，再用 hostSSRCs 判断换轨；这里两者合一：
            // 不属于当前 ssrc 的包一律丢弃，收到新的主播 ssrc 先订阅再判定。
            let mut current_video_ssrc = sess.current_video_ssrc;
            let mut current_audio_ssrc = sess.current_audio_ssrc;
            let mut video_ended = false;
            let mut audio_ended = false;
            // 新视频/音频 ssrc 到达后等 3 秒再判定（`pionrec.go:685-706`）。
            let mut video_change_at: Option<tokio::time::Instant> = None;
            let mut audio_change_at: Option<tokio::time::Instant> = None;
            let mut video_track: Option<Arc<dyn TrackRemote>> = sess.video_track.clone();
            let mut media_ssrc: u32 = sess.media_ssrc;
            // establish 里已经发出首轮订阅；outbox 只留给后续要补发的报文。
            let mut outbox: std::collections::VecDeque<String> = std::collections::VecDeque::new();
            let mut last_video_stream: Option<StreamId> = sess.last_video_stream.clone();
            let mut last_signal_at = tokio::time::Instant::now();
            let mut read_deadline_at = signal_read_deadline(last_signal_at);

            let mut ping_at = tokio::time::Instant::now() + Duration::from_secs(PING_INTERVAL_SECS);
            let mut pli_at = tokio::time::Instant::now() + Duration::from_secs(PLI_INTERVAL_SECS);
            let mut check_at = tokio::time::Instant::now();
            let mut resub_count = 0u32;
            let mut first_frame_deadline =
                tokio::time::Instant::now() + Duration::from_secs(FIRST_FRAME_TIMEOUT_SECS);
            let mut publisher_deadline =
                tokio::time::Instant::now() + Duration::from_secs(NO_PUBLISHER_TIMEOUT_SECS);
            let mut started = false;
            // 热备切换后若音频超前墙钟，跳过若干个包把漂移夹回 ±30ms。
            let mut skip_audio_packets = 0u32;
            // 提前续期：旧连接还在正常收流时就并行准备下一条连接（热备），
            // 拿到新身份后不必等 `will_expire` 再动手。
            let mut early_refresh_at: Option<tokio::time::Instant> =
                Some(tokio::time::Instant::now() + Duration::from_secs(EARLY_REFRESH_SECS));
            // 本轮是否已成功发出 renew_token（网关的 will_expire 可能晚于续期到达）。
            let mut renewed_ok = false;

            /// 触发一次平台 token 刷新（后台跑，不阻塞收流）。
            macro_rules! trigger_refresh {
                ($reason:expr) => {{
                    if renewed_ok {
                        tracing::debug!("本轮续期已完成，忽略重复的刷新提醒");
                        continue;
                    }
                    let cooled = last_refresh_at
                        .map(|t| t.elapsed() >= Duration::from_secs(15))
                        .unwrap_or(true);
                    if refresh_inflight || !cooled {
                        continue;
                    }
                    match job.token_refresh.clone() {
                        Some(refresh) => {
                            refresh_inflight = true;
                            let tx = refresh_tx.clone();
                            vigilrec_task::TaskSet::process_global().spawn(
                                "agora-token-refresh",
                                async move {
                                    let _ = tx.send(refresh().await).await;
                                },
                            );
                            tracing::info!(reason = $reason, "token 即将过期，正在向平台刷新");
                        }
                        None => {
                            tracing::debug!("token 即将过期，但未挂刷新钩子");
                            continue;
                        }
                    }
                }};
            }

            let round: Result<RoundEnd, DriveError> = loop {
                let mut send_failed: Option<DriveError> = None;
                while let Some(msg) = outbox.pop_front() {
                    tracing::debug!(msg = %msg, "发送信令报文");
                    if let Err(e) = send_text(&mut sess.ws, &msg).await {
                        // 发不出去说明 WS 已断，继续跑只会让心跳与订阅全部丢失。
                        send_failed = Some(("agora.ws".to_string(), format!("WS 发送失败：{e}")));
                        break;
                    }
                }
                if let Some((code, msg)) = send_failed {
                    // WS 已断，心跳与订阅都发不出去；按重进房恢复，part 继续。
                    tracing::warn!(code = %code, context = %msg, "WS 发送失败，重新进房续录");
                    break Ok(RoundEnd::Rejoin);
                }
                enum Ev {
                    Text(Result<Option<String>, NetError>),
                    Packet(Option<(bool, RtpPacket)>),
                    Track(Option<Arc<dyn TrackRemote>>),
                    Ended(Option<(bool, u32)>),
                    Refresh(Option<Result<SessionPlan, String>>),
                    Ticket(Option<(String, Result<String, String>)>),
                    Warm(Option<Box<Result<WarmSession, DriveError>>>),
                    EarlyRefresh,
                    Tick,
                    Cancel,
                }
                let ev = tokio::select! {
                    biased;
                    () = job.cancel.cancelled() => Ev::Cancel,
                    r = sess.ws.next_text() => Ev::Text(r),
                    p = sess.pkt_rx.recv() => Ev::Packet(p),
                    t = sess.track_rx.recv() => Ev::Track(t),
                    e = sess.ended_rx.recv() => Ev::Ended(e),
                    r = refresh_rx.recv() => Ev::Refresh(r),
                    t = ticket_rx.recv() => Ev::Ticket(t),
                    w = warm_rx.recv() => Ev::Warm(w.map(Box::new)),
                    () = async move {
                        match early_refresh_at {
                            Some(t) => tokio::time::sleep_until(t).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => Ev::EarlyRefresh,
                    () = tokio::time::sleep_until(next_wake(
                        ping_at,
                        pli_at,
                        check_at,
                        read_deadline_at,
                    )) => Ev::Tick,
                };

                match ev {
                    Ev::Cancel => break Ok(RoundEnd::Stop),
                    Ev::Text(Err(e)) => {
                        // WS 断开是上游常态（edge 轮换、链路抖动、主播重推流都会
                        // 触发，典型报文是 TLS unexpected-eof）。按重进房续录，
                        // 不把整场判失败；恢复不了由外层 MAX_REJOIN 兜底。
                        tracing::warn!(error = %e, "WS 读失败，重新进房续录");
                        break Ok(RoundEnd::Rejoin);
                    }
                    Ev::Text(Ok(None)) => {
                        tracing::warn!("edge 主动关闭连接，重新进房续录");
                        break Ok(RoundEnd::Rejoin);
                    }
                    Ev::Text(Ok(Some(text))) => {
                        tracing::debug!(msg = %&text[..text.len().min(200)], "信令入站报文");
                        if let Some(rid) = renew_id.as_deref() {
                            if text.contains(rid) {
                                tracing::info!(
                                    msg = %&text[..text.len().min(300)],
                                    "renew_token 响应"
                                );
                                renew_id = None;
                            }
                        }
                        // 只有真实 WS 入站报文才重置读超时；RTP 由视频静默逻辑单独管。
                        let now = tokio::time::Instant::now();
                        last_signal_at = now;
                        read_deadline_at = signal_read_deadline(now);
                        match parse_signal(&text) {
                            SignalEvent::AddVideo {
                                uid: uid_v,
                                stream_id,
                                ssrc_id,
                            } => {
                                if let Some(want) = sess.host_uid {
                                    if uid_v != want {
                                        // 连麦的其他人也会触发 `on_add_*`，全收会把别人的
                                        // 画面混进录制（`pionrec.go:566`）。但当前一路都没
                                        // 有时（主播换 uid / 频道名不等于 uid）必须放宽，
                                        // 否则整场 0 字节。等到有轨后再恢复严格过滤。
                                        if current_video_ssrc.is_some() {
                                            tracing::debug!(uid_v, want, "跳过非主播视频流");
                                            continue;
                                        }
                                        tracing::warn!(
                                            uid_v,
                                            want,
                                            "视频发布者 uid 与频道不符，但当前无轨，先接受"
                                        );
                                    }
                                }
                                let ssrc32 = u32::try_from(ssrc_id).unwrap_or(0);
                                if ssrc32 != 0 && current_video_ssrc == Some(ssrc32) {
                                    continue;
                                }
                                // 新的主播 ssrc：可能是主播重推流（换轨），也可能是大小流
                                // 重复轨。Go 先全部订阅，再由 OnTrack 在 3 秒后看旧轨是否
                                // 已停来决定 rejoin（`pionrec.go:672-707`）。
                                last_video_stream = Some(stream_id.clone());
                                outbox.push_back(
                                    SubscribeRequest::video(stream_id.clone(), ssrc_id).to_json(),
                                );
                                outbox.extend(video_high_stream_json(&stream_id));
                                if ssrc32 == 0 {
                                    tracing::debug!(
                                        ?stream_id,
                                        "on_add 未带 ssrcId，按 stream_id 订阅（ssrcId=null）"
                                    );
                                } else if current_video_ssrc.is_none() {
                                    current_video_ssrc = Some(ssrc32);
                                } else if video_change_at.is_none() {
                                    tracing::warn!(
                                        old = ?current_video_ssrc,
                                        new = ssrc_id,
                                        "主播视频轨出现新 ssrc，3 秒后确认旧轨是否已停"
                                    );
                                    video_change_at =
                                        Some(tokio::time::Instant::now() + Duration::from_secs(3));
                                }
                            }
                            SignalEvent::AddAudio {
                                uid: uid_v,
                                stream_id,
                                ssrc_id,
                            } => {
                                if let Some(want) = sess.host_uid {
                                    if uid_v != want {
                                        if current_audio_ssrc.is_some() {
                                            continue;
                                        }
                                        tracing::warn!(
                                            uid_v,
                                            want,
                                            "音频发布者 uid 与频道不符，但当前无轨，先接受"
                                        );
                                    }
                                }
                                let ssrc32 = u32::try_from(ssrc_id).unwrap_or(0);
                                if ssrc32 != 0 && current_audio_ssrc == Some(ssrc32) {
                                    continue;
                                }
                                outbox.push_back(
                                    SubscribeRequest::audio(stream_id.clone(), ssrc_id).to_json(),
                                );
                                if ssrc32 == 0 {
                                    tracing::debug!(
                                        ?stream_id,
                                        "音频 on_add 未带 ssrcId，按 stream_id 订阅（ssrcId=null）"
                                    );
                                } else if current_audio_ssrc.is_none() {
                                    current_audio_ssrc = Some(ssrc32);
                                } else if audio_change_at.is_none() {
                                    tracing::warn!(
                                        old = ?current_audio_ssrc,
                                        new = ssrc_id,
                                        "主播音频轨出现新 ssrc，3 秒后确认旧轨是否已停"
                                    );
                                    audio_change_at =
                                        Some(tokio::time::Instant::now() + Duration::from_secs(3));
                                }
                            }
                            SignalEvent::TokenWillExpire => {
                                // 平台 token 有效期约 60s：先向平台换一枚**新签发**
                                // 的 token，再换 ticket 原地 renew。
                                trigger_refresh!("will_expire");
                            }
                            SignalEvent::TokenExpired => {
                                // 过期瞬间网关会立即断 WS。若之前 `will_expire` 已
                                // 刷新出新身份（`plan` 已更新），直接用新身份重进即可；
                                // 再刷一次会换掉刚生效的 uid，重连反而要等 10s+。
                                if plan.token == sess.conn_token {
                                    tracing::warn!("token 权限已过期，先向平台换新 token 再重进房");
                                    if let Some(refresh) = job.token_refresh.clone() {
                                        match tokio::time::timeout(
                                            Duration::from_secs(8),
                                            refresh(),
                                        )
                                        .await
                                        {
                                            Ok(Ok(p)) => {
                                                plan.token = p.token;
                                                plan.uid_str = p.uid_str;
                                                plan.uid = p.uid;
                                                plan.string_uid = p.string_uid;
                                            }
                                            Ok(Err(e)) => {
                                                tracing::warn!(error = %e, "token 过期后刷新失败")
                                            }
                                            Err(_) => tracing::warn!("token 过期后刷新超时"),
                                        }
                                    }
                                } else {
                                    tracing::info!("token 权限已过期，用已刷新的新身份重进房");
                                }
                                break Ok(RoundEnd::Rejoin);
                            }
                            SignalEvent::UserBanned { code } => {
                                break Err((
                                    "agora.banned".to_string(),
                                    format!("网关封禁（error_code={code}）"),
                                ));
                            }
                            SignalEvent::Joined { .. } | SignalEvent::Other => {}
                        }
                    }
                    Ev::Refresh(Some(Ok(p))) => {
                        refresh_inflight = false;
                        last_refresh_at = Some(tokio::time::Instant::now());
                        let token_changed = p.token != plan.token;
                        let uid_changed = p.uid_str != plan.uid_str;
                        tracing::info!(token_changed, uid_changed, "平台 token 已刷新");
                        if !token_changed && !uid_changed {
                            tracing::warn!("平台仍返回同一枚 token，等待到期后重进房");
                            continue;
                        }
                        // 应用新身份：Swag(475) 每次刷新会换一枚新的匿名 uid，
                        // token 与 uid 必须成对更新，否则 AP 回 `2010009`。
                        plan.token = p.token.clone();
                        plan.uid_str = p.uid_str.clone();
                        plan.uid = p.uid;
                        plan.string_uid = p.string_uid;
                        let new_uid_modes = uid_modes_for(&plan);
                        uid = new_uid_modes
                            .first()
                            .cloned()
                            .unwrap_or_else(|| uid.clone());
                        if uid_changed {
                            // 身份变了：旧会话的网关记录绑的是旧 uid，`renew_token`
                            // 拿新 token 去续会被拒。旧连接继续收流，用新身份并行
                            // 建第二条连接，收到首个关键帧后再瞬时切换（无空档）。
                            if warm_inflight {
                                tracing::debug!("热备连接正在建立，忽略重复刷新");
                                continue;
                            }
                            warm_inflight = true;
                            let tx = warm_tx.clone();
                            let warm_plan = plan.clone();
                            let http = job.http.clone();
                            let cancel = job.cancel.clone();
                            let sid = session_sid.clone();
                            let deadline =
                                tokio::time::Instant::now() + Duration::from_secs(HOT_STANDBY_SECS);
                            warm_task = Some(vigilrec_task::TaskSet::process_global().spawn(
                                "agora-warm-connection",
                                async move {
                                    let r = warm_connection(
                                        warm_plan,
                                        new_uid_modes,
                                        sid,
                                        http,
                                        cancel,
                                        deadline,
                                    )
                                    .await;
                                    let _ = tx.send(r).await;
                                },
                            ));
                            tracing::info!(
                                window_secs = HOT_STANDBY_SECS,
                                "平台已换新身份，开始并行建立热备连接（无感续期）"
                            );
                            continue;
                        }
                        if ticket_inflight {
                            tracing::debug!("续期 ticket 请求仍在途，跳过本次");
                            continue;
                        }
                        // ticket 在后台拉（AP 偶发 1-3s），不能阻塞收流/心跳。
                        ticket_inflight = true;
                        let string_uid = uid.detail_six().map(str::to_string);
                        let http = job.http.clone();
                        let app_id = plan.app_id.clone();
                        let channel = plan.channel.clone();
                        let sid = session_sid.clone();
                        // `hA` 的 `uid` 对字符串身份固定传 0（SDK `e.uid || 0`）。
                        let uid_now = if string_uid.is_some() {
                            0
                        } else {
                            sess.join_uid
                        };
                        let token = p.token;
                        // `hA` 必须带本轮 join 的 edge 列表，否则 AP 回 code!=0。
                        let edges = sess.edges.clone();
                        let tx = ticket_tx.clone();
                        vigilrec_task::TaskSet::process_global().spawn(
                            "agora-ticket-renew",
                            async move {
                                let (ticket, attempt) = fetch_ap_ticket_with_retry(
                                    &*http,
                                    &TicketReq {
                                        app_id: &app_id,
                                        channel: &channel,
                                        string_uid: string_uid.as_deref(),
                                        new_token: &token,
                                        uid: uid_now,
                                        sid: &sid,
                                        edges: &edges,
                                    },
                                )
                                .await;
                                if attempt > 1 {
                                    tracing::info!(
                                        attempt,
                                        ok = ticket.is_ok(),
                                        "换 ticket 重试结束"
                                    );
                                }
                                let _ = tx.send((token, ticket)).await;
                            },
                        );
                        tracing::info!("已向 AP 申请续期 ticket（后台）");
                    }
                    Ev::Ticket(Some((token, result))) => {
                        ticket_inflight = false;
                        match result {
                            Ok(ticket) => {
                                plan.token = token;
                                renewed_ok = true;
                                let msg = renew_token_json(&plan.token, &ticket);
                                renew_id = serde_json::from_str::<serde_json::Value>(&msg)
                                    .ok()
                                    .and_then(|v| {
                                        v.get("_id").and_then(|x| x.as_str()).map(str::to_string)
                                    });
                                outbox.push_back(msg);
                                tracing::info!(
                                    ticket_len = ticket.len(),
                                    "已发送 renew_token 原地续期（不中断收流）"
                                );
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    "续期 ticket 获取失败，改用 leave 后重进房"
                                );
                                plan.token = token;
                                if let Err(err) = send_text(&mut sess.ws, &leave_json()).await {
                                    tracing::debug!(error = %err, "主动 leave 发送失败");
                                }
                                tokio::time::sleep(Duration::from_millis(150)).await;
                                break Ok(RoundEnd::Rejoin);
                            }
                        }
                    }
                    Ev::Ticket(None) => {}
                    Ev::EarlyRefresh => {
                        early_refresh_at = None;
                        trigger_refresh!("early");
                    }
                    Ev::Refresh(Some(Err(e))) => {
                        refresh_inflight = false;
                        tracing::warn!(error = %e, "平台 token 刷新失败，等待到期后重进房");
                    }
                    Ev::Refresh(None) => {
                        refresh_inflight = false;
                    }
                    Ev::Warm(Some(w)) => {
                        warm_inflight = false;
                        warm_task = None;
                        match *w {
                            Ok(warm) => {
                                let WarmSession {
                                    sess: next_sess,
                                    buffered,
                                } = warm;
                                // 旧连接已收到但还没来得及处理的音频先写完，避免切换
                                // 瞬间丢掉 1~2 个包（音频漂移的主要来源）。
                                for _ in 0..1024 {
                                    match sess.pkt_rx.try_recv() {
                                        Ok((false, pkt)) => {
                                            if current_audio_ssrc == Some(pkt.ssrc) {
                                                audio.push(&pkt);
                                            }
                                        }
                                        Ok((true, _)) => {}
                                        Err(_) => break,
                                    }
                                }
                                // 保持同一个裸流分片：解包器复位到「等新连接的 IDR」，
                                // 保留已缓存的 SPS/PPS，切换前后是同一条 Annex-B 流。
                                video.reset_for_switch();
                                let old = std::mem::replace(&mut sess, next_sess);
                                current_video_ssrc = sess.current_video_ssrc;
                                current_audio_ssrc = sess.current_audio_ssrc;
                                video_track = sess.video_track.clone();
                                media_ssrc = sess.media_ssrc;
                                last_video_stream = sess.last_video_stream.clone();

                                let mut emit_err: Option<DriveError> = None;
                                let mut split_seen = false;
                                for (is_video, pkt) in buffered {
                                    if is_video {
                                        if current_video_ssrc != Some(pkt.ssrc) {
                                            continue;
                                        }
                                        if video.push(pkt).is_some() {
                                            split_seen = true;
                                            audio.follow(
                                                video.planner.index(),
                                                video.current_name_secs(),
                                            );
                                            if let Err(e) = emit_ready_parts(
                                                &job,
                                                video.drain_sealed(),
                                                &mut audio,
                                                false,
                                            ) {
                                                emit_err = Some(e);
                                                break;
                                            }
                                        }
                                    } else if current_audio_ssrc == Some(pkt.ssrc) {
                                        audio.push(&pkt);
                                    }
                                }
                                if let Some(e) = emit_err {
                                    break Err(e);
                                }

                                // 音频接续：两条连接的 RTP 基准随机、包边界不对齐，
                                // 零转码下无法样本级拼缝；按墙钟把累计漂移夹回 ±30ms。
                                // 若正好切了新分片，音轨已重置，直接从实时包开始。
                                skip_audio_packets = 0;
                                if !split_seen {
                                    clamp_audio_drift(
                                        &mut audio,
                                        vigilrec_config::clock::mono(),
                                        &mut skip_audio_packets,
                                    );
                                }

                                // 新连接的定时器全部重起；旧连接只保留到这一刻。
                                let now = tokio::time::Instant::now();
                                last_signal_at = now;
                                read_deadline_at = signal_read_deadline(now);
                                ping_at = now + Duration::from_secs(PING_INTERVAL_SECS);
                                pli_at = now + Duration::from_secs(PLI_INTERVAL_SECS);
                                check_at = now;
                                resub_count = 0;
                                video_ended = false;
                                audio_ended = false;
                                video_change_at = None;
                                audio_change_at = None;
                                outbox.clear();
                                renewed_ok = false;
                                ticket_inflight = false;
                                started = started || video.is_started();
                                first_frame_deadline =
                                    now + Duration::from_secs(FIRST_FRAME_TIMEOUT_SECS);
                                publisher_deadline =
                                    now + Duration::from_secs(NO_PUBLISHER_TIMEOUT_SECS);
                                early_refresh_at =
                                    Some(now + Duration::from_secs(EARLY_REFRESH_SECS));
                                tracing::info!(
                                    uid = sess.join_uid,
                                    bytes = video.bytes,
                                    "热备连接已接管，续期无空档"
                                );
                                let _ = old.pc.close().await;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    code = %e.0,
                                    context = %e.1,
                                    "热备连接建立失败，旧连接继续；到期后重进房兜底"
                                );
                            }
                        }
                    }
                    Ev::Warm(None) => {
                        warm_inflight = false;
                        warm_task = None;
                    }
                    Ev::Track(Some(track)) => {
                        let is_video = matches!(track.kind().await, RtpCodecKind::Video);
                        let track_ssrcs = track.ssrcs().await;
                        tracing::info!(is_video, ssrcs = ?track_ssrcs, "收到远端轨道");
                        if is_video && video_track.is_none() {
                            if let Some(s) = track_ssrcs.first() {
                                media_ssrc = *s;
                            }
                            video_track = Some(track.clone());
                        }
                        spawn_poller(track, is_video, sess.pkt_tx.clone(), sess.ended_tx.clone());
                    }
                    Ev::Track(None) => {}
                    Ev::Ended(Some((is_video, ssrc))) => {
                        // 只认当前正在写的轨：其他 ssrc 的结束不影响录制。
                        if is_video && current_video_ssrc == Some(ssrc) {
                            video_ended = true;
                            tracing::warn!(ssrc, "主播视频轨结束（等待新 ssrc 或重进房）");
                        } else if !is_video && current_audio_ssrc == Some(ssrc) {
                            audio_ended = true;
                            tracing::warn!(ssrc, "主播音频轨结束（等待新 ssrc 或重进房）");
                        }
                    }
                    Ev::Ended(None) => {}
                    Ev::Packet(None) => {}
                    Ev::Packet(Some((is_video, pkt))) => {
                        if is_video {
                            // 只写当前主播轨：多路 ssrc 混写会把文件写串
                            // （Go 用 videoOwned/audioOwned 做同一件事）。
                            if current_video_ssrc != Some(pkt.ssrc) {
                                continue;
                            }
                            let split = video.push(pkt);
                            if !started && video.is_started() {
                                started = true;
                                // 恢复出画面 = 上一轮断线/换轨已经恢复，连续重连计数清零。
                                rejoin_count = 0;
                                resub_count = 0;
                                tracing::info!(bytes = video.bytes, "收到首个关键帧，开始录制");
                            }
                            if split.is_some() {
                                // 音频跟着视频的片序号切，边界必须一致。
                                audio.follow(video.planner.index(), video.current_name_secs());
                                // 封口片立刻 mux + 登记，滚动合并才能按片数推进。
                                if let Err(e) =
                                    emit_ready_parts(&job, video.drain_sealed(), &mut audio, false)
                                {
                                    break Err(e);
                                }
                            }
                            // 分辨率变化不在这里重进房：源已锁高流，参数变化只观测
                            // （`ParamWatcher` 在 `push` 里告警），继续同片续写。
                        } else {
                            if current_audio_ssrc != Some(pkt.ssrc) {
                                continue;
                            }
                            // 视频首帧（IDR）之前不写音频：否则音轨会比画面早
                            // 几秒开始，封装后整场音画不同步。
                            if !started {
                                continue;
                            }
                            if skip_audio_packets > 0 {
                                skip_audio_packets -= 1;
                            } else {
                                audio.push(&pkt);
                            }
                        }
                    }
                    Ev::Tick => {
                        let now = tokio::time::Instant::now();
                        if let Some((code, msg)) = signal_read_timeout_error(now, last_signal_at) {
                            // 20s 无任何入站报文：TCP 未察觉但连接已死，同样按重进房恢复。
                            tracing::warn!(code = %code, context = %msg, "信令读超时，重新进房续录");
                            break Ok(RoundEnd::Rejoin);
                        }
                        // 新 ssrc 到达 3 秒后判定换轨（`pionrec.go:685-706`）：
                        // 旧轨已结束或静默 >2s 才重进房，否则视为大小流重复轨。
                        if let Some(at) = video_change_at {
                            if now >= at {
                                video_change_at = None;
                                let now_std = vigilrec_config::clock::mono();
                                let silent = video.last_seen().is_none_or(|t| {
                                    now_std.duration_since(t) > Duration::from_secs(2)
                                });
                                if video_ended || silent {
                                    tracing::warn!(
                                        ssrc = ?current_video_ssrc,
                                        video_ended,
                                        silent,
                                        "主播视频换轨，重新进房订阅"
                                    );
                                    break Ok(RoundEnd::Rejoin);
                                }
                                tracing::info!(ssrc = ?current_video_ssrc, "忽略重复视频轨（旧轨仍在出帧）");
                            }
                        }
                        if let Some(at) = audio_change_at {
                            if now >= at {
                                audio_change_at = None;
                                let now_std = vigilrec_config::clock::mono();
                                let silent = audio.last_seen().is_none_or(|t| {
                                    now_std.duration_since(t) > Duration::from_secs(2)
                                });
                                if audio_ended || silent {
                                    tracing::warn!(
                                        ssrc = ?current_audio_ssrc,
                                        audio_ended,
                                        silent,
                                        "主播音频换轨，重新进房订阅"
                                    );
                                    break Ok(RoundEnd::Rejoin);
                                }
                                tracing::info!(ssrc = ?current_audio_ssrc, "忽略重复音频轨（旧轨仍在出包）");
                            }
                        }
                        if now >= ping_at {
                            outbox.push_back(ping_json());
                            ping_at = now + Duration::from_secs(PING_INTERVAL_SECS);
                        }
                        if now >= pli_at {
                            if let (Some(track), true) = (video_track.as_ref(), media_ssrc != 0) {
                                // 定期请求关键帧：不请求时服务端 GOP 可能长达十几秒，
                                // 首次对齐要等到下一个 IDR 才可能开始。
                                let pli = PictureLossIndication {
                                    sender_ssrc: 0,
                                    media_ssrc,
                                };
                                if let Err(e) = track.write_rtcp(vec![Box::new(pli)]).await {
                                    tracing::debug!(error = %e, "发送 PLI 失败");
                                }
                            }
                            pli_at = now + Duration::from_secs(PLI_INTERVAL_SECS);
                        }
                        if now >= check_at {
                            check_at = now + Duration::from_millis(SEGMENT_CHECK_MS);
                            if !started && now >= publisher_deadline {
                                // 连一路视频 on_add 都没收到：频道里根本没人推流，
                                // 属于「主播未开播/已下播」，是正常情况，不该报错误。
                                // 这个判断必须放在重进房计数之前：否则主播下播后
                                // 会把「频道空」误当成「重进房没救回来」，白白重连
                                // MAX_REJOIN 次再报 PermanentError（日志里的
                                // 「连续 N 次重进房仍未恢复画面」就是这么来的）。
                                let no_publisher =
                                    last_video_stream.is_none() && current_video_ssrc.is_none();
                                if no_publisher {
                                    break Err((
                                        "agora.no_publisher".to_string(),
                                        format!(
                                            "进房成功但频道内没有发布者（{} 秒内无视频 on_add），主播可能未开播",
                                            NO_PUBLISHER_TIMEOUT_SECS
                                        ),
                                    ));
                                }
                            }
                            if !started && now >= first_frame_deadline {
                                if rejoin_count > 0 {
                                    // 有人推流但重进房后仍没等到新画面：再重连一轮，直到次数上限。
                                    break Ok(RoundEnd::Rejoin);
                                }
                                // 诊断：区分「网关没发 RTP」与「RTP 到了但绑不上/PT 不匹配」。
                                let report = sess
                                    .pc
                                    .get_stats(
                                        vigilrec_config::clock::mono(),
                                        rtc::statistics::StatsSelector::None,
                                    )
                                    .await;
                                if let Some(t) = report.transport() {
                                    tracing::warn!(
                                        rx_pkts = t.packets_received,
                                        rx_bytes = t.bytes_received,
                                        ice = ?t.ice_state,
                                        dtls = ?t.dtls_state,
                                        "无帧诊断：transport"
                                    );
                                }
                                let inbound: Vec<_> = report
                                    .inbound_rtp_streams()
                                    .map(|s| {
                                        (
                                            s.mid.clone(),
                                            s.received_rtp_stream_stats.rtp_stream_stats.ssrc,
                                            s.received_rtp_stream_stats.packets_received,
                                        )
                                    })
                                    .collect();
                                tracing::warn!(?inbound, "无帧诊断：入站 RTP 流");
                                break Err((
                                    "agora.no_frame".to_string(),
                                    format!("进房成功但 {FIRST_FRAME_TIMEOUT_SECS} 秒内没有视频帧"),
                                ));
                            }
                            if let Some(at) = video.last_seen() {
                                let idle = vigilrec_config::clock::mono()
                                    .duration_since(at)
                                    .as_secs_f64();
                                if idle >= VIDEO_STALL_SEC {
                                    if resub_count >= MAX_STALL_RESUB {
                                        // 重订阅救不回来：换一整条连接。与换轨同一条
                                        // 恢复路径，避免把「主播上下麦」误判成整场失败。
                                        break Ok(RoundEnd::Rejoin);
                                    }
                                    resub_count = resub_count.saturating_add(1);
                                    tracing::warn!(
                                        idle,
                                        resub_count,
                                        "视频静默，重新请求关键帧并重订阅"
                                    );
                                    // 只置订阅标志不重发报文没用：网关不会因为我们「忘了」
                                    // 就重发 `on_add_video_stream`。必须显式再要一次。
                                    if let Some(stream_id) = &last_video_stream {
                                        outbox.extend(video_high_stream_json(stream_id));
                                    }
                                    if media_ssrc != 0 {
                                        if let Some(track) = video_track.as_ref() {
                                            let pli = PictureLossIndication {
                                                sender_ssrc: 0,
                                                media_ssrc,
                                            };
                                            let _ = track.write_rtcp(vec![Box::new(pli)]).await;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            };

            // 本轮连接收尾：先关 PC，再决定停止还是重进房。
            let _ = sess.pc.close().await;
            // 本轮结束就不再需要热备连接：下一轮会按最新 plan 重建。
            if let Some(t) = warm_task.take() {
                t.abort();
            }
            warm_inflight = false;
            while warm_rx.try_recv().is_ok() {}
            match round {
                Ok(RoundEnd::Stop) => break 'rejoin Ok(()),
                Ok(RoundEnd::Rejoin) => {
                    // 用户主动停止时不能把普通停止当成换轨续录。
                    if job.cancel.is_cancelled() {
                        break 'rejoin Ok(());
                    }
                    rejoin_count = rejoin_count.saturating_add(1);
                    if rejoin_count > MAX_REJOIN {
                        break 'rejoin Err((
                            "agora.rejoin".to_string(),
                            format!("连续 {rejoin_count} 次重进房仍未恢复画面"),
                        ));
                    }
                    let part = video.seal_for_rejoin();
                    audio.follow(part, video.current_name_secs());
                    if let Err(e) = emit_ready_parts(&job, video.drain_sealed(), &mut audio, false)
                    {
                        break 'rejoin Err(e);
                    }
                    tracing::warn!(rejoin_count, part, "Agora 换轨/静默，重新进房续录");
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    continue 'rejoin;
                }
                Err(e) => {
                    // 网关偶发 `error_code=14`（UID_BANNED）不代表 token/身份失效：
                    // 重新选路会分配新的内部 uid，通常立刻就能进（实测换一次 AP
                    // 即成功）。数字 uid 还有「切字符串路径」这条外部回退，先让
                    // 它接管；没有别的 uid 走法时在这里重试，不能把整场判失败。
                    let has_alt_uid = uid_i + 1 < uid_attempts.len();
                    if e.0 == "agora.join_rejected" && !has_alt_uid && !job.cancel.is_cancelled() {
                        rejoin_count = rejoin_count.saturating_add(1);
                        if rejoin_count > MAX_REJOIN {
                            break 'rejoin Err(e);
                        }
                        tracing::warn!(
                            attempt = rejoin_count,
                            context = %e.1,
                            "join 被网关拒绝，重新选路重试"
                        );
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue 'rejoin;
                    }
                    break 'rejoin Err(e);
                }
            }
        };
        // 数字 uid 被网关判身份不匹配时，按 Go 的做法换字符串路径再试一次。
        match attempt {
            Err((code, msg)) if code == "agora.join_rejected" && uid_i + 1 < uid_attempts.len() => {
                uid_i += 1;
                uid = uid_attempts[uid_i].clone();
                tracing::warn!(
                    attempt = uid_i + 1,
                    reason = %msg,
                    "Agora 拒绝数字 uid，改用字符串 uid 路径重试"
                );
                continue;
            }
            other => break other,
        }
    };
    if let Some(t) = warm_task.take() {
        t.abort();
    }

    let finished = video.finish();
    let FinishedVideo {
        parts,
        stats: part_stats,
        sealed,
        bytes: video_bytes,
        session,
    } = finished;
    let frames = session.frames;
    let rtp_first = session.rtp_first;
    let rtp_last = session.rtp_last;
    // 末片也要当场交给 engine（尾组不足 N 片时由合并收尾逻辑处理）。
    if job.on_part.is_some() {
        // 必须先把当前 Ogg 封口：末片没有下一次 rotate 去触发 `follow`，
        // Ogg 还在打开的 writer 里、不在 `parts` 中，`emit_ready_parts`
        // 按序号取不到它就只剩 `take_path_for -> None`，尾片被封成无声 mp4。
        audio.close();
        emit_ready_parts(&job, sealed, &mut audio, true)?;
    }
    let (audio_parts, audio_bytes) = audio.finish();
    outcome?;

    if parts.is_empty() {
        return Err((
            "agora.empty".to_string(),
            "会话结束但没有任何视频数据落盘".to_string(),
        ));
    }
    // 逐片封装：视频裸流 + 同序号 Ogg → 一个 mp4。
    // 不能把所有 Ogg 直接拼起来（ffmpeg 的 ogg demuxer 会
    // `failed to create or replace stream`，音轨只剩第一片）。
    let expected = session.wall_span;
    let streamed = job.on_part.is_some();
    let (output, segments) = if streamed {
        // 每片在封口时就 mux 并登记给 engine 了，收尾只剩清理。
        for (_, p) in &audio_parts {
            let _ = std::fs::remove_file(p);
        }
        (None, Vec::new())
    } else {
        let muxed = mux_all_parts(&job, &parts, &part_stats, &audio_parts, session)?;
        for (_, p) in &audio_parts {
            let _ = std::fs::remove_file(p);
        }
        // 配了切片阈值时，逐片就是最终 part——不再用 `-f segment` 二次切分：
        // 二次切分出来的分片 `avg_frame_rate` 会抖动（短片段甚至被探成 10/60fps），
        // 归档合并会误判「格式不一致」而拒绝合并，尾组永远留在 staging。
        if job.max_segment_sec > 0 && !job.part0.as_os_str().is_empty() {
            (None, place_segments(&job, &muxed)?)
        } else {
            (Some(concat_muxed(&job, &muxed, &parts[0])?), Vec::new())
        }
    };
    let part_count = u32::try_from(parts.len()).unwrap_or(u32::MAX);
    Ok(AgoraResult {
        parts,
        output,
        segments,
        video_bytes,
        audio_bytes,
        frames,
        rtp_first,
        rtp_last,
        wall_span_sec: expected,
        streamed,
        part_count,
    })
}

fn next_wake(
    ping_at: tokio::time::Instant,
    pli_at: tokio::time::Instant,
    check_at: tokio::time::Instant,
    read_deadline_at: tokio::time::Instant,
) -> tokio::time::Instant {
    ping_at.min(pli_at).min(check_at).min(read_deadline_at)
}

/// 信令读超时截止点。
///
/// 对齐 `pionrec.go:555` 的 `SetReadDeadline(now+20s)`：每次收到 WS 文本都重新
/// 起算，ping 回包延迟几秒也不会因 5s 心跳间隔误判。
fn signal_read_deadline(last_inbound: tokio::time::Instant) -> tokio::time::Instant {
    last_inbound + Duration::from_secs(READ_TIMEOUT_SECS)
}

/// 超过 20s 没有任何 WS 入站报文时返回稳定错误码，交给上层重建会话。
fn signal_read_timeout_error(
    now: tokio::time::Instant,
    last_inbound: tokio::time::Instant,
) -> Option<DriveError> {
    if now < signal_read_deadline(last_inbound) {
        return None;
    }
    let err = SignalError::ReadTimeout(READ_TIMEOUT_SECS);
    Some((err.code().to_string(), err.to_string()))
}

/// 连接阶段的上游瞬态错误：重新选路/重连即可恢复，不该结束整场录制。
///
/// `join_rejected` 不在这里：它要先交给「数字 uid → 字符串 uid」回退判断，
/// 没有回退路径时才由调用方单独重试。
fn is_transient_connect(code: &str) -> bool {
    matches!(
        code,
        "agora.ap_unreachable"
            | "agora.ap_empty_body"
            | "agora.ap_bad_json"
            | "agora.no_edge"
            | "agora.join_timeout"
            | "agora.ws"
            | "agora.read_timeout"
    )
}

/// 逐片封装（视频裸流 + 同序号 Ogg），返回与 `parts` 同序的 mp4 临时路径。
///
/// 对齐 Go 的 `muxTo`：每片用自己的帧率封 mp4。不能把所有 Ogg 直接拼起来——
/// ffmpeg 的 ogg demuxer 遇到连续逻辑流会报 `failed to create or replace
/// stream`，音轨只剩第一片。
fn mux_all_parts(
    job: &AgoraJob,
    parts: &[PathBuf],
    stats: &[PartStat],
    audio_parts: &[(u32, PathBuf)],
    session: SessionStat,
) -> Result<Vec<PathBuf>, DriveError> {
    let global_fps = segment_fps(
        session.frames,
        session.wall_span,
        session.rtp_first.unwrap_or(0),
        session.rtp_last.unwrap_or(0),
    );
    let mut inputs = Vec::with_capacity(parts.len());
    for (i, raw) in parts.iter().enumerate() {
        let no = u32::try_from(i + 1).unwrap_or(u32::MAX);
        let tmp = job.work_dir.join(format!(".agora-part-{no}.mp4"));
        let audio = audio_parts
            .iter()
            .find(|(idx, _)| *idx == no)
            .map(|(_, p)| p)
            // 只有 Ogg 头、没有任何 Opus 包的空分片（126B 左右）不能交给 ffmpeg：
            // 会 "Error opening input: End of file" 并可能拖垮整片封装。
            // 命中即删，按纯视频封装（与 `emit_ready_parts` 的 >1024 判据一致）。
            .filter(|p| {
                let usable = std::fs::metadata(p).is_ok_and(|m| m.len() > 1024);
                if !usable {
                    tracing::warn!(path = %p.display(), "音频分片无有效数据，按纯视频封装");
                    let _ = std::fs::remove_file(p);
                }
                usable
            });
        mux_part(job, raw, audio, &tmp, part_fps(stats, i, global_fps))?;
        inputs.push(tmp);
    }
    Ok(inputs)
}

/// 把逐片 mp4 落到会话 part 路径（离线/未挂 hook 时用）。
fn place_segments(job: &AgoraJob, muxed: &[PathBuf]) -> Result<Vec<PartRef>, DriveError> {
    let mut out = Vec::with_capacity(muxed.len());
    for (i, src) in muxed.iter().enumerate() {
        let part_no = u32::try_from(i).unwrap_or(u32::MAX);
        let offset_ms = i64::from(part_no)
            .saturating_mul(i64::try_from(job.max_segment_sec).unwrap_or(i64::MAX))
            .saturating_mul(1000);
        let started = job.started_ms.saturating_add(offset_ms);
        let dest = part_dest(job, part_no);
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::rename(src, &dest).map_err(|e| {
            (
                "agora.segment".to_string(),
                format!("搬移分片失败 {} -> {}: {e}", src.display(), dest.display()),
            )
        })?;
        out.push(part_ref(job, part_no, started));
    }
    Ok(out)
}

/// 把逐片 mp4 零转码拼成整段，并做逐流校验。
fn concat_muxed(
    job: &AgoraJob,
    muxed: &[PathBuf],
    first_raw: &Path,
) -> Result<PathBuf, DriveError> {
    let stem = first_raw
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "agora.mp4".to_string());
    let output = job.work_dir.join(single_output_name(&stem));
    let first = muxed
        .first()
        .ok_or_else(|| ("agora.empty".to_string(), "没有视频分片".to_string()))?;
    if muxed.len() == 1 {
        std::fs::rename(first, &output).map_err(|e| {
            (
                "agora.mux".to_string(),
                format!("搬移成品失败 {}: {e}", output.display()),
            )
        })?;
    } else {
        let list = job.work_dir.join(".agora-concat.txt");
        vigilrec_media_ffmpeg::concat_copy(
            &job.ffmpeg,
            muxed,
            &list,
            &output,
            Duration::from_secs(MUX_TIMEOUT_SECS),
        )
        .map_err(|e| ("agora.mux".to_string(), format!("合片失败：{e}")))?;
        for t in muxed {
            let _ = std::fs::remove_file(t);
        }
        let _ = std::fs::remove_file(&list);
    }
    if !output.exists() {
        return Err((
            "agora.mux".to_string(),
            format!("ffmpeg 返回成功但没有产出 {}", output.display()),
        ));
    }
    // 逐流校验：只有视频没有音频时（主播没开麦）要能说清楚，而不是让用户
    // 打开一个没有声音的文件再回来问。
    let probe = vigilrec_media_ffmpeg::probe(&job.ffprobe, &output)
        .map_err(|e| ("agora.verify".to_string(), format!("校验成品失败：{e}")))?;
    let video_n = probe.streams.iter().filter(|s| s.is_video()).count() as u32;
    let audio_n = probe.streams.iter().filter(|s| s.is_audio()).count() as u32;
    match check_streams(&[("video", video_n), ("audio", audio_n)]) {
        StreamCheck::Complete => {}
        other => {
            tracing::warn!(code = other.code(), "Agora 成品流不完整");
        }
    }
    Ok(output)
}

/// 单片帧率：优先用本片统计，缺失时回退全场。
fn part_fps(stats: &[PartStat], i: usize, fallback: Option<f64>) -> Option<f64> {
    stats
        .get(i)
        .and_then(|s| segment_fps(s.frames, s.wall_span_secs(), s.rtp_first, s.rtp_last))
        .or(fallback)
}

/// 把一片裸流（+ 同序号 Ogg）封成 mp4，`-c:v copy` 不动画面。
fn mux_part(
    job: &AgoraJob,
    raw: &Path,
    audio: Option<&PathBuf>,
    out: &Path,
    fps: Option<f64>,
) -> Result<(), DriveError> {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    // 裸流没有时间戳，按本片统计出的帧率铺时间轴（`pionrec.go:1352-1382`）。
    if let Some(f) = fps {
        args.push("-r".into());
        args.push(format!("{f:.3}"));
    }
    args.push("-f".into());
    args.push("h264".into());
    args.push("-i".into());
    args.push(raw.to_string_lossy().into_owned());
    if let Some(a) = audio {
        args.push("-f".into());
        args.push("ogg".into());
        args.push("-i".into());
        args.push(a.to_string_lossy().into_owned());
        args.push("-map".into());
        args.push("0:v:0".into());
        args.push("-map".into());
        args.push("1:a:0".into());
    } else {
        args.push("-map".into());
        args.push("0:v:0".into());
    }
    args.push("-c:v".into());
    args.push("copy".into());
    if audio.is_some() {
        match job.audio_mode {
            AudioMode::Aac => {
                args.push("-c:a".into());
                args.push("aac".into());
                args.push("-b:a".into());
                args.push(crate::finalize::AAC_BITRATE.into());
            }
            AudioMode::Copy => {
                args.push("-c:a".into());
                args.push("copy".into());
            }
        }
    }
    args.push("-movflags".into());
    args.push("+faststart".into());
    args.push(out.to_string_lossy().into_owned());
    run_ffmpeg(&job.ffmpeg, &args)
}

fn run_ffmpeg(ffmpeg: &str, args: &[String]) -> Result<(), DriveError> {
    use vigilrec_media_ffmpeg::{BoundaryGuard, FfmpegPurpose};
    let _guard: BoundaryGuard = vigilrec_media_ffmpeg::global_boundary()
        .enter(FfmpegPurpose::RemuxCopy, args)
        .map_err(|e| {
            (
                "agora.mux".to_string(),
                format!("ffmpeg 调用被边界守卫拒绝：{e}"),
            )
        })?;
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args(args);
    let out = vigilrec_media_ffmpeg::run_with_timeout(cmd, Duration::from_secs(MUX_TIMEOUT_SECS))
        .map_err(|e| ("agora.mux".to_string(), format!("ffmpeg 封装失败：{e}")))?;
    if !out.stderr_tail.trim().is_empty() {
        tracing::debug!(stderr = %out.stderr_tail, "ffmpeg 收尾 stderr");
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use vigilrec_net::{ChunkSink, Headers, HttpResponse, NetError, StreamHead};

    #[test]
    fn numeric_uid_beats_string_flag() {
        // 密语 474：uid_str="457275987" 被适配器标成 string_uid=true，仍必须先按
        // 数字身份 join。走字符串时 AP 会映射出随机内部 uid，网关随后把 on_add
        // 降级成 uid:"" + uint_id，订阅只回 keepalive、永远没有 RTP。
        let modes = uid_modes_from(457275987, "457275987", true);
        assert_eq!(modes[0], UidMode::Numeric(457275987));
        assert_eq!(modes[1], UidMode::Text("457275987".to_string()));
    }

    #[test]
    fn uuid_uid_stays_text() {
        let modes = uid_modes_from(0, "a1b2c3d4-0000-1111-2222-333344445555", true);
        assert_eq!(
            modes,
            vec![UidMode::Text(
                "a1b2c3d4-0000-1111-2222-333344445555".to_string()
            )]
        );
    }

    #[test]
    fn empty_uid_uses_numeric_plan_uid() {
        assert_eq!(uid_modes_from(42, "", false), vec![UidMode::Numeric(42)]);
    }

    /// 固定返回 AP 响应体的假客户端，用于验证 502 没在 select_ap 里丢。
    struct FakeApClient {
        body: Vec<u8>,
    }

    #[async_trait]
    impl HttpClient for FakeApClient {
        async fn get(&self, _url: &str, _headers: &Headers) -> Result<HttpResponse, NetError> {
            unreachable!("AP 选路只走 POST")
        }

        async fn post(
            &self,
            _url: &str,
            _headers: &Headers,
            _body: Vec<u8>,
        ) -> Result<HttpResponse, NetError> {
            Ok(HttpResponse {
                status: 200,
                body: self.body.clone(),
                headers: Vec::new(),
            })
        }

        async fn head(&self, _url: &str, _headers: &Headers) -> Result<u16, NetError> {
            unreachable!("AP 选路只走 POST")
        }

        async fn get_stream(
            &self,
            _url: &str,
            _headers: &Headers,
            _sink: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            unreachable!("AP 选路只走 POST")
        }
    }

    #[tokio::test]
    async fn select_ap_returns_detail_502_for_join() {
        let body = r#"{
            "response_body": [{
                "buffer": {
                    "cert": "CERT", "cid": 7, "flag": 4096, "uid": 42,
                    "edges_services": [{"ip": "10.1.2.3", "port": 8443}]
                }
            }],
            "detail": {"502": "edge-hint-502"}
        }"#;
        let http = FakeApClient {
            body: body.as_bytes().to_vec(),
        };
        let (ap, detail_502) = select_ap(&http, "APP", "CHAN", "TOK", &UidMode::Numeric(42), "SID")
            .await
            .unwrap();
        assert_eq!(ap.uid, 42);
        assert_eq!(
            detail_502.as_ref().and_then(serde_json::Value::as_str),
            Some("edge-hint-502")
        );

        let ap_response = build_ap_response(&ap, "CHAN", detail_502.as_ref(), 1000, 77);
        let join = join_message_json(
            "APP",
            "CHAN",
            "TOK",
            &UidMode::Numeric(42),
            &ap_response,
            "{}",
            "{}",
            "SESS",
            "PROC",
            1000,
        );
        assert!(
            join.contains("\"ap_response\":{\"code\":0"),
            "502 必须落在 ap_response 内：{join}"
        );
        assert!(
            join.contains("\"detail\":{\"502\":\"edge-hint-502\"}"),
            "join_v3 必须原样带回 AP 的 detail 502：{join}"
        );
    }

    #[test]
    fn multipart_wraps_json_as_single_field() {
        let (body, ct) = ap_multipart("{\"a\":1}");
        let text = String::from_utf8(body).unwrap();
        assert!(ct.starts_with("multipart/form-data; boundary="));
        assert!(text.contains("name=\"request\""));
        assert!(text.contains("{\"a\":1}"));
        assert!(text.ends_with("--\r\n"));
    }

    #[test]
    fn job_limits_translate_mib_to_bytes() {
        let plan = SessionPlan {
            app_id: "app".into(),
            channel: "1".into(),
            token: "tok".into(),
            uid: 1,
            uid_str: "1".into(),
            string_uid: false,
        };
        let job = AgoraJob::new(plan.clone(), "/tmp/x", "host").with_segment_limits(600, 2);
        let l = job.limits();
        assert_eq!(l.max_duration_sec, 600);
        assert_eq!(l.max_bytes, 2 * 1024 * 1024);
        let unlim = AgoraJob::new(plan, "/tmp/x", "host").limits();
        assert!(unlim.is_unlimited());
    }

    #[test]
    fn result_totals_both_tracks() {
        let r = AgoraResult {
            video_bytes: 100,
            audio_bytes: 40,
            ..Default::default()
        };
        assert_eq!(r.total_bytes(), 140);
    }

    #[test]
    fn server_ortc_needs_ice_and_fingerprint() {
        // 缺 iceParameters：必须报字段名，而不是让 SDP 拼出一段空的
        // `a=ice-ufrag:` 再去握手，那样错误只会在 DTLS 阶段以「超时」出现。
        let err = parse_server_ortc("{}").unwrap_err();
        assert_eq!(err.0, "agora.ortc");
        assert!(err.1.contains("iceParameters"), "{}", err.1);

        let err =
            parse_server_ortc(r#"{"iceParameters":{"iceUfrag":"u","icePwd":"p"}}"#).unwrap_err();
        assert!(err.1.contains("fingerprint"), "{}", err.1);
    }

    #[test]
    fn server_ortc_defaults_candidate_priority() {
        let json = r#"{
            "iceParameters": {
                "iceUfrag": "ufrag", "icePwd": "pwd",
                "candidates": [
                    {"ip": "1.2.3.4", "port": 4000},
                    {"ip": "", "port": 4001},
                    {"ip": "5.6.7.8", "port": 0}
                ]
            },
            "dtlsParameters": {"fingerprints": [{"hashFunction": "sha-256", "fingerprint": "AA:BB"}]}
        }"#;
        let o = parse_server_ortc(json).unwrap();
        assert_eq!(o.ufrag, "ufrag");
        assert_eq!(o.algo, "sha-256");
        // 空 ip 与零端口的候选必须被丢掉：留着会让 ICE 对着一个不可达地址
        // 反复重试，表现为「连上了但收不到包」。
        assert_eq!(o.candidates.len(), 1);
        assert_eq!(o.candidates[0].0, "1.2.3.4");
        assert_eq!(o.candidates[0].2, DEFAULT_CANDIDATE_PRIORITY);
    }

    #[test]
    fn next_wake_picks_earliest_deadline() {
        let base = tokio::time::Instant::now();
        let ping_at = base + Duration::from_secs(5);
        let pli_at = base + Duration::from_secs(2);
        let check_at = base + Duration::from_secs(9);
        assert_eq!(
            next_wake(ping_at, pli_at, check_at, base + Duration::from_secs(30)),
            pli_at,
            "读超时较晚时不能改变 ping/PLI 节奏"
        );
        let read_deadline_at = base + Duration::from_secs(1);
        assert_eq!(
            next_wake(ping_at, pli_at, check_at, read_deadline_at),
            read_deadline_at
        );
    }

    #[test]
    fn read_timeout_fires_only_after_full_quiet_window() {
        let last_inbound = tokio::time::Instant::now();
        assert!(signal_read_timeout_error(
            last_inbound + Duration::from_secs(READ_TIMEOUT_SECS - 1),
            last_inbound
        )
        .is_none());
        let err = signal_read_timeout_error(
            last_inbound + Duration::from_secs(READ_TIMEOUT_SECS),
            last_inbound,
        )
        .unwrap();
        assert_eq!(err.0, "agora.read_timeout");
        assert!(err.1.contains("20s"), "{}", err.1);
    }

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vigilrec-agora-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn split_writes_new_part_header_before_idr() {
        let dir = test_dir("rotate");
        let mut sink = VideoSink::new(
            dir.clone(),
            "host".into(),
            1_700_000_000,
            // 片头(B 22) + IDR(7) + P(7) < 40，下一个 IDR 才越过上限 → 恰好在它之前切。
            SegmentLimits::new(0, 40),
        );
        let mut seq = 0u16;
        let mut push = |sink: &mut VideoSink, payload: Vec<u8>, ts: u32| {
            seq = seq.wrapping_add(1);
            sink.push(RtpPacket {
                sequence: seq,
                timestamp: ts,
                ssrc: 7,
                marker: true,
                payload,
            })
        };
        // 参数集先到：没有 SPS/PPS 的首个 IDR 不会被对齐（片头缺参数集会导致封装失败）
        push(&mut sink, vec![0x67, 0x64, 0x00, 0x1f], 0);
        push(&mut sink, vec![0x68, 0xce, 0x3c, 0x80], 0);
        // p1：首个 IDR（片头 AUD + SPS + PPS + IDR）
        push(&mut sink, vec![0x65, 0x88, 0x84], 0);
        // P 帧把累计字节推过 20B 上限，等下一个 IDR 再切
        push(&mut sink, vec![0x41, 1, 2, 3], 3_000);
        // 新 IDR：必须在写入前换到 p2，且 p2 以 AUD 片头起头
        push(&mut sink, vec![0x65, 0x99, 0x88], 6_000);

        let parts = sink.finish().parts;
        assert_eq!(parts.len(), 2, "到点后应切出两片");
        let p2 = std::fs::read(&parts[1]).unwrap();
        assert_eq!(&p2[..5], &[0, 0, 0, 1, 0x09], "新片必须以 AUD 起头");
        assert!(
            p2.windows(5).any(|w| w == [0, 0, 0, 1, 0x65]),
            "新片首个 NAL 必须是 IDR"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn param_sets_are_flushed_with_next_picture() {
        let dir = test_dir("parambuf");
        let mut sink = VideoSink::new(
            dir.clone(),
            "host".into(),
            1_700_000_000,
            SegmentLimits::unlimited(),
        );
        let mut seq = 0u16;
        let mut push = |sink: &mut VideoSink, payload: Vec<u8>, ts: u32| {
            seq = seq.wrapping_add(1);
            sink.push(RtpPacket {
                sequence: seq,
                timestamp: ts,
                ssrc: 7,
                marker: true,
                payload,
            })
        };
        push(&mut sink, vec![0x67, 0x64, 0x00, 0x1f], 0); // SPS
        push(&mut sink, vec![0x68, 0xce, 0x3c, 0x80], 0); // PPS
        push(&mut sink, vec![0x65, 0x88, 0x84], 0); // IDR
        push(&mut sink, vec![0x67, 0x64, 0x00, 0x1f], 3_000); // SPS
        push(&mut sink, vec![0x68, 0xce, 0x3c, 0x80], 6_000); // PPS
        push(&mut sink, vec![0x06, 0x05, 0x01], 9_000); // SEI
        push(&mut sink, vec![0x41, 1, 2, 3], 12_000); // P

        let parts = sink.finish().parts;
        let data = std::fs::read(&parts[0]).unwrap();
        let pos = |nal: u8| {
            data.windows(5)
                .rposition(|w| w == [0, 0, 0, 1, nal])
                .unwrap_or_else(|| panic!("缺少 NAL 0x{nal:02x}"))
        };
        assert!(pos(0x67) < pos(0x41), "SPS 必须紧贴下一帧之前落盘");
        assert!(pos(0x68) < pos(0x41), "PPS 必须紧贴下一帧之前落盘");
        assert!(pos(0x06) < pos(0x41), "SEI 必须紧贴下一帧之前落盘");
        assert_eq!(
            &data[data.len() - 8..],
            &[0, 0, 0, 1, 0x41, 1, 2, 3],
            "文件必须以图像帧结尾"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trailing_param_sets_do_not_end_part() {
        let dir = test_dir("paramtail");
        let mut sink = VideoSink::new(
            dir.clone(),
            "host".into(),
            1_700_000_000,
            SegmentLimits::unlimited(),
        );
        // 参数集先到，保证首个 IDR 能对齐
        sink.push(RtpPacket {
            sequence: 1,
            timestamp: 0,
            ssrc: 7,
            marker: true,
            payload: vec![0x67, 0x64, 0x00, 0x1f],
        });
        sink.push(RtpPacket {
            sequence: 2,
            timestamp: 0,
            ssrc: 7,
            marker: true,
            payload: vec![0x68, 0xce, 0x3c, 0x80],
        });
        sink.push(RtpPacket {
            sequence: 3,
            timestamp: 0,
            ssrc: 7,
            marker: true,
            payload: vec![0x65, 0x88, 0x84],
        });
        // 结尾单独来一组参数集：不能写进片尾，否则就是无图 AU。
        sink.push(RtpPacket {
            sequence: 4,
            timestamp: 3_000,
            ssrc: 7,
            marker: true,
            payload: vec![0x67, 0x64, 0x00, 0x1f],
        });
        let parts = sink.finish().parts;
        let data = std::fs::read(&parts[0]).unwrap();
        let sps = data
            .windows(5)
            .rposition(|w| w == [0, 0, 0, 1, 0x67])
            .unwrap();
        let idr = data
            .windows(5)
            .rposition(|w| w == [0, 0, 0, 1, 0x65])
            .unwrap();
        assert!(sps < idr, "片尾不应出现无图参数集 AU");
        assert_eq!(&data[data.len() - 7..], &[0, 0, 0, 1, 0x65, 0x88, 0x84]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_drops_pending_param_sets() {
        let dir = test_dir("rotparam");
        let mut sink = VideoSink::new(
            dir.clone(),
            "host".into(),
            1_700_000_000,
            SegmentLimits::new(0, 20),
        );
        let mut seq = 0u16;
        let mut push = |sink: &mut VideoSink, payload: Vec<u8>, ts: u32| {
            seq = seq.wrapping_add(1);
            sink.push(RtpPacket {
                sequence: seq,
                timestamp: ts,
                ssrc: 7,
                marker: true,
                payload,
            })
        };
        push(&mut sink, vec![0x67, 0x64, 0x00, 0x1f], 0); // SPS
        push(&mut sink, vec![0x68, 0xce, 0x3c, 0x80], 0); // PPS
        push(&mut sink, vec![0x65, 0x88, 0x84], 0); // 首片 IDR
        push(&mut sink, vec![0x41, 1, 2, 3], 3_000); // 到点
        push(&mut sink, vec![0x67, 0x64, 0x00, 0x1f], 6_000); // SPS 挂起
        push(&mut sink, vec![0x65, 0x99, 0x88], 9_000); // IDR 触发切分

        let parts = sink.finish().parts;
        assert_eq!(parts.len(), 2);
        let p1 = std::fs::read(&parts[0]).unwrap();
        let sps = p1
            .windows(5)
            .rposition(|w| w == [0, 0, 0, 1, 0x67])
            .unwrap();
        let idr = p1
            .windows(5)
            .rposition(|w| w == [0, 0, 0, 1, 0x65])
            .unwrap();
        assert!(sps < idr, "旧片不能以无图参数集收尾");
        let p2 = std::fs::read(&parts[1]).unwrap();
        assert_eq!(&p2[..5], &[0, 0, 0, 1, 0x09], "新片必须以 AUD 起头");
        assert_eq!(&p1[p1.len() - 8..], &[0, 0, 0, 1, 0x41, 1, 2, 3]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejoin_resets_stream_state_so_new_gop_waits_for_idr() {
        let dir = test_dir("reset");
        let mut sink = VideoSink::new(
            dir.clone(),
            "host".into(),
            1_700_000_000,
            SegmentLimits::unlimited(),
        );
        sink.push(RtpPacket {
            sequence: 1,
            timestamp: 0,
            ssrc: 7,
            marker: true,
            payload: vec![0x67, 0x64, 0x00, 0x1f],
        });
        sink.push(RtpPacket {
            sequence: 2,
            timestamp: 0,
            ssrc: 7,
            marker: true,
            payload: vec![0x68, 0xce, 0x3c, 0x80],
        });
        sink.push(RtpPacket {
            sequence: 3,
            timestamp: 0,
            ssrc: 7,
            marker: true,
            payload: vec![0x65, 0x88, 0x84],
        });
        assert!(sink.is_started());
        sink.seal_for_rejoin();
        assert!(!sink.is_started(), "新连接必须重新等首个 IDR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_parts_keep_index_for_pairing() {
        let dir = test_dir("audioidx");
        let mut audio = AudioSink::new(dir.clone(), "host".into(), 1_700_000_000);
        audio.push(&RtpPacket {
            sequence: 1,
            timestamp: 0,
            ssrc: 9,
            marker: false,
            payload: vec![0x78, 0x00, 0x01, 0x02],
        });
        // 视频切到下一片，音频跟随；序号必须保留下来供收尾配对。
        audio.follow(2, 1_700_000_020);
        audio.push(&RtpPacket {
            sequence: 2,
            timestamp: 960,
            ssrc: 9,
            marker: false,
            payload: vec![0x78, 0x00, 0x03, 0x04],
        });
        let (parts, bytes) = audio.finish();
        assert!(bytes > 0);
        let idx: Vec<u32> = parts.iter().map(|(n, _)| *n).collect();
        assert_eq!(idx, vec![1, 2]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 只写了 Ogg 头（OpusHead/OpusTags/空页，~126B）、一帧音频都没采到的空片，
    /// `close()` 必须删掉、不进 parts 列表——否则 staging 里会堆一堆 126B 的
    /// `_pN.ogg` 空壳（metadata().len() > 0 骗过旧判据）。
    #[test]
    fn empty_audio_part_with_only_header_is_dropped() {
        let dir = test_dir("audioempty");
        let mut audio = AudioSink::new(dir.clone(), "host".into(), 1_700_000_000);
        // 打开第一片（writer 建头 ~126B），但一帧都不写，然后跟随视频切到下一片。
        audio.open(1, 1_700_000_000);
        audio.follow(2, 1_700_000_020); // 关掉空片1、打开片2
                                        // 片2 写真实音频，确保保留
        audio.push(&RtpPacket {
            sequence: 1,
            timestamp: 0,
            ssrc: 9,
            marker: false,
            payload: vec![0x78, 0x00, 0x01, 0x02],
        });
        let (parts, bytes) = audio.finish();
        assert!(bytes > 0, "片2 有真实音频，bytes 应 >0");
        let idx: Vec<u32> = parts.iter().map(|(n, _)| *n).collect();
        assert_eq!(idx, vec![2], "空片1（仅头）必须被丢弃，只保留有音频的片2");
        // 目录里确实没有片1残留
        let stray = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains("_p1."));
        assert!(!stray, "片1 空壳文件应已从磁盘删除");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 热落盘文件名必须跟着**本片**开始时间走，而不是整场第一片的时刻。
    ///
    /// 回归：p2/p3 的 `.h264`/`.ogg` 全挂着 part0 的 `_175318_`，而收尾后的
    /// `-P02.mp4` 是 `175338`，同一片的两份文件时间对不上。
    #[test]
    fn segment_names_follow_each_parts_own_start() {
        let dir = test_dir("segtime");
        let start = 1_700_000_000;
        let mut video = VideoSink::new(
            dir.clone(),
            "host".into(),
            start,
            SegmentLimits::unlimited(),
        );
        assert_eq!(video.current_name_secs(), start, "首片用会话开始时间");

        // 模拟首片录了 20 秒后切到下一片：新文件名必须重取本片时间。
        video.wall_first = Some(std::time::Instant::now() - std::time::Duration::from_secs(20));
        video.open_current();
        assert_eq!(video.current_name_secs(), start + 20);

        let vname = video
            .cur
            .as_ref()
            .expect("视频分片已创建")
            .file_name()
            .expect("文件名")
            .to_string_lossy()
            .into_owned();
        assert!(vname.ends_with(".h264"), "{vname}");
        let vtime = vname.rsplit_once("_p").expect("含片序号").0;

        let mut audio = AudioSink::new(dir.clone(), "host".into(), start);
        audio.follow(2, video.current_name_secs());
        // 懒开：follow 只登记 index/时间，首个音频包到达才真正建文件、定 `cur`。
        audio.push(&RtpPacket {
            sequence: 1,
            timestamp: 0,
            ssrc: 9,
            marker: false,
            payload: vec![0x78, 0x00, 0x01, 0x02],
        });
        let aname = audio
            .cur
            .as_ref()
            .expect("音频分片已创建")
            .file_name()
            .expect("文件名")
            .to_string_lossy()
            .into_owned();
        assert!(aname.ends_with("_p2.ogg"), "{aname}");
        assert_eq!(
            aname.rsplit_once("_p").expect("含片序号").0,
            vtime,
            "同一片的音视频热文件必须共用本片时间"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
