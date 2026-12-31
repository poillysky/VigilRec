//! 录制引擎：把 `RoomControl` / `PostControl` 两个接缝接到真实实现。
//!
//! ## 为什么引擎在 `app` 而不在 `capture` 或 `httpd`
//!
//! 依赖方向是 `app → httpd` 与 `app → capture`（`docs/1-架构/03-目录结构.md`）。
//! 引擎要同时用两端：`httpd::RoomControl` 是它实现的 trait，`capture::SessionRunner`
//! 是它驱动的机器。放在 `capture` 里会让 `capture` 反向依赖 `httpd`（成环）；
//! 放在 `httpd` 里会让 HTTP 层直接知道「怎么录」，`NoopControl` 那套接缝就白设计了。
//! 所以引擎落在 `app`——装配层本来就是这个位置。
//!
//! ## 一次录制由什么组成
//!
//! `probe`（是否在播）→ `resolve`（拿 StreamPlan）→ 按协议驱动取流
//! → `SessionWriter` 落盘 → 收尾判活 → 归档 → 后处理。本文件负责编排，
//! 每一段的实现都在下游 crate 里（`capture` / `media-ffmpeg` / `post`），
//! 这里只做三件它们做不了的事：
//!
//! 1. **状态广播**：`RuntimeRegistry`（面板）+ `EventBus`（SSE）+ `PipelineMetrics`（指标）
//!    必须由同一次状态跃迁同时写，三处各自算会漂移。
//! 2. **任务生命周期**：一个房间一个任务，`stop` 走 `CancelFlag` 而不是 `abort`
//!    （`abort` 会让写线程来不及 flush，尾部几秒全丢）。
//! 3. **失败归口**：任何一段失败都折成 `ErrorBrief` 落进运行态 + 一条事件，
//!    用户看到的是「哪个房间为什么停了」，不是一行 tracing 日志。

pub(super) use std::collections::BTreeMap;
pub(super) use std::collections::BTreeSet;
pub(super) use std::path::{Path, PathBuf};
pub(super) use std::sync::{Arc, OnceLock, Weak};
pub(super) use std::time::Duration;

pub(super) use async_trait::async_trait;
pub(super) use parking_lot::Mutex;

/// 「频道内没有发布者」的冷却/状态覆盖窗口（毫秒）。
///
/// 平台列表可能滞后数分钟仍报在线，而 Agora 频道里已经没人推流。
/// 这个窗口内面板显示离线、调度不重复进房；窗口结束后若平台仍报在线，
/// 再进一次房确认。90 秒是「及时性」与「空频道重连成本」的折中。
/// 这是**首次**冷却的基础值；连续 no_publisher 会按次数指数退避（见
/// `no_publisher_backoff_ms`），避免对永远报在线的空频道每 90 秒空拉。
pub(crate) const NO_PUBLISHER_RETRY_MS: i64 = 90_000;

/// 「频道内没有发布者」指数退避的上限（毫秒，30 分钟）。
///
/// 多彩等平台 `f28==2`(真人房分类)永远为真，即使主播早已下播，全量列表也一直
/// 挂着该房；纯 ws 客户端拿不到权威的 `live_in`(真在播) 字段。只能靠 Agora 实测
/// `no_publisher` 兜底，并用指数退避把空拉频率逐步拉长到 30 分钟一次，主播真开播
/// 时（重新有发布者/成功录制）再清零复位。
pub(crate) const NO_PUBLISHER_BACKOFF_MAX_MS: i64 = 30 * 60 * 1_000;

/// 连续 no_publisher 的指数退避：第 n 次冷却 = 基础值 × 2^(n-1)，封顶 30 分钟。
/// streak=0/1 → 基础值 90s；2→180s；3→360s；……封顶 30min。
pub(crate) fn no_publisher_backoff_ms(streak: u32) -> i64 {
    let n = streak.saturating_sub(1).min(10);
    (NO_PUBLISHER_RETRY_MS << n).min(NO_PUBLISHER_BACKOFF_MAX_MS)
}

/// 一场录制结束后、允许自动重开的最小间隔（毫秒）。
///
/// 主播下播后平台状态常有数十秒滞后，期间探测仍报在播；不冷却就会把同一场
/// 直播反复重开成一堆碎文件（对齐参考 girlcams `cooldown = 30 * time.Second`）。
/// 只约束自动路径：手动「开始录制」直接 `start_room`，不受此限。
pub(crate) const SESSION_END_COOLDOWN_MS: i64 = 30_000;

/// 同平台启动许可的兜底持有上限（毫秒）。
///
/// 正常情况下许可在房间进入 `Recording` 时立刻释放；若探测/解析/首帧异常
/// 卡住，不能让整个平台的启动队列陪等，超时后强制放行下一场。
pub(crate) const START_HANDOFF_TIMEOUT_MS: u64 = 60_000;

/// 连续鉴权失败多少次后暂停该房间的自动重试。
///
/// Cookie/Token 过期不会自愈，无限退避等于静默空转。取 3 次：给一次平台侧
/// 瞬时 403（并发控制 WS 抢 token 的已知瞬态）自愈的余地，又不至于拖太久。
pub(crate) const AUTH_FAIL_PAUSE_STREAK: u32 = 3;

/// 缺口类告警的最小缺片数：低于该值的零星跳号只记 WARN 日志，不推
/// `recording_gaps_growing` / `artifact.missing`，避免网络抖动丢 1~3 片时
/// 同时弹两条「录像分片缺失/录制缺口持续增长」制造噪声；真正成片丢失
/// （≥5 片）仍完整告警，且缺口仍会按清单时间轴补齐后照常归档。
pub(crate) const GAP_ALERT_MIN_MISSING: u64 = 5;

/// 按平台**启用的房间数**分配全局并发份额。
///
/// 例：`max=20`，平台 A 有 1 个启用房间、平台 B 有 19 个 → A 份额 1、B 份额
/// 19，合计正好 20。份额是「长期配额」而不是「活跃平台均分」，这样房间多的
/// 平台不会被房间少的平台永久挤占；某平台房间全部禁用/删除后份额自动回收。
pub(crate) fn platform_quota(cfg: &vigilrec_config::Config, platform: &str, max: usize) -> usize {
    let max = max.max(1);
    let total = cfg.rooms.iter().filter(|r| r.is_enabled()).count().max(1);
    let mine = cfg
        .rooms
        .iter()
        .filter(|r| r.is_enabled() && r.platform.as_str() == platform)
        .count();
    if mine == 0 {
        // 配置里已没有该平台的房间（例如刚被删除）或临时平台：只给最低 1 路。
        return 1;
    }
    max.saturating_mul(mine).div_ceil(total).clamp(1, max)
}

