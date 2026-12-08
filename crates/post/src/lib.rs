//! vigilrec-post：后处理层（`docs/2-分层设计/14-L5后处理层.md`）。
//!
//! 三块：
//! - [`module`]：外部二进制模块协议（`--describe` 自描述 + stdin/stdout 行协议 +
//!   端口类型系统），纯解析，可单测。
//! - [`runner`]：模块进程拉起与流式驱动（双读线程 + 取消 + 超时 + ffmpeg 同源注入）。
//! - [`dag`]：拓扑排序、连线校验、增量续跑（脏节点判定）、调度器。
//! - [`queue`]：持久队列三权分离（认领 / 维护占位 / 删除意图 / 删除执行四种 RAII 守卫）。
//! - [`aimd`]：AIMD 并发决策与同步信号量（压力档 → 许可数）。
//! - [`listing`]：录制列表三合一视图与删除协调。
//! - [`nodes`]：内建节点（gen_srt / extract_cover / audio_convert）。
//! - [`service`]：编排服务（claim → 许可 → 增量续跑 → 逐节点执行 → 收尾回填）。
//! - 后续：列表与删除协调、Processor 抽象、NsfwGuard、社区模块分发。

pub mod aimd;
pub mod constraint;
pub mod dag;
pub mod guard;
pub mod listing;
pub mod module;
pub mod nodes;
pub mod notify_nodes;
pub mod processors;
pub mod queue;
pub mod registry;
pub mod runner;
pub mod service;

pub use aimd::{
    judge_pressure, next_pp_permits, PressureEma, PressureLevel, PressureSample, SemGuard,
    SyncSemaphore, ACQUIRE_POLL, CPU_CRITICAL, CPU_HIGH_PP, CPU_LOW_PP, EMA_ALPHA,
    MEM_COMFORTABLE_RATIO, MEM_CRITICAL_RATIO, MEM_HIGH_RATIO,
};
pub use dag::{
    all_succeeded, build_effective_pipeline, build_pre_collected, compute_dirty_nodes,
    group_paths_by_bundle, merge_with_prev_results, node_config_fingerprint, passthrough_outputs,
    port_set, ungroup_paths_from_bundle, Edge, GraphError, NodeInputRef, Pipeline, PipelineNode,
    PortPaths, ReadyNode, Scheduler, ROOT_NODE_ID,
};
pub use module::{
    builtin_module_infos, compare_versions, dedupe_by_version, has_valid_module_filename,
    is_executable_file, name_from_filename, pack_bundle, parse_stdout_line, run_builtin,
    unpack_bundle, version_from_filename, ModuleInfo, ModuleInput, ModuleLocale, ModuleOutput,
    ParamDef, PortType, RecordingContext, StdoutEvent, BUILTIN_PREFIX, BUILTIN_RECORDING_INPUT,
    BUILTIN_UNPACK, BUNDLE_SEP, DEFAULT_PORT_TYPE, DESCRIBE_FLAG, ENV_FFMPEG, ENV_FFPROBE,
    KNOWN_PLATFORMS,
};
pub use nodes::{
    audio_convert, describe_proc_error, exists_on_disk, extract_cover, format_local, gen_srt,
    node_infos, run_node, srt_time, NodeContext, NodeOutcome, AUDIO_CONVERT_TIMEOUT_SECS,
    CONVERT_TMP_SUFFIX, COVER_DEFAULT_AT_SEC, COVER_JPEG_QUALITY, COVER_MAX_AUTO_AT_SEC,
    COVER_TIMEOUT_SECS, DEFAULT_AUDIO_BITRATE, DEFAULT_AUDIO_CODEC, DEFAULT_FFMPEG,
    DEFAULT_FFPROBE, NODE_AUDIO_CONVERT, NODE_EXTRACT_COVER, NODE_GEN_SRT, SRT_PROBE_TIMEOUT_SECS,
};
pub use notify_nodes::{
    build_notice, compress_cover, node_infos as notify_node_infos, run_notify_node, split_inputs,
    ArtifactNotice, NoNotifier, Notifier, COVER_SUFFIX, DISCORD_LIMIT_BYTES, JPEG_Q_END,
    JPEG_Q_START, JPEG_Q_STEP, NODE_NOTIFY_DISCORD, NODE_NOTIFY_TELEGRAM, TELEGRAM_LIMIT_BYTES,
};
pub use queue::{
    needs_delete, recording_key, sidecar_images, BlockReason, ClaimError, DeleteOutcome,
    LivenessSource, PostQueue, PpClaim, PpRemovalExecution, PpRemovalGuard, PpReservation,
    QueueTask, TaskPhase, DELETE_CANCEL_POLL_MS, DELETE_CANCEL_WAIT_MS,
};
pub use runner::{
    apply_tool_env, cancel, describe_info, is_cancelled, make_cancel_flag, merge_params, no_window,
    run_module, CancelFlag, NodeRun, RunError, DESCRIBE_TIMEOUT_SECS, POLL_INTERVAL,
    STDERR_TAIL_CAP,
};
pub use service::{
    default_max_permits, default_params, first_missing_module, is_builtin_node, module_map,
    port_types_compatible, surviving_path, ModuleLookup, PipelineLoader, PostService, RunOutcome,
    RunRequest, ServiceEnv, BACKFILL_PROBE_TIMEOUT_SECS, CLAIM_POLL_MS, CLAIM_RESERVED_WAIT_MS,
    MERGE_MODULE_ID, NODE_TIMEOUT_SECS,
};

