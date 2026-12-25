//! vigilrec-media-ffmpeg：**媒体路径上唯一**允许拉起 ffmpeg/ffprobe 的 crate。
//!
//! 另一个合法的外部进程出口是 `vigilrec-post`（拉起用户装的后处理模块二进制，见
//! `docs/2-分层设计/14-L5后处理层.md` §10.1）——那是插件沙箱，与本 crate 的
//! 「主程序自己调 ffmpeg」是两件事，不能互相替代。
//!
//! 边界（`docs/2-分层设计/11-媒体面.md` §6.8）：主录制路径（HLS / FLV / Agora）**不调用**
//! 本 crate；只有三类异常/收尾场景会进来：
//! 1. TS 源兜底与换封装（`-c copy`，零转码）；
//! 2. 合并产物的时长/轨道校验（`ffprobe`）；
//! 3. 归档换封装（`-c copy`）。
//!
//! 任何一处都不得转码——唯一例外是用户显式选择 `output.archive_merge_copy=false`
//! 时的全量重编，且必须显式调用、显式告警、计入指标（直拼失败不会自动降级）。

pub mod boundary;
pub mod concat;
pub mod probe;
pub mod proc;
pub mod quality;
pub mod release;

pub use boundary::{
    check, contains_transcode, global as global_boundary, BoundaryError, BoundaryGuard,
    FfmpegBoundary, FfmpegPurpose,
};
pub use concat::{
    concat_copy, concat_copy_args, concat_filter_args, concat_list, concat_reencode, extract_audio,
    extract_audio_aac_args, extract_audio_args, normalize_all, normalize_all_frag,
    normalize_all_frag_video_only, normalize_all_ts, normalize_all_video_only, normalize_args,
    normalize_args_video_only_with_tag, normalize_frag_args_video_only_with_tag,
    normalize_frag_args_with_tag, normalize_ts_args, remux, remux_args, ConcatError,
    CONCAT_TIMEOUT_SECS, FALLBACK_AUDIO_BITRATE, FALLBACK_AUDIO_RATE, FALLBACK_CRF, FALLBACK_FPS,
    FALLBACK_GOP, FRAG_MOVFLAGS, VIDEO_TIMESCALE,
};
pub use probe::{
    duration_secs, expected_window, frame_rate_by_packets, frame_rate_degraded, judge_probe,
    parse_probe_json, parse_rational, probe, probe_display_with_timeout, probe_with_timeout,
    resolution, verify_output, MediaProbe, ProbeError, StreamInfo, VerifyOutcome,
    FRAME_RATE_TOLERANCE, MAX_PLAUSIBLE_FRAME_RATE, MAX_REASONABLE_SECS, MIN_PLAYABLE_SECS,
    VERIFY_LOWER_RATIO, VERIFY_MARGIN_SECS, VERIFY_UPPER_RATIO,
};
pub use proc::{
    in_use, in_use_count, is_idle, run_with_timeout, stderr_tail, InUseGuard, NoWindowExt,
    ProcError, ProcOutput, DEFAULT_PROC_TIMEOUT_SECS, STDERR_TAIL_LINES,
};
pub use quality::{
    count_frames, count_packets, detect_black, detect_silence, inspect, judge_audio, judge_black,
    judge_frame_rate, judge_silence, judge_structure, measured_frame_rate, needs_fast_path,
    parse_blackdetect, parse_frame_count, parse_silencedetect, sample_windows, BlackSpan,
    CheckVerdict, QualityConfig, QualityError, QualityReport, SilenceSpan, BLACK_MIN_DURATION_SECS,
    BLACK_PIXEL_THRESHOLD, FRAME_RATE_DRIFT_TOLERANCE, FULL_DECODE_MAX_BYTES, FULL_DECODE_MAX_SECS,
    MIN_DURATION_FOR_DRIFT, QUALITY_TIMEOUT_SECS, SAMPLE_WINDOW_SECS, SILENCE_MIN_DURATION_SECS,
    SILENCE_NOISE_DB,
};
pub use release::{
    build_platform, community_proxy_url, extract_command, hex_encode, is_local_target,
    locate_binaries, parse_checksum_for_asset, parse_sha256_file, part_path, plan_parts,
    platform_pair, purge_stale, read_marker, resolve_asset, rollback, sha256_file, smoke_check,
    swap_files, wait_until_idle, with_install_lock, write_marker, AssetSpec, BuildMarker,
    Downloader, InstallOutcome, InstallPlan, ReleaseError, CHECKSUMS_NAME, EXTRACT_TIMEOUT,
    IDLE_POLL_INTERVAL, MANAGED_BINARIES, MARKER_FILE_NAME, PARALLEL_MIN_BYTES, PARALLEL_PARTS,
    RELEASE_BASE, SMOKE_TIMEOUT, VARIANT_SUFFIXES,
};
