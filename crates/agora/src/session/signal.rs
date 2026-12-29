//! 信令面：AP 选路与票据、WS join、ORTC/SDP offer-answer、Live/Warm 会话。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::SinkExt;
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_H264, MIME_TYPE_OPUS, MIME_TYPE_RTX,
};
use rtc::peer_connection::configuration::RTCIceTransportPolicy;
use rtc::peer_connection::transport::RTCIceCandidateType;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind};
use rtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use tokio_tungstenite::tungstenite::Message;
use vigilrec_contract::{MediaEnd, StreamEnd};
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::{
    register_default_interceptors, MediaEngine, PeerConnection, PeerConnectionBuilder,
    PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceServer, RTCPeerConnectionState,
    RTCSessionDescription, Registry, SettingEngineBuilder,
};

use crate::ortc::{attributes_json, local_ortc};
use crate::rtp::{contains_idr, RtpPacket};
use crate::sdp::{
    build_remote_answer, declares_fu_a, declares_rtx, local_dtls_fingerprint,
    local_ice_credentials, media_mids, IceParameters, RemoteMedia, PT_H264, PT_RTX,
};
use crate::signal::{
    ap_request_json, ap_response_shape, ap_ticket_json, build_ap_response,
    default_video_stream_json, gen_opid, host_uid_from_channel, is_join_rejection, join_envelope,
    join_message_json, parse_ap_response, parse_ap_ticket, parse_cloud_proxy_probe, parse_signal,
    rand_hex, video_high_stream_json, CloudProxyProbe, SignalError, SignalEvent, StreamId,
    SubscribeRequest, UidMode, AP_SERVICE_IDS, AP_TIMEOUT_SECS, AP_URLS, BROWSER_UA,
    CLOUD_PROXY_SERVICE_ID, EDGE_HANDSHAKE_SECS, JOIN_DEADLINE_SECS,
};
use vigilrec_media::CancelFlag;
use vigilrec_net::{HttpClient, NetError};

use super::*;

use super::recv::{collect_initial_adds, spawn_poller};

