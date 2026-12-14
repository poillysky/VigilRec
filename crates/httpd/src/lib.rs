//! vigilrec-httpd：L7 接入层（axum REST + SSE + 文件系统浏览器）。
//!
//! 分层：`docs/2-分层设计/16-L7接入层.md`、契约：`docs/1-架构/04-数据模型与API契约.md`。

pub mod alert_api;
pub mod app;
pub mod assets;
pub mod auth;
pub mod baoyu_api;
pub mod bigo_api;
pub mod cache_api;
pub mod cover_cache;
pub mod data_api;
pub mod diagnose_api;
pub mod duocai_api;
pub mod emitter;
pub mod error;
pub mod event_store;
pub mod events;
pub mod fc2_api;
pub mod fs_watch;
pub mod fsguard;
pub mod meta_api;
pub mod mouflon_api;
pub mod notify_bridge;
pub mod nsfw_api;
pub mod observe_bridge;
pub mod pandatv_api;
pub mod platform_api;
pub mod platform_health_api;
pub mod proxy_api;
pub mod room_search;
pub mod rooms_api;
pub mod rooms_cache;
pub mod routes_sse;
pub mod secret_api;
pub mod soop_api;
pub mod state;
pub mod stripchat_api;
pub mod update_api;

pub use app::default_readiness;
pub use app::{
    build_router, AgoraSignTestResult, AppState, ErrorBriefView, NoopControl, PostControl,
    ProbeResult, RecorderProgressView, RoomControl, RoomRuntimeView, RuntimeRegistry,
    StreamPlanTag, API_VERSION, PLATFORM_MATRIX_VERSION, SERVICE_NAME,
};
pub use assets::{asset_count, asset_names, resolve as resolve_static, INDEX_FILE};
pub use auth::{
    check_password_strength, extract_token, AuthError, Authenticator, FailCounter, Session,
    LOCKOUT_SECS, MAX_FAIL, MAX_SESSIONS, MIN_PASSWORD_LEN, TOKEN_RENEW_SECS, TOKEN_TTL_SECS,
};
pub use emitter::{
    ChannelSend, Command, CutPoint, DataChannel, EmitState, Mailbox, MailboxPush, OrderedEmitter,
    RoomActor, SlowHandlerWatch, TransitionHistory, DATA_CHANNEL_CAPACITY, EMITTER_WINDOW,
    HISTORY_LEN, MAILBOX_CAPACITY, SLOW_HANDLER_MS,
};
pub use error::{ApiError, ApiResult};
pub use events::{
    format_sse, parse_last_event_id, reconnect_delay_secs, BusEvent, EventBus, EventLevel,
    Notification, NotifyCategory, SseEvent, VersionGuard, VersionedFrame, NOTIFY_DEDUPE_WINDOW_MS,
    NOTIFY_KEEP, SSE_HEARTBEAT_SECS, SSE_RETRY_BASE_SECS, SSE_RETRY_MAX_SECS,
};
pub use fs_watch::{
    classify, is_noisy_path, plan_roots, sha256_file, sha256_hex, verify_package, ChangeKind,
    DebounceClass, Debouncer, FsChange, ProgressThrottle, ReplacePlan, SelfUpdater,
    UpdateError as SelfUpdateError, UpdateProgress, WatchRoot, DEBOUNCE_DIR_MS,
    DEBOUNCE_LARGE_FILE_MS, DEBOUNCE_PREVIEW_MS, LARGE_FILE_BYTES, MAX_PENDING_PATHS,
    PROGRESS_THROTTLE_MS,
};
pub use fsguard::{
    decode_path_param, is_executable, is_inside, list_drives, normalize_lexical, DirEntry,
    DirListing, FsError, PathGuard, HIDDEN_PREFIX,
};
pub use notify_bridge::{category_of, level_of, NotifyBridge};
pub use rooms_api::{RoomInput, RoomList, RoomObject};
pub use state::{
    apply_update, build_snapshot, AppSnapshot, ConfigEditor, FieldPath, FieldUpdate, PlatformView,
    RoomView, UpdateError, UpdateOutcome, SLICE_EVENTS, SLICE_PLATFORMS, SLICE_ROOMS,
    SLICE_SETTINGS, SNAPSHOT_EVENT_LIMIT,
};
pub use update_api::{CheckResponse, ManifestAsset, UpdateManifest, UpdateSlot, MANIFEST_VERSION};
/// 房间过程状态（`RoomRuntimeView.state` 的类型，序列化为原字符串）。
pub use vigilrec_contract::RoomPhase;
