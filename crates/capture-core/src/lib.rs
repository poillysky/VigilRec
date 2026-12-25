//! vigilrec-capture-core：L3a 热落盘（命名 / Writer / part 台账 / 封口 / 协议驱动与 session）。
//!
//! 编译期不得依赖 L3b（归档）——归档在 `vigilrec-capture-archive`，外层 facade
//! `vigilrec-capture` 负责把两侧重新导出，对外 API 不变。

pub mod actor;
pub mod budget;
pub mod concurrency;
pub mod dash;
pub mod direct;
pub mod flv_driver;
pub mod flv_session;
pub mod gap;
pub mod hls;
pub mod limiter;
pub mod model_schedule;
pub mod mouflon_sync;
pub mod mp4;
pub mod orchestrator;
pub mod ordered;
pub mod priority;
pub mod relay;
pub mod rtmp_driver;
pub mod run;
pub mod segment;
pub mod session;
pub mod stopline;
pub mod ts_probe;
pub mod ts_writer;
pub mod writer;

pub use actor::{
    is_allowed, BackoffLadder, BackoffReason, BackoffState, FinalizingState, IdleState,
    PauseReason, PausedState, Payload, PhaseState, ProbingState, RecordingState, ResolvingState,
    RoomPhase, StartingState, State, TransitionError, ALLOWED_TRANSITIONS,
    DEFAULT_BACKOFF_JITTER_PCT, DEFAULT_BACKOFF_STEPS_MS,
};
pub use budget::{
    DropReason, EnqueueOutcome, ProbeBudget, ProbeClass, ProbeGrant, ProbeRequest,
    PROBE_MAILBOX_CAP, PROBE_STAGGER_RATIO,
};
pub use concurrency::{
    desired_concurrency, rebalance_interval, ConcurrencyGate, ConcurrencySnapshot,
    MAX_DOWNLOAD_CONCURRENCY, MIN_DOWNLOAD_CONCURRENCY, REBALANCE_INTERVAL_MS,
};
pub use dash::{HttpDashSource, MAX_MPD_BYTES, MPD_ACCEPT};
pub use direct::{
    assemble, block_dir, block_path, block_state_path, check_resume, inspect_blocks, manifest_path,
    probe, probe_head, read_manifest, read_record, validator_of, write_record, BlockState,
    DirectDownloader, DirectResume, Manifest, BLOCK_MAX_ATTEMPTS, CHUNK_SIZE, MANIFEST_VERSION,
};
pub use flv_session::{
    split_tags, split_tags_any_header, FlvBoundaryDedupe, FlvPreambleCache, FlvRotate,
    FlvSplitRuntime, TagFingerprint, FLV_DEDUPE_MAX_PAYLOAD_BYTES, FLV_DEDUPE_MAX_TAGS,
    FLV_SPLIT_FORCE_MARGIN_DIVISOR,
};
pub use gap::{fmt_seq_ranges, GapLedger, GapRange, GapReport};
pub use hls::{
    adaptive_concurrency, short_url, variant_meets_target, AdaptiveController, AdaptiveStats,
    HttpPlaylistSource, HttpSegmentFetcher, QualityOutcome, QualityWait, ADAPTIVE_FAST_MS,
    ADAPTIVE_SLOW_MS, ADAPTIVE_WINDOW, DEFAULT_SEGMENT_CONCURRENCY, PLAYLIST_ACCEPT,
};
pub use limiter::{
    CancelFlag, DownloadRateLimiter, DownloadTimeouts, DEFAULT_METADATA_TIMEOUT_SECS,
    DEFAULT_MP4_TIMEOUT_SECS, DEFAULT_SEGMENT_TIMEOUT_SECS,
};
pub use model_schedule::{
    ModelSchedule, RawStats as ScheduleRawStats, RoomSnapshot, RoomStats as ScheduleRoomStats,
    MAX_SAMPLE_AGE_MS as SCHEDULE_SAMPLE_AGE_MS, MIN_HISTOGRAM_PROBABILITY, RECENT_TIMES_CAP,
};
pub use mouflon_sync::{
    fetch_worker, initial_keys, merge_worker, parse_worker_json, MergeReport, WorkerKeys,
};
pub use mp4::{
    mp4_part_path, parse_content_range, resume_mode, retry_delay, Mp4Downloader, ResumeMode,
    MP4_DEADLINE, MP4_PART_SUFFIX, RETRY_DELAY_STEPS,
};
pub use orchestrator::{
    interruptible_steps, launcher_specs, scheduler_transition_allowed, secs_until_midnight,
    spec_of, ConcurrencyLimits, LastIndexLedger, LauncherKind, LauncherSpec, RefreshTicket,
    RetryBudget, RoomCache, RoomLiveState, SchedulerPhase, SessionExit, StateHub, Subscription,
    TickEngine, CGF_REFRESH_CONCURRENCY, DAY_MS, DEFAULT_TICK_INTERVAL_MS, FSM_SLEEP_STEP_MS,
    MAX_RETRIES, RETRY_INTERVAL_MS, SCHEDULER_TRANSITIONS, SUBSCRIBER_QUEUE_CAP,
};
pub use ordered::{
    judge_tail_404, InitCache, OrderedSegments, SegTimeline, SegmentDedupe, TailVerdict,
    WriteDecision, SEGMENT_DEDUPE_CAP, TAIL_NOT_READY_ATTEMPTS,
};
pub use priority::{
    build_pending_queue, reorder_pending, DownloadPriorityState, PLAYBACK_PRIORITY_WINDOW_SIZE,
};
pub use run::{
    collect_parts, expected_total_secs, group_parts, next_part_media_path, part_paths,
    part_paths_as, probe_part_durations, probe_signature, FormatSignature, Group, GroupMode,
    PartFile, RunTracker, SplitLimits, SplitReason, GROUP_TOLERANCE, MB,
};
pub use segment::{
    part_path, ByteRange, SegmentByteCounter, SegmentDownloader, SegmentKey, SegmentOutcome,
    SegmentRequest, DEFAULT_MAX_ATTEMPTS, PART_SUFFIX, RETRY_BACKOFF_MS,
};
pub use session::{
    cleanup_work_dir, plan_jobs, writer_config, DownloadJob, FetchedPlaylist, PlaylistRefresh,
    PlaylistSource, ReorderBuffer, SegmentFetcher, SessionConfig, SessionOutcome, SessionRunner,
    INIT_TMP_PREFIX, SEGMENT_TMP_PREFIX,
};
pub use stopline::{
    poll_wait, RoundKind, SegmentFailures, SegmentVerdict, StopLines, StopReason, StopVerdict,
    CDN_FAILURE_REFRESH_THRESHOLD, INIT_CACHE_CAP, MAX_CONSECUTIVE_PENDING_RETRIES,
    MAX_EMPTY_PLAYLISTS, MAX_PLAYLIST_ERRORS, MAX_PLAYLIST_REFRESH_FAILURES, MAX_SEGMENT_FAILURES,
    MIN_SEGMENT_SIZE, POLL_INTERVAL_MS, RETRY_DELAYS_MS, SEGMENT_TIMEOUT_MS, SEG_JOB_PERMITS,
    STALL_TIMEOUT_MS, TINY_SEGMENT_BYTES, WARM_REFRESH_INTERVAL_MS,
};
pub use writer::{
    count_intact, read_index, read_index_head, Fragment, FragmentKind, FragmentMeta,
    ProgressCounters, SessionWriter, WriteSummary, WriterConfig, WriterProgress,
    RAW_SESSION_FLUSH_BYTES, SESSION_FLUSH_EVERY, WRITE_BUF_BYTES, WRITE_QUEUE_CAP,
};