/// multipart 边界（AP 请求用）。
pub(super) const AP_BOUNDARY: &str = "----VigilRecAgoraApBoundary";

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
/// `with_cloud_proxy=true` 时 `service_ids=[11,18]`（18=`CLOUD_PROXY`，对齐
/// Web SDK `startProxyServer(3)`），响应会多一条 `flag=1048576` buffer，
/// 其 `edges_services[]` 解析成 `ApBuffer::turn_nodes` 随 join buffer 返回；
/// `false` 时维持 `service_ids=[11,26]` 纯直连。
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
    with_cloud_proxy: bool,
) -> Result<(crate::signal::ApBuffer, Option<serde_json::Value>), SignalError> {
    let opid = gen_opid();
    let service_ids: [i32; 2] = if with_cloud_proxy {
        [AP_SERVICE_IDS[0], CLOUD_PROXY_SERVICE_ID]
    } else {
        AP_SERVICE_IDS
    };
    let json = ap_request_json(
        app_id,
        channel,
        token,
        uid,
        vigilrec_config::obs::now_wall_ms() as i64,
        opid,
        sid,
        &service_ids,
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

/// 云代理可用性探测（docs/04 §弱网「残余丢包的根治路」）。
///
/// 只读不改媒体路径：按云代理服务号 `service_ids=[11,18]` 发一次 AP 请求，
/// 响应含 `flag=1048576` buffer 即项目已开通（顺带记录 TURN 节点，供后续
/// TURN relay 接入用）；AP 报错/无该 buffer 即未开通。任何失败都返回
/// `available=false` 的结论而不是 Err——探测失败不代表录制失败，直连照旧。
///
/// 注意：探测与正式 join 用**同一个 token/sid 形状**（对齐 Web SDK `uA`：
/// 两次请求完全独立，AP 侧不会把探测当 join，无副作用）。
pub async fn probe_cloud_proxy(
    http: &dyn HttpClient,
    app_id: &str,
    channel: &str,
    token: &str,
    uid: &UidMode,
    sid: &str,
) -> CloudProxyProbe {
    let ids = [AP_SERVICE_IDS[0], CLOUD_PROXY_SERVICE_ID];
    let json = ap_request_json(
        app_id,
        channel,
        token,
        uid,
        vigilrec_config::obs::now_wall_ms() as i64,
        gen_opid(),
        sid,
        &ids,
    );
    let (body, content_type) = ap_multipart(&json);
    let headers = vec![
        ("Content-Type".to_string(), content_type),
        ("User-Agent".to_string(), BROWSER_UA.to_string()),
    ];
    let unavailable = CloudProxyProbe {
        available: false,
        turn_nodes: Vec::new(),
    };
    for url in AP_URLS {
        let fut = http.post(url, &headers, body.clone());
        let resp = match tokio::time::timeout(Duration::from_secs(AP_TIMEOUT_SECS), fut).await {
            Err(_) => continue,
            Ok(Err(e)) => {
                tracing::debug!(url, error = %e, "云代理探测：AP 候选不可达");
                continue;
            }
            Ok(Ok(r)) => r,
        };
        let Ok(text) = resp.text() else {
            continue;
        };
        if !(200..300).contains(&resp.status) {
            tracing::debug!(url, status = resp.status, "云代理探测：AP 返回非 2xx");
            continue;
        }
        match parse_cloud_proxy_probe(&text) {
            Ok(probe) => return probe,
            Err(e) => tracing::debug!(url, error = %e, "云代理探测：响应不可解析"),
        }
    }
    unavailable
}

/// 用新 token 向 AP 换续期 ticket（Web SDK `updateTicket` 内部的 `hA`）。
///
/// 续期报文必须带 ticket：只发 token 会被网关以 `error_code=110
/// error to verify token permission` 拒绝。换 ticket 走 SDK 的 `hA`
/// （`uri:28`）：`detail={"1":"", "6":stringUid, "12":"1"}`、`token` 放新
/// token、`service_ids=[11]`、`uid` 用 join 时的 uid、`edges_services` 用
/// 本轮 join 时 AP 返回的 edge 列表、`sid` 复用整场会话的 sid。
pub(super) struct TicketReq<'a> {
    pub(super) app_id: &'a str,
    pub(super) channel: &'a str,
    pub(super) string_uid: Option<&'a str>,
    pub(super) new_token: &'a str,
    pub(super) uid: u64,
    pub(super) sid: &'a str,
    pub(super) edges: &'a [(String, u16)],
}

pub(super) async fn fetch_ap_ticket(
    http: &dyn HttpClient,
    req: &TicketReq<'_>,
) -> Result<String, String> {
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
pub(super) async fn fetch_ap_ticket_with_retry(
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
    cservice_map: Option<&str>,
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
        cservice_map,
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
pub(super) async fn wait_join(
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
                        // join 响应里的 ortc 有完整 SDP/session 凭据，整段 raw 动辄 7KB，
                        // 只在 debug 下留截断预览；常规日志不输出大段原文。
                        tracing::debug!(
                            bytes = text.len(),
                            preview = %text.chars().take(240).collect::<String>(),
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
pub(super) async fn send_text(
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
pub(super) async fn send_video_lock(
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
pub(super) trait NextText {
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
pub(super) struct ServerOrtc {
    pub(super) ufrag: String,
    pub(super) pwd: String,
    pub(super) fingerprint: String,
    pub(super) algo: String,
    pub(super) candidates: Vec<(String, u16, u32)>,
}

/// candidate 的缺省优先级（`pionsdp.go:60`）。
///
/// 服务端偶尔不给 `priority`，缺省值必须与参考实现一致：换一个值会让 ICE 排序
/// 变化，表现为「偶尔连不上」，而这种问题在日志里看不出来。
pub(super) const DEFAULT_CANDIDATE_PRIORITY: u32 = 2_103_266_323;

pub(super) fn json_str(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub(super) fn parse_server_ortc(json: &str) -> Result<ServerOrtc, DriveError> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.ortc",
            format!("服务端 ortc 不是合法 JSON：{e}"),
        )
    })?;
    let ice = v.get("iceParameters").ok_or_else(|| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.ortc",
            "服务端 ortc 缺 iceParameters".to_string(),
        )
    })?;
    let ufrag = json_str(ice, "iceUfrag");
    let pwd = json_str(ice, "icePwd");
    if ufrag.is_empty() || pwd.is_empty() {
        return Err(StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.ortc",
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
        return Err(StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.ortc",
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
pub(super) struct TrackHub {
    pub(super) tx: tokio::sync::mpsc::Sender<Arc<dyn TrackRemote>>,
    /// PC 是否已进入 `Connected`（ICE+DTLS 完成）。
    ///
    /// 网关只对「已经建立媒体通道」的连接处理 `subscribe`；在 DTLS 完成前发订阅
    /// 会被**静默丢弃**（没有 `_result` 响应），表现为「订阅看上去发了、网关一条
    /// RTP 都不发」。Web SDK 的 `_subscribe` 也要求连接状态为 `CONNECTED`。
    pub(super) connected: Arc<std::sync::atomic::AtomicBool>,
    /// 云代理模式下的 relay 候选通知（`on_ice_candidate` 且 `typ==Relay`）。
    ///
    /// `None` = 直连模式，不监听。TURN allocate 成功才会产出 relay 候选，
    /// establish_session 用它做「TURN 就绪」判定。
    pub(super) relay_ready: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

#[async_trait]
impl PeerConnectionEventHandler for TrackHub {
    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        // 轨道事件偶发且必须及时交给主循环；用 `send().await` 背压而不是无界堆积。
        if self.tx.send(track).await.is_err() {
            tracing::debug!("轨道接收端已关闭，丢弃 on_track");
        }
    }

    async fn on_ice_candidate(&self, event: webrtc::peer_connection::RTCPeerConnectionIceEvent) {
        // Relay 策略下只有 relay 候选；拿到第一个即视为 TURN allocation 就绪。
        if let Some(tx) = &self.relay_ready {
            if event.candidate.typ == RTCIceCandidateType::Relay {
                tracing::debug!(
                    address = %event.candidate.address,
                    port = event.candidate.port,
                    relay = ?event.candidate.relay_protocol,
                    "TURN relay 候选就绪"
                );
                let _ = tx.send(());
            }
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

/// 云代理 TURN relay 配置（`agora.cloud_proxy=true` 时由 establish_session 构造）。
pub(super) struct TurnRelay {
    /// `turn:{ip}:443?transport=udp`（proxy3 = TURN over UDP 443）。
    pub(super) url: String,
    /// `username:password`（password = sha256hex(username)，见凭据推导）。
    pub(super) credentials: String,
}

/// relay 候选就绪等待上限（秒）。
///
/// TURN allocate（UDP 443 一次往返）正常 <1s；给 5s 覆盖跨境慢链路。超时视为
/// TURN 不可用，调用方整条重建直连 PC。
pub(super) const TURN_READY_TIMEOUT_SECS: u64 = 5;

/// 建一个只收的 **offerer** PeerConnection，返回 PC 与本地 offer SDP。
///
/// 为什么必须是 offerer：Agora Web SDK（`AgoraRTC_N-4.20.0.js` 的
/// `REQUEST_P2P_CONNECTION_PARAMS` → `join_v3`）标准流程是客户端先
/// `addTransceiver(recvonly)` + `createOffer`，把本地 offer 的 ICE 凭据、DTLS
/// 指纹写进 join 的 `ortc`；网关 ortc 只当 **answer 素材**。反过来的做法
/// （用服务端 ortc 伪造 offer 再本地 answer）网关拿不到本地真实参数，
/// 实测表现为「ICE/DTLS 都通、订阅 ack 成功，但一条 RTP 都不来」。
///
/// `turn` 是云代理 TURN relay（docs/02 §1.2 表 16 `agora.cloud_proxy`）：
/// `Some` 时 ICE 强制 Relay——`turn:{ip}:443?transport=udp`（proxy3 = TURN
/// over UDP 443）+ `username/password` 凭据（`ApBuffer::turn_credentials`，
/// 客户端用 join uid 推导）；webrtc-rs turn_relayer 只支持 `turn:` UDP
/// scheme，与 proxy3 正好匹配。`None` 时标准直连（Google STUN 打洞）。
pub(super) async fn build_offerer(
    hub: Arc<TrackHub>,
    turn: Option<&TurnRelay>,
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
        .map_err(|e| {
            StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.codec",
                format!("注册 opus 失败：{e}"),
            )
        })?;
    engine
        .register_codec(video, RtpCodecKind::Video)
        .map_err(|e| {
            StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.codec",
                format!("注册 H264 失败：{e}"),
            )
        })?;
    let registry = register_default_interceptors(Registry::new(), &mut engine).map_err(|e| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.codec",
            format!("装配拦截器失败：{e}"),
        )
    })?;

    // RTX 重传轨（`103 rtx/90000`，`apt=102`）。
    //
    // 参考实现 `refs/girlcams/app/internal/agora/pionsdp.go:77-92` 在 m=video 里
    // 同时声明 `102 103` 并写 `apt=102`：没有它，SFU 不会按 NACK 发重传，协商了
    // nack/nack pli 也等于空转。实测多彩弱网房间会因此把每个 FU-A 帧都丢成残缺，
    // 解包器进入修复态后只能写零星 IDR——表现为「文件只有几帧」。
    //
    // 注册放在 `register_default_interceptors` 之后：那个函数会给所有视频 codec
    // 追加 `a=rtcp-fb`，RTX 轨按标准不该带反馈行。
    let video_rtx = RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_RTX.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: format!("apt={PT_H264}"),
            rtcp_feedback: Vec::new(),
        },
        payload_type: u8::try_from(PT_RTX).unwrap_or(103),
    };
    engine
        .register_codec(video_rtx, RtpCodecKind::Video)
        .map_err(|e| {
            StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.codec",
                format!("注册 RTX 失败：{e}"),
            )
        })?;

    // 云代理：Relay 策略 + TURN server（去掉 STUN——Relay 模式下 host/srflx
    // 都不收集，stun_gatherer 不参与）；直连：维持原 Google STUN 打洞。
    let config = match turn {
        Some(t) => {
            let (username, password) = t
                .credentials
                .split_once(':')
                .unwrap_or((t.credentials.as_str(), ""));
            RTCConfigurationBuilder::new()
                .with_ice_servers(vec![RTCIceServer {
                    urls: vec![t.url.to_string()],
                    username: username.to_string(),
                    credential: password.to_string(),
                }])
                .with_ice_transport_policy(RTCIceTransportPolicy::Relay)
                .build()
        }
        None => RTCConfigurationBuilder::new()
            .with_ice_servers(vec![RTCIceServer {
                urls: vec!["stun:stun.l.google.com:19302".to_string()],
                ..Default::default()
            }])
            .build(),
    };
    let runtime = webrtc::runtime::default_runtime().ok_or_else(|| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.runtime",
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
            StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.peer",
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
        .map_err(|e| {
            StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.peer",
                format!("添加只收收发器失败：{e}"),
            )
        })?;
    }

    let offer = pc.create_offer(None).await.map_err(|e| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.sdp",
            format!("生成 offer 失败：{e}"),
        )
    })?;
    pc.set_local_description(offer.clone()).await.map_err(|e| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.sdp",
            format!("设置本地描述失败：{e}"),
        )
    })?;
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
pub(super) async fn apply_remote_answer(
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
            StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.sdp",
                "本地 offer 缺 audio 的 a=mid".to_string(),
            )
        })?;
    let video_mid = mids
        .iter()
        .find(|(kind, _)| kind == "video")
        .map(|(_, mid)| mid.clone())
        .filter(|m| !m.is_empty())
        .ok_or_else(|| {
            StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.sdp",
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
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.sdp",
            format!("构造服务端 answer SDP 失败：{e}"),
        )
    })?;
    let answer = RTCSessionDescription::answer(sdp).map_err(|e| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.sdp",
            format!("解析 answer SDP 失败：{e}"),
        )
    })?;
    pc.set_remote_description(answer).await.map_err(|e| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.sdp",
            format!("设置远端 answer 失败：{e}"),
        )
    })
}

