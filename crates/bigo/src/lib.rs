//! BIGO 私有协议字节层。
//!
//! 本 crate 只负责「把 BIGO 的私有二进制响应解析成结构体」与「把请求编码成
//! 字节」，不持有 HTTP 客户端、不做落盘。参考实现：
//! `refs/bigo-live-recorder/internal/bigo/native.go` 与
//! `refs/bigo-live-recorder/internal/bigolistener/`。
//!
//! 分模块：
//! - [`pjoin`]：`pJoinChannel2` 请求与 `pJoinChannelRes` 响应。
//! - [`room`]：房间模式（普通 / 视频多嘉宾 / 语音多嘉宾）。
//! - [`wire`]：Linkd 帧与 wire 编解码。
//! - [`crypto`]：512-bit RSA 交换 + RC4。
//! - [`linkd`]：prepare/login 与单连接查询复用。
//! - [`hub`]：单账号常驻连接 Hub。
//! - [`native`]：Native TCP 媒体协议（登录/订阅/解包/分片重组）。
//! - [`ts`]：Native 媒体 → MPEG-TS 封装（P1-4a）。
//! - [`native_driver`]：Native 录制驱动（分片/重连/写线程），B3 从 `capture` 下沉。
//! - [`guest_room`]：多嘉宾房分轨（按 uid 分发 + 每路独立文件）。
//! - [`error`]：协议错误。

pub mod crypto;
pub mod error;
pub mod guest_room;
pub mod hub;
pub mod linkd;
pub mod native;
pub mod native_driver;
pub mod pjoin;
pub mod proxy_dial;
pub mod room;
pub mod ts;
pub mod wire;

pub use crypto::{
    decode_exchange_frame, legacy_exchange_request, read_exchange_response, Rc4State, RsaKey,
};
pub use error::BigoError;
pub use guest_room::{
    record_native_guest, GuestAudioDemux, GuestJob, GuestNamer, GuestResult, GuestTrackHook,
    GuestTrackResult, MAX_GUEST_TRACKS,
};
pub use hub::{
    Hub, HubState, HubStatus, LinkdConnection, LinkdDialer, ProxyDialer, SessionSource, TcpDialer,
};
pub use linkd::{
    connect, connect_tcp, linkd_addresses, parse_linkd_address, LinkdClient, MatchFn, Session,
    DEFAULT_LINKD_ADDRESSES, LEGACY_RSA_EXPONENT, LEGACY_RSA_KEY_BITS, LINKD_FOREGROUND_STATUS,
    LINKD_IDLE_TIMEOUT, LINKD_IO_TIMEOUT, LINKD_PING_EVERY, MAX_FRAME_LEN, MAX_PENDING_QUERIES,
    PROTOCOL_APP_ID, PROTOCOL_FOLLOW_ALREADY_ACTIVE, PROTOCOL_PREPARE_IP_RESTRICTED,
    PROTOCOL_STATUS_OK, URI_ADD_FOLLOW, URI_ADD_FOLLOW_RES, URI_ENCRYPT_EXCHANGE_KEY,
    URI_ENCRYPT_EXCHANGE_KEY_RES, URI_GET_AUTH_TOKEN, URI_GET_AUTH_TOKEN_RES,
    URI_LIVE_START_NOTIFY, URI_LIVE_START_NOTIFY_ACK, URI_LOGIN, URI_LOGIN_RES,
    URI_NEW_LIVE_NOTIFY, URI_PING, URI_PREPARE_LOGIN, URI_PREPARE_LOGIN_RES, URI_SET_LIVE_NOTICE,
    URI_SET_LIVE_NOTICE_RES,
};
pub use native::{
    decode_guest_audio, decode_native_audio, decode_native_video, keepalive_body, native_aac_rate,
    native_video_type, open_with_dialer, parse_native_audio, query_native_channel,
    read_native_packet, CancelToken, NativeAudioDecode, NativeAudioPacket, NativeAudioSample,
    NativeMediaConn, NativeMediaFrame, NativeMediaSession, NativePacket, NativeVideoAssembler,
    NativeVideoPart, NativeVideoRouter, MAX_NATIVE_FRAME_BYTES, MAX_NATIVE_PENDING_FRAMES,
    MAX_NATIVE_SOURCES, MAX_NATIVE_STARTUP_FRAMES, NATIVE_AUDIENCE_ROLE, NATIVE_CLIENT_VERSION,
    NATIVE_DIAL_TIMEOUT, NATIVE_KEEPALIVE_EVERY, NATIVE_MEDIA_IDLE_TIMEOUT, NATIVE_PJOIN_RETRY,
    NATIVE_PJOIN_TIMEOUT, NATIVE_SETUP_TIMEOUT, NATIVE_WRITE_TIMEOUT, URI_NATIVE_AUDIO,
    URI_NATIVE_AUDIO_LOGIN, URI_NATIVE_AVAILABILITY, URI_NATIVE_AVAILABILITY_ACK,
    URI_NATIVE_CONTROL_REQ, URI_NATIVE_CONTROL_RES, URI_NATIVE_KEEPALIVE, URI_NATIVE_LOGIN_RES,
    URI_NATIVE_STREAM_LIST, URI_NATIVE_STREAM_LIST_ACK, URI_NATIVE_SUBSCRIBE,
    URI_NATIVE_SUBSCRIBE_CONFIRM, URI_NATIVE_VIDEO, URI_NATIVE_VIDEO_LOGIN,
    URI_NATIVE_VIDEO_LOGIN_RES,
};
pub use pjoin::{
    marshal_pjoin_channel2, next_pjoin_seq, MediaProxy, PJoinChannelRes,
    MAX_NATIVE_COLLECTION_ITEMS, PJOIN_CHANNEL2_APP_ID, PJOIN_CHANNEL2_DEFAULT_FLAG,
    PJOIN_CHANNEL2_RES_URI, PJOIN_CHANNEL2_URI, PJOIN_CHANNEL2_VERSION,
};
pub use room::RoomKind;
pub use ts::{
    native_clock_jump, NativeTsClock, NativeTsError, NativeTsMux, NativeVideoHeaders,
    NATIVE_TS_AUDIO_PID, NATIVE_TS_PACKET_SIZE, NATIVE_TS_PAT_PID, NATIVE_TS_PMT_PID,
    NATIVE_TS_VIDEO_PID,
};
pub use wire::{
    marshal_frame, parse_frame, LinkdFrame, WireReader, WireWriter, LINKD_HEADER_LEN,
    MAX_FRAME_SIZE, MAX_STRING_MAP_ENTRIES,
};
