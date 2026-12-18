//! vigilrec-media：纯 Rust 媒体解析与写入（无外部进程）。
//!
//! 依赖方向（`docs/1-架构/03-目录结构.md` §2）：本 crate 只依赖 `config`，
//! **不依赖 `net`**——所有网络 I/O 由 `capture` 注入，本 crate 保持纯函数化、可单测。

pub mod aes;
pub mod audio;
pub mod boxed;
pub mod cancel;
pub mod chunk;
pub mod dash;
pub mod flv;
pub mod fmp4;
pub mod h264;
pub mod ingest;
pub mod m3u8;
pub mod ogg;
pub mod policy;
pub mod sink;
pub mod sniff;
pub mod stability;
pub mod tfdt;
pub mod ts;
pub mod writer;

pub use aes::{
    decrypt_cbc, decrypt_segment, iv_from_hex, iv_from_sequence, resolve_iv, DecryptError,
};
pub use audio::{
    audio_track_in_session, audio_track_present_file, audio_track_present_in,
    ts_audio_track_present, AUDIO_PROBE_MAX_BYTES,
};
pub use boxed::{
    check_tail, find_box, full_box_header, is_container, read_u32, read_u64, scan_boxes,
    scan_children, scan_top_level, trim_incomplete_tail, BoxRef, TailCheck, BOX_HEADER_LARGE,
    BOX_HEADER_MIN,
};
pub use cancel::CancelFlag;
pub use chunk::{Artifact, Chunk, CountingSink, MediaSink, Packet, SinkError, Track};
pub use dash::{
    expand_template, parse_duration_ms, parse_mpd, select_best, stream_summary, DashError,
    DashSegment, DashStream, MAX_FRAGMENTS as DASH_MAX_FRAGMENTS,
};
pub use flv::{
    element_len, is_video_keyframe_element, next_tag, parse_audio_tag, parse_video_tag, write_tag,
    AudioTagInfo, AvcPacket, FlvError, FlvHeader, FlvSegmenter, FlvSplicer, FlvTag, SplitDecision,
    TagType, VideoCodec, VideoTagInfo, DEFAULT_MIN_SEGMENT_INTERVAL_MS, FLV_FILE_HEADER_BLOCK,
    FLV_HEADER_SIZE, MAX_TAG_DATA_SIZE, PREV_TAG_SIZE_LEN, TAG_HEADER_SIZE,
};
pub use fmp4::{
    first_tfdt, patch_sidx_times, patch_tfdt, patch_tfdt_with_scales, track_scales, trun_duration,
    Fmp4Error, Fmp4Writer, PatchStats, SegmentTimeline, TrackScale,
};
pub use h264::{parse_sps_size, PictureSize, NAL_SPS};
pub use ingest::{
    verify_flv_head, IngestError, SegmentMeta, SegmentPayload, SourceCandidate, SourceHealth,
    SourceManager, SourceSwitched, StreamProtocol, SRC_DEMOTE_COOLDOWN_MAX_MS,
    SRC_DEMOTE_COOLDOWN_MS, SRC_EWMA_ALPHA, SRC_FAIL_DEMOTE, SRC_HALF_DEAD_BYTES,
    SRC_LOCK_SEGMENTS, SRC_OPEN_TIMEOUT_MS,
};
pub use m3u8::{
    attributes, decode_mouflon, decrypt_segment_url, extract_encrypted, master_offers_codec,
    parse_iv_hex, parse_keystream_hex, parse_master_playlist, parse_media_playlist, parse_playlist,
    resolve_url, select_variant, sha256, ByteRange, HlsKey, HlsSegment, KeyMethod, M3u8Error,
    MasterPlaylist, MediaPlaylist, MouflonEntry, MouflonKeys, Playlist, Variant, VariantPolicy,
    BUILTIN_PKEYS, MAX_PLAYLIST_BYTES, MIN_KEYSTREAM_BYTES,
};
pub use ogg::{
    lacing_count, ogg_crc32, parse_pages, push_lacing, OggOpusWriter, OggPage,
    DEFAULT_PAGE_DURATION_MS, DEFAULT_PRE_SKIP, FLAG_BOS, FLAG_EOS, LACING_MAX, MAX_PAGE_SEGMENTS,
    OGG_CAPTURE, OPUS_HEAD_LEN, OPUS_HEAD_MAGIC, OPUS_TAGS_MAGIC, PAGE_HEADER_LEN,
};
pub use policy::{
    SegmentPolicy, SegmentReject, SegmentResponse, DEFAULT_BACKOFF_MS, DEFAULT_MAX_ATTEMPTS,
    DEFAULT_MIN_BYTES, DEFAULT_PERMANENT_STATUS, DEFAULT_RETRY_STATUS,
};
pub use sink::FileSink;
pub use sniff::{
    needs_remux, sniff_file, sniff_head, ContainerKind, SNIFF_BYTES,
    TS_PACKET_SIZE as SNIFF_TS_PACKET_SIZE,
};
pub use stability::{
    ParamChange, ParamWatcher, RotationPolicy, VideoParams, ROTATION_FORCE_MARGIN_DIVISOR,
};
pub use tfdt::{shift_tfdt, shift_tfdt_file, TfdtError, MOOF_MAX_BYTES, MOOV_MAX_BYTES};
pub use ts::{
    contains_keyframe, group_by_pid, parse_header, parse_pat, parse_pes, parse_pmt, payload_of,
    ElementaryStream, StreamType, TsDemuxer, TsError, TsHeader, TsProgram, TsSample, PID_NULL,
    PID_PAT, TS_PACKET_SIZE, TS_SYNC_BYTE,
};