/// edge WebSocket 连接类型。
type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 一条已建立、已订阅的 Agora 长连接。
///
/// 把它从主循环里抽出来是为了**双连接热备**：Swag(475) 每次续期都会换一枚新的
/// 匿名 uid，旧连接上的 token 无法原地续；只能在新连接建好、收到首个关键帧后
/// 瞬时切换。旧连接在切换前一直正常收流，录制空档为零。
pub(super) struct LiveSession {
    pub(super) ws: WsStream,
    pub(super) pc: Arc<dyn PeerConnection>,
    pub(super) pkt_tx: tokio::sync::mpsc::Sender<(bool, RtpPacket)>,
    pub(super) pkt_rx: tokio::sync::mpsc::Receiver<(bool, RtpPacket)>,
    pub(super) track_rx: tokio::sync::mpsc::Receiver<Arc<dyn TrackRemote>>,
    pub(super) ended_tx: tokio::sync::mpsc::Sender<(bool, u32)>,
    pub(super) ended_rx: tokio::sync::mpsc::Receiver<(bool, u32)>,
    /// AP 分配的 join uid（换 ticket 要用）。
    pub(super) join_uid: u64,
    /// 本连接建立时使用的 token（区分「已刷新的新 token」与「已过期 token」）。
    pub(super) conn_token: String,
    /// 本轮 join 时 AP 返回的 edge 列表（换 ticket 的 `edges_services`）。
    pub(super) edges: Vec<(String, u16)>,
    /// 当前正在写的主播视频/音频 ssrc。
    pub(super) current_video_ssrc: Option<u32>,
    pub(super) current_audio_ssrc: Option<u32>,
    pub(super) video_track: Option<Arc<dyn TrackRemote>>,
    pub(super) media_ssrc: u32,
    /// 本连接发 RTCP（PLI/NACK）用的 sender_ssrc：必须非零随机。
    ///
    /// 网关会静默丢弃 sender_ssrc=0 的 RTCP（NACK 已实测，PLI 同理），
    /// 导致丢包后永远等不到 IDR、只能重进房。
    pub(super) rtcp_sender_ssrc: u32,
    pub(super) last_video_stream: Option<StreamId>,
    /// 最近一次已知的音频订阅 stream_id（解除静音时补订阅用）。
    pub(super) last_audio_stream: Option<StreamId>,
    /// 音频 ssrc 是否为预置兜底（首轮缺 `on_add_audio_stream` 时填的默认值）。
    pub(super) audio_preset: bool,
    /// 建连首轮是否观测到主播视频处于静音态（`mute_video`）。
    pub(super) host_video_muted: bool,
    /// 频道名推出的主播 uid（on_add 过滤用）。
    pub(super) host_uid: Option<u64>,
}

