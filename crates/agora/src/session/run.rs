//! 主循环：`record` 的收流编排、重连、换轨判定与收尾。

use std::sync::Arc;
use std::time::Duration;

use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtcp::transport_feedbacks::transport_layer_nack::{
    nack_pairs_from_sequence_numbers, TransportLayerNack,
};
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use webrtc::media_stream::track_remote::TrackRemote;

use crate::rtp::RtpPacket;
use crate::segment::SEGMENT_CHECK_MS;
use crate::signal::{
    leave_json, parse_signal, ping_json, rand_hex, renew_token_json, video_high_stream_json,
    SignalError, SignalEvent, StreamId, SubscribeRequest, PING_INTERVAL_SECS, READ_TIMEOUT_SECS,
};
use vigilrec_contract::{MediaEnd, PartBoundary, PartRef, PartSealed, StreamEnd};
use vigilrec_net::NetError;

use super::*;

use super::recv::{clamp_audio_drift, spawn_poller, AudioSink, FinishedVideo, VideoSink};
use super::signal::NextText;
use super::signal::{
    establish_session, fetch_ap_ticket_with_retry, send_text, uid_modes_for, warm_connection,
    TicketReq, WarmSession, HOT_STANDBY_SECS,
};
use super::split::{
    concat_muxed, drain_mux, enqueue_ready_parts, handle_mux_done, mux_all_parts, place_segments,
    spawn_mux_worker, MuxDoneRx,
};
use super::{NACK_INTERVAL_MS, NACK_MAX_PAIRS};

/// token 剩余寿命超过它就不安排「进房 35s 提前刷新」。
///
/// 这个提前刷新是为「平台 token 只有约 60s、网关提前 30s 发 `will_expire`」的
/// 场景准备的（见 [`EARLY_REFRESH_SECS`]）。kiwi 签发的 007e token 寿命是 24h，
/// 按 35s 去刷新只会拿到同一枚缓存 token，白打一次平台接口并刷一条
/// 「平台仍返回同一枚 token」的 WARN。剩余寿命充足时改为依赖网关的
/// `will_expire` 事件（长 token 通常不会发）。
const EARLY_REFRESH_LONG_TOKEN_SECS: i64 = 300;

/// 音频最近一次收包在多少秒内才算「活跃」，用于切分闸门。
///
/// 主播静音/上游停发音频时音频 Ogg 不会增长；若此时正好到 `max_duration` 阈值，
/// 切出的新 part 会整片无音频并触发全平台音轨闸门。静默期间延迟切分，等音频
/// 恢复后的下一个 IDR 再切。
const AUDIO_SPLIT_GATE_SECS: u64 = 2;

async fn recv_mux_done(
    rx: &mut MuxDoneRx,
    pending: usize,
) -> Option<Result<PartBoundary, DriveError>> {
    if pending == 0 {
        std::future::pending().await
    } else {
        rx.recv().await
    }
}