pub(super) use vigilrec_capture::dash::HttpDashSource;
pub(super) use vigilrec_capture::hls::{HttpPlaylistSource, HttpSegmentFetcher};
pub(super) use vigilrec_capture::{
    judge_keep, place, probe_duration, probe_head, prune_empty_dirs, remove_session, writer_config,
    CancelFlag, ConcurrencyGate, DirectDownloader, DownloadRateLimiter, DownloadTimeouts, KeepRule,
    KeepVerdict, Mp4Downloader, RoomCache, RoomLiveState, SegmentDownloader, SessionConfig,
    SessionRunner, SessionWriter, StateHub, DEFAULT_METADATA_TIMEOUT_SECS,
    DEFAULT_MP4_TIMEOUT_SECS,
};
pub(super) use vigilrec_config::metrics::PipelineMetrics;
pub(super) use vigilrec_config::obs::now_wall_ms;
pub(super) use vigilrec_config::store::ConfigStore;
pub(super) use vigilrec_config::Config;
pub(super) use vigilrec_config::ErrCode;
pub(super) use vigilrec_config::ResolvedProfile;
pub(super) use vigilrec_contract::{
    ArtifactReady, LayerError, MediaEnd, PartBoundary, PartRef, PostOutcome, PostStatus, Recovery,
    RoomPhase, StreamEnd,
};
pub(super) use vigilrec_httpd::events::{BusEvent, EventBus, EventLevel, NotifyCategory};
pub(super) use vigilrec_httpd::{
    AgoraSignTestResult, ApiError, ErrorBriefView, PostControl, ProbeResult, RecorderProgressView,
    RoomControl, RoomRuntimeView, RuntimeRegistry, StreamPlanTag,
};
pub(super) use vigilrec_net::{HttpClient, ProxyLeg};
pub(super) use vigilrec_notify::{AlertKind, Event, NotifyHub};
pub(super) use vigilrec_post::{GuardPolicy, PostService, RunOutcome, RunRequest};
pub(super) use vigilrec_sources::{
    AdapterCtx, AdapterRegistry, LegEndpoints, LiveStatus, RoomRef, SourceAdapter, SourceError,
    StreamPlan,
};
pub(super) use vigilrec_state::models::{SessionStatus, TaskStatus};
pub(super) use vigilrec_state::{artifact_id, room_id_for, Layout, Repo};

/// 连续离线满该时长（秒）后由 `set_live` 提升为 `LongOffline`。
///
/// 30 分钟：短于这个长度的下播大多会很快回来，保持常规轮询；超过后基本是
/// 「今天不播了」，退避从常规间隔拉长到 300s，减少无意义的平台请求。
pub(super) const LONG_OFFLINE_AFTER_SECS: i64 = 30 * 60;

mod control;
mod finalize;
mod helpers;
mod hooks;
mod lifecycle;
mod platform_ops;
mod probe;
mod room_state;
mod run;

#[cfg(test)]
mod tests;

use helpers::*;
pub(super) use hooks::StageHooks;
use room_state::RoomState;

/// 媒体扩展名判定（对外 API，保持 `vigilrec_app::engine::is_media_file` 路径）。
pub use helpers::is_media_file;

/// 引擎装配件。字段全公开是为了让 `wiring.rs` 按名填——十来个参数的位置参数
/// 构造器每加一个字段就要改全部调用点，而这里每个字段都长得差不多（`Arc<...>`）。
pub struct EngineParts {
    pub store: Arc<ConfigStore>,
    pub repo: Arc<Repo>,
    pub layout: Layout,
    pub runtime: Arc<RuntimeRegistry>,
    pub metrics: Arc<PipelineMetrics>,
    pub notify: Arc<NotifyHub>,
    pub legs: Arc<vigilrec_net::LegRegistry>,
    pub bus: Arc<Mutex<EventBus>>,
    /// 房间实时状态权威缓存（与 httpd 的 SSE 订阅共享同一份）。
    pub state_hub: Arc<Mutex<StateHub>>,
    pub post: Arc<PostService>,
    /// MOUFLON 密钥表（内置 4 条 + 同步服务补的）。
    ///
    /// 由装配层构造一次并共享：`parse_playlist` 每轮轮询都要查表，每次现建一张
    /// 会让 Worker 同步的结果永远用不上（新建的表里只有内置 4 条）。
    pub mouflon: Arc<parking_lot::RwLock<vigilrec_media::m3u8::MouflonKeys>>,
    /// CDN 主机选路器（L2-14/L2-15）。装配层造好并挂上预测引擎后传进来。
    pub cdn: Option<Arc<vigilrec_net::CdnSelector>>,
    /// ECH 通道池（按腿各一份；清单/分片竞速取 Cdn 腿，Api 腿已挂在客户端上）。
    ///
    /// 是可热替换的句柄：`net.ech_hosts` 改了要整体换池，引擎每次现取当前快照。
    pub ech: vigilrec_net::EchPool,
    /// 平台插件共享注册表（装配层传入；None 时回退仅内置+旧侧载，供测试用）。
    pub adapters: Option<Arc<AdapterRegistry>>,
}

/// 调度探测结果复用的有效窗口（毫秒）。
pub(crate) const PROBE_REUSE_TTL_MS: i64 = 5_000;

