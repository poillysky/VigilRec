//! vigilrec-agora：Agora 原生 WebRTC 收流（纯协议，零 cgo、零浏览器）。
//!
//! 依赖方向（`docs/1-架构/03-目录结构.md` §2）：本 crate 只依赖 `config` 与
//! `media`，不依赖 `net`——HTTP/WS 由 `capture` 注入，这里保持纯逻辑、可离线单测。
//!
//! 模块划分对应 `docs/2-分层设计/11-媒体面.md` §6.5：
//! - [`signal`]：AP 选路（§6.5.1）、join_v3 报文（§6.5.2）、订阅与心跳（§6.5.4）；
//! - [`sdp`]：服务端 offer 构造（§6.5.3）；
//! - [`rtp`]：RTP 重排、H264 FU-A/STAP-A 重组、Opus 去包（§6.5.5）；
//! - [`params`]：可调参数与 Go→Rust 类型映射（§6.5.9/§6.5.11）。

pub mod finalize;
pub mod ortc;
pub mod params;
pub mod rtp;
pub mod sdp;
pub mod segment;
pub mod session;
pub mod signal;

pub use finalize::{
    check_streams, segment_fps, single_output_name, AudioMode, StreamCheck, AAC_BITRATE,
    DRAIN_TIMEOUT_SECS, MIN_WALL_SPAN_SEC, MUX_TIMEOUT_SECS, RTP_VIDEO_CLOCK,
};

pub use ortc::{attributes_json, local_ortc, recv_video_codec_count};

pub use params::{
    codec_name, default_options, AgoraOptions, CodecId, OptionsSnapshot, WebRtcPlan,
    AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, MAX_RECONNECT_FAIL, MAX_VIDEO_STALL_RESUB, NACK_BUFFER,
    NACK_MAX_PER_PACKET, RTP_REORDER_WINDOW, VIDEO_STALL_RESUB_GAP_SEC, VIDEO_STALL_SEC,
    VIDEO_START_SEC,
};
pub use rtp::{
    DepacketizeOutcome, H264Depacketizer, OpusPacket, ReorderOutcome, RtpPacket, RtpReorder,
};
pub use sdp::{
    build_remote_answer, build_server_offer, local_dtls_fingerprint, local_ice_credentials,
    media_mids, IceParameters, RemoteMedia, SdpError, TWCC_EXT_URI,
};
pub use segment::{
    civil_from_unix, parse_sps_size, sanitize_host, segment_name, tail_index, worth_sealing,
    PictureSize, SegmentLimits, SegmentPlanner, SplitTrigger, DEFAULT_MAX_SEGMENT_MB,
    DEFAULT_MAX_SEGMENT_SEC, MIN_SEAL_BYTES, SEGMENT_CHECK_MS,
};
pub use signal::{
    ap_request_json, build_ap_response, default_video_stream_json, extract_error_code, gen_opid,
    host_uid_from_channel, is_join_rejection, join_envelope, join_message_json, parse_ap_response,
    parse_signal, pick_ap_buffer, ping_json, rand_hex, rand_str, set_fallback_option_json,
    switch_video_json, video_high_stream_json, ApBuffer, SignalError, SignalEvent,
    SubscribeRequest, UidMode, AP_SERVICE_IDS, AP_TIMEOUT_SECS, AP_URI, AP_URLS, AP_WEBRTC_FLAG,
    BROWSER_UA, EDGE_HANDSHAKE_SECS, ERR_UID_BANNED, FALLBACK_AUDIO_ONLY, FALLBACK_DISABLE,
    FALLBACK_LOW_STREAM, JOIN_DEADLINE_SECS, PING_INTERVAL_SECS, READ_TIMEOUT_SECS, SDK_VERSION,
    STREAM_TYPE_HIGH, STREAM_TYPE_LOW,
};
