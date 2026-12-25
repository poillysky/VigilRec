//! `session` 的单测：报文构造、ORTC/SDP 解析、uid 模式、切片命名等。

#![cfg(test)]
#![allow(clippy::unwrap_used)]

use std::time::Duration;

use crate::rtp::RtpPacket;
use crate::signal::READ_TIMEOUT_SECS;
use crate::signal::{build_ap_response, join_message_json, UidMode};

use super::recv::{AudioSink, VideoSink};
use super::run::{idr_wait_action, next_wake, signal_read_timeout_error, IdrWaitAction};
use super::signal::{ap_multipart, parse_server_ortc, uid_modes_from, DEFAULT_CANDIDATE_PRIORITY};
use super::split::{drain_mux, enqueue_ready_parts};
use vigilrec_contract::{MediaEnd, PartSealed};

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
    let (ap, detail_502) = select_ap(
        &http,
        "APP",
        "CHAN",
        "TOK",
        &UidMode::Numeric(42),
        "SID",
        false,
    )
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
        None,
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
    assert_eq!(err.code, "agora.ortc");
    assert!(err.message.contains("iceParameters"), "{}", err.message);

    let err = parse_server_ortc(r#"{"iceParameters":{"iceUfrag":"u","icePwd":"p"}}"#).unwrap_err();
    assert!(err.message.contains("fingerprint"), "{}", err.message);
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
    let nack_at = base + Duration::from_secs(4);
    let check_at = base + Duration::from_secs(9);
    assert_eq!(
        next_wake(
            ping_at,
            pli_at,
            nack_at,
            check_at,
            base + Duration::from_secs(30)
        ),
        pli_at,
        "读超时较晚时不能改变 ping/PLI 节奏"
    );
    let read_deadline_at = base + Duration::from_secs(1);
    assert_eq!(
        next_wake(ping_at, pli_at, nack_at, check_at, read_deadline_at),
        read_deadline_at
    );
    // NACK 的 100ms 节拍也要能成为最早截止时间，否则丢包请求会被饿死。
    let nack_soon = base + Duration::from_millis(100);
    assert_eq!(
        next_wake(
            ping_at,
            pli_at,
            nack_soon,
            check_at,
            base + Duration::from_secs(30)
        ),
        nack_soon,
        "NACK 截止时间最早时必须先触发"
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
    assert_eq!(err.code, "agora.read_timeout");
    assert_eq!(err.kind, MediaEnd::Transient);
    assert!(err.message.contains("20s"), "{}", err.message);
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
        None,
        None,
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
fn split_is_deferred_while_audio_is_silent() {
    let dir = test_dir("split-gate");
    let mut sink = VideoSink::new(
        dir.clone(),
        "host".into(),
        1_700_000_000,
        SegmentLimits::new(0, 40),
        None,
        None,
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
    push(&mut sink, vec![0x67, 0x64, 0x00, 0x1f], 0);
    push(&mut sink, vec![0x68, 0xce, 0x3c, 0x80], 0);
    push(&mut sink, vec![0x65, 0x88, 0x84], 0);
    push(&mut sink, vec![0x41, 1, 2, 3], 3_000);
    // 已超过字节上限，但音频静默：IDR 到达也不切，继续写当前片。
    sink.set_split_allowed(false);
    push(&mut sink, vec![0x65, 0x99, 0x88], 6_000);
    assert!(sink.sealed.is_empty(), "音频静默期间不应切出新片");
    // 音频恢复后，下一个 IDR 按原片头规则切分。
    sink.set_split_allowed(true);
    push(&mut sink, vec![0x65, 0xaa, 0x88], 9_000);
    assert_eq!(sink.sealed.len(), 1, "音频恢复后应在 IDR 处切分");
    assert_eq!(sink.finish().parts.len(), 2);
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
        None,
        None,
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
        None,
        None,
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
        None,
        None,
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
        None,
        None,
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
    let before = sink.planner.index();
    sink.reset_for_switch();
    assert_eq!(sink.planner.index(), before, "换轨/重连必须留在同一 part");
    assert!(!sink.is_started(), "新连接必须重新等首个 IDR");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn audio_parts_keep_index_for_pairing() {
    let dir = test_dir("audioidx");
    let mut audio = AudioSink::new(dir.clone(), "host".into(), 1_700_000_000, None);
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

#[cfg(unix)]
#[test]
fn background_mux_is_atomic_and_preserves_sources_on_failure() {
    use super::split::{run_mux_request, MuxRequest};
    use crate::finalize::AudioMode;
    use std::os::unix::fs::PermissionsExt;

    let dir = test_dir("atomic-mux");
    let part0 = dir.join("part0.mp4");
    let raw_path = dir.join("raw_0.h264");
    let ogg_path = dir.join("audio_1.ogg");
    std::fs::write(&raw_path, vec![0u8; 4096]).unwrap();
    std::fs::write(&ogg_path, vec![0u8; 2048]).unwrap();
    let stat = PartStat {
        start: std::time::Instant::now(),
        end: std::time::Instant::now(),
        frames: 30,
        rtp_first: 0,
        rtp_last: 3000,
        paused_secs: 0.0,
    };
    let make_req = || MuxRequest {
        raw: ReadyPart {
            part_no: 0,
            path: raw_path.clone(),
            started_ms: 1_700_000_000_000,
            ended_ms: 1_700_000_001_000,
            bytes: 4096,
            stat,
            split_reason: SplitReason::Threshold,
        },
        audio_path: ogg_path.clone(),
        final_seal: true,
        last_in_batch: true,
    };

    // 1) ffmpeg 失败：临时半成品清掉、正式 mp4 不出现、源 h264/ogg 全保留。
    let fail_sh = dir.join("fail-ffmpeg.sh");
    std::fs::write(&fail_sh, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&fail_sh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = run_mux_request(
        fail_sh.to_str().unwrap(),
        AudioMode::Copy,
        &part0,
        make_req(),
    );
    assert!(err.is_err());
    assert!(raw_path.exists() && ogg_path.exists(), "失败必须保留源素材");
    assert!(!part0.exists(), "失败不得留下正式半成品");
    assert!(
        !std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains("muxtmp")),
        "失败不得残留 muxtmp 临时文件"
    );

    // 2) 成功：临时文件原子 rename 成正式目标（内容来自 mock 产物），源清理。
    let ok_sh = dir.join("ok-ffmpeg.sh");
    std::fs::write(
        &ok_sh,
        "#!/bin/sh\nfor last; do :; done\nprintf 'MOCKMP4' > \"$last\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&ok_sh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let boundary = run_mux_request(ok_sh.to_str().unwrap(), AudioMode::Copy, &part0, make_req())
        .expect("mock 成功应原子落位");
    assert!(boundary.sealed.is_some());
    assert_eq!(std::fs::read(&part0).unwrap(), b"MOCKMP4");
    assert!(!raw_path.exists() && !ogg_path.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn audio_sink_pads_rtp_gap_and_rebases_across_streams() {
    let dir = test_dir("audio-rtp-pad");
    let mut audio = AudioSink::new(dir.clone(), "host".into(), 1_700_000_000, None);
    // 20ms Opus 静音包（960 样本）。
    let pkt = |seq: u16, ts: u32| RtpPacket {
        sequence: seq,
        timestamp: ts,
        ssrc: 20000,
        marker: false,
        payload: vec![0xfc, 0xff, 0xfe],
    };
    audio.push(&pkt(1, 1_000));
    // ts 跳 50 个包（漏了 49 个包 = 49*960 样本空洞）：应补 49 帧静音。
    audio.push(&pkt(51, 1_000 + 960 * 50));
    assert_eq!(
        audio.written_samples,
        51 * 960,
        "Ogg 音轨必须按 RTP 时钟补出丢包/静音空洞，不能把后续音频提前"
    );
    // 换连接/换 ssrc 后基准随机跳变：只重定基，不补跨连接历史洞。
    audio.reset_rtp_clock();
    audio.push(&pkt(1, 9_000_000));
    assert_eq!(audio.written_samples, 52 * 960);
    let (parts, _) = audio.finish();
    assert_eq!(parts.len(), 1, "有真实样本的分片应保留");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn enqueue_ready_parts_rejects_missing_audio_before_queueing() {
    let dir = test_dir("enqueue-missing-audio");
    let job = AgoraJob::new(SessionPlan::default(), dir.clone(), "host")
        .with_output(dir.join("part0.mp4"), 1_700_000_000_000)
        .with_part_hook(Box::new(|_| {}));
    let mut audio = AudioSink::new(dir.clone(), "host".into(), 1_700_000_000, None);
    let raw_path = dir.join("raw.h264");
    std::fs::write(&raw_path, vec![1u8; 2048]).unwrap();
    let raws = vec![ReadyPart {
        part_no: 0,
        path: raw_path,
        started_ms: 1_700_000_000_000,
        ended_ms: 1_700_000_001_000,
        bytes: 2048,
        stat: PartStat {
            start: std::time::Instant::now(),
            end: std::time::Instant::now(),
            frames: 30,
            rtp_first: 0,
            rtp_last: 3000,
            paused_secs: 0.0,
        },
        split_reason: SplitReason::Threshold,
    }];
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut pending = 0usize;
    let err = enqueue_ready_parts(&job, raws, &mut audio, false, &tx, &mut pending)
        .expect_err("缺音频分片必须拒绝投递");
    assert_eq!(err.code, "agora.missing_audio");
    assert_eq!(pending, 0);
    assert!(
        dir.join("raw.h264").exists(),
        "缺音频拒绝投递时必须保留源视频裸流，不能删素材"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn drain_mux_waits_and_forwards_boundaries_in_order() {
    use std::sync::{Arc, Mutex};

    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = Arc::clone(&seen);
    let hook: PartHook = Box::new(move |b: &PartBoundary| {
        if let Some(s) = &b.sealed {
            seen2.lock().unwrap().push(s.part_no);
        }
    });
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    for part_no in 0..2u32 {
        let sealed = PartSealed {
            run_id: 0,
            part_no,
            media_path: PathBuf::from(format!("/tmp/{part_no}.mp4")),
            index_path: PathBuf::from(format!("/tmp/{part_no}.idx")),
            started_ms: 0,
            ended_ms: 1000,
            bytes: 10,
            duration_ms: 1000,
            container: "mp4".into(),
            split_reason: SplitReason::Threshold,
        };
        tx.send(Ok(PartBoundary::final_seal(sealed))).unwrap();
    }
    drop(tx);
    let mut pending = 2usize;
    drain_mux(&mut pending, &mut rx, Some(&hook)).await.unwrap();
    assert_eq!(pending, 0);
    assert_eq!(seen.lock().unwrap().as_slice(), &[0, 1]);
}

/// 只写了 Ogg 头（OpusHead/OpusTags/空页，~126B）、一帧音频都没采到的空片，
/// `close()` 必须删掉、不进 parts 列表——否则 staging 里会堆一堆 126B 的
/// `_pN.ogg` 空壳（metadata().len() > 0 骗过旧判据）。
#[test]
fn empty_audio_part_with_only_header_is_dropped() {
    let dir = test_dir("audioempty");
    let mut audio = AudioSink::new(dir.clone(), "host".into(), 1_700_000_000, None);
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
        None,
        None,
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

    let mut audio = AudioSink::new(dir.clone(), "host".into(), start, None);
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

#[test]
fn idr_wait_escalates_to_resubscribe_only() {
    // 2026-12-18：等 IDR 超时只重订阅 + PLI，绝不重进房。
    assert_eq!(idr_wait_action(0, false), IdrWaitAction::KeepWaiting);
    assert_eq!(
        idr_wait_action(IDR_WAIT_ESCALATE_SECS - 1, false),
        IdrWaitAction::KeepWaiting
    );
    assert_eq!(
        idr_wait_action(IDR_WAIT_ESCALATE_SECS, false),
        IdrWaitAction::Resubscribe
    );
    assert_eq!(
        idr_wait_action(IDR_WAIT_ESCALATE_SECS, true),
        IdrWaitAction::Resubscribe
    );
    assert_eq!(
        idr_wait_action(IDR_WAIT_ESCALATE_SECS * 2, true),
        IdrWaitAction::Resubscribe
    );
}