/// 删除本场裸视频 `.h264`、剩余音频 `.ogg` 与封装中间文件（`.agora-part-*.mp4`、concat 列表）。
/// 只动调用方传入的本次路径与 Agora 自有隐藏临时名，不碰同目录其它成品 mp4。
fn clean_agora_intermediates(
    work_dir: &std::path::Path,
    raw_parts: &[std::path::PathBuf],
    audio_parts: &[(u32, std::path::PathBuf)],
) {
    for p in raw_parts {
        let _ = std::fs::remove_file(p);
    }
    for (_, p) in audio_parts {
        let _ = std::fs::remove_file(p);
    }
    if let Ok(rd) = std::fs::read_dir(work_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if (name.starts_with(".agora-part-") && name.ends_with(".mp4"))
                || name == ".agora-concat.txt"
            {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

fn live_part_sealed(raw: &ReadyPart) -> PartSealed {
    PartSealed {
        run_id: 0,
        part_no: raw.part_no,
        media_path: raw.path.clone(),
        index_path: raw.path.with_extension("idx"),
        started_ms: raw.started_ms,
        ended_ms: raw.ended_ms,
        bytes: raw.bytes,
        duration_ms: u64::try_from(raw.ended_ms.saturating_sub(raw.started_ms)).unwrap_or(0),
        container: "ts".to_string(),
        split_reason: raw.split_reason,
    }
}

fn live_part_ref(path: std::path::PathBuf, started_ms: i64, part_no: u32) -> PartRef {
    PartRef {
        run_id: 0,
        part_no,
        index_path: path.with_extension("idx"),
        media_path: path,
        started_ms,
        container: "ts".to_string(),
    }
}

/// 实时 TS 分片封口直接上报 engine：缺音频的片立即删除并拒绝产出无音轨文件。
fn emit_live_boundary(
    job: &AgoraJob,
    mut raw: ReadyPart,
    audio_ok: bool,
    final_seal: bool,
    next_ref: Option<PartRef>,
) -> Result<(), DriveError> {
    if !audio_ok {
        let _ = std::fs::remove_file(&raw.path);
        return Err(StreamEnd::infra(
            MediaEnd::Transient,
            "agora.missing_audio",
            format!("Agora 分片 {} 缺少音频轨，拒绝产出无音轨分片", raw.part_no),
        ));
    }
    // 关闭合并时 part0 走单片模板（无 `-P` 后缀）：一旦还要继续出下一片，
    // 先把 part0 改名 `-P01`，否则续片会出现 `-P02` 空档。封口回调会把
    // 台账 media_path 同步成新名。
    if raw.part_no == 0 && !final_seal {
        let (media, _index) =
            vigilrec_state::layout::promote_part0_files(&raw.path, &raw.path.with_extension("idx"));
        raw.path = media;
    }
    let sealed = live_part_sealed(&raw);
    let boundary = if final_seal {
        PartBoundary::final_seal(sealed)
    } else {
        let Some(next) = next_ref else {
            return Err(StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.part",
                "Agora 实时分片切分缺少下一片路径".to_string(),
            ));
        };
        PartBoundary::rotate(sealed, next)
    };
    if let Some(hook) = &job.on_part {
        hook(&boundary);
    }
    Ok(())
}

fn audio_active_for_split(audio: &AudioSink) -> bool {
    audio.last_seen().is_some_and(|t| {
        vigilrec_config::clock::mono().duration_since(t)
            <= Duration::from_secs(AUDIO_SPLIT_GATE_SECS)
    })
}

/// 是否/何时安排一次提前刷新。
///
/// - token 解析不出过期时间（未知格式）：保守按老行为，35s 后刷新；
/// - 剩余寿命 > [`EARLY_REFRESH_LONG_TOKEN_SECS`]：不安排；
/// - 否则 35s 后刷新（短 token 的正常续期节奏）。
fn early_refresh_deadline(token: &str) -> Option<tokio::time::Instant> {
    let Some(exp) = crate::signal::token_expire_at(token) else {
        return Some(tokio::time::Instant::now() + Duration::from_secs(EARLY_REFRESH_SECS));
    };
    let now = vigilrec_config::clock::wall_secs();
    let remaining = exp - now;
    if remaining > EARLY_REFRESH_LONG_TOKEN_SECS {
        tracing::debug!(
            remaining_secs = remaining,
            "token 剩余寿命充足，不安排提前刷新"
        );
        return None;
    }
    Some(tokio::time::Instant::now() + Duration::from_secs(EARLY_REFRESH_SECS))
}

/// 一轮连接的结束方式（`record` 的外层重进房循环用它区分）。
#[derive(Debug, Clone, Copy)]
pub(super) enum RoundEnd {
    /// 用户停止 / 取消。
    Stop,
    /// 换轨或静默未恢复，需要重连并续 part。
    Rejoin,
}

pub async fn record(job: AgoraJob) -> Result<AgoraResult, DriveError> {
    // 引擎流式录制（on_part）走实时单文件 TS：可见日期目录由 TS hub 首帧时建。
    let live_ts = job.on_part.is_some() && !job.is_live();
    if !live_ts {
        tokio::fs::create_dir_all(&job.work_dir)
            .await
            .map_err(|e| {
                StreamEnd::infra(
                    MediaEnd::Fatal,
                    "agora.io",
                    format!("创建工作目录失败：{e}"),
                )
            })?;
    }
    // 云代理开关（`agora.cloud_proxy`）直接由 establish_session 在 AP 选路时
    // 使用（service_ids=[11,18] + TURN relay + 失败回退直连），不再单独探测。

    // Swag(475) 的 uid 可能是 UUID，密语(474) 则把数字 uid 按字符串签名。
    // 对齐 Go（`pionrec.go:327-347`）：数字 uid 先走数字路径，join 被判身份
    // 不匹配（error_code=14）再回退字符串；`string_uid` 直接走字符串。
    let uid_attempts = uid_modes_for(&job.plan);
    let mut uid_i = 0usize;
    let mut uid = uid_attempts[0].clone();

    // 落盘器跨「重进房」复用：换轨时只换连接，已经写出的 part 序号与音轨
    // 序列必须继续，否则同一场直播会被拆成多个 run，归档也拼不回去。
    let start_secs = vigilrec_config::obs::now_wall_ms() as i64 / 1000;
    let ts_hub = if live_ts {
        Some(Arc::new(super::ts::TsHub::new()))
    } else {
        None
    };
    let mut video = if let Some(hub) = &ts_hub {
        VideoSink::new_ts(
            job.work_dir.clone(),
            job.host.clone(),
            start_secs,
            job.limits(),
            job.live_video_tx.clone(),
            job.live_fps_hint.clone(),
            super::recv::TsTarget {
                hub: Arc::clone(hub),
                part0: job.part0.clone(),
            },
        )
    } else {
        VideoSink::new(
            job.work_dir.clone(),
            job.host.clone(),
            start_secs,
            job.limits(),
            job.live_video_tx.clone(),
            job.live_fps_hint.clone(),
        )
    };
    // 首片已在 `VideoSink::new` 里打开；这里补挂进度镜像并立即公布一次，
    // 否则首片要等到第一次切片后面板才有字节数（不切片就永远是 0）。
    video.progress_path = job.progress_path.clone();
    if let Some(cur) = video.cur.clone() {
        video.publish_progress(&cur);
    }
    let mut audio = if let Some(hub) = &ts_hub {
        AudioSink::new_ts(
            job.work_dir.clone(),
            job.host.clone(),
            start_secs,
            job.live_audio_tx.clone(),
            Arc::clone(hub),
        )
    } else {
        AudioSink::new(
            job.work_dir.clone(),
            job.host.clone(),
            start_secs,
            job.live_audio_tx.clone(),
        )
    };
    // 非流式旧路径仍使用后台顺序 mux 队列（live_ts 直接上报 TS 分片，不投递）。
    let (mux_tx, mut mux_done_rx) =
        spawn_mux_worker(job.part0.clone(), job.ffmpeg.clone(), job.audio_mode);
    let mut pending_mux = 0usize;
    let mut rejoin_count = 0u32;

    // 「开录后」基线：首个关键帧对齐那一刻的累计计数。depack/reorder 的计数
    // 跨重进房累计不清零，最终账目用增量 post_* 回答「开录之后链路是否干净」
    // ——开局等 IDR 造成的 dropped 不计入（起始缺 1s 已豁免）。
    #[derive(Default)]
    struct PostStartBase {
        depack: Option<(u64, u64, u64, u64)>,
        reorder_rtx: Option<(u64, u64, u64)>,
        at: Option<tokio::time::Instant>,
    }
    let mut post_start_base = PostStartBase::default();
    macro_rules! mark_post_start {
        () => {
            if post_start_base.depack.is_none() {
                post_start_base.depack = Some(video.depack.stats());
                post_start_base.reorder_rtx = Some((
                    video.reorder.gaps(),
                    video.reorder.late(),
                    super::recv::rtx_seen(),
                ));
                post_start_base.at = Some(tokio::time::Instant::now());
            }
        };
    }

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
    // 首个后台分片 mux 失败原因：只记错不中断整场收流（单片坏掉不该停掉后续直播）。
    let mut mux_err: Option<DriveError> = None;
    let outcome: Result<(), DriveError> = loop {
        let attempt: Result<(), DriveError> = 'rejoin: loop {
            // ── 建连（AP 选路 → join_v3 → 首轮 on_add → answer → 订阅）──
            let mut sess = match establish_session(
                &plan,
                uid.clone(),
                &session_sid,
                &job.http,
                &job.cancel,
                job.cloud_proxy,
            )
            .await
            {
                Ok(s) => s,
                Err(e) => {
                    if is_transient_connect(&e.code) && !job.cancel.is_cancelled() {
                        rejoin_count = rejoin_count.saturating_add(1);
                        if rejoin_count > MAX_REJOIN {
                            break 'rejoin Err(e);
                        }
                        tracing::warn!(
                            attempt = rejoin_count,
                            code = %e.code,
                            context = %e.message,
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
            // 新视频 ssrc 到达后等 3 秒再判定（`pionrec.go:685-706`）：
            // 旧轨已停则同连接切轨（切新片、不重进房），否则视为大小流重复轨。
            let mut video_change_at: Option<tokio::time::Instant> = None;
            let mut pending_video_ssrc: Option<u32> = None;
            let mut video_track: Option<Arc<dyn TrackRemote>> = sess.video_track.clone();
            let mut media_ssrc: u32 = sess.media_ssrc;
            // RTCP（PLI/NACK）的 sender_ssrc 必须非零随机（对齐 pion interceptor
            // 的 `rand.Uint32()`，generator_interceptor.go:157）：网关校验过 0，
            // 会静默丢弃整条反馈——NACK 实测 rtx 恒 0，PLI 也带 0 时丢包后只能
            // 干等 IDR 超时重进房。统一用连接级随机 SSRC。
            let mut rtcp_sender_ssrc = sess.rtcp_sender_ssrc;
            // establish 里已经发出首轮订阅；outbox 只留给后续要补发的报文。
            let mut outbox: std::collections::VecDeque<String> = std::collections::VecDeque::new();
            let mut last_video_stream: Option<StreamId> = sess.last_video_stream.clone();
            let mut last_audio_stream: Option<StreamId> = sess.last_audio_stream.clone();
            let mut audio_preset = sess.audio_preset;
            // 主播是否明确处于视频静音态（`mute_video`）。静音期间无帧落盘是预期行为，
            // 静默重订阅/重进房的日志据此降级，不刷 WARN；解除静音后恢复原判断。
            let mut host_video_muted = sess.host_video_muted;
            let mut last_signal_at = tokio::time::Instant::now();
            let mut read_deadline_at = signal_read_deadline(last_signal_at);

            let mut ping_at = tokio::time::Instant::now() + Duration::from_secs(PING_INTERVAL_SECS);
            let mut pli_at = tokio::time::Instant::now() + Duration::from_secs(PLI_INTERVAL_SECS);
            // 丢洞后的紧急关键帧请求时刻。`None` = 当前没有未处理的洞。
            let mut gap_pli_at: Option<tokio::time::Instant> = None;
            // 等 IDR 的升级状态：见「洞」时起算，跨过一次重订阅后继续计时。
            // `None` = 现在没在等 IDR。idr_wait_resub = 本轮已做过 1 次重订阅。
            let mut idr_wait_since: Option<tokio::time::Instant> = None;
            let mut idr_wait_resub = false;
            let mut nack_at = tokio::time::Instant::now() + Duration::from_millis(NACK_INTERVAL_MS);
            let mut check_at = tokio::time::Instant::now();
            let mut resub_count = 0u32;
            // 音频看门狗：视频在正常出帧但音频长时间没有任何包（例如主播静音
            // 态进房后解除静音、网关没补发 on_add/on_add 丢了订阅记录）时，
            // 定期补发音频订阅，带退避上限，避免刷屏。
            let mut audio_resub_at = tokio::time::Instant::now() + Duration::from_secs(10);
            let mut audio_resub_backoff_secs: u64 = 10;
            let mut audio_silent_logged = false;
            // 静默判定用「已落盘帧数」而不是「最后收包时刻」：丢包后解包器进入
            // 修复态，RTP 包还在到、但除 IDR 外全被丢弃——按收包时间判永远
            // 不静默，文件不再增长却一直显示「正在录制」（多彩实测 6 分钟只写
            // 7 帧且无任何恢复动作）。
            let mut last_frame_count = 0u64;
            let mut last_frame_at = tokio::time::Instant::now();
            let mut first_frame_deadline =
                tokio::time::Instant::now() + Duration::from_secs(FIRST_FRAME_TIMEOUT_SECS);
            let mut publisher_deadline =
                tokio::time::Instant::now() + Duration::from_secs(NO_PUBLISHER_TIMEOUT_SECS);
            let mut started = false;
            // 热备切换后若音频超前墙钟，跳过若干个包把漂移夹回 ±30ms。
            let mut skip_audio_packets = 0u32;
            // 提前续期：旧连接还在正常收流时就并行准备下一条连接（热备），
            // 拿到新身份后不必等 `will_expire` 再动手；长寿命 token 不安排
            // （见 [`early_refresh_deadline`]）。
            let mut early_refresh_at: Option<tokio::time::Instant> =
                early_refresh_deadline(&plan.token);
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
                        send_failed = Some(StreamEnd::infra(
                            MediaEnd::Transient,
                            "agora.ws",
                            format!("WS 发送失败：{e}"),
                        ));
                        break;
                    }
                }
                if let Some(end) = send_failed {
                    // WS 已断，心跳与订阅都发不出去；按重进房恢复，part 继续。
                    tracing::warn!(code = %end.code, context = %end.message, "WS 发送失败，重新进房续录");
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
                    Mux(Option<Result<PartBoundary, DriveError>>),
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
                    m = recv_mux_done(&mut mux_done_rx, pending_mux) => Ev::Mux(m),
                    () = async move {
                        match early_refresh_at {
                            Some(t) => tokio::time::sleep_until(t).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => Ev::EarlyRefresh,
                    () = tokio::time::sleep_until(next_wake(
                        ping_at,
                        pli_at,
                        nack_at,
                        check_at,
                        read_deadline_at,
                    )) => Ev::Tick,
                };

                match ev {
                    Ev::Cancel => break Ok(RoundEnd::Stop),
                    Ev::Mux(msg) => {
                        if let Err(e) = handle_mux_done(msg, &mut pending_mux, job.on_part.as_ref())
                        {
                            tracing::warn!(error = %e, "分片后台封装失败，跳过该片继续收流录制");
                            if mux_err.is_none() {
                                mux_err = Some(e);
                            }
                        }
                    }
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
                        // 网关会在主播换编码/换档时下发 RTP 能力变化。它决定了后续
                        // RTP 的 pt/编码是否还与我们声明的 102 一致，必须能溯源。
                        if text.contains("on_rtp_capability_change") {
                            tracing::info!(
                                raw = %text.chars().take(800).collect::<String>(),
                                "RTP 能力变化报文"
                            );
                        }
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
                                // 已停来决定 rejoin（`pionrec.go:672-707`）。这里同连接
                                // 动态绑定新 ssrc（rtc 补丁），3 秒后旧轨已停就本地切轨。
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
                                    pending_video_ssrc = Some(ssrc32);
                                    tracing::info!(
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
                                    if audio_preset {
                                        // 预置兜底命中了真实 ssrc：绑定已成立，
                                        // 但订阅 stream_id 当时是猜的，按真实值补发一次。
                                        audio_preset = false;
                                        last_audio_stream = Some(stream_id.clone());
                                        outbox.push_back(
                                            SubscribeRequest::audio(stream_id, ssrc_id).to_json(),
                                        );
                                    }
                                    continue;
                                }
                                if audio_preset && ssrc32 != 0 {
                                    // 预置的是兜底 ssrc，真实 ssrc 由 rtc 补丁动态
                                    // 绑定（不再重进房重建 answer），记住真实值并补订阅。
                                    crate::signal::remember_audio_ssrc(ssrc32);
                                    tracing::info!(
                                        preset = ?current_audio_ssrc,
                                        real = ssrc32,
                                        "主播音频真实 ssrc 与预置不一致，同连接切换"
                                    );
                                    audio_preset = false;
                                    current_audio_ssrc = Some(ssrc32);
                                    audio.reset_rtp_clock();
                                    audio_ended = false;
                                    last_audio_stream = Some(stream_id.clone());
                                    outbox.push_back(
                                        SubscribeRequest::audio(stream_id, ssrc_id).to_json(),
                                    );
                                    continue;
                                }
                                crate::signal::remember_audio_ssrc(ssrc32);
                                last_audio_stream = Some(stream_id.clone());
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
                                } else {
                                    let now_std = vigilrec_config::clock::mono();
                                    let silent = audio.last_seen().is_none_or(|t| {
                                        now_std.duration_since(t) > Duration::from_secs(2)
                                    });
                                    if audio_ended || silent {
                                        tracing::info!(
                                            old = ?current_audio_ssrc,
                                            new = ssrc32,
                                            "主播音频切轨（旧轨已停），同连接切换 ssrc"
                                        );
                                        current_audio_ssrc = Some(ssrc32);
                                        audio.reset_rtp_clock();
                                        audio_ended = false;
                                        audio_silent_logged = false;
                                        audio_resub_backoff_secs = 10;
                                        audio_resub_at =
                                            tokio::time::Instant::now() + Duration::from_secs(10);
                                    } else {
                                        tracing::debug!(
                                            old = ?current_audio_ssrc,
                                            new = ssrc32,
                                            "忽略重复音频轨（旧轨仍在出包）"
                                        );
                                    }
                                }
                            }
                            SignalEvent::UnmuteAudio { uid }
                                if sess.host_uid.is_none_or(|want| uid == want) =>
                            {
                                let stream_id = last_audio_stream
                                    .clone()
                                    .or_else(|| sess.host_uid.map(StreamId::Num))
                                    .unwrap_or(StreamId::Num(0));
                                let ssrc = current_audio_ssrc.unwrap_or(0);
                                tracing::info!(
                                    uid,
                                    ?stream_id,
                                    ssrc,
                                    "主播音频解除静音，补发音频订阅"
                                );
                                last_audio_stream = Some(stream_id.clone());
                                outbox.push_back(
                                    SubscribeRequest::audio(stream_id, u64::from(ssrc)).to_json(),
                                );
                            }
                            SignalEvent::MuteAudio { uid }
                                if sess.host_uid.is_none_or(|want| uid == want) =>
                            {
                                tracing::info!(uid, "主播音频静音（等待 unmute 或新 ssrc）");
                            }
                            SignalEvent::MuteVideo { uid }
                                if sess.host_uid.is_none_or(|want| uid == want) =>
                            {
                                host_video_muted = true;
                                tracing::info!(uid, "主播视频静音");
                            }
                            SignalEvent::UnmuteVideo { uid }
                                if sess.host_uid.is_none_or(|want| uid == want) =>
                            {
                                host_video_muted = false;
                                tracing::info!(uid, "主播视频解除静音");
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
                                break Err(StreamEnd::infra(
                                    MediaEnd::Fatal,
                                    "agora.banned",
                                    format!("网关封禁（error_code={code}）"),
                                ));
                            }
                            SignalEvent::Joined { .. } | SignalEvent::Other => {}
                            // 上面带 uid 守卫的静音事件：非主播的忽略。
                            SignalEvent::UnmuteAudio { .. }
                            | SignalEvent::MuteAudio { .. }
                            | SignalEvent::MuteVideo { .. }
                            | SignalEvent::UnmuteVideo { .. } => {}
                        }
                    }
                    Ev::Refresh(Some(Ok(p))) => {
                        refresh_inflight = false;
                        last_refresh_at = Some(tokio::time::Instant::now());
                        let token_changed = p.token != plan.token;
                        let uid_changed = p.uid_str != plan.uid_str;
                        tracing::info!(token_changed, uid_changed, "平台 token 已刷新");
                        if !token_changed && !uid_changed {
                            // 长寿命 token（kiwi 签发 24h）刷新必然同枚：这不是异常，
                            // 只是平台端缓存没变，降到 info，别按告警刷屏。
                            let now_secs = vigilrec_config::clock::wall_secs();
                            let remaining =
                                crate::signal::token_expire_at(&plan.token).map(|e| e - now_secs);
                            match remaining {
                                Some(r) if r > EARLY_REFRESH_LONG_TOKEN_SECS => tracing::info!(
                                    remaining_secs = r,
                                    "平台刷新返回同一枚长寿命 token，按到期时间续期"
                                ),
                                _ => {
                                    tracing::warn!("平台仍返回同一枚 token，等待到期后重进房")
                                }
                            }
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
                            let job_cloud_proxy = job.cloud_proxy;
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
                                        job_cloud_proxy,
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
                                audio.reset_rtp_clock();
                                // 热备切换把 reorder 计数清零（RtpReorder::new），
                                // 「开录后」基线失效；清空后下面的 mark_post_start!() 重取。
                                post_start_base.depack = None;
                                post_start_base.reorder_rtx = None;
                                let old = std::mem::replace(&mut sess, next_sess);
                                current_video_ssrc = sess.current_video_ssrc;
                                current_audio_ssrc = sess.current_audio_ssrc;
                                video_track = sess.video_track.clone();
                                media_ssrc = sess.media_ssrc;
                                rtcp_sender_ssrc = sess.rtcp_sender_ssrc;
                                last_video_stream = sess.last_video_stream.clone();
                                last_audio_stream = sess.last_audio_stream.clone();
                                audio_preset = sess.audio_preset;
                                host_video_muted = sess.host_video_muted;

                                let mut emit_err: Option<DriveError> = None;
                                let mut split_seen = false;
                                for (is_video, pkt) in buffered {
                                    if is_video {
                                        if current_video_ssrc != Some(pkt.ssrc) {
                                            continue;
                                        }
                                        video.set_split_allowed(audio_active_for_split(&audio));
                                        if video.push(pkt).is_some() {
                                            split_seen = true;
                                            let had_audio = audio.current_has_audio();
                                            audio.follow(
                                                video.planner.index(),
                                                video.current_name_secs(),
                                            );
                                            let emit_res = if live_ts {
                                                let next_ref = video.current_ts_path().map(|p| {
                                                    live_part_ref(
                                                        p,
                                                        video.current_part_started_ms(),
                                                        video.planner.index().saturating_sub(1),
                                                    )
                                                });
                                                let mut res = Ok(());
                                                let mut emitted = false;
                                                for raw in video.drain_sealed() {
                                                    emitted = true;
                                                    res = emit_live_boundary(
                                                        &job,
                                                        raw,
                                                        had_audio,
                                                        false,
                                                        next_ref.clone(),
                                                    );
                                                    if res.is_err() {
                                                        break;
                                                    }
                                                }
                                                if res.is_ok() && !emitted && !had_audio {
                                                    res = Err(StreamEnd::infra(
                                                        MediaEnd::Transient,
                                                        "agora.missing_audio",
                                                        "Agora 分片缺少音频轨，拒绝产出无音轨分片"
                                                            .to_string(),
                                                    ));
                                                }
                                                res
                                            } else {
                                                enqueue_ready_parts(
                                                    &job,
                                                    video.drain_sealed(),
                                                    &mut audio,
                                                    false,
                                                    &mux_tx,
                                                    &mut pending_mux,
                                                )
                                            };
                                            if let Err(e) = emit_res {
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
                                // 热备切换后帧计数沿用旧连接的进度，静默计时重起，
                                // 否则切换瞬间会把「上一连接最后落盘的帧」当成刚有画面。
                                last_frame_count = video.frames;
                                last_frame_at = now;
                                video_ended = false;
                                audio_ended = false;
                                video_change_at = None;
                                pending_video_ssrc = None;
                                audio_resub_at = now + Duration::from_secs(10);
                                audio_resub_backoff_secs = 10;
                                audio_silent_logged = false;
                                outbox.clear();
                                renewed_ok = false;
                                ticket_inflight = false;
                                started = started || video.is_started();
                                mark_post_start!();
                                first_frame_deadline =
                                    now + Duration::from_secs(FIRST_FRAME_TIMEOUT_SECS);
                                publisher_deadline =
                                    now + Duration::from_secs(NO_PUBLISHER_TIMEOUT_SECS);
                                early_refresh_at = early_refresh_deadline(&plan.token);
                                tracing::info!(
                                    uid = sess.join_uid,
                                    bytes = video.bytes,
                                    "热备连接已接管，续期无空档"
                                );
                                let _ = old.pc.close().await;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    code = %e.code,
                                    context = %e.message,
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
                            // 刚拿到视频轨就主动要一个关键帧：网关在订阅后不会
                            // 主动补 IDR，周期 PLI 要等 join+3s、gap-PLI 还要
                            // 先见洞再等 300ms 宽限——白等几秒（实测起录 9.6s）。
                            if media_ssrc != 0 {
                                let pli = PictureLossIndication {
                                    sender_ssrc: rtcp_sender_ssrc,
                                    media_ssrc,
                                };
                                if let Err(e) = track.write_rtcp(vec![Box::new(pli)]).await {
                                    tracing::debug!(error = %e, "首个 PLI 发送失败");
                                } else {
                                    tracing::info!("视频轨到手，立即发 PLI 请求关键帧");
                                }
                            }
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
                            video.set_split_allowed(audio_active_for_split(&audio));
                            let split = video.push(pkt);
                            // 检测到洞即武装：NACK 已由下方周期请求重传，这里给
                            // 100ms 宽限（RTX 大概率秒到；实测 RTX 常不回包，300ms
                            // 宽限白等 → 2026-12-15 砍到 100ms）；到期洞仍在就发
                            // 紧急 PLI 催 IDR，让关键帧赶在 512 包缓冲 flush 之前
                            // 排队——等 flush（约 3.5s）才发 PLI 的话 IDR 只能在
                            // 修复态里白等，1 包丢失照样陪葬 4s GOP（实测 fps 13.85）。
                            if video.reorder.has_holes() && gap_pli_at.is_none() {
                                gap_pli_at = Some(tokio::time::Instant::now());
                            }
                            // 见洞即开始「等 IDR」计时（D 的起点，精确到洞出现那一刻）。
                            if started && video.reorder.has_holes() && idr_wait_since.is_none() {
                                idr_wait_since = Some(tokio::time::Instant::now());
                            }
                            if !started && video.is_started() {
                                started = true;
                                mark_post_start!();
                                idr_wait_since = None;
                                idr_wait_resub = false;
                                // 恢复出画面 = 上一轮断线/换轨已经恢复，连续重连计数清零。
                                rejoin_count = 0;
                                resub_count = 0;
                                // 静默计时从真开录这一刻起算（此前只有零星 P 帧被丢）。
                                last_frame_count = video.frames;
                                last_frame_at = tokio::time::Instant::now();
                                tracing::info!(bytes = video.bytes, "收到首个关键帧，开始录制");
                            }
                            if split.is_some() {
                                // 音频跟着视频的片序号切，边界必须一致。
                                let had_audio = audio.current_has_audio();
                                audio.follow(video.planner.index(), video.current_name_secs());
                                let emit_res = if live_ts {
                                    let next_ref = video.current_ts_path().map(|p| {
                                        live_part_ref(
                                            p,
                                            video.current_part_started_ms(),
                                            video.planner.index().saturating_sub(1),
                                        )
                                    });
                                    let mut res = Ok(());
                                    let mut emitted = false;
                                    for raw in video.drain_sealed() {
                                        emitted = true;
                                        res = emit_live_boundary(
                                            &job,
                                            raw,
                                            had_audio,
                                            false,
                                            next_ref.clone(),
                                        );
                                        if res.is_err() {
                                            break;
                                        }
                                    }
                                    if res.is_ok() && !emitted && !had_audio {
                                        res = Err(StreamEnd::infra(
                                            MediaEnd::Transient,
                                            "agora.missing_audio",
                                            "Agora 分片缺少音频轨，拒绝产出无音轨分片".to_string(),
                                        ));
                                    }
                                    res
                                } else {
                                    // 投递后台 mux，完成后由主循环上报，不阻塞收包。
                                    enqueue_ready_parts(
                                        &job,
                                        video.drain_sealed(),
                                        &mut audio,
                                        false,
                                        &mux_tx,
                                        &mut pending_mux,
                                    )
                                };
                                if let Err(e) = emit_res {
                                    break Err(e);
                                }
                            }
                            // 分辨率变化不在这里重进房：源已锁高流，参数变化只观测
                            // （`ParamWatcher` 在 `push` 里告警），继续同片续写。
                        } else {
                            // 同连接音频轨自动接管：rtc 补丁按 PT 把新 SSRC 绑到了
                            // 同一个音频 receiver，但主循环只写当前 ssrc。旧音频轨
                            // 可能已静音/切轨（或预置 ssrc 未命中），此时直接切换到
                            // 真实包 ssrc 并补发订阅，不再为此重进房。
                            if current_audio_ssrc == Some(pkt.ssrc) {
                                // 真实包命中了当前 ssrc：预置标记完成使命，后续新
                                // ssrc 只按「旧轨静默」判定，避免重复包误切。
                                audio_preset = false;
                            } else {
                                let old_silent = audio_preset
                                    || current_audio_ssrc.is_none()
                                    || audio_ended
                                    || audio.last_seen().is_none_or(|t| {
                                        vigilrec_config::clock::mono().duration_since(t)
                                            > Duration::from_secs(2)
                                    });
                                if pkt.ssrc == 0 || !old_silent {
                                    continue;
                                }
                                let old = current_audio_ssrc;
                                current_audio_ssrc = Some(pkt.ssrc);
                                audio.reset_rtp_clock();
                                audio_preset = false;
                                audio_ended = false;
                                crate::signal::remember_audio_ssrc(pkt.ssrc);
                                let stream_id = last_audio_stream
                                    .clone()
                                    .or_else(|| sess.host_uid.map(StreamId::Num))
                                    .unwrap_or(StreamId::Num(0));
                                last_audio_stream = Some(stream_id.clone());
                                outbox.push_back(
                                    SubscribeRequest::audio(stream_id, u64::from(pkt.ssrc))
                                        .to_json(),
                                );
                                tracing::info!(
                                    old = ?old,
                                    real = pkt.ssrc,
                                    "音频轨同连接接管真实 ssrc"
                                );
                            }
                            if audio_silent_logged {
                                audio_silent_logged = false;
                                audio_resub_backoff_secs = 10;
                            }
                            // 视频首帧（IDR）之前、或换轨/重连暂停等新 IDR 期间不写音频：
                            // 否则音轨会比画面早或晚一段，封装后整场音画不同步。
                            if !started || video.is_paused() {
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
                        if let Some(end) = signal_read_timeout_error(now, last_signal_at) {
                            // 20s 无任何入站报文：TCP 未察觉但连接已死，同样按重进房恢复。
                            tracing::warn!(code = %end.code, context = %end.message, "信令读超时，重新进房续录");
                            break Ok(RoundEnd::Rejoin);
                        }
                        // 新 ssrc 到达 3 秒后判定切轨（`pionrec.go:685-706`）：
                        // 旧轨已结束或静默 >2s 就同连接切新片续录（rtc 补丁已动态
                        // 绑定新 ssrc，不重进房）；旧轨仍在出帧则视为大小流重复轨。
                        if let Some(at) = video_change_at {
                            if now >= at {
                                video_change_at = None;
                                if let Some(new_ssrc) = pending_video_ssrc.take() {
                                    let now_std = vigilrec_config::clock::mono();
                                    let silent = video.last_seen().is_none_or(|t| {
                                        now_std.duration_since(t) > Duration::from_secs(2)
                                    });
                                    if video_ended || silent {
                                        let old = current_video_ssrc;
                                        current_video_ssrc = Some(new_ssrc);
                                        media_ssrc = new_ssrc;
                                        video_ended = false;
                                        resub_count = 0;
                                        idr_wait_since = None;
                                        idr_wait_resub = false;
                                        gap_pli_at = None;
                                        // 短时切轨不封片：沿用热备切换同一条安全路径，
                                        // 保留当前 part，新轨等首个 IDR 后续写同一文件。
                                        video.reset_for_switch();
                                        audio.reset_rtp_clock();
                                        post_start_base.depack = None;
                                        post_start_base.reorder_rtx = None;
                                        mark_post_start!();
                                        last_frame_count = video.frames;
                                        last_frame_at = now;
                                        if let (Some(track), true) =
                                            (video_track.as_ref(), media_ssrc != 0)
                                        {
                                            let pli = PictureLossIndication {
                                                sender_ssrc: rtcp_sender_ssrc,
                                                media_ssrc,
                                            };
                                            let _ = track.write_rtcp(vec![Box::new(pli)]).await;
                                        }
                                        tracing::info!(
                                            old = ?old,
                                            new = new_ssrc,
                                            part = video.planner.index(),
                                            "主播视频切轨（旧轨已停），同 part 续录"
                                        );
                                    } else {
                                        tracing::info!(
                                            ssrc = ?current_video_ssrc,
                                            pending = new_ssrc,
                                            "忽略重复视频轨（旧轨仍在出帧）"
                                        );
                                    }
                                }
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
                                    sender_ssrc: rtcp_sender_ssrc,
                                    media_ssrc,
                                };
                                if let Err(e) = track.write_rtcp(vec![Box::new(pli)]).await {
                                    tracing::debug!(error = %e, "发送 PLI 失败");
                                }
                            }
                            pli_at = now + Duration::from_secs(PLI_INTERVAL_SECS);
                        }
                        // 丢洞后的紧急 PLI：见洞武装，100ms 宽限（给 NACK/RTX
                        // 一次机会）后仍缺就发。洞在缓冲挂着（未 flush、未进
                        // 修复态）也发：提前催 IDR 让它赶在 flush 前排队，flush
                        // 一出洞 IDR 紧随其后，修复态只吞洞前残帧而非整个 GOP。
                        if let Some(at) = gap_pli_at {
                            if now >= at {
                                let holes = video.reorder.has_holes();
                                if holes || video.depack.is_damaged() {
                                    if let (Some(track), true) =
                                        (video_track.as_ref(), media_ssrc != 0)
                                    {
                                        let pli = PictureLossIndication {
                                            sender_ssrc: rtcp_sender_ssrc,
                                            media_ssrc,
                                        };
                                        if let Err(e) = track.write_rtcp(vec![Box::new(pli)]).await
                                        {
                                            tracing::debug!(error = %e, "紧急 PLI 发送失败");
                                        }
                                        tracing::debug!(
                                            rtx = super::recv::rtx_seen(),
                                            holes = video.reorder.has_holes(),
                                            "检测到丢包洞，已加发 PLI 请求关键帧"
                                        );
                                    }
                                    gap_pli_at = Some(now + Duration::from_millis(100));
                                } else {
                                    gap_pli_at = None;
                                }
                            }
                        }
                        if now >= nack_at {
                            nack_at = now + Duration::from_millis(NACK_INTERVAL_MS);
                            // 主动 NACK（等价 pion ConfigureNack interceptor）：
                            // 把重排窗口里还挂着的洞按 100ms 节流报给网关，网关
                            // 从缓存里用 RTX（103）补包。没有它，`rtcp-fb nack`
                            // 协商了也空转——SFU 收不到请求就永不重传，一个 FU-A
                            // 帧丢一包就进修复态扔掉整段（多彩实测 dropped 8935
                            // vs nalus 3362、rtx=0）。
                            if let (Some(track), true) = (video_track.as_ref(), media_ssrc != 0) {
                                let missing = video.reorder.missing_seqs();
                                if !missing.is_empty() {
                                    let pairs = nack_pairs_from_sequence_numbers(&missing);
                                    let nack = TransportLayerNack {
                                        sender_ssrc: rtcp_sender_ssrc,
                                        media_ssrc,
                                        nacks: pairs.into_iter().take(NACK_MAX_PAIRS).collect(),
                                    };
                                    if let Err(e) = track.write_rtcp(vec![Box::new(nack)]).await {
                                        tracing::debug!(error = %e, "发送 NACK 失败");
                                    }
                                }
                            }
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
                                    break Err(StreamEnd::infra(MediaEnd::NoPublisher, "agora.no_publisher",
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
                                break Err(StreamEnd::infra(
                                    MediaEnd::StreamEnded,
                                    "agora.no_frame",
                                    format!("进房成功但 {FIRST_FRAME_TIMEOUT_SECS} 秒内没有视频帧"),
                                ));
                            }
                            if started {
                                // 以「真正落盘的帧数」推进静默计时：包到了但全被
                                // 解包器丢弃时，文件不涨却永远不会被判静默。
                                if video.frames != last_frame_count {
                                    last_frame_count = video.frames;
                                    last_frame_at = now;
                                    resub_count = 0;
                                    // 帧在落盘 = IDR 已填洞 → 等 IDR 的计时清掉。
                                    idr_wait_since = None;
                                    idr_wait_resub = false;
                                } else {
                                    let idle = now.duration_since(last_frame_at).as_secs_f64();
                                    if idle >= VIDEO_STALL_SEC {
                                        if resub_count >= MAX_STALL_RESUB {
                                            // 重订阅救不回来：换一整条连接。与换轨同一条
                                            // 恢复路径，避免把「主播上下麦」误判成整场失败。
                                            break Ok(RoundEnd::Rejoin);
                                        }
                                        resub_count = resub_count.saturating_add(1);
                                        // 区分「没有包」与「包在到但全被丢弃」：
                                        // pkt_idle 小 → 解包器/PT/修复态问题；
                                        // pkt_idle 与 idle 接近 → 网关/连接层面不再推流。
                                        let pkt_idle = video
                                            .last_seen()
                                            .map(|t| {
                                                vigilrec_config::clock::mono()
                                                    .duration_since(t)
                                                    .as_secs_f64()
                                            })
                                            .unwrap_or(-1.0);
                                        let (nalus, dropped, losses, recoveries) =
                                            video.depack.stats();
                                        let log = |warn: bool| {
                                            if warn {
                                                tracing::warn!(
                                                    idle,
                                                    resub_count,
                                                    frames = video.frames,
                                                    bytes = video.bytes,
                                                    pkt_idle,
                                                    nalus,
                                                    dropped,
                                                    losses,
                                                    recoveries,
                                                    gaps = video.reorder.gaps(),
                                                    late = video.reorder.late(),
                                                    buffered = video.reorder.buffered(),
                                                    rtx = super::recv::rtx_seen(),
                                                    ssrc = ?current_video_ssrc,
                                                    "视频静默（无新帧落盘），重新请求关键帧并重订阅"
                                                );
                                            } else if host_video_muted {
                                                tracing::debug!(
                                                    idle,
                                                    resub_count,
                                                    frames = video.frames,
                                                    pkt_idle,
                                                    resub = true,
                                                    "主播视频静音中，重订阅等待解除静音"
                                                );
                                            } else {
                                                tracing::debug!(
                                                    idle,
                                                    resub_count,
                                                    frames = video.frames,
                                                    pkt_idle,
                                                    resub = true,
                                                    "视频静默持续，再次重订阅"
                                                );
                                            }
                                        };
                                        log(resub_count <= 2 && !host_video_muted);
                                        // 只置订阅标志不重发报文没用：网关不会因为我们「忘了」
                                        // 就重发 `on_add_video_stream`。必须显式再要一次。
                                        if let Some(stream_id) = &last_video_stream {
                                            outbox.extend(video_high_stream_json(stream_id));
                                        }
                                        if media_ssrc != 0 {
                                            if let Some(track) = video_track.as_ref() {
                                                let pli = PictureLossIndication {
                                                    sender_ssrc: rtcp_sender_ssrc,
                                                    media_ssrc,
                                                };
                                                let _ = track.write_rtcp(vec![Box::new(pli)]).await;
                                            }
                                        }
                                    }
                                }
                            }
                            // 音频看门狗：视频在出帧但音频长时间没包（主播静音态
                            // 进房后解静音、网关丢了订阅记录等），周期补订阅；
                            // 退避 10s→20s→40s→60s 封顶，避免对静音房间刷信令。
                            if started && now >= audio_resub_at {
                                let silent = audio.last_seen().is_none_or(|t| {
                                    vigilrec_config::clock::mono().duration_since(t)
                                        > Duration::from_secs(10)
                                });
                                if silent {
                                    let stream_id = last_audio_stream
                                        .clone()
                                        .or_else(|| sess.host_uid.map(StreamId::Num))
                                        .unwrap_or(StreamId::Num(0));
                                    let ssrc = current_audio_ssrc.unwrap_or(0);
                                    if !audio_silent_logged {
                                        tracing::info!(
                                            ?stream_id,
                                            ssrc,
                                            video_frames = video.frames,
                                            "音频持续无包，补发音频订阅"
                                        );
                                        audio_silent_logged = true;
                                    } else {
                                        tracing::debug!(
                                            ?stream_id,
                                            ssrc,
                                            "音频仍无包，再次补发音频订阅"
                                        );
                                    }
                                    last_audio_stream = Some(stream_id.clone());
                                    outbox.push_back(
                                        SubscribeRequest::audio(stream_id, u64::from(ssrc))
                                            .to_json(),
                                    );
                                    audio_resub_at =
                                        now + Duration::from_secs(audio_resub_backoff_secs);
                                    audio_resub_backoff_secs =
                                        (audio_resub_backoff_secs * 2).min(60);
                                } else {
                                    audio_silent_logged = false;
                                    audio_resub_backoff_secs = 10;
                                    audio_resub_at = now + Duration::from_secs(10);
                                }
                            }
                            // D：等 IDR 升级。包在流但解包器等 IDR（丢洞无 RTX）时
                            // 只重订阅 + 发 PLI，不再重进房（旧逻辑 5s+5s 就换连接，
                            // 正是 12-17 无音频事故的触发源）；真正连包都没了由上面的
                            // 视频静默看门狗兜底。
                            if started && (video.reorder.has_holes() || video.depack.is_damaged()) {
                                let since = *idr_wait_since.get_or_insert(now);
                                let waited = now.duration_since(since).as_secs();
                                match idr_wait_action(waited, idr_wait_resub) {
                                    IdrWaitAction::KeepWaiting => {}
                                    IdrWaitAction::Resubscribe => {
                                        let first = !idr_wait_resub;
                                        idr_wait_resub = true;
                                        idr_wait_since = Some(now);
                                        if first {
                                            tracing::warn!(
                                                waited,
                                                "等 IDR 超时，重订阅视频流并再发 PLI"
                                            );
                                        } else {
                                            tracing::debug!(
                                                waited,
                                                "等 IDR 仍超时，重复订阅视频流并再发 PLI"
                                            );
                                        }
                                        if let Some(stream_id) = &last_video_stream {
                                            outbox.extend(video_high_stream_json(stream_id));
                                        }
                                        if media_ssrc != 0 {
                                            if let Some(track) = video_track.as_ref() {
                                                let pli = PictureLossIndication {
                                                    sender_ssrc: rtcp_sender_ssrc,
                                                    media_ssrc,
                                                };
                                                let _ = track.write_rtcp(vec![Box::new(pli)]).await;
                                            }
                                        }
                                    }
                                }
                            } else if idr_wait_since.is_some() {
                                // 洞愈合 / 修复态已退出 → 等 IDR 完成，清计时。
                                idr_wait_since = None;
                                idr_wait_resub = false;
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
                        break 'rejoin Err(StreamEnd::infra(
                            MediaEnd::Transient,
                            "agora.rejoin",
                            format!("连续 {rejoin_count} 次重进房仍未恢复画面"),
                        ));
                    }
                    // 短时换轨/静默重进房**不封片**：保留当前 part 继续写，直到
                    // max_duration/max_size 阈值才切。reset_for_switch 记暂停起点，
                    // 首帧恢复后 fps 分母扣除空档；音频同 part 在暂停期同步停写并重定
                    // RTP 时钟基线，避免重连空档造成音画错位。
                    video.reset_for_switch();
                    post_start_base.depack = None;
                    post_start_base.reorder_rtx = None;
                    audio.reset_rtp_clock();
                    if host_video_muted {
                        tracing::info!(
                            rejoin_count,
                            part = video.planner.index(),
                            "主播视频静音中，重新进房等待解除静音（同 part 续录）"
                        );
                    } else {
                        tracing::warn!(
                            rejoin_count,
                            part = video.planner.index(),
                            "Agora 换轨/静默，重新进房，同 part 续录"
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    continue 'rejoin;
                }
                Err(e) => {
                    // 网关偶发 `error_code=14`（UID_BANNED）不代表 token/身份失效：
                    // 重新选路会分配新的内部 uid，通常立刻就能进（实测换一次 AP
                    // 即成功）。数字 uid 还有「切字符串路径」这条外部回退，先让
                    // 它接管；没有别的 uid 走法时在这里重试，不能把整场判失败。
                    let has_alt_uid = uid_i + 1 < uid_attempts.len();
                    if e.code == "agora.join_rejected" && !has_alt_uid && !job.cancel.is_cancelled()
                    {
                        rejoin_count = rejoin_count.saturating_add(1);
                        if rejoin_count > MAX_REJOIN {
                            break 'rejoin Err(e);
                        }
                        tracing::warn!(
                            attempt = rejoin_count,
                            context = %e.message,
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
            Err(end) if end.code == "agora.join_rejected" && uid_i + 1 < uid_attempts.len() => {
                uid_i += 1;
                uid = uid_attempts[uid_i].clone();
                tracing::warn!(
                    attempt = uid_i + 1,
                    reason = %end.message,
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
    // 直播旁路：不落盘、不收尾封装，结束即返回（发送端 drop 让下游收到 EOF）。
    if job.is_live() {
        let _ = outcome;
        audio.close();
        return Ok(AgoraResult {
            parts: Vec::new(),
            output: None,
            segments: Vec::new(),
            video_bytes: video.bytes,
            audio_bytes: audio.bytes,
            frames: video.frames,
            rtp_first: video.rtp_first,
            rtp_last: video.rtp_last,
            wall_span_sec: video.wall_span(),
            streamed: true,
            part_count: 0,
        });
    }

    // 每场一条 INFO 帧账目：写入帧率、源头 RTP 时间跨度、丢包与恢复计数。
    // 「成品帧率低于平台标准（如 Agora 15fps）」的报告靠它一锤定音——
    // dropped/losses 高是链路丢包（接收端还有得修），全零则是源头编码率
    // 本身就低（接收端无帧可捞，如实呈现）。
    let (nalus, dropped, losses, recoveries) = video.depack.stats();
    let gaps = video.reorder.gaps();
    let late = video.reorder.late();
    let buffered = video.reorder.buffered();
    let rtx = super::recv::rtx_seen();
    let vbytes = video.bytes;
    // 「开录后」增量：从首个关键帧对齐到收尾，链路本身丢了多少。
    // 开录后 dropped/gaps 高 = 中途丢包且没被修复（要修 NACK/RTX）；
    // 全 0 = 开录后链路干净，画面流畅成立（起始 1s 内的豁免不计）。
    // 必须在 `video.finish()`（消费 video）之前取。
    let (post_nalus, post_dropped, post_losses, post_recoveries, post_gaps, post_late, post_rtx) =
        if let (Some((n, d, l, r)), Some((g, la, rt))) =
            (post_start_base.depack, post_start_base.reorder_rtx)
        {
            let (n2, d2, l2, r2) = video.depack.stats();
            (
                n2.saturating_sub(n),
                d2.saturating_sub(d),
                l2.saturating_sub(l),
                r2.saturating_sub(r),
                video.reorder.gaps().saturating_sub(g),
                video.reorder.late().saturating_sub(la),
                super::recv::rtx_seen().saturating_sub(rt),
            )
        } else {
            // 整场没有对齐出画面：增量无意义，全 0 由 nalus/dropped 总量说话。
            (0, 0, 0, 0, 0, 0, 0)
        };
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
    tracing::info!(
        frames,
        nalus,
        dropped,
        losses,
        recoveries,
        gaps,
        late,
        buffered,
        rtx,
        post_nalus,
        post_dropped,
        post_losses,
        post_recoveries,
        post_gaps,
        post_late,
        post_rtx,
        bytes = vbytes,
        wall_span = format!("{:.2}", session.wall_span),
        rtp_first = ?rtp_first,
        rtp_last = ?rtp_last,
        "会话帧账目（写入帧数 / 源头RTP跨度 / 丢包恢复计数 / 开录后增量）"
    );
    // 末片也要交给 engine（尾组不足 N 片时由合并收尾逻辑处理）。
    // 收流以错误结束（典型：重进房后主播已下播，`no_publisher`）但此前已录到
    // 分片时，同样要把末片封装并上报，否则下面按错误清理中间产物会把已录到
    // 的整片一起删掉、归档里什么都没有。只影响封装，不吞掉原错误（见 `outcome?`）。
    let has_recorded_parts = !parts.is_empty();
    if live_ts {
        if (outcome.is_ok() || has_recorded_parts) && mux_err.is_none() && !sealed.is_empty() {
            let audio_ok = audio.current_has_audio();
            for raw in sealed {
                if let Err(e) = emit_live_boundary(&job, raw, audio_ok, true, None) {
                    if mux_err.is_none() {
                        mux_err = Some(e);
                    }
                    break;
                }
            }
        }
    } else if job.on_part.is_some() && (outcome.is_ok() || has_recorded_parts) && mux_err.is_none()
    {
        // 必须先把当前 Ogg 封口：末片没有下一次 rotate 去触发 `follow`，
        // Ogg 还在打开的 writer 里、不在 `parts` 中，按序号取不到它就只剩
        // `take_path_for -> None`。
        audio.close();
        if let Err(e) =
            enqueue_ready_parts(&job, sealed, &mut audio, true, &mux_tx, &mut pending_mux)
        {
            mux_err = Some(e);
        }
    }
    // 等所有在途后台封装完成并上报完毕再返回，避免调用方提前收口台账或后台改文件。
    if let Err(e) = drain_mux(&mut pending_mux, &mut mux_done_rx, job.on_part.as_ref()).await {
        if mux_err.is_none() {
            mux_err = Some(e);
        }
    }
    let (audio_parts, audio_bytes) = audio.finish();
    let streamed = job.on_part.is_some();
    // 非流式旧路径：清理本次会话全部裸 `.h264` 与剩余 `.ogg` 残骸；实时 TS
    // 分片本身就是成品，绝不能删。
    if !live_ts && pending_mux == 0 && (streamed || outcome.is_err() || mux_err.is_some()) {
        clean_agora_intermediates(&job.work_dir, &parts, &audio_parts);
    }
    // 收流阶段的根错误优先返回，不被尾片闸门错误掩盖。
    outcome?;
    if let Some(e) = mux_err {
        return Err(e);
    }

    if parts.is_empty() {
        if live_ts && frames > 0 {
            return Err(StreamEnd::infra(
                MediaEnd::Transient,
                "agora.missing_audio",
                "Agora 会话有视频帧但始终没有音频轨，拒绝产出无音轨文件".to_string(),
            ));
        }
        return Err(StreamEnd::infra(
            MediaEnd::StreamEnded,
            "agora.empty",
            "会话结束但没有任何视频数据落盘".to_string(),
        ));
    }
    // 逐片封装：视频裸流 + 同序号 Ogg → 一个 mp4。
    // 不能把所有 Ogg 直接拼起来（ffmpeg 的 ogg demuxer 会
    // `failed to create or replace stream`，音轨只剩第一片）。
    let expected = session.wall_span;
    let (output, segments) = if streamed {
        (None, Vec::new())
    } else {
        let built = (|| -> Result<_, DriveError> {
            let muxed = mux_all_parts(&job, &parts, &part_stats, &audio_parts, session)?;
            // 配了切片阈值时，逐片就是最终 part——不再用 `-f segment` 二次切分：
            // 二次切分出来的分片 `avg_frame_rate` 会抖动（短片段甚至被探成 10/60fps），
            // 归档合并会误判「格式不一致」而拒绝合并，尾组永远留在 staging。
            if job.max_segment_sec > 0 && !job.part0.as_os_str().is_empty() {
                Ok((None, place_segments(&job, &muxed)?))
            } else {
                Ok((Some(concat_muxed(&job, &muxed, &parts[0])?), Vec::new()))
            }
        })();
        // 非 streamed 封装成功或失败都要清掉输入裸 `.h264`、剩余 `.ogg` 与封装中间临时文件。
        clean_agora_intermediates(&job.work_dir, &parts, &audio_parts);
        built?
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

/// 「等 IDR」升级决定（D，2026-12-15；2026-12-18 去掉重进房）：洞已存在
/// `waited` 秒时该做什么。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum IdrWaitAction {
    /// 还没到阈值，继续等（PLI 已在 100ms 节拍上催）。
    KeepWaiting,
    /// 到阈值：重订阅视频流 + 再发 PLI。持续没有 IDR 也只在同连接重复，
    /// 绝不因此重进房（包仍在流，换连接只会制造无音频分片）。
    Resubscribe,
}

/// 等 IDR 超时升级判定（阈值后每轮都重订阅 + PLI）。
///
/// 实测网关不回 RTX，洞只能靠 PLI 催 IDR 填（PLI sender_ssrc 非零后正常
/// 1–3s 就来）；`already_resubscribed` 仅用于调用方日志降噪。
pub(super) fn idr_wait_action(waited_secs: u64, _already_resubscribed: bool) -> IdrWaitAction {
    if waited_secs < IDR_WAIT_ESCALATE_SECS {
        IdrWaitAction::KeepWaiting
    } else {
        IdrWaitAction::Resubscribe
    }
}

pub(super) fn next_wake(
    ping_at: tokio::time::Instant,
    pli_at: tokio::time::Instant,
    nack_at: tokio::time::Instant,
    check_at: tokio::time::Instant,
    read_deadline_at: tokio::time::Instant,
) -> tokio::time::Instant {
    ping_at
        .min(pli_at)
        .min(nack_at)
        .min(check_at)
        .min(read_deadline_at)
}

/// 信令读超时截止点。
///
/// 对齐 `pionrec.go:555` 的 `SetReadDeadline(now+20s)`：每次收到 WS 文本都重新
/// 起算，ping 回包延迟几秒也不会因 5s 心跳间隔误判。
pub(super) fn signal_read_deadline(last_inbound: tokio::time::Instant) -> tokio::time::Instant {
    last_inbound + Duration::from_secs(READ_TIMEOUT_SECS)
}

/// 超过 20s 没有任何 WS 入站报文时返回稳定错误码，交给上层重建会话。
pub(super) fn signal_read_timeout_error(
    now: tokio::time::Instant,
    last_inbound: tokio::time::Instant,
) -> Option<DriveError> {
    if now < signal_read_deadline(last_inbound) {
        return None;
    }
    let err = SignalError::ReadTimeout(READ_TIMEOUT_SECS);
    Some(super::signal_error_end(&err))
}

/// 连接阶段的上游瞬态错误：重新选路/重连即可恢复，不该结束整场录制。
///
/// `join_rejected` 不在这里：它要先交给「数字 uid → 字符串 uid」回退判断，
/// 没有回退路径时才由调用方单独重试。
pub(super) fn is_transient_connect(code: &str) -> bool {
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

#[cfg(test)]
mod intermediate_cleanup_tests {
    #[test]
    fn clean_agora_intermediates_removes_only_dead_temp_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let w = dir.path();
        let raw1 = w.join("a_1.h264");
        let raw2 = w.join("a_2.h264");
        let ogg = w.join("a_1.ogg");
        let inter = w.join(".agora-part-2.mp4");
        let list = w.join(".agora-concat.txt");
        let good_mp4 = w.join("a_1.mp4");
        let normal_seg = w.join("a_1-P02.mp4");
        for p in [&raw1, &raw2, &ogg, &inter, &list, &good_mp4, &normal_seg] {
            std::fs::write(p, b"data").expect("write test file");
        }
        let audio_parts = vec![(1u32, ogg.clone())];
        super::clean_agora_intermediates(w, &[raw1.clone(), raw2.clone()], &audio_parts);
        for gone in [&raw1, &raw2, &ogg, &inter, &list] {
            assert!(!gone.exists(), "中间/裸流残骸应删：{}", gone.display());
        }
        assert!(
            good_mp4.exists() && normal_seg.exists(),
            "正常 mp4 绝不能动"
        );
    }
}