/// 建好的热备连接 + 切换点前缓冲的视频包（含首个 IDR 及其参数集）。
pub(super) struct WarmSession {
    pub(super) sess: LiveSession,
    pub(super) buffered: Vec<(bool, RtpPacket)>,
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
pub(super) fn uid_modes_for(plan: &SessionPlan) -> Vec<UidMode> {
    uid_modes_from(plan.uid, &plan.uid_str, plan.string_uid)
}

/// [`uid_modes_for`] 的纯逻辑本体（便于单测）。
pub(super) fn uid_modes_from(uid: u64, uid_str: &str, string_uid: bool) -> Vec<UidMode> {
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
pub(super) async fn establish_session(
    plan: &SessionPlan,
    uid: UidMode,
    session_sid: &str,
    http: &Arc<dyn HttpClient>,
    cancel: &CancelFlag,
    cloud_proxy: bool,
) -> Result<LiveSession, DriveError> {
    let (ap, ap_detail_502) = select_ap(
        http.as_ref(),
        &plan.app_id,
        &plan.channel,
        &plan.token,
        &uid,
        session_sid,
        cloud_proxy,
    )
    .await
    .map_err(|e| super::signal_error_end(&e))?;
    tracing::info!(
        edges = ?ap.edges,
        uid = ap.uid,
        hint = ?ap_detail_502,
        turn = ap.turn_nodes.len(),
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

    // 云代理 TURN relay（docs/04 §弱网）：节点 + 凭据都拿到才走 Relay；
    // 缺任一项（未开通/无节点）自动降级直连，不影响录制。
    let turn = if cloud_proxy {
        match ap.turn_credentials(join_uid) {
            Some((url, credentials)) => {
                tracing::info!(%url, "云代理 TURN relay：使用云代理节点（Relay 策略）");
                Some(TurnRelay { url, credentials })
            }
            None => {
                tracing::warn!("云代理已启用但 AP 未返回 TURN 节点，回退直连");
                None
            }
        }
    } else {
        None
    };

    // 先建本地 offerer：join_v3 里的 ortc 必须是它的真实 ICE 凭据与 DTLS 指纹。
    // TURN 模式先等 relay 候选就绪（TURN allocate 完成）；超时整条重建直连。
    let new_hub = |relay_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>| {
        let (track_tx, track_rx) = tokio::sync::mpsc::channel(TRACK_EVENT_CAP);
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hub = Arc::new(TrackHub {
            tx: track_tx,
            connected: Arc::clone(&connected),
            relay_ready: relay_tx,
        });
        (hub, track_rx, connected)
    };
    let (pc, offer_sdp, track_rx, connected, turn_active) = if let Some(t) = turn {
        let (relay_tx, mut relay_rx) = tokio::sync::mpsc::unbounded_channel();
        let (hub, track_rx, connected) = new_hub(Some(relay_tx));
        let (pc, sdp) = build_offerer(hub, Some(&t)).await?;
        // set_local_description 已触发 gathering；TURN allocate 成功会回调
        // on_ice_candidate(typ=Relay)。等第一个 relay 候选，超时即判失败，
        // 整条重建直连 PC（hub/track 通道不复用，旧 PC 直接丢弃）。
        let wait = tokio::time::timeout(
            Duration::from_secs(TURN_READY_TIMEOUT_SECS),
            relay_rx.recv(),
        )
        .await;
        match wait {
            Ok(Some(())) => {
                tracing::info!(url = %t.url, "云代理 TURN relay 就绪");
                (pc, sdp, track_rx, connected, true)
            }
            _ => {
                tracing::warn!(url = %t.url, "TURN 失败回退直连（relay 候选未就绪）");
                let (hub2, track_rx2, connected2) = new_hub(None);
                let (pc2, sdp2) = build_offerer(hub2, None).await?;
                (pc2, sdp2, track_rx2, connected2, false)
            }
        }
    } else {
        let (hub, track_rx, connected) = new_hub(None);
        let (pc, sdp) = build_offerer(hub, None).await?;
        (pc, sdp, track_rx, connected, false)
    };
    // 只打能力布尔值（不打 SDP 本体）：RTX/FU-A 是弱网帧完整性的前提，
    // 缺了会表现为「包在到、帧全丢、文件只有几帧」，必须能从日志一眼确认。
    tracing::info!(
        rtx = declares_rtx(&offer_sdp),
        fu_a = declares_fu_a(&offer_sdp),
        turn_relay = turn_active,
        "本地 offer 媒体能力"
    );
    let (ufrag, pwd) = local_ice_credentials(&offer_sdp).ok_or_else(|| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.sdp",
            "本地 offer 缺 a=ice-ufrag/a=ice-pwd".to_string(),
        )
    })?;
    let (algo, fingerprint) = local_dtls_fingerprint(&offer_sdp).ok_or_else(|| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.sdp",
            "本地 offer 缺 a=fingerprint".to_string(),
        )
    })?;
    let local_ortc_json =
        local_ortc(&ufrag, &pwd, &fingerprint, &algo).map_err(|e| super::signal_error_end(&e))?;

    // cservice_map 跟随实际连接形态：TURN relay 建连成功才声明；TURN 失败
    // 回退直连后不能带（docs/04：网关按 cservice_map 选转发面，直连报了会
    // 与 edge 侧状态不一致）。
    let cservice_map = if turn_active { Some("1") } else { None };

    let conn_token = plan.token.clone();
    let (mut ws, server_ortc_json) = connect_and_join(
        plan,
        &ap,
        ap_detail_502.as_ref(),
        &uid,
        cancel,
        &local_ortc_json,
        cservice_map,
    )
    .await
    .map_err(|e| super::signal_error_end(&e))?;
    let server = parse_server_ortc(&server_ortc_json)?;
    // 先收首轮 on_add_*：answer 里要带真实 SSRC，否则 webrtc-rs 无法把 RTP
    // 绑到 receiver track（见 collect_initial_adds 注释）。首轮缺音频 on_add
    // （主播音频 muted，网关只发 mute_audio）时下面会预置音频 ssrc 兜底。
    let host_uid = host_uid_from_channel(&plan.channel);
    let mut adds = collect_initial_adds(&mut ws, host_uid, cancel).await?;
    // 主播音频 muted 时网关不下发 `on_add_audio_stream`，只发 `mute_audio`。
    // 此时不能放弃音频：用最近观测到的音频 ssrc（默认 20000）预置 answer 的
    // `a=ssrc` 并照常订阅，否则 rtc 0.21 多 m= 段下音频 RTP 全部被丢、整场无音轨。
    let audio_preset = adds.audio.as_ref().is_none_or(|(_, ssrc)| *ssrc == 0);
    let host_audio_muted = adds.audio_muted;
    let host_video_muted = adds.video_muted;
    let audio_ssrc = if audio_preset {
        // 新连接每次 join 网关都会重发基础 SSRC（实测音频恒为 20000、视频 40000）；
        // 进程内记录的上一次音频 SSRC 可能是同连接换轨后的 20002，直接拿来预置
        // 会让订阅的 ssrcId 与网关实际分配的流对不上。这里回到基础值。
        let ssrc = crate::signal::DEFAULT_AUDIO_SSRC;
        let stream_id = adds.audio.as_ref().map_or_else(
            || host_uid.map_or(StreamId::Num(0), StreamId::Num),
            |(stream_id, _)| stream_id.clone(),
        );
        // 主播音频静音态进房时缺 on_add 是预期行为，降为 INFO；未观测到 mute_audio
        // 却缺音频流才是网关异常，保留 WARN。
        if host_audio_muted {
            tracing::info!(
                ssrc,
                ?stream_id,
                "首轮缺有效音频 on_add（主播音频 muted），预置音频 ssrc 与订阅"
            );
        } else {
            tracing::warn!(
                ssrc,
                ?stream_id,
                "首轮缺有效音频 on_add，预置音频 ssrc 与订阅"
            );
        }
        adds.audio = Some((stream_id, ssrc));
        ssrc
    } else {
        adds.audio.as_ref().map(|(_, s)| *s).unwrap_or(0)
    };
    tracing::debug!(
        local_ufrag = %ufrag,
        remote_ufrag = %server.ufrag,
        video_ssrc = ?adds.video.as_ref().map(|(_, s)| *s),
        audio_ssrc = ?adds.audio.as_ref().map(|(_, s)| *s),
        audio_preset,
        cname = ?adds.cname,
        "ICE 凭据与首轮 SSRC"
    );
    apply_remote_answer(
        &pc,
        &server,
        &offer_sdp,
        Some(audio_ssrc),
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
    let rtcp_sender_ssrc: u32 = loop {
        let v: u32 = rand::random();
        if v != 0 {
            break v;
        }
    };
    let current_video_ssrc = adds.video.as_ref().map(|(_, s)| *s).filter(|s| *s != 0);
    let current_audio_ssrc = adds.audio.as_ref().map(|(_, s)| *s).filter(|s| *s != 0);
    let mut last_video_stream = None;
    // 首轮 on_add 已被 collect_initial_adds 消费，这里直接补发订阅。
    // 每连接一次：把默认视频档位钉死在高流，避免网关按带宽自适应降档。
    let default_stream = default_video_stream_json(crate::signal::STREAM_TYPE_HIGH);
    tracing::debug!(payload = %default_stream, "发送 default_video_stream（锁高流）");
    send_text(&mut ws, &default_stream).await.map_err(|e| {
        StreamEnd::infra(MediaEnd::Transient, "agora.ws", format!("WS 发送失败：{e}"))
    })?;
    if let Some((stream_id, ssrc)) = adds.video.clone() {
        let sub = SubscribeRequest::video(stream_id.clone(), u64::from(ssrc)).to_json();
        tracing::debug!(payload = %sub, "发送视频订阅");
        send_text(&mut ws, &sub).await.map_err(|e| {
            StreamEnd::infra(MediaEnd::Transient, "agora.ws", format!("WS 发送失败：{e}"))
        })?;
        send_video_lock(&mut ws, &stream_id).await.map_err(|e| {
            StreamEnd::infra(MediaEnd::Transient, "agora.ws", format!("WS 发送失败：{e}"))
        })?;
        // 密语类频道是字符串身份，发布者 on_add 的 uid 为空串、身份只在 uint_id。
        // 参考实现 Pion 在 uid 为空时发的是 `stream_id: 0`；Web SDK 直接订阅
        // `e.uid`（也就是空串）。两种表达都补发一次，让网关按能匹配的那条走：
        // 之前的「字符串化 uint_id」已被网关明确回 2021，不再发送。
        if let StreamId::Num(n) = &stream_id {
            if *n != 0 {
                for alt in [StreamId::Num(0), StreamId::Text(String::new())] {
                    let sub = SubscribeRequest::video(alt.clone(), u64::from(ssrc)).to_json();
                    tracing::debug!(payload = %sub, "发送视频订阅（空 uid 兜底）");
                    send_text(&mut ws, &sub).await.map_err(|e| {
                        StreamEnd::infra(
                            MediaEnd::Transient,
                            "agora.ws",
                            format!("WS 发送失败：{e}"),
                        )
                    })?;
                    send_video_lock(&mut ws, &alt).await.map_err(|e| {
                        StreamEnd::infra(
                            MediaEnd::Transient,
                            "agora.ws",
                            format!("WS 发送失败：{e}"),
                        )
                    })?;
                }
            }
        }
        last_video_stream = Some(stream_id);
    }
    let mut last_audio_stream = None;
    if let Some((stream_id, ssrc)) = adds.audio.clone() {
        let sub = SubscribeRequest::audio(stream_id.clone(), u64::from(ssrc)).to_json();
        tracing::debug!(payload = %sub, "发送音频订阅");
        send_text(&mut ws, &sub).await.map_err(|e| {
            StreamEnd::infra(MediaEnd::Transient, "agora.ws", format!("WS 发送失败：{e}"))
        })?;
        if let StreamId::Num(n) = &stream_id {
            // `Num(0)` 是预置兜底时的「未知 uid」：数字 0 与空串两种表达都发一次。
            let alts: Vec<StreamId> = if *n != 0 {
                vec![StreamId::Num(0), StreamId::Text(String::new())]
            } else {
                vec![StreamId::Text(String::new())]
            };
            for alt in alts {
                let sub = SubscribeRequest::audio(alt, u64::from(ssrc)).to_json();
                tracing::debug!(payload = %sub, "发送音频订阅（空 uid 兜底）");
                send_text(&mut ws, &sub).await.map_err(|e| {
                    StreamEnd::infra(MediaEnd::Transient, "agora.ws", format!("WS 发送失败：{e}"))
                })?;
            }
        }
        last_audio_stream = Some(stream_id);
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
        rtcp_sender_ssrc,
        last_video_stream,
        last_audio_stream,
        audio_preset,
        host_video_muted,
        host_uid,
    })
}

