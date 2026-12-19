//! vigilrec-capture-archive：L3b 冷归档（合并 / 收尾 / 清扫 / 恢复 / 冷热分层）。
//!
//! 允许依赖 [`vigilrec_capture_core`] 的 part 类型；反过来 core 不得依赖本 crate
//! （编译期由依赖图强制，见 `docs/01` §9.1）。

pub mod finalize;
pub mod janitor;
pub mod lifecycle;
pub mod merge;
pub mod recover;
pub mod tiering;

pub use finalize::{
    fsync_dir, fsync_file, judge_keep, move_to_damaged, place, probe_duration, prune_empty_dirs,
    remove_session, unique_dest, KeepRule, KeepVerdict, PlaceError, Placed, TransferKind,
};
pub use janitor::{
    date_dirs, mtime_ms, now_ms, plan_max_items, plan_retention, sweep, sweep_archive_fragments,
    sweep_empty_dirs, sweep_retention, sweep_staging, sweep_stale_work_dirs, within_grace,
    JanitorConfig, JanitorReport, RetentionCandidate, DEFAULT_GRACE_SEC, RETENTION_BATCH,
    STALE_WORK_GRACE_SEC,
};
pub use lifecycle::{
    DomainLifecycle, LifecycleSet, RootLevel, TickReport, DEFAULT_SWEEP_INTERVAL_MS,
};
pub use merge::{
    classify_media, merge_group, merge_run, MergeConfig, MergeError, MergeOutcome, MissingGuard,
    MissingGuardPolicy, PartPlayability, TimelineMode,
};
pub use recover::{
    index_path_for, inspect_file, is_media, is_mp4, normalize, prune_staging, recover,
    scan_staging, KnownSession, RecoveryAction, RecoveryReport, SessionState, StagedFile,
    INDEX_EXTENSION, MEDIA_EXTENSIONS, STAGING_DEPTH,
};
pub use tiering::{cold_path, plan_tiering, TierCandidate, TierPlan};