/// 录制引擎。
pub struct Engine {
    pub(crate) store: Arc<ConfigStore>,
    pub(crate) repo: Arc<Repo>,
    pub(crate) layout: Layout,
    runtime: Arc<RuntimeRegistry>,
    pub(crate) metrics: Arc<PipelineMetrics>,
    notify: Arc<NotifyHub>,
    legs: Arc<vigilrec_net::LegRegistry>,
    bus: Arc<Mutex<EventBus>>,
    state_hub: Arc<Mutex<StateHub>>,
    /// 直播状态世代号与刷新票据：真实录制路径在这里做 `generation` 防护。
    live_cache: Mutex<RoomCache>,
    /// 房间状态（武装/切分/失败计数/任务/合并门），可脱离 Engine 单测。
    pub(crate) rooms: RoomState,
    adapters: Arc<AdapterRegistry>,
    post: Arc<PostService>,
    mouflon: Arc<parking_lot::RwLock<vigilrec_media::m3u8::MouflonKeys>>,
    /// 在线预测引擎（L2-15）。装配层在 `build_with` 里挂上，缺席时预测全走 EWMA/直方图。
    ///
    /// 用 `OnceLock` 而不是构造参数：`Engine::new` 的 `EngineParts` 已有十个字段，
    /// 而预测引擎是**可选增强**——缺席时选路与调度必须照常工作，把它做成必填参数
    /// 会让所有测试都要造一份带磁盘目录的 `PredictionEngine`。
    predictor: OnceLock<Arc<vigilrec_net::PredictionEngine>>,
    /// 开播规律学习器（L2-15 的 schedule 侧）。同样可选。
    schedule: OnceLock<Arc<vigilrec_capture::ModelSchedule>>,
    /// CDN 主机选路器（L2-14/L2-15）。装配层挂上后适配器才会用它排 TLD 顺序。
    ///
    /// 放 `Option<Arc<...>>` 而不是 `OnceLock`：选路器要在 `Engine::new` 里就
    /// 存在（适配器上下文每次探测都要 `clone` 一份），而挂预测引擎是之后的事
    /// （`set_predictor` 内部走锁），所以生命周期与 `predictor` 不同。
    cdn: Option<Arc<vigilrec_net::CdnSelector>>,
    /// ECH 通道池（按腿）：CDN 腿用于清单/分片的竞速兜底。
    ///
    /// 与 `AppState` 共享同一个句柄——热重载后这里下一次 `current()` 就是新池。
    ech: vigilrec_net::EchPool,
    /// 指向自己的弱引用。
    ///
    /// `RoomControl::start` 只拿到 `&self`，而启动录制要 `Arc<Self>`（后台任务必须持有引擎）。
    /// 拿到 `Arc` 的常规手法是 `Arc::increment_strong_count` + `from_raw`，那是 `unsafe`，
    /// 而 workspace 的 `unsafe_code = "forbid"` 直接禁掉；`Arc::new_cyclic` 也拿不到强引用。
    /// 所以在 `new()` 里登记自己的弱引用，`start` 时升级。
    me: OnceLock<Weak<Engine>>,
    /// 录制任务单调编号（`JobHandle.token` 用）。
    next_job_id: std::sync::atomic::AtomicU64,
    /// 阶段 Hook（平台差异注入点）。主链只调 Hook，不认平台名。
    pub(super) hooks: Arc<dyn StageHooks>,
    /// 调度探测结果的短期复用缓存（房间 id → (时刻 ms, Probe)）。
    ///
    /// 调度器刚用 `probe_status` 确认在播后开始录制，`run_room` 会立刻再探一次；
    /// 5 秒内的一次性复用能省掉每个房间每次开录的重复请求（尤其含缓存的平台）。
    probe_cache: Mutex<std::collections::BTreeMap<String, (i64, vigilrec_sources::Probe)>>,
}

impl Engine {
    /// 装配引擎。
    pub fn new(p: EngineParts) -> Arc<Self> {
        let me: OnceLock<Weak<Engine>> = OnceLock::new();
        // 装配层传进来的就是 AppState/HTTP 共用的那份账本；把它登记为进程级
        // 单例，让拿不到 Engine 引用的 capture / sources / post 也能往同一本账
        // 累加（分片重试、token 刷新、后处理 actor 明细）。
        let metrics = p.metrics.clone();
        vigilrec_config::metrics::set_global(metrics.clone());
        // 声明式侧载目录取「配置文件所在目录 / data/adapters」：配置与数据都
        // 跟着部署目录走，不引入新配置项（D-05）。目录不存在时等价于没有侧载。
        let adapters = p.adapters.unwrap_or_else(|| {
            let sidecar_dir = p
                .store
                .path()
                .parent()
                .map(|d| d.join(vigilrec_sources::sidecar::SIDECAR_DIR))
                .unwrap_or_else(|| {
                    std::path::PathBuf::from(vigilrec_sources::sidecar::SIDECAR_DIR)
                });
            Arc::new(AdapterRegistry::builtin_with_sidecars(&sidecar_dir))
        });
        let engine = Arc::new(Self {
            store: p.store,
            repo: p.repo,
            layout: p.layout,
            runtime: p.runtime,
            metrics,
            notify: p.notify,
            legs: p.legs,
            bus: p.bus,
            state_hub: p.state_hub,
            live_cache: Mutex::new(RoomCache::new()),
            rooms: RoomState::default(),
            adapters,
            post: p.post,
            mouflon: p.mouflon,
            predictor: OnceLock::new(),
            schedule: OnceLock::new(),
            cdn: p.cdn,
            ech: p.ech,
            me,
            next_job_id: std::sync::atomic::AtomicU64::new(1),
            hooks: Arc::new(hooks::DefaultStageHooks),
            probe_cache: Mutex::new(std::collections::BTreeMap::new()),
        });
        // 登记失败只可能是「已登记过」，`new` 里不可能发生，但也不值得 panic。
        let _ = engine.me.set(Arc::downgrade(&engine));
        engine
    }

    /// 挂上在线预测引擎与开播规律学习器。
    ///
    /// 重复挂载直接忽略：`OnceLock` 一旦写入就不可替换，而重挂意味着装配层被调了两次
    /// （测试里偶发），换掉旧引擎会让正在训练的样本流断成两截。
    pub fn attach_predictor(
        &self,
        predictor: Arc<vigilrec_net::PredictionEngine>,
        schedule: Arc<vigilrec_capture::ModelSchedule>,
    ) {
        let _ = self.predictor.set(predictor);
        let _ = self.schedule.set(schedule);
    }

    /// 在线预测引擎（未挂载时 `None`）。
    pub fn predictor(&self) -> Option<&Arc<vigilrec_net::PredictionEngine>> {
        self.predictor.get()
    }

    /// 开播规律学习器（未挂载时 `None`）。
    pub fn schedule_learning(&self) -> Option<&Arc<vigilrec_capture::ModelSchedule>> {
        self.schedule.get()
    }

    /// 缓存一次成功的调度探测结果，供即将开始的录制复用（一次性、5 秒有效）。
    pub(crate) fn stash_probe(&self, room_id: &str, probe: &vigilrec_sources::Probe) {
        let now = Self::ts_ms();
        let mut map = self.probe_cache.lock();
        map.retain(|_, (at, _)| now.saturating_sub(*at) < PROBE_REUSE_TTL_MS);
        map.insert(room_id.to_string(), (now, probe.clone()));
    }

    /// 取出最近缓存的探测结果（取出即删除，过期返回 `None`）。
    pub(crate) fn take_cached_probe(&self, room_id: &str) -> Option<vigilrec_sources::Probe> {
        let now = Self::ts_ms();
        let mut map = self.probe_cache.lock();
        let (at, probe) = map.remove(room_id)?;
        (now.saturating_sub(at) < PROBE_REUSE_TTL_MS).then_some(probe)
    }

    /// 把自己升级成 `Arc`（`RoomControl::start` 需要）。
    fn arc(&self) -> Option<Arc<Engine>> {
        self.me.get().and_then(Weak::upgrade)
    }

    /// 当前在跑的房间数（诊断用）。
    pub fn running_rooms(&self) -> usize {
        self.rooms.jobs.lock().len()
    }

