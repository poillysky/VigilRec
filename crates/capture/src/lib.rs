//! vigilrec-capture：录制核心（L3）。
//!
//! BT/torrent/magnet 下载：crates/ 下无 torrent/magnet/bt 实现，口径为
//! 「首版不落地，文档已裁决为预留」；本 crate 不提供 torrent 入口，也不造空壳生产调用点。

pub mod actor;
pub mod agora_session;
pub mod budget;
pub mod concurrency;
pub mod dash;
pub mod direct;
pub mod finalize;
pub mod flv_driver;
pub mod flv_session;
pub mod gap;
pub mod hls;
pub mod janitor;
pub mod lifecycle;
pub mod limiter;
pub mod merge;
pub mod model_schedule;
pub mod mouflon_sync;
pub mod mp4;
pub mod native_driver;
pub mod orchestrator;
pub mod ordered;
pub mod priority;
pub mod recover;
pub mod relay;
pub mod rtmp_driver;
pub mod run;
pub mod schedule;
pub mod segment;
pub mod session;
pub mod stopline;
pub mod tiering;
pub mod ts_probe;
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
pub use finalize::{
    fsync_dir, fsync_file, judge_keep, move_to_damaged, place, probe_duration, prune_empty_dirs,
    remove_session, unique_dest, KeepRule, KeepVerdict, PlaceError, Placed, TransferKind,
};
pub use flv_session::{
    split_tags, split_tags_any_header, FlvBoundaryDedupe, FlvPreambleCache, FlvRotate,
    FlvSplitRuntime, TagFingerprint, FLV_DEDUPE_MAX_PAYLOAD_BYTES, FLV_DEDUPE_MAX_TAGS,
    FLV_SPLIT_FORCE_MARGIN_DIVISOR,
};
pub use gap::{fmt_seq_ranges, GapLedger, GapRange, GapReport};
pub use hls::{
    adaptive_concurrency, short_url, AdaptiveController, AdaptiveStats, HttpPlaylistSource,
    HttpSegmentFetcher, ADAPTIVE_FAST_MS, ADAPTIVE_SLOW_MS, ADAPTIVE_WINDOW,
    DEFAULT_SEGMENT_CONCURRENCY, PLAYLIST_ACCEPT,
};
pub use janitor::{
    date_dirs, mtime_ms, now_ms, plan_max_items, plan_retention, sweep, sweep_archive_fragments,
    sweep_empty_dirs, sweep_retention, sweep_staging, within_grace, JanitorConfig, JanitorReport,
    RetentionCandidate, DEFAULT_GRACE_SEC, RETENTION_BATCH,
};
pub use lifecycle::{DomainLifecycle, LifecycleSet, TickReport, DEFAULT_SWEEP_INTERVAL_MS};
pub use limiter::{
    CancelFlag, DownloadRateLimiter, DownloadTimeouts, DEFAULT_METADATA_TIMEOUT_SECS,
    DEFAULT_MP4_TIMEOUT_SECS, DEFAULT_SEGMENT_TIMEOUT_SECS,
};
pub use merge::{merge_group, merge_run, MergeConfig, MergeError, MergeOutcome};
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
pub use recover::{
    index_path_for, inspect_file, is_media, is_mp4, normalize, prune_staging, recover,
    scan_staging, KnownSession, RecoveryAction, RecoveryReport, SessionState, StagedFile,
    INDEX_EXTENSION, MEDIA_EXTENSIONS, STAGING_DEPTH,
};
pub use run::{
    collect_parts, expected_total_secs, group_parts, next_part_media_path, part_paths,
    part_paths_as, probe_part_durations, probe_signature, FormatSignature, Group, GroupMode,
    PartFile, RunTracker, SplitLimits, SplitReason, GROUP_TOLERANCE, MB,
};
pub use schedule::{
    group_by_lineage, lineage_of, platforms_of, poll_interval_for, schedule_poll_interval,
    CoolDown, Lineage, ScheduleMatrix, TimeSlot, FSW_PLATFORMS, NSFW_PLATFORMS, PRIVATE_PLATFORMS,
    SCHEDULE_ACTIVE_THRESHOLD, SCHEDULE_BUCKETS_PER_DAY, SCHEDULE_DAYS, SCHEDULE_MAX_SECS,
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
// 可疑标记的实现在 `vigilrec_state::suspect`（post 也要读，不能只放在 capture），
// 这里保持同名转出，capture 内部与历史调用点无需改路径。
pub use tiering::{cold_path, plan_tiering, TierCandidate, TierPlan};
pub use vigilrec_state::suspect::{
    clear as clear_suspect, is_marked as is_suspect, mark as mark_suspect, marker_path,
    reasons as suspect_reasons, SUSPECT_SUFFIX,
};
pub use writer::{
    count_intact, read_index, Fragment, FragmentKind, FragmentMeta, ProgressCounters,
    SessionWriter, WriteSummary, WriterConfig, WriterProgress, RAW_SESSION_FLUSH_BYTES,
    SESSION_FLUSH_EVERY, WRITE_BUF_BYTES, WRITE_QUEUE_CAP,
};