pub use listing::{
    delete_recording, format_stamp, list_recordings, parse_timestamp_from_stem, snapshot_now,
    timestamps_of, ActiveSession, DeleteConfig, DeleteError, ListingSources, RecordingEntry,
    REMOVE_RETRY_ATTEMPTS, REMOVE_RETRY_DELAY_MS,
};

pub use processors::{
    build_sprite, image_height, preview_targets, sample_interval, trim_snapshots,
    FixStampProcessor, MoveProcessor, PreviewSprite, PreviewTarget, Processor, ProcessorCtx,
    ProcessorError, ShellProcessor, SliceProcessor, SLICE_DEFAULT_SEGMENT_SEC, SLICE_TIMEOUT_SECS,
    SNAPSHOT_KEEP_MS, SPRITE_DEFAULT_CELL_WIDTH, SPRITE_DEFAULT_COLUMNS, SPRITE_DEFAULT_SAMPLES,
    SPRITE_MAX_INTERVAL_SEC, SPRITE_TIMEOUT_SECS,
};

pub use guard::{
    blur_all, blur_image, blurred_path, display_path, judge_frame, needs_confirm, nsfw_tag,
    select_frames, FrameVerdict, GuardError, GuardPolicy, BLACK_LUMA_THRESHOLD, BLURRED_TAG,
    BLUR_TIMEOUT_SECS, DEFAULT_BLUR_RADIUS, MAX_CONSECUTIVE_SKIPS, SKIN_RATIO_THRESHOLD,
};

pub use registry::{
    apply_mirror, current_platform, download_url_for, entry_from_info, expected_hash_for,
    install_bytes, install_module, installed_map, installed_version, is_safe_id,
    looks_like_version, module_files, needs_upgrade, parse_registry, platform_exe_ext,
    remove_module_files, sha256_hex, target_file_name, tmp_path, uninstall_module, validate_entry,
    InstallError, InstallOutcome, InstallSink, RegistryModule, CONNECT_TIMEOUT_SECS,
    INSTALL_TMP_SUFFIX, PROGRESS_STEP_BYTES, READ_TIMEOUT_SECS, TOTAL_TIMEOUT_SECS,
};

pub use constraint::{
    assert_copy_only, audit_pipeline, audit_summary, check_copy_only, mentions_encoder, self_check,
    AuditFinding, TranscodePolicy, TranscodeViolation, CODEC_FLAGS, COPY_ONLY_ARGS, COPY_VALUE,
    ENCODER_HINTS, NORMALIZE_ARGS,
};