    /// 当前在跑的房间 id（编排层用来发现「已从配置里消失但还在录」的房间）。
    pub(crate) fn running_ids(&self) -> Vec<String> {
        self.rooms.jobs.lock().keys().cloned().collect()
    }

    /// 该房间是否正在录制。
    ///
    /// 编排层每轮都要问一次，所以做成不取 `Arc` 的只读查询：`RoomControl::start`
    /// 在已录时返回 `conflict`，把冲突当控制流用会让日志里全是假的 409。
    pub(crate) fn is_running(&self, room_id: &str) -> bool {
        self.rooms.jobs.lock().contains_key(room_id)
    }

    /// 取消单个房间的录制，返回是否真的取消了一个任务。
    ///
    /// 与 `RoomControl::stop` 的区别是「空闲时不算错」：编排层看到房间已下播就要
    /// 收尾，此时任务可能刚好自己结束，报错只会制造噪音。
    pub(crate) fn cancel_room(&self, room_id: &str) -> bool {
        // 只被「房间已移除/已禁用」的收割路径调用：一并解除武装，避免重新启用后
        // 仍带着旧的武装状态自动开录。
        self.set_armed(room_id, false);
        // **不摘句柄**：任务收尾（finalize 可能数十秒）期间句柄必须留着占位，
        // 否则调度会以为房间空闲而再开一场。任务自己收尾时按 token 摘除。
        let newly = match self.rooms.jobs.lock().get(room_id) {
            Some(h) if !h.cancel.is_cancelled() => {
                h.cancel.cancel();
                true
            }
            _ => false,
        };
        if newly {
            self.push_event(
                EventLevel::Info,
                NotifyCategory::Recording,
                "room.stopping",
                room_id,
            );
        }
        newly
    }

    /// 取消全部录制任务，返回取消的数量。
    ///
    /// 进程退出前必须调：`CancelFlag` 拉起后写线程才会 `flush` 尾部，
    /// 直接 `exit` 会丢掉最后几秒——直播录制里那几秒往往正是用户要的。
    /// 这里**不等待**任务结束（它们会在几百毫秒内自行收尾），调用方按需 sleep。
    pub fn stop_all(&self) -> usize {
        let mut jobs = self.rooms.jobs.lock();
        let n = jobs.len();
        for h in jobs.values() {
            h.cancel.cancel();
        }
        jobs.clear();
        n
    }

    // ---------------------------------------------------------- 启动收尾

    /// 剔除当前正在录制的房间：重启收尾绝不能碰它们的写线程与文件。
    pub(crate) fn filter_running_sessions(
        &self,
        sessions: Vec<vigilrec_state::SessionRecord>,
    ) -> Vec<vigilrec_state::SessionRecord> {
        let running = self.running_ids();
        sessions
            .into_iter()
            .filter(|s| !running.contains(&s.room_id))
            .collect()
    }

    /// 重启收尾入口：对每条遗留会话恢复水位线 → 收尾写线程 → 归档/后处理。
    ///
    /// 返回成功走完归档的会话 id。`sessions` 由装配层在启动时从
    #[cfg(test)]
    pub(crate) fn mark_running_for_test(&self, room_id: &str) {
        self.rooms.jobs.lock().insert(
            room_id.to_string(),
            JobHandle {
                cancel: CancelFlag::new(),
                platform: "test".to_string(),
                token: 0,
            },
        );
    }

    // ---------------------------------------------------------- 状态广播

    pub(crate) fn ts_ms() -> i64 {
        i64::try_from(now_wall_ms()).unwrap_or(0)
    }