/// 热备窗口（秒）：从平台换新身份到旧 token 到期之间，必须在这个窗口内建好
/// 第二条连接并收到关键帧；超时就走原来的「到期后重进房」兜底。
pub const HOT_STANDBY_SECS: u64 = 25;

/// 用新身份并行建第二条连接，直到拿到首个关键帧。
pub(super) async fn warm_connection(
    plan: SessionPlan,
    uid_modes: Vec<UidMode>,
    session_sid: String,
    http: Arc<dyn HttpClient>,
    cancel: CancelFlag,
    deadline: tokio::time::Instant,
    cloud_proxy: bool,
) -> Result<WarmSession, DriveError> {
    let mut last_err: Option<DriveError> = None;
    loop {
        for mode in &uid_modes {
            if cancel.is_cancelled() {
                return Err(StreamEnd::infra(
                    MediaEnd::Fatal,
                    "agora.cancel",
                    "用户取消录制".to_string(),
                ));
            }
            match establish_session(
                &plan,
                mode.clone(),
                &session_sid,
                &http,
                &cancel,
                cloud_proxy,
            )
            .await
            {
                Ok(sess) => return warm_pump(sess, &cancel, deadline).await,
                Err(e) => {
                    tracing::debug!(code = %e.code, context = %e.message, "热备连接建立失败，重试");
                    last_err = Some(e);
                }
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(last_err.unwrap_or_else(|| {
                StreamEnd::infra(
                    MediaEnd::Fatal,
                    "agora.warm_timeout",
                    "热备连接在窗口内未建立".to_string(),
                )
            }));
        }
        tokio::time::sleep(Duration::from_millis(800).min(deadline.saturating_duration_since(now)))
            .await;
    }
}

/// 热备预热：拉起轨道轮询，缓冲视频包，等到首个关键帧后连同连接一起交回主循环。
pub(super) async fn warm_pump(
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
                return Err(StreamEnd::infra(MediaEnd::Fatal, "agora.cancel", "用户取消录制".to_string()));
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(StreamEnd::infra(MediaEnd::Fatal, "agora.warm_timeout",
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
                                sender_ssrc: sess.rtcp_sender_ssrc,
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
                    Ok(Some(t)) => {
                        warm_handle_signal(&mut sess, &t).await;
                    }
                    Ok(None) => {
                        return Err(StreamEnd::infra(MediaEnd::Transient, "agora.ws", "热备连接被 edge 关闭".to_string()));
                    }
                    Err(e) => {
                        return Err(StreamEnd::infra(MediaEnd::Transient, "agora.ws", format!("热备连接读失败：{e}")));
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
                        return Err(StreamEnd::infra(MediaEnd::Transient, "agora.ws", "热备连接收流通道关闭".to_string()));
                    }
                }
            }
            e = sess.ended_rx.recv() => {
                if let Some((true, ssrc)) = e {
                    if sess.current_video_ssrc == Some(ssrc) {
                        return Err(StreamEnd::infra(MediaEnd::Fatal, "agora.warm_track", "热备连接视频轨结束".to_string()));
                    }
                }
            }
            () = async move { tokio::time::sleep_until(pli_at).await } => {
                pli_at = tokio::time::Instant::now() + Duration::from_millis(500);
                if sess.media_ssrc != 0 {
                    if let Some(track) = sess.video_track.as_ref() {
                        let pli = PictureLossIndication {
                            sender_ssrc: sess.rtcp_sender_ssrc,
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
///
/// 预置音频 ssrc 与真实 ssrc 不同不再丢弃连接：rtc 补丁会按 payload type 把新
/// SSRC 动态绑到已有 receiver track，只需更新当前 ssrc 并补订阅。
pub(super) async fn warm_handle_signal(sess: &mut LiveSession, text: &str) {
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
                if sess.audio_preset {
                    sess.audio_preset = false;
                    sess.last_audio_stream = Some(stream_id.clone());
                    let _ = send_text(
                        &mut sess.ws,
                        &SubscribeRequest::audio(stream_id, ssrc_id).to_json(),
                    )
                    .await;
                }
                return;
            }
            if ssrc32 != 0 {
                crate::signal::remember_audio_ssrc(ssrc32);
            }
            if sess.audio_preset && ssrc32 != 0 {
                tracing::info!(
                    preset = ?sess.current_audio_ssrc,
                    real = ssrc32,
                    "热备连接音频真实 ssrc 与预置不同，同连接切换"
                );
                sess.audio_preset = false;
                sess.current_audio_ssrc = Some(ssrc32);
            }
            let _ = send_text(
                &mut sess.ws,
                &SubscribeRequest::audio(stream_id.clone(), ssrc_id).to_json(),
            )
            .await;
            sess.last_audio_stream = Some(stream_id);
            if ssrc32 != 0 && sess.current_audio_ssrc.is_none() {
                sess.audio_preset = false;
                sess.current_audio_ssrc = Some(ssrc32);
            }
        }
        SignalEvent::UnmuteAudio { uid } if sess.host_uid.is_none_or(|want| uid == want) => {
            let stream_id = sess
                .last_audio_stream
                .clone()
                .or_else(|| sess.host_uid.map(StreamId::Num))
                .unwrap_or(StreamId::Num(0));
            let ssrc = sess.current_audio_ssrc.unwrap_or(0);
            let _ = send_text(
                &mut sess.ws,
                &SubscribeRequest::audio(stream_id.clone(), u64::from(ssrc)).to_json(),
            )
            .await;
            sess.last_audio_stream = Some(stream_id);
        }
        _ => {}
    }
}
