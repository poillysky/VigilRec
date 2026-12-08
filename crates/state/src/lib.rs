//! vigilrec-state
//!
//! 路径布局（唯一拼装入口）与磁盘生命周期。

pub mod db;
pub mod disk;
pub mod ids;
pub mod layout;
pub mod legacy;
pub mod meta;
pub mod migrations;
pub mod models;
pub mod reconcile;
pub mod repo;
pub mod suspect;

pub use db::{
    Store, StoreError, ALL_TABLES, KV_NEXT_ARTIFACT_SEQ, KV_NEXT_EVENT_SEQ, KV_NEXT_SESSION_ID,
    KV_NEXT_TASK_SEQ, KV_SCHEMA_VERSION, MIGRATIONS, SCHEMA_VERSION, T_ARTIFACTS, T_EVENTS, T_KV,
    T_ROOMS, T_SEGMENTS, T_SESSIONS, T_TASKS,
};
pub use disk::{
    cleanup_old_logs, cleanup_stale, dir_size_bytes, file_disk_usage, is_stale, judge,
    nearest_existing, now_ms, probe_with, DiskError, DiskSpace, DiskStatus, IoRates, IoSample,
    WaterLevel, Watermark, DEFAULT_RESERVE_BYTES, DEFAULT_STOP_PCT, DEFAULT_WARN_PCT,
    LOG_KEEP_COUNT, STALE_TMP_MAX_AGE_SECS,
};
pub use ids::{
    artifact_id, is_valid_id, session_id_text, task_id, time_id, timestamp_of, ID_SEPARATOR,
    SHORT_RAND_BITS, SHORT_RAND_MASK,
};
pub use layout::{
    date_dir, normalize_container, parse_timestamp, render_template, sanitize_component,
    session_stem, timestamp, Layout, SessionPaths, TemplateVars, DEFAULT_DATA_DIR,
};
pub use legacy::{ImportReport, LegacyRecord};
pub use meta::{
    cleanup_meta_tmp, clear_pp_progress, config_fingerprint, delete_meta, ensure_meta,
    extract_verified_module_outputs, find_meta_for, is_meta_write_tmp_name, list_all_meta_paths,
    looks_like_file_extension, meta_path_for, meta_subdir, pp_execution_finish, pp_execution_start,
    read_meta, recording_stem, remove_empty_dirs, set_pp_done, set_pp_progress, set_segment_stats,
    set_status, username_from_path, username_from_stem, write_meta, MetaStatus, PpExecCode,
    PpExecutionEntry, PpNodeProgress, VideoMeta, EMPTY_DIR_MIN_AGE_SECS, META_TMP_MIN_AGE_SECS,
    META_VERSION,
};
pub use models::{
    normalize_live_url, room_id_for, ArtifactRecord, ErrorBrief, EventRecord, RoomRecord,
    RoomState, SegStatus, SegmentRecord, SessionRecord, SessionStatus, TaskNode, TaskRecord,
    TaskStatus,
};
pub use reconcile::{
    cleanup_orphan_meta, is_genuinely_active, migrate_flat_meta_files,
    migrate_truncated_stem_meta_files, owned_elsewhere, repair_meta, scan_and_ensure_meta,
    started_at_from_name, NoHost, OrphanReport, PendingItem, ReconcileHost, ReconcileOptions,
    ReconcileReport, RepairOutcome, SkipReason, SEGMENT_EXTENSIONS, VIDEO_EXTENSIONS,
};
pub use repo::{Repo, EVENT_KEEP};
pub use suspect::{
    clear as clear_suspect, is_marked as is_suspect, mark as mark_suspect, marker_path,
    reasons as suspect_reasons, SUSPECT_SUFFIX,
};