    /// 一次状态跃迁同时写三处：运行态、事件总线、指标。
    pub(crate) fn set_state(&self, room_id: &str, phase: RoomPhase) {
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.state = phase;
            // 离开录制态就撤掉实时进度，避免前端在收尾/退避时还显示「正在录制」。
            if phase != RoomPhase::Recording {
                v.recorder = None;
            } else {
                // 进入录制态必须清掉上一轮探测/解析残留的错误快照：否则
                // 面板会同时显示「正在录制 + 网络异常/旧错误码」，明明已经恢复。
                v.last_error = None;
            }
        });
        self.push_event(
            EventLevel::Info,
            NotifyCategory::Recording,
            &format!("room.{}", phase.event_suffix()),
            room_id,
        );
        // 真正进入录制 → 释放同平台启动许可，允许该平台的下一场开始。
        // 失败/取消路径由任务收尾与超时看门狗释放。
        if phase == RoomPhase::Recording {
            self.rooms.release_start(room_id);
        }
    }

    pub(crate) fn set_live(&self, room_id: &str, status: LiveStatus, point: bool) {
        // 「无法判定」不覆盖上次已知状态（docs/04 §2.1）：一次空响应/网络抖动
        // 不该把「在线」翻成「未知」。只有从未有过状态时才落 unknown。
        if matches!(status, LiveStatus::Unknown) {
            let prev = self.runtime.get(room_id).live_status;
            if !prev.is_empty() && prev != "unknown" {
                return;
            }
        }
        let at = Self::ts_ms();
        // 长期离线提升：连续 `offline` 满阈值 → `LongOffline`（退避 300s）。
        // 离线计时只在明确离线时累计；任何在播/私秀/未知都会清零，避免把
        // 「偶尔抽风一次」的房间永久当成长期离线。
        let status = if status == LiveStatus::Offline {
            let since = self.rooms.offline_since(room_id, at);
            if at.saturating_sub(since) >= LONG_OFFLINE_AFTER_SECS.saturating_mul(1000) {
                LiveStatus::LongOffline
            } else {
                status
            }
        } else {
            self.rooms.clear_offline_since(room_id);
            status
        };
        let kind = status.online_kind();
        // 门票房的二级形态再细分：积分房（会员/扣点）标 `point`，其余 `ticket`。
        let kind_str = match kind {
            Some(k) => {
                if point && matches!(k, vigilrec_sources::OnlineKind::Ticket) {
                    "point".to_string()
                } else {
                    k.as_str().to_string()
                }
            }
            None => String::new(),
        };
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.live_status = status.as_str().to_string();
            v.online = kind.is_some();
            v.online_kind = kind_str.clone();
        });
        // 真实录制路径上的状态发布：先过 RoomCache 的世代号票据，再进 StateHub。
        Self::publish_live_state(
            &self.live_cache,
            &self.state_hub,
            room_id,
            status.is_live(),
            at,
            None,
        );
    }

    /// 房间直播状态落到缓存 + 状态总线的唯一入口。
    ///
    /// `RoomCache::finish_refresh` 用刷新票据校验 `generation`：上一场迟到的探测
    /// 结果不会覆盖本场状态。只有被采纳的状态才发布给 StateHub 的 SSE 订阅者。
    fn publish_live_state(
        cache: &Mutex<RoomCache>,
        hub: &Mutex<StateHub>,
        room_id: &str,
        live: bool,
        at_ms: i64,
        viewers: Option<u64>,
    ) -> bool {
        let mut cache = cache.lock();
        if cache.generation(room_id) == 0 {
            cache.register(room_id);
        }
        let was_online = cache.is_online(room_id);
        let generation = if live && !was_online {
            cache.next_generation(room_id)
        } else {
            cache.generation(room_id)
        };
        let Some(ticket) = cache.begin_refresh(room_id, at_ms) else {
            return false;
        };
        let mut state = RoomLiveState::new(live, at_ms, generation);
        if let Some(v) = viewers {
            state = state.with_viewers(v);
        }
        if !cache.finish_refresh(&ticket, state.clone()) {
            return false;
        }
        drop(cache);
        hub.lock().publish(room_id, state);
        true
    }

    /// 记录一次带层标签的失败（日志 + `/metrics`）。
    ///
    /// 只在**跨层边界**调用一次：同一失败若在多个地方打点，指标会翻倍，
    /// 运维看到的就是「一次故障、两次计数」。
    ///
    /// 层、指标码、可重试标记全部来自 [`StreamEnd`]（产生点当场给出），
    /// 这里**不再**有「原始码 → 层」的字符串表。
    fn record_layer_failure(&self, end: &StreamEnd) {
        let err = LayerError::new(
            end.layer,
            end.metric_code.clone(),
            end.retryable,
            end.message.clone(),
        );
        // 「进房成功但没有发布者视频」是主播离线/未推流的常态，不是程序故障：
        // 半糖的 real_room_id 在主播离线后仍然存在，探测会继续报在播，若这里
        // 按 ERROR 打印，日志会被每轮重试刷满。调度侧另有 5 分钟冷却。
        //
        // 这里按码判**日志级别**（不是判定策略）：同为「媒体层没流」的
        // `stream_ended` 是正常下播收尾、不会走到这个函数，不能一并降级。
        if matches!(end.code.as_str(), "agora.no_frame" | "agora.empty") {
            tracing::warn!(
                layer = err.layer.as_str(),
                code = err.code,
                retryable = err.retryable,
                context = %err.context,
                "主播未出流（离线/未推流）"
            );
        } else if matches!(
            end.metric_code.as_str(),
            "no_media_live" | "agora.no_media_live"
        ) {
            tracing::warn!(
                layer = err.layer.as_str(),
                code = err.code,
                retryable = err.retryable,
                context = %err.context,
                "平台报在播但暂未取到流，按可恢复状态冷却重试"
            );
        } else if end.metric_code.as_str() == "merge_failed" {
            tracing::warn!(
                layer = err.layer.as_str(),
                code = err.code,
                retryable = err.retryable,
                context = %err.context,
                "分片合并失败，保留 staging 分片待重试"
            );
        } else {
            tracing::error!(
                layer = err.layer.as_str(),
                code = err.code,
                retryable = err.retryable,
                context = %err.context,
                "分层错误"
            );
        }
        self.metrics
            .record_layer_error(err.layer.as_str(), &err.code, err.retryable);
    }

    /// 读取最近一次会话失败（错误码 + 时刻），供调度器判断「主播离线」冷却。
    pub(crate) fn last_no_media_at(&self, room_id: &str) -> Option<i64> {
        self.rooms.last_no_media_at(room_id)
    }

    /// 清掉房间的最近错误显示。
    ///
    /// 正常下播或成功录制后必须清：否则编排器会把上一场的
    /// `agora.no_media_live` 当成当前状态，主播重新上线后还要白等 5 分钟。
    fn clear_error(&self, room_id: &str) {
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.last_error = None;
        });
    }

    /// 只更新错误快照，不推事件/不打日志（用于连续异常的去重冷却）。
    pub(crate) fn set_error_quiet(&self, room_id: &str, code: &str, message: &str) {
        let code = self.display_error_code(room_id, code);
        let at = Self::ts_ms();
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.last_error = Some(ErrorBriefView {
                code: code.clone(),
                message: message.to_string(),
                at,
            });
        });
    }

    pub(crate) fn set_error(&self, room_id: &str, code: &str, message: &str) {
        let code = self.display_error_code(room_id, code);
        let at = Self::ts_ms();
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.last_error = Some(ErrorBriefView {
                code: code.clone(),
                message: message.to_string(),
                at,
            });
        });
        let mut ev = BusEvent::new(
            EventLevel::Error,
            NotifyCategory::Recording,
            "room.error",
            at,
        )
        .with_room(room_id)
        .with_detail("code", code.as_str())
        .with_detail("message", message);
        ev.seq = 0;
        self.bus.lock().publish(ev);
    }

    /// 房间所属平台名（房间已删/找不到返回 `None`）。
    fn room_platform(&self, room_id: &str) -> Option<String> {
        let cfg = self.store.load_full();
        self.room_cfg(&cfg, room_id).map(|r| r.platform)
    }

    /// 对外错误展示码：按平台能力收敛实现专属码，避免「没接 Agora 的平台
    /// 报 `agora.*`」这类串台（docs/04 §2.3）。
    ///
    /// **只作用于面板视图**：原始码仍由 [`Self::record_layer_failure`] 写日志
    /// 与 `/metrics`，否则排查时会丢掉真实分层信息。
    fn display_error_code(&self, room_id: &str, raw: &str) -> String {
        Self::display_error_code_for(self.room_platform(room_id).as_deref(), raw)
    }

    /// [`Self::display_error_code`] 的纯函数形态（便于单测，不碰引擎状态）。
    ///
    /// 平台能力以能力矩阵声明的协议为准：`agora.*` 只给声明了 `webrtc` 的平台，
    /// `native_*` 只给声明了 `native` 的平台，其余一律收敛成通用 `session_failed`。
    fn display_error_code_for(platform: Option<&str>, raw: &str) -> String {
        let cap = platform.and_then(vigilrec_sources::capability::find);
        let supports = |proto: &str| {
            cap.as_ref()
                .is_some_and(|c| c.protocols.iter().any(|p| p == proto))
        };
        if raw.starts_with("agora.") {
            return if supports("webrtc") {
                raw.to_string()
            } else {
                "session_failed".to_string()
            };
        }
        if matches!(raw, "native_dead" | "native_write") {
            return if supports("native") {
                raw.to_string()
            } else {
                "session_failed".to_string()
            };
        }
        raw.to_string()
    }

    /// 代理降级事件队列（编排循环每轮 drain 一次）。
    pub(crate) fn drain_proxy_degrade(&self) -> Vec<vigilrec_net::ProxyDegradeEvent> {
        self.legs.degrade().drain()
    }

    /// 关停静音代理降级（进程退出路径调用）。
    ///
    /// 优雅关闭会主动取消在途请求，连接是我们自己掐断的，`connect`/`timeout`
    /// 失败属于预期；不静音会每次重启都留一条「代理质量下降」到落盘事件流里。
    pub(crate) fn mute_proxy_degrade(&self) {
        self.legs.degrade().mute();
    }

    /// 把代理降级事件搬进事件总线。
    ///
    /// `crates/notify/src/proxy_events.rs` 给的是 `notify::Event`（渠道告警
    /// 用的形状），前端事件流要的是 `BusEvent`，两者字段不同，这里做一次
    /// 映射。**只搬 `detail` 文本，不搬结构化字段**：`notify::Event.detail`
    /// 已经做过脱敏（只有腿名/原因/下一步），代理 URL 与凭据从不进事件。
    pub(crate) fn publish_degrade_events(&self, recs: &[vigilrec_net::ProxyDegradeEvent]) {
        for ev in vigilrec_notify::degrade_events(recs) {
            let level = match ev.level {
                vigilrec_notify::Level::Info => EventLevel::Info,
                vigilrec_notify::Level::Warn => EventLevel::Warn,
                vigilrec_notify::Level::Error => EventLevel::Error,
            };
            let mut bus = BusEvent::new(
                level,
                NotifyCategory::Network,
                "notify.proxy_degraded",
                ev.ts,
            );
            bus.detail.insert("message".to_string(), ev.detail);
            self.bus.lock().publish(bus);
        }
    }

    pub(crate) fn push_event(
        &self,
        level: EventLevel,
        category: NotifyCategory,
        key: &str,
        room_id: &str,
    ) {
        self.push_event_detail(level, category, key, room_id, &[]);
    }

    /// 带结构化 `detail` 的事件（给排障留原因码与脱敏后的可读消息）。
    pub(crate) fn push_event_detail(
        &self,
        level: EventLevel,
        category: NotifyCategory,
        key: &str,
        room_id: &str,
        detail: &[(&str, &str)],
    ) {
        let mut ev = BusEvent::new(level, category, key, Self::ts_ms()).with_room(room_id);
        for (k, v) in detail {
            // 事件会落盘并透出到前端，统一在入口脱敏并限制长度一次。
            let clean = vigilrec_config::redact_text(v);
            let clean = if clean.chars().count() > 300 {
                let mut s: String = clean.chars().take(300).collect();
                s.push('…');
                s
            } else {
                clean
            };
            ev = ev.with_detail(k, &clean);
        }
        self.bus.lock().publish(ev);
    }

    /// 发一条告警（走 `notify_on` 过滤与去重，与应用内通知同一条路）。
    pub(crate) async fn alert(&self, kind: AlertKind, room_id: &str, detail: &str) {
        let ev = Event::new(kind, detail, Self::ts_ms()).with_room(room_id);
        self.notify.notify(&ev, Self::ts_ms()).await;
    }

    /// 把降级事件同时投给外部渠道（告警去重与节流由 `notify` 负责）。
    ///
    /// 只对 `is_urgent` 的降级发：`direct` 兜底意味着真实 IP 已经暴露，
    /// `give_up` 意味着这条腿彻底不可用——两者都该进手机。`backup` 只是
    /// 换了条备用线路，进事件流足够。
    pub(crate) async fn alert_degrade(&self, recs: &[vigilrec_net::ProxyDegradeEvent]) {
        for rec in recs.iter().filter(|r| vigilrec_notify::is_urgent(r)) {
            let ev = vigilrec_notify::degrade_event(rec);
            self.notify.notify(&ev, Self::ts_ms()).await;
        }
    }

    /// `mouflon.sync_interval`（秒，`<= 0` 表示不周期同步）。
    pub(crate) fn sync_interval_secs(&self) -> i64 {
        self.store.load_full().mouflon.sync_interval
    }

    /// 用 Worker 拉回的密钥表补本地（只补缺的，本地已有永不覆盖）。
    ///
    /// 返回新增条目数。**不缓存 `updated_at` 做跳过**：本地表在内存里，进程重启
    /// 就没了，按哈希跳过会让重启后的第一次同步什么都不补。
    pub(crate) async fn sync_mouflon_keys(&self) -> Result<usize, String> {
        let cfg = self.store.load_full();
        let url = cfg.mouflon.worker_url.trim().to_string();
        if url.is_empty() {
            return Err("mouflon.worker_url 未配置".into());
        }
        let client = self.legs.client(ProxyLeg::Api);
        let worker =
            vigilrec_capture::fetch_worker(client.as_ref(), &url, cfg.mouflon.auth_token.as_str())
                .await?;
        let report = vigilrec_capture::merge_worker(&mut self.mouflon.write(), worker);
        if report.dropped > 0 {
            tracing::warn!(
                dropped = report.dropped,
                "Worker 推来的 keystream 有非法条目，已忽略"
            );
        }
        if report.changed() {
            tracing::info!(
                added = report.added,
                total = report.total,
                updated_at = report.updated_at.as_deref().unwrap_or("-"),
                "MOUFLON 密钥表已更新"
            );
            self.push_event(
                EventLevel::Info,
                NotifyCategory::Platform,
                "mouflon.keys_updated",
                "",
            );
        }
        Ok(report.added)
    }

    // ---------------------------------------------------------- 配置解析

    /// 按房间 id 找配置项。
    ///
    /// `room_id` 是 URL 派生的 hash，配置里没有这一列，所以只能全表扫
    /// （与 `httpd::rooms_api::find_room_index` 同口径）。
    pub(crate) fn room_cfg(
        &self,
        cfg: &Config,
        room_id: &str,
    ) -> Option<vigilrec_config::RoomConfig> {
        cfg.rooms
            .iter()
            .find(|r| room_id_for(&r.url) == room_id)
            .cloned()
    }

    /// 该房间的 effective profile（探测/录制/落盘/后处理全链唯一读入口）。
    ///
    /// 每次现算，不缓存：07§4.2 要求「改 profile 只影响下一次探测/落盘，
    /// 不打断在录房间」——缓存就得处理失效，而现算本来就是对的。
    fn profile_for(&self, room: &vigilrec_config::RoomConfig, cfg: &Config) -> ResolvedProfile {
        cfg.resolve_room_profile(room)
    }

    /// 该房间某条腿的出口客户端。
    ///
    /// 全局三腿是单例（`LegRegistry`），只有「该域对该平台做了逐腿覆盖」时
    /// 才现建一个域级客户端——否则多域共用同一槽位，最后写入的域会污染另一个
    /// 域的出口。判据用 `overrides_leg` 而不是比较 URL：把平台腿显式覆盖成
    /// 与全局相同的 URL 时也该走域级客户端（那是「钉死这条腿」的语义）。
    fn client_for_leg(
        &self,
        profile: &ResolvedProfile,
        platform: &str,
        leg: vigilrec_config::ProfileLeg,
    ) -> Arc<dyn HttpClient> {
        let net_leg = proxy_leg_of(leg);
        // 平台级 `use_proxy = false`：这条腿必须直连，域 Profile 与全局腿都
        // 不再生效。判据放在这里而不是 `choose_leg` 里，是因为「强制直连」
        // 与「用哪条代理」是两件事：前者要现建一个无代理客户端，后者只是挑
        // 一个 URL。
        if !self.platform_allows_proxy(platform) {
            return self.direct_leg_client(net_leg, platform);
        }
        let url = match choose_leg(profile, platform, leg) {
            LegChoice::Global => {
                // 全局腿有备份/兜底时包一层降级链：`net.proxy_backups` 与
                // `net.proxy_fallback` 只有在这条路径上才真正生效。
                // 主腿直连且无备份时 `fallback_client` 返回 `None`（包一层
                // 只是白多一次分派），直接给单例客户端。
                return match self.legs.fallback_client(net_leg) {
                    Some(c) => c.with_platform(platform),
                    None => self.legs.client(net_leg).with_platform(platform),
                };
            }
            LegChoice::Domain(u) => u,
        };
        let proxy = vigilrec_net::proxy::ProxyConfig::new(url.as_str());
        match self.legs.build_for(Some(&proxy), net_leg) {
            Ok(c) => c.with_platform(platform),
            Err(e) => {
                // 域级代理建不起来（URL 非法等）时退回全局腿，并留一条告警：
                // 静默直连会让本该走代理的域裸奔，比慢一点危险得多。
                tracing::warn!(
                    platform,
                    leg = net_leg.as_str(),
                    // 只打去凭据后的 URL：`socks5://user:pass@host` 的
                    // userinfo 是凭据，进日志就等于泄露（红线 8）。
                    url = %vigilrec_config::security::strip_userinfo(&url),
                    error = %e,
                    "域级代理腿构造失败，退回全局腿"
                );
                self.legs.client(net_leg).with_platform(platform)
            }
        }
    }

    /// 显式直连的客户端（计划声明 `ProxyLeg::Direct` 时用）。
    ///
    /// 不能拿 `self.legs.client(Api)` 顶替：全局 api 腿可能配了代理，那就不再是
    /// 直连了。这里现建一个不带代理的客户端（`build_for(None, ..)` 内部走
    /// `no_proxy()`，不读环境变量）。
    fn direct_client(&self) -> Arc<dyn HttpClient> {
        match self.legs.build_for(None, ProxyLeg::Api) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "直连客户端构造失败，退回 api 腿");
                self.legs.client(ProxyLeg::Api)
            }
        }
    }

    /// 某平台被强制直连时的腿客户端（不带任何代理）。
    ///
    /// 与 [`Self::direct_client`] 的差别只在腿槽位：这里保留 `net_leg`，让
    /// 限速、ECH、UA 等按腿区分的策略仍然生效，只是把代理摘掉。
    fn direct_leg_client(
        &self,
        net_leg: vigilrec_net::ProxyLeg,
        platform: &str,
    ) -> Arc<dyn HttpClient> {
        match self.legs.build_for(None, net_leg) {
            Ok(c) => c.with_platform(platform),
            Err(e) => {
                tracing::warn!(
                    platform,
                    leg = net_leg.as_str(),
                    error = %e,
                    "强制直连客户端构造失败，退回全局腿"
                );
                self.legs.client(net_leg).with_platform(platform)
            }
        }
    }

    /// 该平台是否允许走代理（配置缺失视为允许）。
    ///
    /// 缺省允许：`platforms_cfg` 出厂是空表，缺省禁止会让 `net.proxies.*`
    /// 里配好的代理在用户点开弹窗前全部静默失效。
    fn platform_allows_proxy(&self, platform: &str) -> bool {
        self.store
            .load_full()
            .platforms_cfg
            .get(platform)
            .map(|p| p.use_proxy)
            .unwrap_or(true)
    }

    /// 探测用的出口客户端：一律走该域的 `api` 腿。
    fn client_for(&self, room: &vigilrec_config::RoomConfig, cfg: &Config) -> Arc<dyn HttpClient> {
        let profile = self.profile_for(room, cfg);
        self.client_for_leg(&profile, &room.platform, vigilrec_config::ProfileLeg::Api)
    }

    /// 转推用：按取流计划声明的出口腿（`plan.proxy`）选客户端。
    ///
    /// 之前转推固定拿全局 api 腿客户端，`Cdn` 腿的 BIGO/Stripchat 等计划会
    /// 走错代理。这里与录制路径复用同一套 `plan_leg` + `client_for_leg`。
    pub(crate) fn relay_http_for(&self, room_id: &str, plan: &StreamPlan) -> Arc<dyn HttpClient> {
        let cfg = self.store.load_full();
        let Some(room) = self.room_cfg(&cfg, room_id) else {
            return self.direct_client();
        };
        self.relay_http_with_room(&cfg, &room, plan)
    }

    /// 转推用（未加入配置的全平台房间）：按平台+URL 临时构造的房间选客户端。
    pub(crate) fn relay_http_for_ext(
        &self,
        platform: &str,
        url: &str,
        plan: &StreamPlan,
    ) -> Arc<dyn HttpClient> {
        let cfg = self.store.load_full();
        let room = vigilrec_config::RoomConfig {
            platform: platform.to_string(),
            url: url.to_string(),
            name: String::new(),
            enabled: Some(true),
            important: false,
            profile: None,
        };
        self.relay_http_with_room(&cfg, &room, plan)
    }

    fn relay_http_with_room(
        &self,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        plan: &StreamPlan,
    ) -> Arc<dyn HttpClient> {
        let profile = self.profile_for(room, cfg);
        match plan_leg(plan) {
            Some(leg) => self.client_for_leg(&profile, &room.platform, leg),
            None => self.direct_client(),
        }
    }

    /// 转推用：按取流计划解析出的代理 URL（RTMP/Native 裸协议需要原始地址）。
    pub(crate) fn relay_proxy_for(&self, room_id: &str, plan: &StreamPlan) -> Option<String> {
        let cfg = self.store.load_full();
        let room = self.room_cfg(&cfg, room_id)?;
        self.relay_proxy_with_room(&cfg, &room, plan)
    }

    /// 转推用（未加入配置的全平台房间）：按平台+URL 临时构造的房间解析代理 URL。
    pub(crate) fn relay_proxy_for_ext(
        &self,
        platform: &str,
        url: &str,
        plan: &StreamPlan,
    ) -> Option<String> {
        let cfg = self.store.load_full();
        let room = vigilrec_config::RoomConfig {
            platform: platform.to_string(),
            url: url.to_string(),
            name: String::new(),
            enabled: Some(true),
            important: false,
            profile: None,
        };
        self.relay_proxy_with_room(&cfg, &room, plan)
    }

    fn relay_proxy_with_room(
        &self,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        plan: &StreamPlan,
    ) -> Option<String> {
        let profile = self.profile_for(room, cfg);
        plan_leg(plan)
            .map(|leg| profile.proxy_for(&room.platform, leg))
            .filter(|p| !p.trim().is_empty())
    }

    /// 本房间三条腿的出口（适配器按腿发请求用）。
    ///
    /// 三腿一起给：适配器在 `resolve` 里可能同时打 api（房间详情）和 cdn
    /// （CDN 清单竞速），两条腿的域策略可能完全不同，装配层分不清它要用哪条，
    /// 所以整组交出去，由适配器经 `ctx.http_for(leg)` 自取。
    fn endpoints_for(&self, profile: &ResolvedProfile, platform: &str) -> LegEndpoints {
        LegEndpoints::new(
            self.client_for_leg(profile, platform, vigilrec_config::ProfileLeg::Api),
            self.client_for_leg(profile, platform, vigilrec_config::ProfileLeg::Cdn),
            self.client_for_leg(profile, platform, vigilrec_config::ProfileLeg::Browse),
            self.client_for_leg(profile, platform, vigilrec_config::ProfileLeg::Upload),
        )
    }

    /// 组装适配器上下文（四处调用点共用，免得每处都手写五个字段）。
    fn adapter_ctx(
        &self,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        profile: &ResolvedProfile,
        http: Arc<dyn HttpClient>,
    ) -> AdapterCtx {
        AdapterCtx {
            http,
            cfg: cfg.clone(),
            platform: room.platform.clone(),
            cdn: self.cdn.clone(),
            profile: Some(Arc::new(profile.clone())),
            endpoints: Some(Arc::new(self.endpoints_for(profile, &room.platform))),
            // 平台内部 ID 来自运行态（首次探测回填、落 redb `rooms` 表）：
            // 有它适配器就走按 ID 查询的主路径（docs/04 §4）。
            known_source_id: self.runtime.get(&room_id_for(&room.url)).source_model_id,
            // 已记住的主播展示名：探测拿不到真实昵称的平台用它兜底，防止 slug 覆盖。
            known_host_name: Some(self.runtime.get(&room_id_for(&room.url)).host_name)
                .filter(|s| !s.trim().is_empty()),
            // CDN 竞速的兜底腿：与录制层的 `CdnRacer` 共用同一份按腿 ECH 池
            // （各取 `for_leg(Cdn)`），否则 master 直连被 CF 拦时会退化成
            // 「所有 TLD 都失败」。每次现取当前快照：热重载后下一次探测即用新池。
            ech: Some(self.ech.current()),
        }
    }
}

/// 一次录制的成果。
pub(super) struct Recorded {
    session_id: u64,
    bytes: u64,
    fragments: u64,
    /// part0 的**最终**媒体路径。开启合并时入口即 `-P01`；关闭合并且未切分时
    /// 就是入口 `paths.media`。`finalize_and_post` 必须用它而不是入口的旧名。
    final_media: std::path::PathBuf,
    /// 分轨产出的全部文件（`native_guest` 专用；其它协议为空）。
    ///
    /// 分轨每路一个独立文件序列，且**不做自动合并**（docs/03 §6），所以归档
    /// 必须逐文件处理，不能只拿 part0。
    guest_files: Vec<std::path::PathBuf>,
}

// 对外兼容转发：这些状态方法原先在 `Engine` 上，迁到 `RoomState` 后
// 保留同签名转发，`disk_guard` / `orchestrator` 调用点零改动。
impl Engine {
    pub(crate) fn is_armed(&self, room_id: &str) -> bool {
        self.rooms.is_armed(room_id)
    }
    /// 取出并清空「立即探测」唤醒集合（编排器消费）。
    pub(crate) fn take_wakes(&self) -> BTreeSet<String> {
        self.rooms.take_wakes()
    }
    pub(crate) fn set_armed(&self, room_id: &str, on: bool) {
        self.rooms.set_armed(room_id, on);
        // 武装要跨重启存活：否则重启后所有房间退化成「只探测不录」。
        if let Err(e) = self.repo.set_room_armed(room_id, on) {
            tracing::warn!(room = %room_id, error = %e, "武装状态落库失败");
        }
        if on {
            // 开启监控要尽快生效：让编排器下一轮清退避/终态并立即探测。
            self.rooms.wake(room_id);
        }
        // 武装状态要能被前端读到（按钮语义是「监控开关」，不随录制状态自变）。
        self.runtime
            .update(room_id, |v: &mut vigilrec_httpd::RoomRuntimeView| {
                v.armed = on;
                // 停止监控/摘队时清掉软失败留下的 Backoff，否则前端「监控状态」
                // 会一直显示「重试中…」，看起来像还在录。
                if !on && v.state == RoomPhase::Backoff {
                    v.state = RoomPhase::Idle;
                }
            });
    }

    /// 取下一个录制任务号。
    pub(crate) fn next_job_token(&self) -> u64 {
        self.next_job_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// 探测确认当前不在播后，清掉上一场软失败留下的 `Backoff`。
    ///
    /// 只回退 `Backoff → Idle`，不碰录制/收尾等其它状态：下播或不再重试时，
    /// 「监控状态」应该回到「等待开播」，而不是永远停在「重试中…」。
    pub(crate) fn clear_backoff(&self, room_id: &str) {
        self.runtime
            .update(room_id, |v: &mut vigilrec_httpd::RoomRuntimeView| {
                if v.state == RoomPhase::Backoff {
                    v.state = RoomPhase::Idle;
                }
            });
    }
    pub(crate) fn set_disk_low(&self, roots: BTreeSet<PathBuf>, archive_low: bool) {
        self.rooms.set_disk_low(roots, archive_low)
    }
    pub(crate) fn resolve_fail_streak(&self, room_id: &str) -> u32 {
        self.rooms.resolve_fail_streak(room_id)
    }
    pub(crate) fn last_soft_error_at(&self, room_id: &str) -> Option<i64> {
        self.rooms.last_soft_error_at(room_id)
    }
    pub(crate) fn last_no_publisher_at(&self, room_id: &str) -> Option<i64> {
        self.rooms.last_no_publisher_at(room_id)
    }
    pub(crate) fn no_publisher_retry_ms(&self, room_id: &str) -> i64 {
        self.rooms.no_publisher_retry_ms(room_id)
    }
    pub(crate) fn last_session_end_at(&self, room_id: &str) -> Option<i64> {
        self.rooms.last_session_end_at(room_id)
    }
}
