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

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex;

/// 「频道内没有发布者」的冷却/状态覆盖窗口（毫秒）。
///
/// 平台列表可能滞后数分钟仍报在线，而 Agora 频道里已经没人推流。
/// 这个窗口内面板显示离线、调度不重复进房；窗口结束后若平台仍报在线，
/// 再进一次房确认。90 秒是「及时性」与「空频道重连成本」的折中。
pub(crate) const NO_PUBLISHER_RETRY_MS: i64 = 90_000;

use vigilrec_capture::dash::HttpDashSource;
use vigilrec_capture::hls::{HttpPlaylistSource, HttpSegmentFetcher};
use vigilrec_capture::{
    judge_keep, place, probe_duration, probe_head, prune_empty_dirs, remove_session, writer_config,
    CancelFlag, ConcurrencyGate, DirectDownloader, DownloadRateLimiter, DownloadTimeouts, KeepRule,
    KeepVerdict, Mp4Downloader, RoomCache, RoomLiveState, SegmentDownloader, SessionConfig,
    SessionRunner, SessionWriter, StateHub, DEFAULT_METADATA_TIMEOUT_SECS,
    DEFAULT_MP4_TIMEOUT_SECS,
};
use vigilrec_config::metrics::PipelineMetrics;
use vigilrec_config::obs::now_wall_ms;
use vigilrec_config::store::ConfigStore;
use vigilrec_config::Config;
use vigilrec_config::ErrCode;
use vigilrec_config::ResolvedProfile;
use vigilrec_contract::{
    ArtifactReady, Layer, LayerError, PartBoundary, PartRef, PostOutcome, PostStatus,
};
use vigilrec_httpd::events::{BusEvent, EventBus, EventLevel, NotifyCategory};
use vigilrec_httpd::{
    AgoraSignTestResult, ApiError, ErrorBriefView, PostControl, ProbeResult, RecorderProgressView,
    RoomControl, RoomRuntimeView, RuntimeRegistry, StreamPlanTag,
};
use vigilrec_net::{HttpClient, ProxyLeg};
use vigilrec_notify::{AlertKind, Event, NotifyHub};
use vigilrec_post::{GuardPolicy, PostService, RunOutcome, RunRequest};
use vigilrec_sources::{
    AdapterCtx, AdapterRegistry, LegEndpoints, LiveStatus, RoomRef, SourceAdapter, SourceError,
    StreamPlan,
};
use vigilrec_state::models::{SessionStatus, TaskStatus};
use vigilrec_state::{artifact_id, room_id_for, Layout, Repo};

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
    /// ECH 通道池（清单/分片竞速的兜底腿）。
    pub ech: Arc<vigilrec_net::EchClients>,
}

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
    adapters: AdapterRegistry,
    post: Arc<PostService>,
    mouflon: Arc<parking_lot::RwLock<vigilrec_media::m3u8::MouflonKeys>>,
    jobs: Mutex<BTreeMap<String, JobHandle>>,
    /// 每个房间的合并串行锁（对齐参考实现的「房间级合并工作线程」）。
    ///
    /// 滚动合并（part 封口即触发）与 run 结束合并共用同一把锁：同房并发
    /// 重编码会同时读同一批分片，且先完成的那个删源后，另一个必然失败并
    /// 可能重复产出成品。锁按房间惰性创建，房间移除后残留无妨（只占一个空锁）。
    merge_gates: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// 每房间合并执行器：part 封口只更新 pending，最多一个 worker 在跑。
    ///
    /// 之前是「每封口一片就 spawn 一个任务」，合并慢时任务随 part 线性堆积。
    /// 现在同房间最多一个 worker + 一个待处理标记，天然背压。
    merge_workers: Mutex<BTreeMap<String, MergeWorkerState>>,
    /// 已「武装」的房间（用户点过开始录制）。
    ///
    /// 与 `enabled` 是两级语义（对齐参考实现 `armed`）：`enabled` = 参与定时探测，
    /// `armed` = 探测到在播时真正开录。**新加房间默认未武装**——否则把一个正在
    /// 直播的房间加进来会立刻开录，用户明确要求「添加后只监控、不自动录」。
    /// `stop` 解除武装但保持 `enabled`（继续探测在线状态），`start` 武装。
    armed: Mutex<BTreeSet<String>>,
    /// 正在「切分续录」的房间（对齐 girlscam `split_continue`）。
    ///
    /// 阈值切分后 part 立刻接着开下一个，这次续录**不应**再等 `start_gate`
    /// 串行闸门——否则每切一段就要空等 `start_gate_seconds` 秒，接缝处白白
    /// 丢一截内容。房间在封口续录那一刻插入，run 真正结束（跳出 part 循环）
    /// 或再次进入新 part 时移除；编排器 `try_start` 看到在册就跳过闸门。
    split_continue: Mutex<BTreeSet<String>>,
    /// 连续「平台在播、但会话拿不到视频」的次数。
    ///
    /// 用于去重报警：主播下播后平台状态可能滞后几分钟，这种不一致会反复
    /// 触发无视频失败；只在连续异常的第一场报错，后续只记 WARN 并保留
    /// `last_error` 供调度器做冷却（见 `orchestrator::OFFLINE_RETRY_MS`）。
    no_media_streak: Mutex<BTreeMap<String, u32>>,
    /// 每房间「解析/探测上游失败」的连续次数。
    ///
    /// 平台接口偶发非 200（列表说在线、detail 取数失败）不是程序故障，也不能
    /// 每 30 秒刷一次 ERROR：从第 2 次起只记 WARN，并由调度器按次数指数退避
    /// （60s → 5min 封顶）。解析成功即清零。
    resolve_fail_streak: Mutex<BTreeMap<String, u32>>,
    /// 最近一次「软失败」（上游/AP 临时不可用）的时刻（Unix 毫秒）。
    ///
    /// 软失败**不写 last_error**、不上报红：这类失败会自愈，写进运行态只会让
    /// 面板长期挂一条过期红字。调度器用这里的时刻做指数退避。
    soft_error_at: Mutex<BTreeMap<String, i64>>,
    /// 「频道内无人推流」最近一次发生的时刻（Unix 毫秒）。
    ///
    /// 与 `last_error` 分开存：这是**正常情况**（主播还没推流/刚下播），
    /// 不进错误显示、不报警；只用来给调度器一个 5 分钟冷却，避免对空频道
    /// 每 30 秒重复进房。手动点「开始录制」不受此冷却限制。
    no_publisher_at: Mutex<BTreeMap<String, i64>>,
    /// 磁盘低水位（任一域进入 `Stop`）的跨模块桥接。
    ///
    /// 已进入低水位的**域**集合（profile id）。录制主循环只查自己房间所属域：
    /// 一个存储根满只停该域的新录制与在录房间，其它域不受影响。
    ///
    /// `disk_guard` 每轮 tick 后写入；引擎不共享 `LifecycleSet` 的锁。
    disk_low_domains: Mutex<BTreeSet<String>>,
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
    /// ECH 通道池：HLS 清单/分片的竞速兜底腿。
    ech: Arc<vigilrec_net::EchClients>,
    /// 指向自己的弱引用。
    ///
    /// `RoomControl::start` 只拿到 `&self`，而启动录制要 `Arc<Self>`（后台任务必须持有引擎）。
    /// 拿到 `Arc` 的常规手法是 `Arc::increment_strong_count` + `from_raw`，那是 `unsafe`，
    /// 而 workspace 的 `unsafe_code = "forbid"` 直接禁掉；`Arc::new_cyclic` 也拿不到强引用。
    /// 所以在 `new()` 里登记自己的弱引用，`start` 时升级。
    me: OnceLock<Weak<Engine>>,
}

/// 在跑的房间任务。
///
/// 只留 `CancelFlag` 不留 `JoinHandle`：`JoinHandle` 丢掉就是 detach，
/// 而 detach 正是我们要的语义——`stop` 返回后任务可能还在 flush 最后几片，
/// 这时候 `await` 它会卡住 HTTP 请求，`abort` 它会丢数据。
struct JobHandle {
    cancel: CancelFlag,
    /// 所属平台（录制公平配额按平台统计）。
    platform: String,
}

/// 一次待执行的滚动合并上下文；同一房间只保留**最新一份**。
struct MergeJob {
    cfg: Arc<Config>,
    room: vigilrec_config::RoomConfig,
    host: String,
    layout: Layout,
    part0_media: PathBuf,
}

/// 每房间合并执行器状态：同一时刻最多一个 worker，part 封口只更新 pending。
#[derive(Default)]
struct MergeWorkerState {
    running: bool,
    pending: Option<MergeJob>,
}

/// 平台公平配额判定：返回 `(是否允许, 该平台份额)`。
///
/// 规则：活跃平台均分全局名额；某平台已占满份额时，只有在其它平台**未用份额
/// 也预留够**的前提下才允许借用空闲名额，避免一个平台吃光全局、新平台饿死。
fn quota_allows(max: usize, per: &BTreeMap<&str, usize>, platform: &str) -> (bool, usize) {
    let new_platform = !per.contains_key(platform);
    let distinct = per.len() + usize::from(new_platform);
    let share = max
        .div_ceil(distinct.max(1))
        .clamp(1, crate::PLATFORM_QUOTA);
    let mine = per.get(platform).copied().unwrap_or(0);
    let total: usize = per.values().sum();
    let unmet_others: usize = per
        .iter()
        .filter(|(p, _)| **p != platform)
        .map(|(_, c)| share.saturating_sub(*c))
        .sum();
    (mine < share || total + 1 + unmet_others <= max, share)
}

/// 磁盘水位看门狗：drop 时 abort，避免 run 结束后残留轮询任务。
struct DiskWatchdog(tokio::task::JoinHandle<()>);

impl Drop for DiskWatchdog {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 直链分块默认并发（对齐参考实现的保守起点，按积压再扩）。
const DEFAULT_DIRECT_CONCURRENCY: usize = 4;

/// 只有「服务器不支持 Range」这一类错误可回退单连接；其它错误（凭据失效、
/// 资源变更、拼接失败）退回单连接只会再失败一次并掩盖根因。
fn should_fall_back_to_single_connection(err: &str) -> bool {
    err.contains("不支持分块") || err.contains("忽略了 Range")
}

/// 按配置构造分片下载器：把 `record.segment_timeout_sec` 落到分片下载超时，
/// 防止单分片卡死拖住整轮 HLS/DASH 拉取。其余参数（重试/退避/验收策略）用默认，
/// 只覆盖分片超时——保持其它行为不变。
fn segment_downloader_for(cfg: &Config, _room: &vigilrec_config::RoomConfig) -> SegmentDownloader {
    let seg = cfg.record.segment_timeout_sec.max(1) as u64;
    let timeouts =
        DownloadTimeouts::new(DEFAULT_METADATA_TIMEOUT_SECS, seg, DEFAULT_MP4_TIMEOUT_SECS);
    // 残体阈值对齐参考实现：<=1000 字节的正文不可能是有效分片（占位/残页），
    // 归一化为失败走统一重试；init 段走独立通道（`fetch_init`），不受此限制。
    let policy = vigilrec_media::SegmentPolicy {
        min_bytes: vigilrec_capture::TINY_SEGMENT_BYTES + 1,
        ..Default::default()
    };
    SegmentDownloader::new()
        .with_timeouts(timeouts)
        .with_policy(policy)
}

/// Agora 音频模式：读 `agora.audio_mode`，**默认 `Copy`（零转码红线）**。
///
/// 单独抽成函数是为了让「生产路径真的按 config 选值」可离线单测——
/// 构造完整 `Engine` 要连仓库、事件总线和一堆 `Arc`，而这里只关心配置解析。
fn agora_audio_mode(cfg: &Config) -> vigilrec_agora::AudioMode {
    vigilrec_agora::AudioMode::parse(&cfg.agora.audio_mode)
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
            adapters: AdapterRegistry::builtin(),
            post: p.post,
            mouflon: p.mouflon,
            jobs: Mutex::new(BTreeMap::new()),
            merge_gates: Mutex::new(BTreeMap::new()),
            merge_workers: Mutex::new(BTreeMap::new()),
            armed: Mutex::new(BTreeSet::new()),
            split_continue: Mutex::new(BTreeSet::new()),
            no_media_streak: Mutex::new(BTreeMap::new()),
            resolve_fail_streak: Mutex::new(BTreeMap::new()),
            soft_error_at: Mutex::new(BTreeMap::new()),
            no_publisher_at: Mutex::new(BTreeMap::new()),
            disk_low_domains: Mutex::new(BTreeSet::new()),
            predictor: OnceLock::new(),
            schedule: OnceLock::new(),
            cdn: p.cdn,
            ech: p.ech,
            me,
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

    /// 把自己升级成 `Arc`（`RoomControl::start` 需要）。
    fn arc(&self) -> Option<Arc<Engine>> {
        self.me.get().and_then(Weak::upgrade)
    }

    /// 当前在跑的房间数（诊断用）。
    pub fn running_rooms(&self) -> usize {
        self.jobs.lock().len()
    }

    /// 当前在跑的房间 id（编排层用来发现「已从配置里消失但还在录」的房间）。
    pub(crate) fn running_ids(&self) -> Vec<String> {
        self.jobs.lock().keys().cloned().collect()
    }

    /// 该房间是否正在录制。
    ///
    /// 编排层每轮都要问一次，所以做成不取 `Arc` 的只读查询：`RoomControl::start`
    /// 在已录时返回 `conflict`，把冲突当控制流用会让日志里全是假的 409。
    pub(crate) fn is_running(&self, room_id: &str) -> bool {
        self.jobs.lock().contains_key(room_id)
    }

    /// 该房间是否已武装（探测到在播时允许自动开录）。
    pub(crate) fn is_armed(&self, room_id: &str) -> bool {
        self.armed.lock().contains(room_id)
    }

    /// 该域是否已进入低水位（`Stop`）。录制主循环据此优雅收尾当前 part。
    pub(crate) fn disk_low_for(&self, domain: &str) -> bool {
        self.disk_low_domains.lock().contains(domain)
    }

    /// 由 `disk_guard` 每轮 tick 后写入：只记录本轮到 `Stop` 的域。
    pub(crate) fn set_disk_low_domains(&self, domains: BTreeSet<String>) {
        let mut cur = self.disk_low_domains.lock();
        if *cur != domains {
            *cur = domains;
        }
    }

    /// 该房间的合并串行锁。
    ///
    /// 惰性创建并复用：滚动合并与 run 结束合并必须排队执行，否则同一批
    /// staging 分片会被两个 ffmpeg 同时读取、先后删源，产出重复成品。
    fn merge_gate(&self, room_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.merge_gates
            .lock()
            .entry(room_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// 设置武装状态。新加房间不在集合里，即默认未武装。
    pub(crate) fn set_armed(&self, room_id: &str, on: bool) {
        let mut armed = self.armed.lock();
        if on {
            armed.insert(room_id.to_string());
        } else {
            armed.remove(room_id);
        }
    }

    /// 标记房间处于「切分续录」（对齐 girlscam `split_continue`）。
    ///
    /// 编排器 `try_start` 见到在册就跳过 `start_gate` 串行闸门，避免每切一段
    /// 就空等 `start_gate_seconds` 秒，接缝处丢内容。
    pub(crate) fn set_split_continue(&self, room_id: &str, on: bool) {
        let mut set = self.split_continue.lock();
        if on {
            set.insert(room_id.to_string());
        } else {
            set.remove(room_id);
        }
    }

    /// 该房间当前是否处于切分续录（编排器据此免等启动闸门）。
    pub(crate) fn is_split_continue(&self, room_id: &str) -> bool {
        self.split_continue.lock().contains(room_id)
    }

    /// 取消单个房间的录制，返回是否真的取消了一个任务。
    ///
    /// 与 `RoomControl::stop` 的区别是「空闲时不算错」：编排层看到房间已下播就要
    /// 收尾，此时任务可能刚好自己结束，报错只会制造噪音。
    pub(crate) fn cancel_room(&self, room_id: &str) -> bool {
        // 只被「房间已移除/已禁用」的收割路径调用：一并解除武装，避免重新启用后
        // 仍带着旧的武装状态自动开录。
        self.set_armed(room_id, false);
        match self.jobs.lock().remove(room_id) {
            Some(h) => {
                h.cancel.cancel();
                self.push_event(
                    EventLevel::Info,
                    NotifyCategory::Recording,
                    "room.stopping",
                    room_id,
                );
                true
            }
            None => false,
        }
    }

    /// 取消全部录制任务，返回取消的数量。
    ///
    /// 进程退出前必须调：`CancelFlag` 拉起后写线程才会 `flush` 尾部，
    /// 直接 `exit` 会丢掉最后几秒——直播录制里那几秒往往正是用户要的。
    /// 这里**不等待**任务结束（它们会在几百毫秒内自行收尾），调用方按需 sleep。
    pub fn stop_all(&self) -> usize {
        let mut jobs = self.jobs.lock();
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
    /// `Repo::sessions_needing_finalize` 查出并过滤过运行中的房间。
    pub(crate) async fn finalize_startup_sessions(
        &self,
        sessions: Vec<vigilrec_state::SessionRecord>,
    ) -> Vec<u64> {
        let cfg = self.store.load_full();
        let mut done = Vec::new();
        for sess in sessions {
            match self.finalize_one_startup(&cfg, &sess).await {
                Ok(()) => done.push(sess.id),
                Err((code, msg)) => {
                    tracing::warn!(session_id = sess.id, %code, %msg, "启动收尾失败");
                    // 已经是 Completed（入库成功、只是台账回填没走到）就不该被
                    // 打成 Failed；其余情况终结成 Failed，避免下次重启又被
                    // `sessions_needing_finalize` 捞出来。
                    let _ = self.repo.update_session(
                        sess.id,
                        |r: &mut vigilrec_state::SessionRecord| {
                            if !matches!(r.status, SessionStatus::Completed) {
                                r.status = SessionStatus::Failed;
                            }
                        },
                    );
                }
            }
        }
        done
    }

    /// 启动补后处理：把库里遗留的 `Pending` 任务（崩溃前 `commit_artifact` 成功、
    /// 但 `run_post` 还没跑完就退出的死链，见 `repo::backfill_artifact_tasks`）
    /// 逐条补做，返回真正跑完的条数。
    ///
    /// 对齐参考实现 `recovery.rs` 4b：成品在盘、任务表里 Pending，重启后必须把
    /// 它消费掉，否则这条任务永远是僵尸。消费流程 = claim（`Pending→Running`）→
    /// 按 `artifact.path` 反查房间跑 `run_post` → 记 `Done`/`Failed`。
    ///
    /// 反查不到房间（房间配置已被删）的成品直接标 `Failed`：留着 Pending 会让
    /// 每次重启都重试一个永远不会成功的任务。
    pub(crate) async fn resume_pending_post_tasks(&self) -> usize {
        let pending = match self.repo.pending_tasks() {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "读取待执行后处理任务失败，跳过启动补后处理");
                return 0;
            }
        };
        if pending.is_empty() {
            return 0;
        }
        let cfg = self.store.load_full();
        let now = Self::ts_ms();
        let mut done = 0usize;
        for task in pending {
            // 已终结（比如被 /api/tasks/cancel）就不再碰。
            let Some(artifact) = self.repo.get_artifact(&task.artifact_id).ok().flatten() else {
                let _ = self.repo.update_task(&task.id, |t| {
                    t.status = TaskStatus::Failed;
                    t.error = Some("产物记录不存在".to_string());
                    t.updated_at = now;
                });
                continue;
            };
            let room = match self.room_cfg(&cfg, &artifact.room_id) {
                Some(r) => r,
                None => {
                    let _ = self.repo.update_task(&task.id, |t| {
                        t.status = TaskStatus::Failed;
                        t.error = Some("房间配置已不存在".to_string());
                        t.updated_at = now;
                    });
                    continue;
                }
            };
            // claim：只把还处于 Pending 的推进到 Running，避免与别的消费者撞车。
            let claimed = self
                .repo
                .update_task(&task.id, |t| {
                    if t.status == TaskStatus::Pending {
                        t.status = TaskStatus::Running;
                        t.heartbeat_at = now;
                        t.updated_at = now;
                    }
                })
                .unwrap_or(false);
            if !claimed {
                continue;
            }
            let ready = artifact_ready_from_record(&artifact, &room.name);
            // manual：启动补做视为人工触发，不受「未开流水线就跳过」的静默影响。
            let _ = self.run_post(&ready, true).await;
            let _ = self.repo.update_task(&task.id, |t| {
                // run_post 不返回成败（空流水线是正常态）；能走到这里即视为已消费。
                // 真正需重试的由 run_post 内部 alert 记录，任务本身记 Done 防重复消费。
                t.status = TaskStatus::Done;
                t.updated_at = Self::ts_ms();
            });
            done += 1;
        }
        done
    }

    /// 启动补合并：把上次进程遗留的「run 已收尾但未合并」的分片逐 run 补做。
    ///
    /// 正常收尾会当场合并；但合并失败（例如历史版本留下的 0 字节分片把整组
    /// concat 拖垮）、进程在合并前退出等情况，会留下 `merged_into == None`
    /// 的已收尾 part。这里按 `(room_id, run_id)` 分组，用首片的
    /// [`Self::finalize_and_post`] 重走一遍（内部仍按配置分组，且只会消费
    /// `merged_into == None` 的片，天然幂等）。
    ///
    /// 正在录制的房间一律跳过：它的 part 可能还在追加，合并只在房间停止后做。
    pub(crate) async fn merge_pending_runs(&self) -> usize {
        let cfg = self.store.load_full();
        let sessions = self.repo.sessions_pending_merge().unwrap_or_default();
        let mut groups: BTreeMap<(String, u64), Vec<vigilrec_state::SessionRecord>> =
            BTreeMap::new();
        for s in sessions {
            // run_id == 0 是未启用合并的单文件会话，没有待合并语义。
            if s.run_id > 0 {
                groups
                    .entry((s.room_id.clone(), s.run_id))
                    .or_default()
                    .push(s);
            }
        }

        let mut merged = 0usize;
        for ((room_id, run_id), mut recs) in groups {
            if self.is_running(&room_id) {
                tracing::debug!(room_id, run_id, "房间在录，跳过启动补合并");
                continue;
            }
            recs.sort_by_key(|s| (s.part_no, s.id));
            let Some(first) = recs.first() else { continue };
            let media = PathBuf::from(&first.media_path);
            if !media.is_file() {
                continue;
            }
            let paths = vigilrec_state::SessionPaths {
                dir: media
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .to_path_buf(),
                media,
                index: PathBuf::from(&first.index_path),
            };
            let room = cfg
                .rooms
                .iter()
                .find(|r| vigilrec_state::room_id_for(&r.url) == room_id)
                .cloned()
                .unwrap_or_else(|| vigilrec_config::RoomConfig {
                    platform: first.platform.clone(),
                    name: first.host_name.clone(),
                    profile: first.profile.clone(),
                    ..Default::default()
                });
            let host = first.host_name.clone();
            let protocol = first.protocol.clone();
            let started_ms = first.started_at;
            tracing::info!(room_id, run_id, parts = recs.len(), "启动补合并");
            match self
                .finalize_and_post(
                    &SessionRef {
                        cfg: &cfg,
                        room: &room,
                        host: &host,
                        room_id: &room_id,
                        started_ms,
                        protocol: protocol.as_str(),
                    },
                    &paths,
                    &self.layout,
                )
                .await
            {
                Ok(()) => merged += 1,
                Err((code, msg)) => {
                    tracing::warn!(room_id, run_id, %code, %msg, "启动补合并失败，保留分片待下次重试");
                }
            }
        }
        merged
    }

    /// 单条遗留会话的收尾。
    async fn finalize_one_startup(
        &self,
        cfg: &Arc<Config>,
        sess: &vigilrec_state::SessionRecord,
    ) -> Result<(), (String, String)> {
        let media = PathBuf::from(&sess.media_path);
        let index = PathBuf::from(&sess.index_path);

        // 从 `.idx` 恢复水位线：最大序号 + 已录时长。索引缺失时按「从头」处理，
        // 收尾路径不取流，这两个值只用于让 resume_from 把重排/时间线摆回断点。
        let frags = vigilrec_capture::read_index(&index).unwrap_or_default();
        let last_seq = frags.iter().map(|f| f.seq).max();
        let duration_secs = sess.duration_ms(Self::ts_ms()) as f64 / 1000.0;

        // 临时 writer：SessionWriter::spawn 用 File::create 截断目标，绝不能指向
        // 已有的 staging 媒体。收尾只借它的 finish() 做一次 flush/sync。
        let work = std::env::temp_dir().join(format!("vigilrec-finalize-{}", sess.id));
        let _ = std::fs::remove_dir_all(&work);
        let _ = std::fs::create_dir_all(&work);
        let probe = work.join("resume.mp4");
        let session_cfg = SessionConfig {
            seg_job_permits: 1,
            write_queue: 1,
            patch_tfdt: false,
            limit_kbps: 0,
            ..SessionConfig::default()
        };
        let writer = SessionWriter::spawn(writer_config(&session_cfg, &probe))
            .map_err(|e| ("io_failed".to_string(), format!("收尾写线程失败：{e}")))?;
        // ★ 生产调用点：断点续录的同一条 API 在这里被启动收尾复用。
        let runner = SessionRunner::new(
            session_cfg,
            Arc::new(FinalizeSource) as Arc<dyn vigilrec_capture::PlaylistSource>,
            Arc::new(FinalizeFetcher) as Arc<dyn vigilrec_capture::SegmentFetcher>,
            writer,
            work.clone(),
            0,
        )
        .resume_from(last_seq, duration_secs);
        let _ = runner.finish();
        let _ = std::fs::remove_dir_all(&work);

        let bytes = std::fs::metadata(&media).map(|m| m.len()).unwrap_or(0);
        let fragments = frags.len() as u64;
        let _ = self.repo.finish_session(
            sess.id,
            Self::ts_ms(),
            bytes,
            fragments,
            SessionStatus::Completed,
        );

        if !media.exists() {
            return Err((
                "artifact_missing".to_string(),
                format!("媒体文件不存在：{}", media.display()),
            ));
        }

        let paths = vigilrec_state::SessionPaths {
            dir: media
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf(),
            media,
            index,
        };
        let room = cfg
            .rooms
            .iter()
            .find(|r| vigilrec_state::room_id_for(&r.url) == sess.room_id)
            .cloned()
            .unwrap_or_else(|| vigilrec_config::RoomConfig {
                platform: sess.platform.clone(),
                name: sess.host_name.clone(),
                profile: sess.profile.clone(),
                ..Default::default()
            });
        let host = sess.host_name.clone();
        let room_id = sess.room_id.clone();
        let started_ms = sess.started_at;
        let layout = self.layout.clone();
        self.finalize_and_post(
            &SessionRef {
                cfg,
                room: &room,
                host: &host,
                room_id: &room_id,
                started_ms,
                protocol: sess.protocol.as_str(),
            },
            &paths,
            &layout,
        )
        .await?;
        // 归档成功后补一条产物记录并回填 artifact_id。实时路径
        // `finalize_and_post` 里跑的是 `commit_artifact`；启动收尾这条链路
        // （崩溃/关机遗留的会话）以前只搬文件不写产物表，结果台账停在「产物
        // 未知」、前端包列表与 art 管理都看不见这份成品。
        // 归档把媒体搬走之后，`finalize_and_post` 自己写产物表；这条链路以前
        // 只搬文件不登记。按「本房间、路径在 archive 下、创建时刻最近」找那条
        // 刚落库的记录回来补 `artifact_id`。
        let before: Vec<String> = self
            .repo
            .artifacts_of_room(&room_id)
            .map(|v| v.into_iter().map(|a| a.id).collect())
            .unwrap_or_default();
        let fresh = self
            .repo
            .artifacts_of_room(&room_id)
            .unwrap_or_default()
            .into_iter()
            .find(|a| !before.contains(&a.id) && Path::new(&a.path).starts_with(layout.archive()))
            .map(|a| PathBuf::from(a.path));
        self.backfill_startup_artifact(&room_id, &host, fresh.as_deref());
        Ok(())
    }

    /// 启动收尾产出的成品补登记：写 `ArtifactRecord` 并回填 `artifact_id`。
    ///
    /// 幂等——已有同 session 的产物记录（或会话已回填过）就直接跳过，重复
    /// 启动不会产出重复条目。
    fn backfill_startup_artifact(&self, room_id: &str, host: &str, dest: Option<&Path>) {
        // 会话台账里那条记录的媒体路径还是 staging 原路径（文件已搬走），所以
        // 按「本 run 里还没回填过、且属于同一 run」的那条来找，找不到就不补——
        // 绝不凭空造一条会话关联。
        let Ok(list) = self.repo.sessions_of_room(room_id) else {
            return;
        };
        let dest = match dest {
            Some(d) => d.to_path_buf(),
            // 归档失败/产物为空（`finalize_and_post` 静默跳过）时不该补一条
            // 指向不存在文件的成品记录。
            None => return,
        };
        let dest_str = dest.to_string_lossy().to_string();
        if list
            .iter()
            .any(|s| s.merged_into.as_deref() == Some(dest_str.as_str()))
        {
            return;
        }
        let Some(rec) = list
            .iter()
            .filter(|s| s.artifact_id.is_none() && s.merged_into.is_none())
            .max_by_key(|s| s.started_at)
        else {
            return;
        };
        let size = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        let art = vigilrec_state::ArtifactRecord {
            id: artifact_id(Self::ts_ms()),
            session_id: rec.id,
            room_id: room_id.to_string(),
            path: dest_str,
            size_bytes: size,
            duration_ms: u64::try_from(rec.duration_ms(Self::ts_ms()).max(0)).unwrap_or(0),
            container: dest
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_else(|| "mp4".to_string()),
            verified: true,
            suspect: false,
            created_at: Self::ts_ms(),
            post_tasks: Vec::new(),
            source_sessions: vec![rec.id],
        };
        tracing::debug!(room = %room_id, host, artifact = %art.id, "启动收尾补登记产物");
        let _ = self.repo.commit_artifact(&art, &[rec.id]);
    }

    #[cfg(test)]
    pub(crate) fn mark_running_for_test(&self, room_id: &str) {
        self.jobs.lock().insert(
            room_id.to_string(),
            JobHandle {
                cancel: CancelFlag::new(),
                platform: "test".to_string(),
            },
        );
    }

    // ---------------------------------------------------------- 状态广播

    pub(crate) fn ts_ms() -> i64 {
        i64::try_from(now_wall_ms()).unwrap_or(0)
    }

    /// 一次状态跃迁同时写三处：运行态、事件总线、指标。
    pub(crate) fn set_state(&self, room_id: &str, state: &str) {
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.state = state.to_string();
            // 离开录制态就撤掉实时进度，避免前端在收尾/退避时还显示「正在录制」。
            if state != "Recording" {
                v.recorder = None;
            }
        });
        self.push_event(
            EventLevel::Info,
            NotifyCategory::Recording,
            &format!("room.{}", state.to_ascii_lowercase()),
            room_id,
        );
    }

    pub(crate) fn set_live(&self, room_id: &str, status: LiveStatus) {
        let at = Self::ts_ms();
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.live_status = status.as_str().to_string();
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
    fn record_layer_failure(&self, code: &str, context: &str) {
        let raw_code = code;
        let (layer, code, retryable) = classify_layer(code);
        let err = LayerError::new(layer, code, retryable, context);
        // 「进房成功但没有发布者视频」是主播离线/未推流的常态，不是程序故障：
        // 半糖的 real_room_id 在主播离线后仍然存在，探测会继续报在播，若这里
        // 按 ERROR 打印，日志会被每轮重试刷满。调度侧另有 5 分钟冷却。
        if matches!(raw_code, "agora.no_frame" | "agora.empty") {
            tracing::warn!(
                layer = err.layer.as_str(),
                code = err.code,
                retryable = err.retryable,
                context = %err.context,
                "主播未出流（离线/未推流）"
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
            .record_layer_error(err.layer.as_str(), err.code, err.retryable);
    }

    /// 读取最近一次会话失败（错误码 + 时刻），供调度器判断「主播离线」冷却。
    pub(crate) fn last_error_code_at(&self, room_id: &str) -> Option<(String, i64)> {
        self.runtime.get(room_id).last_error.map(|e| (e.code, e.at))
    }

    /// 连续「在线但无视频」计数 +1，返回新值。
    fn bump_no_media(&self, room_id: &str) -> u32 {
        let mut m = self.no_media_streak.lock();
        let n = m.entry(room_id.to_string()).or_insert(0);
        *n = n.saturating_add(1);
        *n
    }

    /// 成功录到媒体 / 确认下播后清零连续异常计数。
    fn reset_no_media(&self, room_id: &str) {
        self.no_media_streak.lock().remove(room_id);
    }

    /// 记录一次上游解析失败，返回连续失败次数。
    fn bump_resolve_fail(&self, room_id: &str) -> u32 {
        let mut m = self.resolve_fail_streak.lock();
        let n = m.entry(room_id.to_string()).or_insert(0);
        *n = n.saturating_add(1);
        *n
    }

    /// 解析成功 / 确认离线后清零上游连续失败计数。
    fn reset_resolve_fail(&self, room_id: &str) {
        self.resolve_fail_streak.lock().remove(room_id);
        self.soft_error_at.lock().remove(room_id);
    }

    /// 上游连续失败次数（调度器据此做指数退避）。
    pub(crate) fn resolve_fail_streak(&self, room_id: &str) -> u32 {
        self.resolve_fail_streak
            .lock()
            .get(room_id)
            .copied()
            .unwrap_or(0)
    }

    /// 记录一次软失败时刻（不写面板错误，只供调度器退避）。
    fn note_soft_error(&self, room_id: &str) {
        self.soft_error_at
            .lock()
            .insert(room_id.to_string(), Self::ts_ms());
    }

    /// 最近一次软失败时刻（Unix 毫秒）。
    pub(crate) fn last_soft_error_at(&self, room_id: &str) -> Option<i64> {
        self.soft_error_at.lock().get(room_id).copied()
    }

    /// 记录「频道内无人推流」（正常未开播，不报警），供调度器冷却。
    fn note_no_publisher(&self, room_id: &str) {
        self.no_publisher_at
            .lock()
            .insert(room_id.to_string(), Self::ts_ms());
    }

    /// 最近一次「频道内无人推流」的时刻（Unix 毫秒）。
    pub(crate) fn last_no_publisher_at(&self, room_id: &str) -> Option<i64> {
        self.no_publisher_at.lock().get(room_id).copied()
    }

    /// 确认下播 / 成功录制后清掉空频道冷却，主播一上线就能立即开录。
    fn clear_no_publisher(&self, room_id: &str) {
        self.no_publisher_at.lock().remove(room_id);
    }

    /// 是否处于「频道空、平台状态滞后」的覆盖窗口内。
    fn no_publisher_active(&self, room_id: &str) -> bool {
        self.last_no_publisher_at(room_id)
            .is_some_and(|at| Self::ts_ms().saturating_sub(at) < NO_PUBLISHER_RETRY_MS)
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
        let at = Self::ts_ms();
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.last_error = Some(ErrorBriefView {
                code: code.to_string(),
                message: message.to_string(),
                at,
            });
        });
    }

    pub(crate) fn set_error(&self, room_id: &str, code: &str, message: &str) {
        let at = Self::ts_ms();
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.last_error = Some(ErrorBriefView {
                code: code.to_string(),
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
        .with_detail("code", code)
        .with_detail("message", message);
        ev.seq = 0;
        self.bus.lock().publish(ev);
    }

    /// 代理降级事件队列（编排循环每轮 drain 一次）。
    pub(crate) fn drain_proxy_degrade(&self) -> Vec<vigilrec_net::ProxyDegradeEvent> {
        self.legs.degrade().drain()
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
        let ev = BusEvent::new(level, category, key, Self::ts_ms()).with_room(room_id);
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
        }
    }

    /// 房间名 → 房间 ID（转推端点用 URL 里的房间名寻址）。
    pub(crate) fn room_id_by_name(&self, name: &str) -> Option<String> {
        let cfg = self.store.load_full();
        cfg.rooms
            .iter()
            .find(|r| r.name == name)
            .map(|r| room_id_for(&r.url))
    }

    /// 录中周期刷新元数据（标题/主播/封面/在线）——只更新运行态，**不**中断录制
    /// （对齐参考 `manager.rs:699 actor.refresh_probe()`）。探测失败静默忽略。
    pub(crate) async fn refresh_room_meta(&self, room_id: &str) -> Result<(), (String, String)> {
        let cfg = self.store.load_full();
        let room = self
            .room_cfg(&cfg, room_id)
            .ok_or_else(|| ("room_missing".to_string(), format!("房间不存在：{room_id}")))?;
        let adapter = self
            .adapters
            .for_platform(&room.platform)
            .ok_or_else(|| ("unknown_platform".to_string(), room.platform.clone()))?;
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        let ctx = self.adapter_ctx(&cfg, &room, &profile, client);
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };
        let probe = adapter
            .probe(&ctx, &roomref)
            .await
            .map_err(|e| (source_error_code(&e), e.to_string()))?;
        let host = if probe.streamer.is_empty() {
            room.name.clone()
        } else {
            probe.streamer.clone()
        };
        // 对齐参考 `actor.rs:650 refresh_probe`：录制中周期探测发现标题/主播变更时
        // 发 `title_changed` 事件（可观测性）。先取旧值再写，避免 update 闭包里再锁。
        let prev = self.runtime.get(room_id);
        let title_changed = !probe.title.is_empty() && probe.title != prev.room_name;
        let host_changed = !probe.streamer.is_empty() && probe.streamer != prev.host_name;
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.host_name = host;
            v.room_name = probe.title.clone();
            if probe.cover.is_some() {
                v.cover = probe.cover.clone();
            }
        });
        if title_changed {
            self.push_event(
                EventLevel::Info,
                NotifyCategory::Recording,
                "title_changed",
                room_id,
            );
        }
        if host_changed {
            self.push_event(
                EventLevel::Info,
                NotifyCategory::Recording,
                "host_changed",
                room_id,
            );
        }
        Ok(())
    }

    /// 取房间当前的取流计划（探测 + 解析，不落库、不录制）。
    ///
    /// 与 `run_room` 的差别：不写运行态、不发事件、不检查并发上限。转推只是
    /// 「另一条读同一路流的消费者」，它不该在面板上把房间标成「录制中」。
    pub(crate) async fn plan_for(&self, room_id: &str) -> Result<StreamPlan, (String, String)> {
        let cfg = self.store.load_full();
        let room = self.room_cfg(&cfg, room_id).ok_or_else(|| {
            (
                "room_not_found".to_string(),
                format!("房间不存在：{room_id}"),
            )
        })?;
        let adapter = self.adapters.for_platform(&room.platform).ok_or_else(|| {
            (
                "unknown_platform".to_string(),
                format!("未知平台：{}", room.platform),
            )
        })?;
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        let ctx = self.adapter_ctx(&cfg, &room, &profile, client);
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };
        let probe = adapter
            .probe(&ctx, &roomref)
            .await
            .map_err(|e| ("probe_failed".to_string(), format!("探测失败：{e}")))?;
        if !probe.live {
            return Err((
                "room_offline".to_string(),
                format!("房间未在播（{}）", probe.status.as_str()),
            ));
        }
        adapter
            .resolve(&ctx, &probe)
            .await
            .map_err(|e| (source_error_code(&e), format!("解析失败：{e}")))
    }

    // ---------------------------------------------------------- 探测

    /// 单次探测：不落库、不录制，只回答「在播吗、标题是什么、走什么协议」。
    pub(crate) async fn probe_room(&self, room_id: &str) -> Result<ProbeResult, ApiError> {
        self.probe_room_inner(room_id, true).await
    }

    /// 轻量探测：只回答「在播吗」，**不解析流协议**。
    ///
    /// 前端点「录制」前的预检只需要 `live`：真正开录时 `run_room` 自己会
    /// resolve。而 BIGO 的 resolve 要走 native pJoin/Hub，单次可达约 10 秒，
    /// 预检再跑一遍等于让用户在「检查中…」白等一轮。
    pub(crate) async fn probe_room_lite(&self, room_id: &str) -> Result<ProbeResult, ApiError> {
        self.probe_room_inner(room_id, false).await
    }

    async fn probe_room_inner(
        &self,
        room_id: &str,
        resolve: bool,
    ) -> Result<ProbeResult, ApiError> {
        let cfg = self.store.load_full();
        let room = self
            .room_cfg(&cfg, room_id)
            .ok_or_else(|| ApiError::not_found(format!("房间不存在：{room_id}")))?;
        let adapter = self.adapters.for_platform(&room.platform).ok_or_else(|| {
            ApiError::bad_request(
                "unknown_platform",
                format!(
                    "未知平台：{}（可用：{}）",
                    room.platform,
                    self.adapters.names().join("/")
                ),
            )
        })?;
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        let ctx = self.adapter_ctx(&cfg, &room, &profile, client);
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };
        let started = Instant::now();
        // 单次探测最多等 6 秒：wreq 客户端级超时是 30 秒，叠加 3 次重试会让
        // 「检查中…」白等半分钟；这里整体截断，超时按不可达处理。
        let probe =
            match tokio::time::timeout(Duration::from_secs(6), adapter.probe(&ctx, &roomref)).await
            {
                Ok(Ok(probe)) => probe,
                Ok(Err(e)) => {
                    let msg = format!("探测失败：{e}");
                    // 必须落 last_error：否则前端 live_status 仍为 unknown 且无错误，
                    // 会一直停在「检测中…」。
                    self.set_error_quiet(room_id, "probe_failed", &msg);
                    return Err(ApiError::bad_request("probe_failed", msg));
                }
                Err(_) => {
                    let msg = "探测超时（6s）：平台接口不可达".to_string();
                    self.set_error_quiet(room_id, "probe_failed", &msg);
                    return Err(ApiError::bad_request("probe_failed", msg));
                }
            };
        self.metrics
            .record_probe(u64::try_from(started.elapsed().as_millis()).unwrap_or(0));
        self.set_live(room_id, probe.status);
        self.clear_error(room_id);

        // 探测阶段就把「能解析出什么协议」答出来：用户点「探测」是想知道
        // 这个房间该走 HLS 还是 FLV，而不是只想知道在不在播。
        // lite 模式跳过这一步：resolve 可能很慢（BIGO native pJoin/Hub），
        // 而开录前预检只关心在不在播。
        let plan_tag = if resolve {
            match adapter.resolve(&ctx, &probe).await {
                Ok(plan) => Some(plan_tag(&plan)),
                Err(_) => None,
            }
        } else {
            None
        };
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            if !probe.streamer.is_empty() {
                v.host_name = probe.streamer.clone();
            }
            if !probe.title.is_empty() {
                v.room_name = probe.title.clone();
            }
            // 封面只在成功拿到非空 URL 时覆盖：平台偶尔一次返回空封面不该
            // 抹掉上一次的好图。进程重启后运行态为空，必须靠这里回填，否则
            // 离线房间会一直停在首字母占位（旧实现只在开录路径写 cover）。
            if let Some(c) = probe.cover.as_deref().filter(|s| !s.trim().is_empty()) {
                v.cover = Some(c.to_string());
            }
            // lite 模式没有 resolve 结果：不能拿 None 覆盖上一次的有效协议标签。
            if resolve {
                v.stream_plan = plan_tag.clone();
            }
        });
        Ok(ProbeResult {
            live: probe.live,
            live_status: probe.status.as_str().to_string(),
            host_name: non_empty(&probe.streamer),
            room_name: non_empty(&probe.title),
            cover: probe.cover.filter(|s| !s.trim().is_empty()),
            stream_plan: plan_tag,
            stream_error: None,
        })
    }

    /// 用某平台的适配器试跑一条链接，不建房间、不落库、不改运行态。
    ///
    /// 与 [`Self::probe_room`] 的三处差别，都是为了「配置完当场验证」这个用途：
    /// - 房间是临时拼的（只取 platform/url），所以平台还没建任何房间也能测；
    /// - 不写 `RuntimeRegistry`：测一次不该在面板上留下「这个平台在播」的痕迹，
    ///   也不该触发 `set_live` 让编排器以为可以开录；
    /// - 不记 `record_probe` 指标：那是房间级探测量，混进平台自检会让
    ///   `ProbeBudget` 的统计失真。
    ///
    /// `resolve` 失败不回错误而是折进 `stream_error`：探测通了但取不到流
    /// （典型是 Cookie 过期导致 403）正是用户最需要看到的信息，直接报错会把
    /// 「在播但取不到流」和「链接都不通」混成同一个失败。
    /// 给「没有房间」的平台级调用（子平台列表、强制登录）组装适配器上下文。
    ///
    /// 与 `test_platform_url` 的差别只是没有房间 URL：鲍鱼的子平台列表与登录
    /// 都不针对某个房间，凭据从 `platforms_cfg.baoyu` 取，出口按平台级
    /// `use_proxy` 决定。用一个空 URL 的临时 `RoomConfig` 走同一套
    /// `client_for` / `profile_for`，是为了让「平台级调用」和「房间级调用」
    /// 拿到完全一致的出口与域策略——另写一套构造必然在两处漂移。
    fn platform_ctx(&self, platform: &str) -> Result<AdapterCtx, ApiError> {
        let cfg = self.store.load_full();
        let room = vigilrec_config::RoomConfig {
            platform: platform.to_string(),
            url: String::new(),
            name: String::new(),
            enabled: Some(true),
            important: false,
            profile: None,
        };
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        Ok(self.adapter_ctx(&cfg, &room, &profile, client))
    }

    pub(crate) async fn test_platform_url(
        &self,
        platform: &str,
        url: &str,
    ) -> Result<ProbeResult, ApiError> {
        let cfg = self.store.load_full();
        let adapter = self.adapters.for_platform(platform).ok_or_else(|| {
            ApiError::bad_request(
                "unknown_platform",
                format!(
                    "未知平台：{platform}（可用：{}）",
                    self.adapters.names().join("/")
                ),
            )
        })?;
        let room = vigilrec_config::RoomConfig {
            platform: platform.to_string(),
            url: url.to_string(),
            name: String::new(),
            enabled: Some(true),
            important: false,
            profile: None,
        };
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        let ctx = self.adapter_ctx(&cfg, &room, &profile, client);
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };
        let probe = adapter
            .probe(&ctx, &roomref)
            .await
            .map_err(|e| ApiError::bad_request("probe_failed", format!("探测失败：{e}")))?;
        let (plan_tag, stream_error) = match adapter.resolve(&ctx, &probe).await {
            Ok(plan) => (Some(plan_tag(&plan)), None),
            Err(e) => (None, Some(format!("{e}"))),
        };
        Ok(ProbeResult {
            live: probe.live,
            live_status: probe.status.as_str().to_string(),
            host_name: non_empty(&probe.streamer),
            room_name: non_empty(&probe.title),
            cover: probe.cover.filter(|s| !s.trim().is_empty()),
            stream_plan: plan_tag,
            stream_error,
        })
    }

    /// 编排层用的轻量探测：只问「在播吗」，不解析取流地址。
    /// 与 [`Self::probe_room`] 的差别是**不做 resolve**。resolve 要额外打一次上游
    /// （拿播放列表/播放地址），而 reconcile 每轮对每个房间只关心「要不要开录」；
    /// 真开录时 `run_room` 自己会 resolve。每轮多做一次 resolve 等于把探测请求量
    /// 翻倍，正是 `ProbeBudget` 要压下去的那部分。
    pub(crate) async fn probe_status(&self, room_id: &str) -> Result<LiveStatus, (String, String)> {
        let cfg = self.store.load_full();
        let room = self
            .room_cfg(&cfg, room_id)
            .ok_or_else(|| ("room_missing".to_string(), format!("房间不存在：{room_id}")))?;
        let adapter = self.adapters.for_platform(&room.platform).ok_or_else(|| {
            (
                "unknown_platform".to_string(),
                format!("未知平台：{}", room.platform),
            )
        })?;
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        let ctx = self.adapter_ctx(&cfg, &room, &profile, client);
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };
        let started = Instant::now();
        let probe = adapter
            .probe(&ctx, &roomref)
            .await
            .map_err(|e| (source_error_code(&e), format!("探测失败：{e}")))?;
        self.metrics
            .record_probe(u64::try_from(started.elapsed().as_millis()).unwrap_or(0));
        // 媒体层刚确认「频道里没人推流」，而平台列表往往滞后几分钟仍报在线。
        // 覆盖窗口内以媒体事实为准显示离线，避免面板「在线却录不到」来回跳。
        let status = if probe.live && self.no_publisher_active(room_id) {
            LiveStatus::Offline
        } else {
            probe.status
        };
        self.set_live(room_id, status);
        // 探测成功说明上一轮的错误快照已经过期；不清掉会让「需登录/检测失败」
        // 一直挂在房间上，即使主播已经恢复。
        self.clear_error(room_id);
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            if !probe.streamer.is_empty() {
                v.host_name = probe.streamer.clone();
            }
            if !probe.title.is_empty() {
                v.room_name = probe.title.clone();
            }
            // 同上：周期探测是重启后封面回填的唯一入口（离线房间也一样）。
            if let Some(c) = probe.cover.as_deref().filter(|s| !s.trim().is_empty()) {
                v.cover = Some(c.to_string());
            }
        });
        Ok(status)
    }

    // ---------------------------------------------------------- 录制主链

    /// 启动一个房间。立刻返回，真正的工作在后台任务里。
    ///
    /// `force` = 用户手动点「录制」：探测到离线也继续解析并尝试进房，由
    /// Agora 的「无发布者/首帧超时」给出真实结论。调度器自动开录传 `false`，
    /// 仍按探测结果提前跳过离线房间，避免每轮白开任务。
    pub(crate) async fn start_room(
        self: &Arc<Self>,
        room_id: &str,
        force: bool,
    ) -> Result<(), ApiError> {
        let cfg = self.store.load_full();
        let room = self
            .room_cfg(&cfg, room_id)
            .ok_or_else(|| ApiError::not_found(format!("房间不存在：{room_id}")))?;
        if !room.is_enabled() {
            return Err(ApiError::conflict(
                "room_disabled",
                format!("房间已禁用：{room_id}"),
            ));
        }
        // 手动开始 = 用户明确要录：武装该房间（探测到在播会继续自动录）。
        self.set_armed(room_id, true);
        let cancel = CancelFlag::new();
        {
            let mut jobs = self.jobs.lock();
            if jobs.contains_key(room_id) {
                return Err(ApiError::conflict(
                    "room_busy",
                    format!("房间已在录制中：{room_id}"),
                ));
            }
            let max = (cfg.recorder.max_concurrent.max(1) as usize).min(crate::GLOBAL_QUOTA);
            if jobs.len() >= max {
                return Err(ApiError::conflict(
                    "too_many_recordings",
                    format!("并发已达上限 {max}（recorder.max_concurrent）"),
                ));
            }
            // 平台公平配额：活跃平台均分全局名额；某平台已占满自己的份额时，
            // 只有在**其它平台未用份额也留够**的前提下才允许借用空闲名额，
            // 避免一个平台把所有名额吃光、新平台永远排不进来。
            let mut per: BTreeMap<&str, usize> = BTreeMap::new();
            for job in jobs.values() {
                *per.entry(job.platform.as_str()).or_default() += 1;
            }
            let (allowed, share) = quota_allows(max, &per, room.platform.as_str());
            if !allowed {
                return Err(ApiError::conflict(
                    "platform_quota",
                    format!(
                        "平台 {} 已达公平配额 {share}（全局 {}/{max}）",
                        room.platform,
                        jobs.len()
                    ),
                ));
            }
            jobs.insert(
                room_id.to_string(),
                JobHandle {
                    cancel: cancel.clone(),
                    platform: room.platform.clone(),
                },
            );
        }
        let engine = self.clone();
        let id = room_id.to_string();
        tokio::spawn(async move {
            let result = engine.clone().run_room(&id, cancel, force).await;
            engine.jobs.lock().remove(&id);
            engine.runtime.update(&id, |v: &mut RoomRuntimeView| {
                v.state = "Idle".to_string();
                v.current_session = None;
            });
            engine.push_event(
                EventLevel::Info,
                NotifyCategory::Recording,
                "room.stopped",
                &id,
            );
            if let Err((code, message)) = result {
                if code == "agora.no_media_live" {
                    // 平台在播但拿不到视频：第一场报错 + 告警，后续只留 WARN
                    // 和错误快照（供调度器 5 分钟冷却）。主播下播后平台状态
                    // 常滞后，不能把这种不一致无限刷成 PermanentError。
                    let streak = engine.bump_no_media(&id);
                    if streak == 1 {
                        engine.set_error(&id, &code, &message);
                        engine.record_layer_failure(&code, &message);
                        let host = engine.runtime.get(&id).host_name;
                        engine
                            .alert(
                                AlertKind::PermanentError,
                                &id,
                                &format!("{host} 在线但取不到视频流：{message}"),
                            )
                            .await;
                    } else {
                        engine.set_error_quiet(&id, &code, &message);
                        tracing::warn!(
                            streak,
                            code = %code,
                            "主播在线但无视频流，继续重试（不重复报警）"
                        );
                    }
                } else if matches!(
                    code.as_str(),
                    "upstream"
                        | "network"
                        | "probe_failed"
                        | "agora.ap_unreachable"
                        | "agora.ap_empty_body"
                        | "agora.ap_bad_json"
                        | "agora.no_edge"
                        | "agora.join_timeout"
                        | "agora.ws"
                        | "agora.read_timeout"
                        | "agora.rejoin"
                        | "agora.join_rejected"
                ) {
                    // 平台接口偶发失败 / AP 临时不给节点：这些会自愈，**不写
                    // 面板错误**（否则一条过期红字会一直挂着），只记 WARN 和
                    // 软失败时刻，由调度器按连续次数指数退避。
                    let streak = engine.bump_resolve_fail(&id);
                    engine.note_soft_error(&id);
                    tracing::warn!(
                        streak,
                        code = %code,
                        context = %message,
                        "上游/AP 暂时不可用，退避重试（不写面板错误）"
                    );
                } else {
                    engine.set_error(&id, &code, &message);
                    engine.record_layer_failure(&code, &message);
                }
                engine.metrics.room_stopped();
            } else {
                // 正常录到媒体：连续异常计数清零（错误已在 run_room 内清）。
                engine.reset_no_media(&id);
                engine.reset_resolve_fail(&id);
            }
        });
        Ok(())
    }

    /// 后台任务主体：探测 → 解析 → 取流 → 收尾 → 归档 → 后处理。
    ///
    /// `force` 语义见 [`Self::start_room`]：手动开录时探测离线也继续尝试。
    async fn run_room(
        self: Arc<Self>,
        room_id: &str,
        cancel: CancelFlag,
        force: bool,
    ) -> Result<(), (String, String)> {
        let cfg = self.store.load_full();
        let room = self
            .room_cfg(&cfg, room_id)
            .ok_or_else(|| ("room_missing".to_string(), format!("房间不存在：{room_id}")))?;
        let adapter = self.adapters.for_platform(&room.platform).ok_or_else(|| {
            (
                "unknown_platform".to_string(),
                format!("未知平台：{}", room.platform),
            )
        })?;
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        let ctx = self.adapter_ctx(&cfg, &room, &profile, client.clone());
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };

        self.set_state(room_id, "Probing");
        let probe = match adapter.probe(&ctx, &roomref).await {
            Ok(p) => p,
            Err(e) => {
                let code = source_error_code(&e);
                return Err((code, format!("探测失败：{e}")));
            }
        };
        // 手动开录不要把「探测离线」直接写回面板：平台状态可能滞后，真实结论
        // 交给下面的解析/进房。自动开录（force=false）仍按探测状态即时显示。
        if !force || probe.live {
            self.set_live(room_id, probe.status);
        }
        let host = if probe.streamer.is_empty() {
            room.name.clone()
        } else {
            probe.streamer.clone()
        };
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.host_name = host.clone();
            v.room_name = probe.title.clone();
            // 封面只在探测**成功拿到**时覆盖：平台偶尔一次返回空封面不该把
            // 上一次的好图抹掉（列表里会闪一下又变回首字母）。
            if probe.cover.is_some() {
                v.cover = probe.cover.clone();
            }
        });
        if !probe.live {
            if force {
                // 用户手动点了「录制」：必须真的试一次。平台探测说离线也继续
                // 解析并进房，由 Agora 的「频道内没有发布者/首帧超时」给出结论。
                tracing::info!(room_id, "手动开录：平台探测离线，仍尝试解析并进房");
            } else {
                let wait = probe.status.backoff().unwrap_or(Duration::ZERO);
                self.push_event(
                    EventLevel::Info,
                    NotifyCategory::Recording,
                    "room.offline",
                    room_id,
                );
                // 已确认离线：清掉空频道冷却，主播真正上线时不必再等。
                self.clear_no_publisher(room_id);
                // 上一次会话的错误快照也清掉：面板不该在「已离线」时还挂着旧报警。
                self.clear_error(room_id);
                // 未开播不是错误：`ApiError` 会让前端弹红条，而「没在播」是常态。
                let _ = wait;
                return Ok(());
            }
        }

        // 确认在播 → 记一次开播规律样本（L2-15 schedule 侧）。
        //
        // 放在「确认在播」之后而不是探测一开始：编排层每轮都会探测离线房间，
        // 在那里记样本等于把「每 20 秒一次的空探测」全标成开播事件。
        if probe.live {
            if let Some(learning) = self.schedule.get() {
                learning.record(room_id, Self::ts_ms());
            }
        }

        self.set_state(room_id, "Resolving");
        let plan = match adapter.resolve(&ctx, &probe).await {
            Ok(p) => p,
            // 探测与解析之间主播正好下播 / 房间被平台回收：这是正常下线，
            // 不是错误。按离线收尾，避免每轮开始录制都刷一次「分层错误」。
            Err(SourceError::Offline) => {
                self.set_live(room_id, LiveStatus::Offline);
                self.push_event(
                    EventLevel::Info,
                    NotifyCategory::Recording,
                    "room.offline",
                    room_id,
                );
                self.clear_no_publisher(room_id);
                self.clear_error(room_id);
                self.reset_resolve_fail(room_id);
                return Ok(());
            }
            Err(e) => {
                let code = source_error_code(&e);
                return Err((code, format!("解析失败：{e}")));
            }
        };
        // 解析成功：上游连续失败计数清零（后续若会话失败是另一类问题）。
        self.reset_resolve_fail(room_id);
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.stream_plan = Some(plan_tag(&plan));
        });

        // 域策略在这里落地：profile 决定出口腿、落盘根、留存与打码。
        // 现算不缓存（07§4.2）：改 profile 只影响这一次及之后的会话。
        let profile = self.profile_for(&room, &cfg);
        // 录制出口按**计划声明的腿**走（06§3：适配器声明 `plan.proxy`），
        // 而不是恒走 api 腿——CDN 分片与平台接口本来就不该共用一条出口。
        let client = match plan_leg(&plan) {
            Some(leg) => self.client_for_leg(&profile, &room.platform, leg),
            // `Direct`：显式直连，不借用任何全局腿（全局腿可能配了代理）。
            None => self.direct_client(),
        };
        // 域隔离落盘根：profile 配了 `storage_root` 就落到 `<root>/staging`、
        // `<root>/archive`，否则沿用全局 `output.*`（`with_roots` 空串不覆盖）。
        //
        // 平台级覆盖优先（07§4.2）：`platform_overrides.<平台>.storage_root`
        // 非空时落到 `<root>/staging`、`<root>/archive`，空则回退通用根。
        // 展开规则与通用根同一套，所以在 `storage_roots_for` 里算完再交给
        // `with_roots`，这里不再判空。
        let (staging_root, archive_root) = profile.storage_roots_for(&room.platform);
        let layout = self.layout.clone().with_roots(&staging_root, &archive_root);

        // 存储根水位：低于阈值时只暂停**该根**的新会话，其它根不受影响。
        // 磁盘水位按**域**判定（`disk_guard` 每 10s 探盘）：一个存储根满只停
        // 该域，不会因为 A 域满把 B 域的在录房间也掐掉。
        let disk_domain = room
            .profile
            .as_deref()
            .unwrap_or(vigilrec_config::profile::DEFAULT_PROFILE_ID);
        if self.disk_low_for(disk_domain) {
            self.alert(
                AlertKind::PermanentError,
                room_id,
                &format!("域 {disk_domain} 磁盘低水位，暂停新录制"),
            )
            .await;
            return Err((
                "disk_low".to_string(),
                format!("域 {disk_domain} 磁盘低水位"),
            ));
        }
        // 录制中周期复查：该域到 Stop 就取消本房间（收尾/归档仍执行），
        // 覆盖 FLV/RTMP/Agora 这些不走 playlist 主循环的驱动。
        let wd_cancel = cancel.clone();
        let wd_engine = Arc::clone(&self);
        let wd_domain = disk_domain.to_string();
        let _disk_wd = DiskWatchdog(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(10));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                if wd_cancel.is_cancelled() {
                    return;
                }
                if wd_engine.disk_low_for(&wd_domain) {
                    tracing::error!(
                        domain = %wd_domain,
                        "磁盘低水位，取消本房间录制以安全收尾"
                    );
                    wd_cancel.cancel();
                    return;
                }
            }
        }));

        self.set_state(room_id, "Starting");
        let started_ms = Self::ts_ms();
        // 落盘后缀按协议定：FLV 直链写 `.flv`，TS 直链写 `.ts`，
        // HLS 与 MP4 直链写 `.mp4`。HLS 的真实字节可能是经典 TS 分片也可能
        // 是 fMP4 分片（同一平台不同线路会变），启动时无从得知，收尾时用
        // `sniff_file` 判真实容器再决定要不要 `-c copy` 换封装（见
        // `finalize_and_post`）。staging 名字只是临时中转，归档名才是给用户看的。
        let staging_container = match &plan {
            StreamPlan::Flv(_) => "flv",
            StreamPlan::Direct(direct) => match direct.container {
                vigilrec_sources::Container::Ts => "ts",
                _ => "mp4",
            },
            StreamPlan::Hls(_) | StreamPlan::Dash(_) | StreamPlan::WebRtc(_) => "mp4",
            // RTMP 由 ffmpeg 产出 mpegts，落盘为 `.ts`（收尾 -c copy 换 mp4）。
            StreamPlan::Rtmp(_) => "ts",
            // BIGO 原生直接封装 MPEG-TS，天然就是 `.ts`。
            StreamPlan::Native(_) => "ts",
        };
        // 文件名口径对齐参考实现 `layout.rs session_stem`：
        // - `archive_merge_enabled=true` → `<host>_<stamp>-P01`（part 从 1 起补零两位）；
        // - 关闭合并 → 单片模板口径（`staging_template`，默认不带 `-P`）。
        // 这样从第一秒起 staging 里就是 `-P01`，切分时自然续 `-P02…`，无需
        // 「录到一半再改名」。
        let paths = if cfg.output.archive_merge_enabled {
            layout.session_with(
                &room.platform,
                &host,
                started_ms,
                Some(1),
                staging_container,
            )
        } else {
            let room_seq = self
                .repo
                .sessions_of_room(room_id)
                .unwrap_or_default()
                .into_iter()
                .map(|s| s.seq)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            layout.session_single_with(
                &room.platform,
                &host,
                started_ms,
                room_seq,
                staging_container,
            )
        };
        if let Err(e) = std::fs::create_dir_all(&paths.dir) {
            return Err((
                "io_failed".to_string(),
                format!("创建会话目录失败 {}: {e}", paths.dir.display()),
            ));
        }

        self.metrics.room_started();
        self.alert(
            AlertKind::RecordStart,
            room_id,
            &format!("{host} 开始录制（{}）", plan.protocol()),
        )
        .await;
        self.push_event(
            EventLevel::Info,
            NotifyCategory::Recording,
            "room.recording.start",
            room_id,
        );

        // Agora token 有效期约 60s：到期前由 record 层触发这里重新解析房间，
        // 拿一枚新签发的 token（capture 不认识平台适配器）。
        let agora_refresh: vigilrec_capture::agora_session::TokenRefresh = {
            let adapter = adapter.clone();
            let ctx = ctx.clone();
            let probe = probe.clone();
            // 诊断：平台 refresh 是否连身份 uid 一起换了（决定能否双连接重叠续期）。
            let last_uid: Arc<std::sync::Mutex<Option<String>>> =
                Arc::new(std::sync::Mutex::new(None));
            Arc::new(move || {
                let adapter = adapter.clone();
                let ctx = ctx.clone();
                let probe = probe.clone();
                let last_uid = Arc::clone(&last_uid);
                Box::pin(async move {
                    match adapter.resolve(&ctx, &probe).await {
                        Ok(StreamPlan::WebRtc(p)) => {
                            let prev = {
                                let mut g = last_uid.lock().unwrap_or_else(|e| e.into_inner());
                                let prev = g.clone();
                                *g = Some(p.uid_str.clone());
                                prev
                            };
                            let same = prev.as_deref().map(|s| s == p.uid_str);
                            tracing::info!(
                                uid_len = p.uid_str.len(),
                                uid_same_as_prev = ?same,
                                "续期重新解析：身份对比"
                            );
                            Ok(p)
                        }
                        Ok(_) => Err("重新解析返回的不是 WebRTC 计划".to_string()),
                        Err(e) => Err(format!("{e}")),
                    }
                })
            })
        };

        // 平台重新解析器：HLS 会话的预热刷新 / CDN 连败换 URL 都走它。
        let hls_resolver: Arc<dyn vigilrec_capture::hls::PlaylistResolver> =
            Arc::new(AdapterPlaylistResolver {
                adapter: adapter.clone(),
                ctx: ctx.clone(),
                platform: room.platform.clone(),
                url: room.url.clone(),
                name: room.name.clone(),
                room_id: probe
                    .opaque
                    .as_ref()
                    .and_then(|d| d.0.get("room_id"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            });

        let outcome = match &plan {
            StreamPlan::Hls(hls) => {
                self.record_hls(
                    &cfg,
                    &room,
                    &paths,
                    &layout,
                    hls,
                    client.clone(),
                    room_id,
                    &host,
                    started_ms,
                    cancel.clone(),
                    Some(hls_resolver),
                )
                .await
            }
            StreamPlan::Dash(dash) => {
                self.record_dash(
                    &cfg,
                    &room,
                    &paths,
                    &layout,
                    dash,
                    client.clone(),
                    room_id,
                    &host,
                    started_ms,
                    cancel.clone(),
                )
                .await
            }
            StreamPlan::Direct(direct) => {
                self.record_direct(
                    &room,
                    &paths,
                    direct,
                    client.clone(),
                    room_id,
                    &host,
                    started_ms,
                    cancel.clone(),
                )
                .await
            }
            StreamPlan::Flv(flv) => {
                // FLV 没有分片表，但会话记账的形状要与 HLS 一致，
                // 否则 `finalize_and_post` 得维护两套。
                let session = self.repo.open_session(
                    room_id,
                    &room.platform,
                    &host,
                    room.profile.as_deref(),
                    "flv",
                    &paths.media.to_string_lossy(),
                    &paths.index.to_string_lossy(),
                    started_ms,
                    0,
                    None,
                    None,
                );
                match session {
                    Err(e) => Err(("store_failed".to_string(), format!("建会话失败：{e}"))),
                    Ok(session) => {
                        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
                            v.current_session = Some(session.id);
                        });
                        // FLV 没有分片状态机，必须在这里显式进入 Recording：
                        // 否则整场停留在 Starting，监控页显示「连接中…」且进度采样
                        // 任务立刻退出，「正在录制/已录制」两列永远为空。
                        self.set_state(room_id, "Recording");
                        // FLV 的切分发生在驱动内部（`rotate_now`），engine 只登记
                        // part0 一条会话。不在这里挂回调，P02.. 就一直"不在台账里"：
                        // `build_run_part_files` 只能看到一片（`parts_per_group` 永远
                        // 凑不满 → 每组都只归档一片）、`remove_session` 也永远删不到
                        // 它们（staging 收不干净）。回调同步写一次库，开销可忽略。
                        let hook_engine = Arc::clone(&self);
                        let hook_cfg = cfg.clone();
                        let hook_room = room.clone();
                        let hook_host = host.clone();
                        let hook_room_id = room_id.to_string();
                        let hook_layout = layout.clone();
                        let hook_run_id = session.id;
                        let hook_part0 = paths.media.clone();
                        let progress_slot: vigilrec_capture::flv_driver::ProgressSlot =
                            Arc::new(std::sync::Mutex::new(None));
                        let finished_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
                        let hook_finished = Arc::clone(&finished_bytes);
                        let on_part: Option<vigilrec_capture::flv_driver::PartHook> =
                            Some(Box::new(move |b: &PartBoundary| {
                                if let Some(sealed) = &b.sealed {
                                    hook_finished.fetch_add(
                                        sealed.bytes,
                                        std::sync::atomic::Ordering::Relaxed,
                                    );
                                }
                                hook_engine.record_part_boundary(
                                    &hook_cfg,
                                    &hook_room,
                                    &hook_host,
                                    &hook_room_id,
                                    &hook_layout,
                                    "flv",
                                    hook_run_id,
                                    b,
                                    &hook_part0,
                                );
                            }));
                        let job = vigilrec_capture::flv_driver::FlvJob {
                            client: client.clone(),
                            url: flv.url.clone(),
                            headers: flv.headers.clone(),
                            media: paths.media.clone(),
                            max_duration_sec: cfg.recorder.max_duration,
                            max_size_mb: cfg.recorder.max_size_mb,
                            max_retries: cfg.recorder.max_retries,
                            rw_timeout_sec: cfg.recorder.flv.rw_timeout_sec,
                            buf_size_kb: cfg.recorder.flv.buf_size_kb,
                            reconnect_delay_max: cfg.recorder.flv.reconnect_delay_max,
                            started_ms,
                            on_part,
                            progress: Some(progress_slot.clone()),
                            cancel: cancel.clone(),
                        };
                        let result = {
                            let progress_tick = self.arc().map(|arc| {
                                spawn_recorder_progress(
                                    arc,
                                    room_id.to_string(),
                                    ProgressMedia::Fixed(paths.media.clone()),
                                    started_ms,
                                    session.id,
                                    Some(progress_slot),
                                    Some(finished_bytes),
                                )
                            });
                            let r = vigilrec_capture::flv_driver::record_flv(job).await;
                            if let Some(t) = progress_tick {
                                t.abort();
                            }
                            r
                        };
                        // FLV 的切分在驱动内部完成：`rotate_now` 已通过回调把
                        // 上一片收尾并登记新片。这里只补**最后一片**（仍在
                        // Recording）的 ended_at——已收尾的片绝不能再被 `now`
                        // 覆盖，否则 part0 的墙钟时长会变成整场时长，分组与
                        // 成品时长校验都会失真。
                        if let Ok(r) = result.as_ref() {
                            let now = Self::ts_ms();
                            for part in &r.parts {
                                let media = part.media_path.to_string_lossy().to_string();
                                let rec = self
                                    .repo
                                    .sessions_of_room(room_id)
                                    .unwrap_or_default()
                                    .into_iter()
                                    .find(|s| s.media_path == media);
                                if let Some(rec) = rec.filter(|s| s.ended_at.is_none()) {
                                    let (bytes, fragments) = if rec.id == session.id {
                                        (r.bytes, r.fragments)
                                    } else {
                                        (0, 0)
                                    };
                                    let _ = self.repo.finish_session(
                                        rec.id,
                                        now,
                                        bytes,
                                        fragments,
                                        SessionStatus::Completed,
                                    );
                                }
                            }
                        }
                        result.map(|r| Recorded {
                            session_id: session.id,
                            bytes: r.bytes,
                            fragments: r.fragments,
                            final_media: paths.media.clone(),
                        })
                    }
                }
            }
            StreamPlan::Rtmp(rtmp) => {
                // RTMP：ffmpeg -c copy 拉流 → mpegts，原样落盘为 .ts（会话记账形状与
                // FLV 一致，收尾走同一套 finalize_and_post 换封装为 mp4）。
                let session = self.repo.open_session(
                    room_id,
                    &room.platform,
                    &host,
                    room.profile.as_deref(),
                    "rtmp",
                    &paths.media.to_string_lossy(),
                    &paths.index.to_string_lossy(),
                    started_ms,
                    0,
                    None,
                    None,
                );
                match session {
                    Err(e) => Err(("store_failed".to_string(), format!("建会话失败：{e}"))),
                    Ok(session) => {
                        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
                            v.current_session = Some(session.id);
                        });
                        // RTMP 没有 playlists 状态机，进入录制要显式置位（同 FLV/WebRTC）。
                        self.set_state(room_id, "Recording");
                        let hook_engine = Arc::clone(&self);
                        let hook_cfg = cfg.clone();
                        let hook_room = room.clone();
                        let hook_host = host.clone();
                        let hook_room_id = room_id.to_string();
                        let hook_layout = layout.clone();
                        let hook_run_id = session.id;
                        let hook_part0 = paths.media.clone();
                        let on_part: Option<vigilrec_capture::rtmp_driver::PartHook> =
                            Some(Box::new(move |b: &PartBoundary| {
                                hook_engine.record_part_boundary(
                                    &hook_cfg,
                                    &hook_room,
                                    &hook_host,
                                    &hook_room_id,
                                    &hook_layout,
                                    "rtmp",
                                    hook_run_id,
                                    b,
                                    &hook_part0,
                                );
                            }));
                        let proxy_leg = match &rtmp.proxy {
                            vigilrec_sources::ProxyLeg::Direct => None,
                            vigilrec_sources::ProxyLeg::Api => {
                                Some(vigilrec_config::ProfileLeg::Api)
                            }
                            vigilrec_sources::ProxyLeg::Cdn => {
                                Some(vigilrec_config::ProfileLeg::Cdn)
                            }
                            vigilrec_sources::ProxyLeg::Browse => {
                                Some(vigilrec_config::ProfileLeg::Browse)
                            }
                        };
                        // RTMP 不吃 HTTP 代理栈，必须把同一腿的代理交给驱动起隧道；
                        // 这里不走 `AdapterCtx::proxy_for`，因为平台级 `use_proxy=false`
                        // 是「允许走代理」的开关而非「协议是否必需代理」——Hot51 没代理
                        // 直接不可用，不能因为开关被短路成直连。
                        let rtmp_proxy = proxy_leg
                            .map(|leg| profile.proxy_for(&room.platform, leg))
                            .unwrap_or_default();
                        let job = vigilrec_capture::rtmp_driver::RtmpJob {
                            ffmpeg_path: cfg.recorder.ffmpeg_path.clone(),
                            url: rtmp.url.clone(),
                            proxy: rtmp_proxy,
                            media: paths.media.clone(),
                            rw_timeout_sec: cfg.recorder.flv.rw_timeout_sec,
                            max_duration_sec: cfg.recorder.max_duration,
                            max_size_mb: cfg.recorder.max_size_mb,
                            started_ms,
                            on_part,
                            // 断流重签：CDN 对同一 sign 的重复连接会拒，必须重新
                            // 解析房间拿新 sign，才能在同一个 part 内续写。
                            refresh: {
                                let refresh_engine = Arc::clone(&self);
                                let refresh_room_id = room_id.to_string();
                                let f: vigilrec_capture::rtmp_driver::RtmpRefresh =
                                    std::sync::Arc::new(move || {
                                        let engine = Arc::clone(&refresh_engine);
                                        let rid = refresh_room_id.clone();
                                        let fut: std::pin::Pin<
                                            Box<
                                                dyn std::future::Future<
                                                        Output = Result<String, String>,
                                                    > + Send,
                                            >,
                                        > = Box::pin(async move {
                                            match engine.plan_for(&rid).await {
                                                Ok(StreamPlan::Rtmp(p)) => Ok(p.url),
                                                Ok(_) => Err("房间当前不是 RTMP 流".to_string()),
                                                Err((c, m)) => Err(format!("{c}: {m}")),
                                            }
                                        });
                                        fut
                                    });
                                Some(f)
                            },
                            cancel: cancel.clone(),
                        };
                        let result = {
                            let progress_tick = self.arc().map(|arc| {
                                spawn_recorder_progress(
                                    arc,
                                    room_id.to_string(),
                                    ProgressMedia::Fixed(paths.media.clone()),
                                    started_ms,
                                    session.id,
                                    None,
                                    None,
                                )
                            });
                            let r = vigilrec_capture::rtmp_driver::record_rtmp(job).await;
                            if let Some(t) = progress_tick {
                                t.abort();
                            }
                            r
                        };
                        if let Ok(r) = result.as_ref() {
                            let now = Self::ts_ms();
                            for part in &r.parts {
                                let media = part.media_path.to_string_lossy().to_string();
                                let rec = self
                                    .repo
                                    .sessions_of_room(room_id)
                                    .unwrap_or_default()
                                    .into_iter()
                                    .find(|s| s.media_path == media);
                                // 轮转时回调已收尾的片保留自己的 ended_at；
                                // 这里只补最后一片。
                                if let Some(rec) = rec.filter(|s| s.ended_at.is_none()) {
                                    let (bytes, fragments) = if rec.id == session.id {
                                        (r.bytes, r.fragments)
                                    } else {
                                        (0, 0)
                                    };
                                    let _ = self.repo.finish_session(
                                        rec.id,
                                        now,
                                        bytes,
                                        fragments,
                                        SessionStatus::Completed,
                                    );
                                }
                            }
                        }
                        result.map(|r| Recorded {
                            session_id: session.id,
                            bytes: r.bytes,
                            fragments: r.fragments,
                            final_media: paths.media.clone(),
                        })
                    }
                }
            }
            StreamPlan::Native(native) => {
                // BIGO 原生原画：直接订阅 Native TCP，经 `NativeTsMux` 封装成
                // MPEG-TS 落盘，全程零转码、零 remux。会话记账与 RTMP/FLV 一致，
                // 收尾仍由 `finalize_and_post` 按目标容器做 `-c copy`。
                let session = self.repo.open_session(
                    room_id,
                    &room.platform,
                    &host,
                    room.profile.as_deref(),
                    "native",
                    &paths.media.to_string_lossy(),
                    &paths.index.to_string_lossy(),
                    started_ms,
                    0,
                    None,
                    None,
                );
                match session {
                    Err(e) => Err(("store_failed".to_string(), format!("建会话失败：{e}"))),
                    Ok(session) => {
                        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
                            v.current_session = Some(session.id);
                        });
                        self.set_state(room_id, "Recording");
                        let hook_engine = Arc::clone(&self);
                        let hook_cfg = cfg.clone();
                        let hook_room = room.clone();
                        let hook_host = host.clone();
                        let hook_room_id = room_id.to_string();
                        let hook_layout = layout.clone();
                        let hook_run_id = session.id;
                        let hook_part0 = paths.media.clone();
                        let progress_slot: vigilrec_capture::native_driver::ProgressSlot =
                            Arc::new(std::sync::Mutex::new(None));
                        let finished_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
                        let hook_finished = Arc::clone(&finished_bytes);
                        let on_part: Option<vigilrec_capture::native_driver::PartHook> =
                            Some(Box::new(move |b: &PartBoundary| {
                                if let Some(sealed) = &b.sealed {
                                    hook_finished.fetch_add(
                                        sealed.bytes,
                                        std::sync::atomic::Ordering::Relaxed,
                                    );
                                }
                                hook_engine.record_part_boundary(
                                    &hook_cfg,
                                    &hook_room,
                                    &hook_host,
                                    &hook_room_id,
                                    &hook_layout,
                                    "native",
                                    hook_run_id,
                                    b,
                                    &hook_part0,
                                );
                            }));
                        let refresh_sid = native.channel.sid;
                        let refresh_uid = native.owner_uid;
                        let refresh: Option<vigilrec_capture::native_driver::NativeRefresh> = {
                            let refresh_engine = Arc::clone(&self);
                            let refresh_room_id = room_id.to_string();
                            Some(std::sync::Arc::new(move || {
                                let engine = Arc::clone(&refresh_engine);
                                let rid = refresh_room_id.clone();
                                let fut: std::pin::Pin<
                                    Box<
                                        dyn std::future::Future<
                                                Output = vigilrec_capture::native_driver::NativeRefreshOutcome,
                                            > + Send,
                                    >,
                                > = Box::pin(async move {
                                    // 先做 3s 轻量探测（对齐参考 refreshOrigin 的
                                    // Room() 轻量刷新）：明确下播就立即收尾，不必
                                    // 等 BIGO native pJoin 的昂贵 resolve。
                                    let lite = tokio::time::timeout(
                                        Duration::from_secs(3),
                                        engine.probe_room_lite(&rid),
                                    )
                                    .await;
                                    if let Ok(Ok(p)) = lite {
                                        if !p.live {
                                            return vigilrec_capture::native_driver::NativeRefreshOutcome::Ended;
                                        }
                                    }
                                    match engine.plan_for(&rid).await {
                                        Ok(StreamPlan::Native(plan))
                                            if plan.channel.sid == refresh_sid
                                                && plan.owner_uid == refresh_uid =>
                                        {
                                            vigilrec_capture::native_driver::NativeRefreshOutcome::Channel(plan)
                                        }
                                        // 换房、下播或已切回网页播放：本场原生录制收尾，
                                        // 交给下一轮编排重新决策，绝不私自续接别的房间。
                                        Ok(_) => {
                                            vigilrec_capture::native_driver::NativeRefreshOutcome::Ended
                                        }
                                        Err((code, _))
                                            if code == "room_offline"
                                                || code == "offline"
                                                || code == "room_not_found" =>
                                        {
                                            vigilrec_capture::native_driver::NativeRefreshOutcome::Ended
                                        }
                                        Err((code, msg)) => {
                                            vigilrec_capture::native_driver::NativeRefreshOutcome::Failed(
                                                format!("{code}: {msg}"),
                                            )
                                        }
                                    }
                                });
                                fut
                            }))
                        };
                        let job = vigilrec_capture::native_driver::NativeJob {
                            plan: native.clone(),
                            media: paths.media.clone(),
                            max_duration_sec: cfg.recorder.max_duration,
                            max_size_mb: cfg.recorder.max_size_mb,
                            max_retries: cfg.recorder.max_retries,
                            reconnect_delay_max: cfg.recorder.flv.reconnect_delay_max,
                            started_ms,
                            on_part,
                            progress: Some(progress_slot.clone()),
                            refresh,
                            media_proxy: plan_leg(&StreamPlan::Native(native.clone()))
                                .map(|leg| profile.proxy_for(&room.platform, leg))
                                .filter(|p| !p.is_empty()),
                            cancel: cancel.clone(),
                        };
                        let result = {
                            let progress_tick = self.arc().map(|arc| {
                                spawn_recorder_progress(
                                    arc,
                                    room_id.to_string(),
                                    ProgressMedia::Fixed(paths.media.clone()),
                                    started_ms,
                                    session.id,
                                    Some(progress_slot),
                                    Some(finished_bytes),
                                )
                            });
                            let r = vigilrec_capture::native_driver::record_native(job).await;
                            if let Some(t) = progress_tick {
                                t.abort();
                            }
                            r
                        };
                        if let Ok(r) = result.as_ref() {
                            let now = Self::ts_ms();
                            for part in &r.parts {
                                let media = part.media_path.to_string_lossy().to_string();
                                let rec = self
                                    .repo
                                    .sessions_of_room(room_id)
                                    .unwrap_or_default()
                                    .into_iter()
                                    .find(|s| s.media_path == media);
                                // 轮转时回调已收尾的片保留自己的 ended_at；
                                // 这里只补最后一片。
                                if let Some(rec) = rec.filter(|s| s.ended_at.is_none()) {
                                    let (bytes, fragments) = if rec.id == session.id {
                                        (r.bytes, r.fragments)
                                    } else {
                                        (0, 0)
                                    };
                                    let _ = self.repo.finish_session(
                                        rec.id,
                                        now,
                                        bytes,
                                        fragments,
                                        SessionStatus::Completed,
                                    );
                                }
                            }
                        }
                        result.map(|r| Recorded {
                            session_id: session.id,
                            bytes: r.bytes,
                            fragments: r.fragments,
                            final_media: paths.media.clone(),
                        })
                    }
                }
            }
            StreamPlan::WebRtc(rtc_plan) => {
                // Agora 的产物形态与另外三条链不同：视频是 Annex-B 裸流、
                // 音频是 Ogg，驱动器收尾时已经用 ffmpeg `-c:v copy` 封成了
                // mp4。所以这里把成品搬到 `paths.media`，后面走同一套
                // `finalize_and_post`——嗅探会认出它已经是 mp4，不会再换封装。
                let session = self.repo.open_session(
                    room_id,
                    &room.platform,
                    &host,
                    room.profile.as_deref(),
                    "webrtc",
                    &paths.media.to_string_lossy(),
                    &paths.index.to_string_lossy(),
                    started_ms,
                    0,
                    None,
                    None,
                );
                match session {
                    Err(e) => Err(("store_failed".to_string(), format!("建会话失败：{e}"))),
                    Ok(session) => {
                        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
                            v.current_session = Some(session.id);
                        });
                        // 与 FLV 同理：WebRTC 链没有 playlists 状态机，进入录制要显式置位。
                        self.set_state(room_id, "Recording");
                        // 每封口一片就当场登记台账并拉起滚动合并。缺了这一步，
                        // Agora 的片要等主播下播、`record()` 返回后才出现，
                        // “每 N 片自动合并转移”永远不会在录制过程中发生。
                        let hook_engine = Arc::clone(&self);
                        let hook_cfg = cfg.clone();
                        let hook_room = room.clone();
                        let hook_host = host.clone();
                        let hook_room_id = room_id.to_string();
                        let hook_layout = layout.clone();
                        let hook_run_id = session.id;
                        let hook_part0 = paths.media.clone();
                        // 已封口分片的累计字节 + 当前裸流路径。WebRTC 没有写线程账本，
                        // 封口片又会被滚动合并转移/删除；只量 staging 目录会让
                        // 「正在录制」每到接缝就从头计算。当前片路径由落盘器实时公布
                        // （裸流按 `record()` 内的开录时刻命名，engine 无法自行拼准）。
                        let sealed_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
                        let cur_part = Arc::new(std::sync::Mutex::new(PathBuf::new()));
                        let hook_sealed = Arc::clone(&sealed_bytes);
                        let agora_hook: vigilrec_capture::agora_session::PartHook =
                            Box::new(move |b: &vigilrec_contract::PartBoundary| {
                                if let Some(s) = &b.sealed {
                                    hook_sealed
                                        .fetch_add(s.bytes, std::sync::atomic::Ordering::Relaxed);
                                }
                                hook_engine.record_part_boundary(
                                    &hook_cfg,
                                    &hook_room,
                                    &hook_host,
                                    &hook_room_id,
                                    &hook_layout,
                                    "webrtc",
                                    hook_run_id,
                                    b,
                                    &hook_part0,
                                );
                            });
                        let job = vigilrec_capture::agora_session::AgoraJob::new(
                            rtc_plan.clone(),
                            &paths.dir,
                            &host,
                        )
                        // 音频模式从 config 来：默认 Copy 零转码，
                        // 只有 agora.audio_mode 显式写 aac 才转 AAC。
                        .with_audio_mode(agora_audio_mode(&cfg))
                        .with_segment_limits(
                            u64::try_from(cfg.recorder.max_duration.max(0)).unwrap_or(0),
                            u64::try_from(cfg.recorder.max_size_mb.max(0)).unwrap_or(0),
                        )
                        .with_output(paths.media.clone(), started_ms)
                        .with_progress_path(Arc::clone(&cur_part))
                        .with_token_refresh(agora_refresh)
                        .with_http(client.clone())
                        .with_cancel(cancel.clone())
                        .with_tools(
                            cfg.recorder.ffmpeg_path.clone(),
                            cfg.recorder.ffprobe_path.clone(),
                        )
                        .with_part_hook(agora_hook);
                        let result = {
                            let progress_tick = self.arc().map(|arc| {
                                spawn_recorder_progress(
                                    arc,
                                    room_id.to_string(),
                                    ProgressMedia::Current(Arc::clone(&cur_part)),
                                    started_ms,
                                    session.id,
                                    None,
                                    Some(Arc::clone(&sealed_bytes)),
                                )
                            });
                            let r = vigilrec_capture::agora_session::record(job).await;
                            if let Some(t) = progress_tick {
                                t.abort();
                            }
                            r
                        };
                        let settled = match &result {
                            Ok(r) => {
                                // 裸流与 Ogg 只是中间产物，成功后一律清掉；留在
                                // 会话目录里会让归档后的目录多出一堆垃圾。
                                for p in &r.parts {
                                    let _ = std::fs::remove_file(p);
                                }
                                let _ = std::fs::remove_file(paths.media.with_extension("ogg"));
                                if r.streamed {
                                    // 每片已在封口时由 `record_part_boundary` 登记并
                                    // 触发滚动合并；这里只上报本次 run 的结果，
                                    // 不能再重复登记会话行。
                                    // 收尾兜底：末片为空或回调没来得及封口时，
                                    // 把本 run 仍处于 Recording 的行一并收口，
                                    // 否则合并扫描会一直看到“未封口片”。
                                    if let Ok(rows) = self.repo.sessions_of_run(session.id) {
                                        for rec in rows.into_iter().filter(|r| r.ended_at.is_none())
                                        {
                                            let _ = self.repo.finish_session(
                                                rec.id,
                                                Self::ts_ms(),
                                                0,
                                                0,
                                                SessionStatus::Completed,
                                            );
                                        }
                                    }
                                    Ok(Recorded {
                                        session_id: session.id,
                                        bytes: r.video_bytes + r.audio_bytes,
                                        fragments: u64::from(r.part_count),
                                        final_media: paths.media.clone(),
                                    })
                                } else if !r.segments.is_empty() {
                                    // 收尾已按 `max_duration` 切成多个 mp4，且 part0
                                    // 就是 `paths.media`。这里补齐 part1.. 的台账：
                                    // 下一片开始时收尾上一片，最后一片到会话结束。
                                    let now = Self::ts_ms();
                                    let mut prev_id = session.id;
                                    for seg in r.segments.iter().skip(1) {
                                        let _ = self.repo.finish_session(
                                            prev_id,
                                            seg.started_ms,
                                            0,
                                            0,
                                            SessionStatus::Completed,
                                        );
                                        match self.repo.open_session(
                                            room_id,
                                            &room.platform,
                                            &host,
                                            room.profile.as_deref(),
                                            "webrtc",
                                            &seg.media_path.to_string_lossy(),
                                            &seg.index_path.to_string_lossy(),
                                            seg.started_ms,
                                            seg.part_no,
                                            Some(session.id),
                                            Some("threshold"),
                                        ) {
                                            Ok(rec) => prev_id = rec.id,
                                            Err(e) => tracing::warn!(
                                                error = %e,
                                                part_no = seg.part_no,
                                                "Agora 分段登记会话失败（该片仍会写盘）"
                                            ),
                                        }
                                    }
                                    let _ = self.repo.finish_session(
                                        prev_id,
                                        now,
                                        0,
                                        0,
                                        SessionStatus::Completed,
                                    );
                                    Ok(Recorded {
                                        session_id: session.id,
                                        bytes: r.video_bytes + r.audio_bytes,
                                        fragments: u64::try_from(r.segments.len())
                                            .unwrap_or(u64::MAX),
                                        final_media: paths.media.clone(),
                                    })
                                } else if let Some(out) = &r.output {
                                    if let Err(e) = std::fs::rename(out, &paths.media) {
                                        Err((
                                            "io_failed".to_string(),
                                            format!("搬移 Agora 成品失败：{e}"),
                                        ))
                                    } else {
                                        Ok(Recorded {
                                            session_id: session.id,
                                            bytes: r.video_bytes + r.audio_bytes,
                                            fragments: u64::from(
                                                u32::try_from(r.parts.len()).unwrap_or(0),
                                            ),
                                            final_media: paths.media.clone(),
                                        })
                                    }
                                } else {
                                    Err((
                                        "agora.empty".to_string(),
                                        "Agora 会话结束但没有成品".to_string(),
                                    ))
                                }
                            }
                            Err(e) => Err(e.clone()),
                        };
                        // part0 可能已在上面的分段循环里用「下一片开始时刻」收尾，
                        // 不能再拿 now 覆盖（否则它的墙钟时长会变成整场时长）。
                        if let Some(rec) = self
                            .repo
                            .sessions_of_room(room_id)
                            .unwrap_or_default()
                            .into_iter()
                            .find(|s| s.id == session.id && s.ended_at.is_none())
                        {
                            let _ = self.repo.finish_session(
                                rec.id,
                                Self::ts_ms(),
                                settled.as_ref().map(|r| r.bytes).unwrap_or(0),
                                settled.as_ref().map(|r| r.fragments).unwrap_or(0),
                                SessionStatus::Completed,
                            );
                        }
                        settled
                    }
                }
            }
        };

        self.metrics.room_stopped();
        let recorded = match outcome {
            Ok(r) => r,
            Err((code, message)) => {
                // 已落盘的部分仍然要归档：中途断流的素材不能因为最后一段失败就丢掉。
                let _ = self
                    .finalize_and_post(
                        &SessionRef {
                            cfg: &cfg,
                            room: &room,
                            host: &host,
                            room_id,
                            started_ms,
                            protocol: plan.protocol(),
                        },
                        &paths,
                        &layout,
                    )
                    .await;
                if code == "agora.no_publisher" {
                    // 频道里连发布者都没有：主播没开播/刚下播，属于正常情况。
                    // 不打错误、不报警，只做 5 分钟冷却，避免对空频道反复进房。
                    self.push_event(
                        EventLevel::Info,
                        NotifyCategory::Recording,
                        "room.offline",
                        room_id,
                    );
                    // 媒体事实优先：立刻把面板翻成离线，不等下一轮平台探测
                    // 把滞后的「在线」再写回来（覆盖窗口见 NO_PUBLISHER_RETRY_MS）。
                    self.set_live(room_id, LiveStatus::Offline);
                    self.reset_no_media(room_id);
                    self.clear_error(room_id);
                    self.note_no_publisher(room_id);
                    tracing::info!(code = %code, "频道内没有发布者，按未开播处理");
                    return Ok(());
                }
                if is_no_media_end(&code) {
                    // 会话以「没有媒体」结束：主播可能刚下播，也可能平台状态
                    // 滞后（比如 449 频道还在但没人推流）。再探一次才能定性。
                    let still_live = match self.probe_status(room_id).await {
                        // 大厅/群秀在开录前是允许的，这里同样算「本该有流」。
                        Ok(s) => s.is_live() || s == LiveStatus::GroupShow,
                        Err((_, e)) => {
                            // 探测不通时按「下线」处理：宁可漏报一次真故障，
                            // 也不要把正常下播刷成 PermanentError。
                            tracing::warn!(error = %e, "会话结束但探测失败，按离线处理");
                            false
                        }
                    };
                    if !still_live {
                        self.push_event(
                            EventLevel::Info,
                            NotifyCategory::Recording,
                            "room.offline",
                            room_id,
                        );
                        self.reset_no_media(room_id);
                        self.clear_error(room_id);
                        tracing::info!(code = %code, "主播已下线/不可录，结束本次录制");
                        return Ok(());
                    }
                    // 平台说在播却拿不到视频：交给任务层按连续次数决定是否报警。
                    return Err(("agora.no_media_live".to_string(), message));
                }
                self.alert(
                    AlertKind::PermanentError,
                    room_id,
                    &format!("{host} 录制失败：{message}"),
                )
                .await;
                return Err((code, message));
            }
        };

        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.current_session = Some(recorded.session_id);
        });
        self.alert(
            AlertKind::RecordStop,
            room_id,
            &format!(
                "{host} 录制结束：{} 片 / {:.1} MB",
                recorded.fragments,
                recorded.bytes as f64 / (1024.0 * 1024.0)
            ),
        )
        .await;
        self.set_state(room_id, "Finalizing");
        // 归档用 part0 的**最终**路径（切分时 part0 已被改名为 `-P01`，
        // 入口 `paths.media` 的旧名已不存在）。索引名随媒体名走。
        let final_paths = vigilrec_state::SessionPaths {
            dir: paths.dir.clone(),
            media: recorded.final_media.clone(),
            index: recorded.final_media.with_extension("idx"),
        };
        self.finalize_and_post(
            &SessionRef {
                cfg: &cfg,
                room: &room,
                host: &host,
                room_id,
                started_ms,
                protocol: plan.protocol(),
            },
            &final_paths,
            &layout,
        )
        .await?;
        // 正常结束（主播下播/用户停止）：清零连续异常，并立刻刷新在线状态，
        // 面板不用等下一轮 30 秒探测就能从「在播」翻到「离线」。
        self.reset_no_media(room_id);
        self.clear_error(room_id);
        self.clear_no_publisher(room_id);
        if let Ok(status) = self.probe_status(room_id).await {
            tracing::debug!(status = status.as_str(), "会话结束后刷新在线状态");
        }
        Ok(())
    }

    /// HLS 全链：清单轮询 + 分片下载 + 解密 + 写盘。
    #[allow(clippy::too_many_arguments)]
    async fn record_hls(
        &self,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        paths: &vigilrec_state::SessionPaths,
        layout: &vigilrec_state::Layout,
        hls: &vigilrec_sources::HlsPlan,
        client: Arc<dyn HttpClient>,
        room_id: &str,
        host: &str,
        started_ms: i64,
        cancel: CancelFlag,
        resolver: Option<Arc<dyn vigilrec_capture::hls::PlaylistResolver>>,
    ) -> Result<Recorded, (String, String)> {
        let headers = hls.headers.clone();
        // 密钥表是共享的：内置 4 条 + Worker 同步补的，每轮轮询都查同一张表。
        // 每次现建一张只会得到内置 4 条，同步结果永远用不上。
        let keys = Arc::new(self.mouflon.read().clone());
        if let Some(spec) = &hls.mouflon {
            if !keys.contains(&spec.pkey) {
                // 未知 pkey：`parse_playlist` 会把该分片 URI 当明文处理并 404，
                // 与其静默失败不如把「缺哪把钥匙」写进事件，运维才知道要同步。
                self.push_event(
                    EventLevel::Warn,
                    NotifyCategory::Platform,
                    "mouflon.unknown_pkey",
                    room_id,
                );
                tracing::warn!(pkey = %spec.pkey, room = %room_id, "MOUFLON 未知 pkey，分片可能解不开");
            }
        }
        // 清单与分片共用同一个竞速器：首选 TLD 记忆跨两类请求生效。
        let racer = Arc::new(vigilrec_net::CdnRacer::new(
            vigilrec_net::CdnHttp::Shared(client.clone()),
            Some((*self.ech).clone()),
            Vec::new(),
        ));
        let mut source = HttpPlaylistSource::new(
            client.clone(),
            hls.url.clone(),
            headers.clone(),
            media_variant(hls.variant),
        )
        .with_mouflon(keys)
        .with_cdn(room.platform.clone(), racer.clone())
        .with_alternates(hls.alternates.clone());
        if let Some(resolver) = resolver {
            source = source.with_resolver(resolver);
        }
        let source = Arc::new(source);
        let fetcher = Arc::new(
            HttpSegmentFetcher::new(client.clone(), headers.clone(), hls.key_decoder)
                .with_downloader(segment_downloader_for(cfg, room))
                .with_platform(room.platform.clone())
                .with_racer(racer),
        );
        self.run_playlist_session(
            cfg, room, paths, layout, "hls", source, fetcher, headers, room_id, host, started_ms,
            cancel,
        )
        .await
    }

    /// DASH（MPD）全链：清单展开 + 分片下载 + 写盘。
    ///
    /// 与 [`Self::record_hls`] 共用 [`Self::run_playlist_session`]：MPD 展开成
    /// 同形清单之后，两种协议在下载层没有区别（21§7「复用 §09-6.5 分片下载
    /// 引擎」）。差别只有三处：清单源换成 [`HttpDashSource`]、没有 MOUFLON
    /// 密钥表、没有 `EXT-X-KEY`（`key_decoder: None` 下 `key_spec` 恒 `None`）。
    #[allow(clippy::too_many_arguments)]
    async fn record_dash(
        &self,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        paths: &vigilrec_state::SessionPaths,
        layout: &vigilrec_state::Layout,
        dash: &vigilrec_sources::DashPlan,
        client: Arc<dyn HttpClient>,
        room_id: &str,
        host: &str,
        started_ms: i64,
        cancel: CancelFlag,
    ) -> Result<Recorded, (String, String)> {
        let headers = dash.headers.clone();
        let source = Arc::new(HttpDashSource::new(
            client.clone(),
            dash.url.clone(),
            headers.clone(),
            media_variant(dash.variant),
        ));
        let fetcher = Arc::new(
            HttpSegmentFetcher::new(client.clone(), headers.clone(), None)
                .with_downloader(segment_downloader_for(cfg, room))
                .with_platform(room.platform.clone()),
        );
        self.run_playlist_session(
            cfg, room, paths, layout, "dash", source, fetcher, headers, room_id, host, started_ms,
            cancel,
        )
        .await
    }

    /// 分片类协议（HLS / DASH）的公共录制主循环。
    ///
    /// 两者只在「清单怎么来」上不同：HLS 是解析 `m3u8`，DASH 是把 MPD 展开成
    /// 同形清单。下载、重排、保序写盘、缺口记账、会话记账全部相同，所以这段
    /// 必须是同一个函数——复制一份出来只会让以后修 bug 修一处漏一处。
    #[allow(clippy::too_many_arguments)]
    async fn run_playlist_session(
        &self,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        paths: &vigilrec_state::SessionPaths,
        layout: &vigilrec_state::Layout,
        protocol: &str,
        source: Arc<dyn vigilrec_capture::PlaylistSource>,
        fetcher: Arc<dyn vigilrec_capture::SegmentFetcher>,
        headers: Vec<(String, String)>,
        room_id: &str,
        host: &str,
        started_ms: i64,
        cancel: CancelFlag,
    ) -> Result<Recorded, (String, String)> {
        let session_cfg = SessionConfig {
            seg_job_permits: cfg.recorder.segment_concurrency.max(1) as usize,
            write_queue: cfg.record.write_queue.max(1) as usize,
            patch_tfdt: true,
            limit_kbps: 0,
            // 停滞判死（`recorder.stall_timeout`，秒）与清单轮询间隔
            // （`record.poll_interval_ms`）都只作用于原生 HLS/DASH 会话。
            stall_timeout_ms: u64::try_from(cfg.recorder.stall_timeout.max(1))
                .unwrap_or(45)
                .saturating_mul(1000),
            // CDN 持续报错时提前判死重连（`recorder.stall_err_divisor`，0/1 关闭）。
            stall_err_divisor: u32::try_from(cfg.recorder.stall_err_divisor.max(0))
                .unwrap_or(u32::MAX),
            poll_interval_ms: u64::try_from(cfg.record.poll_interval_ms.max(1)).unwrap_or(1200),
            empty_round_limit: u32::try_from(cfg.record.empty_round_limit.max(1))
                .unwrap_or(u32::MAX),
            pending_limit: u32::try_from(cfg.record.pending_limit.max(1)).unwrap_or(u32::MAX),
            segment_fail_limit: u32::try_from(cfg.record.segment_fail_limit.max(1))
                .unwrap_or(u32::MAX),
        };
        // 单文件切分阈值（§18-3）：`recorder.max_duration`/`max_size_mb`。
        // 两项都为 0 时 `SplitLimits::unlimited()` 为真，tracker 永不封口，
        // 行为与旧版单文件完全一致——切分是「按配置开启」而非默认改变。
        let limits = vigilrec_capture::SplitLimits::from_config(
            cfg.recorder.max_duration,
            cfg.recorder.max_size_mb,
        );

        // part 0 沿用入口传进来的 `paths`（无 `-P` 后缀，兼容旧归档命名与
        // `finalize_and_post` 的 `paths.media` 判定）；后续 part 用
        // `<stem>-P<nn>` 口径（`layout.rs` §「开合并且会切分」）。所有 part
        // 共用同一个会话目录 `paths.dir`，容器后缀沿用 part 0 的扩展名。
        let container = paths
            .media
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("mp4")
            .to_string();
        let mut tracker = vigilrec_capture::RunTracker::new(
            // run_id 先用 0 占位，首次 `open_session` 拿到真实 id 后再回填。
            0, started_ms, limits,
        );

        // 首轮取消转发任务在每次 part 重建 runner 时重挂（runner 的 cancel
        // flag 由自身创建，故每 part 单独 bridge）。
        let mut part_no: u32 = 0;
        // 跨 part 累计的秒数，续录时用于让 `OrderedSegments` 的时长基线连续。
        let mut accumulated_sec: f64 = 0.0;
        // 各 part 已写出的最后 seq，作为下一 part 的 `resume_from`。
        let mut resume_after: Option<u64> = None;
        // 本次 run 的会话 id（首个 part 的 id），也是 `run_id`。
        let mut run_id: Option<u64> = None;
        // 用于最终返回的聚合统计与「是否有非取消中断」的原因。
        let mut total_fragments: u64 = 0;
        let mut total_bytes: u64 = 0;
        // HLS 每片一个写线程账本；跨片累计后给 UI 的「正在录制」用。
        let finished_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut total_missing: u64 = 0;
        let mut total_gaps: u64 = 0;
        let mut interrupt_reason: Option<String> = None;
        let mut session_id_first: u64 = 0;
        // 切分时预先生成「下一 part 的开录时刻」，同时用于文件名与台账，
        // 保证 `-Pnn` 前面的时间戳就是这个 part 自己的开始时间。
        let mut pending_started_ms: Option<i64> = None;

        // part0 直接用入口传进来的 `paths`。开启合并时入口已按 `-P01` 命名，
        // 关闭合并时是单片模板名；两种情况下 `-P` 序号都从这里起算。
        let mut cur_paths = paths.clone();
        // part0 文件名的 stem 基名（去掉可能已有的 `-P01` 后缀）。切分后的
        // 续录 part 都在此基名上追加 `-P<nn>`，保证同一 run 前缀完全一致。
        let raw_stem: String = paths
            .media
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let part_base: String = strip_part_suffix(&raw_stem).to_string();
        // 「是否已经因为切分把 part0 改名成 `-P01`」——入口已带 `-P01` 时为真，
        // 首次 seal 就无需再改名。
        let mut part0_renamed = raw_stem.len() != part_base.len();
        // part0 的会话 id（改名后要回写它的 media_path/index_path）。
        let mut part0_session_id: Option<u64> = None;
        // part0 的最终媒体路径（改名后指向 `-P01`），供 finalize 归集。
        let mut part0_final: std::path::PathBuf = cur_paths.media.clone();
        // 跨 part 继承最近一次生效的 init URL：清单滑窗不保证每份快照都重复
        // `EXT-X-MAP`，不继承会让续录 part 缺 moov（归档合并整组失败）。
        let mut last_init_url: Option<String> = None;

        loop {
            // —— 新开一个 part：建会话台账 ——
            // 每个 part 的墙钟起点：part0 = 入口时间，续录 part = 切分时预生成的
            // 时刻（与文件名时间戳严格一致）。判停基线与合并分组都依赖它。
            let part_started_ms = if part_no == 0 {
                started_ms
            } else {
                pending_started_ms.take().unwrap_or_else(Self::ts_ms)
            };
            let split_reason = if part_no == 0 {
                None
            } else {
                // 续录 part 的成因固定为阈值切分（后续可扩展 discontinuity）。
                Some("threshold")
            };
            let session = self
                .repo
                .open_session(
                    room_id,
                    &room.platform,
                    host,
                    room.profile.as_deref(),
                    protocol,
                    &cur_paths.media.to_string_lossy(),
                    &cur_paths.index.to_string_lossy(),
                    part_started_ms,
                    part_no,
                    run_id,
                    split_reason,
                )
                .map_err(|e| ("store_failed".to_string(), format!("建会话失败：{e}")))?;
            if run_id.is_none() {
                run_id = Some(session.id);
                session_id_first = session.id;
                part0_session_id = Some(session.id);
                tracker = vigilrec_capture::RunTracker::new(session.id, started_ms, limits);
                self.set_state(room_id, "Recording");
                self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
                    v.current_session = Some(session.id);
                });
            }

            // —— 组装本 part 的写线程与 runner ——
            let writer_cfg = writer_config(&session_cfg, &cur_paths.media);
            let writer = SessionWriter::spawn(writer_cfg).map_err(|e| {
                (
                    "io_failed".to_string(),
                    format!("打开写线程失败 {}: {e}", cur_paths.media.display()),
                )
            })?;
            let runner = SessionRunner::new(
                session_cfg.clone(),
                // 每个 part 都重新拉清单/下载：source/fetcher 是 `Arc`，克隆共享。
                source.clone(),
                fetcher.clone(),
                writer,
                cur_paths.dir.clone(),
                // 判停线（Stall）的起点必须是**本 part 的开录时刻**：续录 part 若
                // 沿用整个 run 的 `started_ms`，新 runner 一创建就已经「静止」了
                // 一整个 part 的时长（如 30s），首个结算轮会立刻判 Stall 收工。
                u64::try_from(part_started_ms).unwrap_or(0),
            );
            let mut runner = runner
                .with_headers(headers.clone())
                .with_init_url(last_init_url.clone())
                .with_tracker(tracker.clone());
            tracing::debug!(
                room_id,
                part_no,
                inherited_init = last_init_url.is_some(),
                "part 启动 init 继承"
            );
            // 录制进度采样：写线程的账本每秒快照一次到运行态，
            // 前端「正在录制 / 已录制」两列靠它实时刷新。
            let progress_tick = self.arc().map(|arc| {
                spawn_recorder_progress(
                    arc,
                    room_id.to_string(),
                    ProgressMedia::Fixed(cur_paths.media.clone()),
                    started_ms,
                    session.id,
                    Some(Arc::new(std::sync::Mutex::new(Some(
                        runner.progress_handle(),
                    )))),
                    Some(finished_bytes.clone()),
                )
            });
            // part ≥1：从上一 part 的 `last_seq` 之后续录，并让时长基线接续
            // （`accumulated_sec` 是本次 run 至此累计时长），避免新 part 的
            // `OrderedSegments` 误判「起点无内容」或时长归零。
            if part_no > 0 {
                runner = runner.resume_from(resume_after, accumulated_sec);
            }

            // —— 每个 part 单独挂取消 bridge ——
            let handle = runner.cancel_flag();
            let bridge = {
                let inner = handle.clone();
                let outer = cancel.clone();
                tokio::spawn(async move {
                    outer.cancelled().await;
                    inner.cancel();
                })
            };

            let outcome = {
                // part 期间周期检查：①磁盘低水位 → 优雅收尾（对齐参考
                // `shared.disk_low() → break`）②录中刷新标题/在线元数据（对齐参考
                // `sleep_until(next_probe) → refresh_probe`，仅更新元数据不强停）。
                // 用 select 而非在 SessionRunner 内插钩子：不动 capture 内循环，
                // 语义与参考「round vs sleep_until」结构一致。
                let tick = Duration::from_millis(
                    u64::try_from(cfg.record.poll_interval_ms.max(1))
                        .unwrap_or(1200)
                        .max(3_000),
                );
                let mut next_meta_probe = tokio::time::Instant::now() + Duration::from_secs(30);
                let run_fut = runner.run(part_started_ms);
                tokio::pin!(run_fut);
                loop {
                    tokio::select! {
                        biased;
                        out = &mut run_fut => break out,
                        _ = tokio::time::sleep(tick) => {
                            // 磁盘到 Stop：本轮不再等 run 自然结束，直接取消让它
                            // 把手里剩下的写完再收工（Cancelled 走 Completed 落库）。
                            if self.disk_low_for(
                                room.profile.as_deref().unwrap_or(
                                    vigilrec_config::profile::DEFAULT_PROFILE_ID,
                                ),
                            ) {
                                tracing::warn!(
                                    room_id,
                                    part_no,
                                    "磁盘低水位，优雅收尾当前 part"
                                );
                                // 用提前克隆的取消句柄（run_fut 已借用 runner 可变引用）。
                                handle.cancel();
                                // 再等一小会写完残余分片；随后 run_fut 会返回。
                            }
                            // 录中周期刷新元数据（标题/主播/在线），失败忽略。
                            if tokio::time::Instant::now() >= next_meta_probe {
                                next_meta_probe =
                                    tokio::time::Instant::now() + Duration::from_secs(30);
                                if let Some(engine) = self.arc() {
                                    let rid = room_id.to_string();
                                    tokio::spawn(async move {
                                        if let Err((code, msg)) = engine.refresh_room_meta(&rid).await {
                                            tracing::debug!(room_id = %rid, %code, error = %msg, "录制期刷新元数据失败");
                                        }
                                    });
                                }
                            }
                        }
                    }
                }
            };
            tracing::info!(
                part_no,
                outcome = ?outcome,
                "part 收工，判断是切分续录还是 run 结束"
            );
            if let Some(t) = progress_tick {
                t.abort();
            }
            let part_missing = runner.gaps().total_missing();
            let part_gaps = runner.gaps().total_gaps();
            let ended_init = runner.init_url().is_some();
            if let Some(url) = runner.init_url() {
                last_init_url = Some(url.to_string());
            }
            tracing::debug!(room_id, part_no, ended_init, "part 收工 init 继承记录");
            let summary = runner.finish();
            bridge.abort();

            total_missing += part_missing;
            total_gaps += u64::from(part_gaps);

            let (fragments, bytes, last_seq, sealed) = match &outcome {
                vigilrec_capture::SessionOutcome::Ended { fragments, bytes } => {
                    (*fragments, *bytes, None, false)
                }
                vigilrec_capture::SessionOutcome::Stopped {
                    reason,
                    fragments,
                    bytes,
                } => {
                    interrupt_reason = Some(reason.as_str().to_string());
                    (*fragments, *bytes, None, false)
                }
                vigilrec_capture::SessionOutcome::Cancelled { fragments, bytes } => {
                    interrupt_reason = Some("cancelled".to_string());
                    (*fragments, *bytes, None, false)
                }
                vigilrec_capture::SessionOutcome::SplitSealed {
                    fragments,
                    bytes,
                    last_seq,
                } => (*fragments, *bytes, Some(*last_seq), true),
            };
            let bytes = summary.as_ref().map(|s| s.bytes).unwrap_or(bytes);
            total_fragments += fragments;
            total_bytes += bytes;
            finished_bytes.store(total_bytes, std::sync::atomic::Ordering::Relaxed);

            // —— 结算本 part 的会话台账 ——
            let ended_at = Self::ts_ms();
            let _ = self.repo.finish_session(
                session.id,
                ended_at,
                bytes,
                fragments,
                SessionStatus::Completed,
            );
            let _ = self.repo.update_session(session.id, |s| {
                s.missing_seqs = part_missing;
                s.gap_count = u64::from(part_gaps);
            });

            // —— 判断是否封口续录 ——
            if sealed {
                let last_seq = last_seq.unwrap_or(0);
                // 先取本 part 已录时长（seal 会清零），累计给下一 part 续录基线。
                accumulated_sec += tracker.part_duration_sec();
                tracker.seal(Self::ts_ms());

                // 首次切分：part0 之前按「单片」口径 `<host>_<ts>_<seq:06>` 落盘，
                // 一旦确认发生切分，就把 part0 就地改名为 `-P01`（文档 §18 表
                // 「开启合并 + 发生切分」口径），并同步会话台账的 media/index 路径。
                if !part0_renamed {
                    part0_renamed = true;
                    // part0 已按 staging 模板渲染，直接在此基名上追加 `-P01`。
                    let stem = vigilrec_state::layout::session_stem_from(&part_base, Some(1));
                    let media = cur_paths.dir.join(format!("{stem}.{container}"));
                    let index = cur_paths.dir.join(format!("{stem}.idx"));
                    if let Err(e) = std::fs::rename(&cur_paths.media, &media) {
                        return Err((
                            "io_failed".to_string(),
                            format!(
                                "part0 改名为 -P01 失败 {} -> {}: {e}",
                                cur_paths.media.display(),
                                media.display()
                            ),
                        ));
                    }
                    // 索引跟着媒体一起改；缺失（异常断流）时忽略。
                    let old_index = cur_paths.index.clone();
                    if old_index.exists() {
                        let _ = std::fs::rename(&old_index, &index);
                    }
                    // 回写 part0 会话台账，使 DB 里的 media_path/index_path 指向新名。
                    if let Some(pid) = part0_session_id {
                        let media_s = media.to_string_lossy().to_string();
                        let index_s = index.to_string_lossy().to_string();
                        let _ = self.repo.update_session(pid, |s| {
                            s.media_path = media_s;
                            s.index_path = index_s;
                        });
                    }
                    cur_paths = vigilrec_state::SessionPaths {
                        dir: cur_paths.dir.clone(),
                        media,
                        index,
                    };
                    part0_final = cur_paths.media.clone();
                }

                resume_after = Some(last_seq);
                part_no += 1;
                // 续录 part 的路径：文件名里的时间戳换成**这个 part 自己的开录
                // 时刻**（不能沿用 part0 的 run 起点），后缀仍是 `-P<part:02>`；
                // 同一时刻同时写进会话台账，保证文件名与 `started_at` 严格一致。
                let next_started_ms = Self::ts_ms();
                pending_started_ms = Some(next_started_ms);
                let next_base = vigilrec_state::layout::restamp_stem(&part_base, next_started_ms)
                    .unwrap_or_else(|| {
                        vigilrec_state::layout::session_stem(host, next_started_ms, None)
                    });
                let stem = vigilrec_state::layout::session_stem_from(&next_base, Some(part_no + 1));
                let media = cur_paths.dir.join(format!("{stem}.{container}"));
                let index = cur_paths.dir.join(format!("{stem}.idx"));
                cur_paths = vigilrec_state::SessionPaths {
                    dir: cur_paths.dir.clone(),
                    media,
                    index,
                };
                if let Err(e) = std::fs::create_dir_all(&cur_paths.dir) {
                    return Err((
                        "io_failed".to_string(),
                        format!("创建 part 目录失败 {}: {e}", cur_paths.dir.display()),
                    ));
                }
                // —— 滚动合并：已满组立即产出成品，不阻塞下一分片录制 ——
                //
                // 与 run 结束合并共用房间级串行锁（`merge_gates`），避免同批
                // 分片被并发读取/删源。只处理已满组，末尾未满组留待后续
                // （对齐参考 `sealed_only=true`）。
                if cfg.output.archive_merge_enabled && run_id.is_some() {
                    if let Some(engine) = self.arc() {
                        engine.spawn_rolling_merge(cfg, room, host, room_id, layout, &part0_final);
                    }
                }
                // 标记本次续录：下一 part 的 `open_session` 前，编排器若需再
                // 走 `try_start`（例如 part 间发生重建），跳过 `start_gate`。
                self.set_split_continue(room_id, true);
                continue;
            }
            // 非切分：run 真正结束，跳出循环。
            break;
        }
        // run 结束：清掉续录标记（此后再开录必须重新排队等闸门）。
        self.set_split_continue(room_id, false);

        self.metrics.record_bytes(total_bytes);

        if let Some(reason) = &interrupt_reason {
            // 非主动取消的中断都会由调度器在下一轮重新拉起录制任务；这里
            // 记一次 task_restart，stall 单独再记一份便于告警按原因聚合。
            if reason != "cancelled" {
                self.metrics.record_task_restart();
                if reason == "stall" {
                    self.metrics.record_stall();
                }
            }
            self.push_event(
                EventLevel::Warn,
                NotifyCategory::Recording,
                "room.recording.interrupted",
                room_id,
            );
        }
        if total_gaps > 0 {
            self.alert(
                AlertKind::RecordingGapsGrowing,
                room_id,
                &format!(
                    "{} 本轮出现 {} 处空洞（缺 {} 片）",
                    room.name, total_gaps, total_missing
                ),
            )
            .await;
        }
        Ok(Recorded {
            session_id: session_id_first,
            bytes: total_bytes,
            fragments: total_fragments,
            final_media: part0_final,
        })
    }

    /// 单文件直链（mp4/ts）：走断点续传下载器，不分片。
    #[allow(clippy::too_many_arguments)]
    async fn record_direct(
        &self,
        room: &vigilrec_config::RoomConfig,
        paths: &vigilrec_state::SessionPaths,
        direct: &vigilrec_sources::DirectPlan,
        client: Arc<dyn HttpClient>,
        room_id: &str,
        host: &str,
        started_ms: i64,
        cancel: CancelFlag,
    ) -> Result<Recorded, (String, String)> {
        let session = self
            .repo
            .open_session(
                room_id,
                &room.platform,
                host,
                room.profile.as_deref(),
                "direct",
                &paths.media.to_string_lossy(),
                &paths.index.to_string_lossy(),
                started_ms,
                0,
                None,
                None,
            )
            .map_err(|e| ("store_failed".to_string(), format!("建会话失败：{e}")))?;
        self.set_state(room_id, "Recording");
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            v.current_session = Some(session.id);
        });
        let progress_tick = self.arc().map(|arc| {
            spawn_recorder_progress(
                arc,
                room_id.to_string(),
                ProgressMedia::Fixed(paths.media.clone()),
                started_ms,
                session.id,
                None,
                None,
            )
        });
        // R-15：直链鉴权/永久错误分类（对齐 girlscam direct.rs `dial()`：401/403→Auth、
        // 404/410→Ended、其它 4xx→Permanent）。下载器把所有错误都坍缩成字符串，
        // 无法可靠区分死 Cookie，故在下载前先探一次响应头按状态码分类，命中即返回
        // 明确错误码交给 orchestrator classify_start_error 决定暂停/停止/重试。
        if let Some(head) = probe_head(
            client.as_ref(),
            &direct.url,
            &direct.headers,
            std::time::Duration::from_secs(DEFAULT_METADATA_TIMEOUT_SECS),
        )
        .await
        {
            if let Some(err) = classify_direct_status(head.status) {
                if let Some(t) = progress_tick {
                    t.abort();
                }
                let _ = self.repo.finish_session(
                    session.id,
                    Self::ts_ms(),
                    0,
                    0,
                    SessionStatus::Failed,
                );
                return Err(err);
            }
        }
        // R-14：先走 2MiB 分块 + manifest/validator 续传（对齐
        // refs/M3U8Quicker/src-tauri/src/downloader/direct.rs）。服务器不支持
        // Range 时 DirectDownloader 会明确报错，此时退回原来的单连接下载器。
        let limiter = Arc::new(DownloadRateLimiter::new(0));
        let cancel_arc = Arc::new(cancel);
        let gate = Arc::new(ConcurrencyGate::new(DEFAULT_DIRECT_CONCURRENCY, 16));
        let out_dir = paths.media.parent().unwrap_or(&paths.dir);
        let filename = paths
            .media
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("media.mp4");
        let bytes = match DirectDownloader::new()
            .download(
                client.clone(),
                &direct.url,
                &direct.headers,
                out_dir,
                filename,
                limiter.clone(),
                cancel_arc.clone(),
                gate,
                None,
            )
            .await
        {
            Ok((_out, bytes)) => bytes,
            Err(e) if should_fall_back_to_single_connection(&e) => {
                tracing::warn!(error = %e, "直链不支持分块，回退单连接下载");
                Mp4Downloader::new()
                    .download(
                        client.as_ref(),
                        &direct.url,
                        &direct.headers,
                        &paths.media,
                        limiter.as_ref(),
                        cancel_arc.as_ref(),
                    )
                    .await
                    .map_err(|e| ("download_failed".to_string(), format!("直链下载失败：{e}")))?
            }
            Err(e) => {
                return Err((
                    "download_failed".to_string(),
                    format!("直链分块下载失败：{e}"),
                ))
            }
        };
        if let Some(t) = progress_tick {
            t.abort();
        }
        self.metrics.record_bytes(bytes);
        let _ = self.repo.finish_session(
            session.id,
            Self::ts_ms(),
            bytes,
            1,
            SessionStatus::Completed,
        );
        Ok(Recorded {
            session_id: session.id,
            bytes,
            fragments: 1,
            final_media: paths.media.clone(),
        })
    }

    /// 收尾：判活 → 归档 → 建产物 → 后处理。
    async fn finalize_and_post(
        &self,
        sess: &SessionRef<'_>,
        paths: &vigilrec_state::SessionPaths,
        layout: &vigilrec_state::Layout,
    ) -> Result<(), (String, String)> {
        let SessionRef {
            cfg,
            room,
            host,
            room_id,
            started_ms,
            protocol,
        } = *sess;
        if !paths.media.exists() {
            // part0 可能已被滚动合并消费（`archive_merge_delete_parts=true` 时源片
            // 已删）：此时不能按「媒体不存在」失败，要继续合掉本 run 仍在 staging
            // 的尾巴分片（台账里记着每个 part 的路径，不依赖 part0 反推目录）。
            if finalize_merge_enabled(protocol) && cfg.output.archive_merge_enabled {
                let (produced, had_parts) = self
                    .merge_run_tail_with_retry(cfg, room, host, room_id, layout, paths)
                    .await;
                if produced == 0 && had_parts {
                    self.alert(
                        AlertKind::PermanentError,
                        room_id,
                        &format!("{host} 分片合并失败，已保留 staging 分片待重试"),
                    )
                    .await;
                }
                // part0 已不在：无论尾巴是否合并成功，都要尝试收空目录。
                // 还有分片时目录非空，prune 自然不会删。
                if let Err(e) = prune_empty_dirs(&paths.dir, layout.staging()) {
                    tracing::warn!(error = %e, "收 staging 空目录失败（产物已落盘）");
                }
                return Ok(());
            }
            return Err((
                "artifact_missing".to_string(),
                format!("媒体文件不存在：{}", paths.media.display()),
            ));
        }
        // 仅录音频（`recorder.audio_only`）：归档前把音轨抽出来替换 staging。
        // 抽失败就保留原文件——用户宁可拿到一份带画面的录像，也不该因为
        // 「想省空间」而整段丢失。
        if cfg.recorder.audio_only {
            // 输出必须是 `.mp4`：临时名若沿用源后缀（`.flv`/`.ts`），ffmpeg 会按
            // 扩展名选 FLV/TS 封装，`-movflags` 直接报错，抽音轨永远失败。
            let tmp =
                vigilrec_state::Layout::temp_beside(&paths.media, "audio").with_extension("mp4");
            let ffmpeg = cfg.recorder.ffmpeg_path.clone();
            let src = paths.media.clone();
            let out = tmp.clone();
            let extracted = tokio::task::spawn_blocking(move || {
                vigilrec_media_ffmpeg::extract_audio(
                    &ffmpeg,
                    &src,
                    &out,
                    Duration::from_secs(vigilrec_media_ffmpeg::CONCAT_TIMEOUT_SECS),
                )
            })
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("抽音轨任务异常：{e}");
                Err(vigilrec_media_ffmpeg::ConcatError::NoInput)
            });
            match extracted {
                Ok(_) => {
                    if let Err(e) = std::fs::rename(&tmp, &paths.media) {
                        tracing::warn!(error = %e, "抽音轨产物替换失败，保留原始录像");
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    tracing::warn!(error = %e, "抽音轨失败，保留原始录像");
                }
            }
        }
        let bytes = std::fs::metadata(&paths.media)
            .map(|m| m.len())
            .unwrap_or(0);
        let duration = probe_duration(&cfg.recorder.ffprobe_path, &paths.media);
        let rule = KeepRule::from_config(
            cfg.recorder.min_file_size_mb,
            cfg.recorder.min_valid_duration,
        );
        // 容器/可播判定必须先于体积/时长判定：10 字节的占位文件、或 mapping 里
        // 缺 moov 的半截文件，体积和时长都可能"过关"，但根本打不开。以前走到
        // remux/搬运才会炸成 `moov atom not found`（退出码 183），启动补合并
        // 因此永久失败、legacy 会话卡在 Recording。
        let unplayable = matches!(
            vigilrec_media::sniff_file(&paths.media),
            vigilrec_media::ContainerKind::Unknown
        ) && probe_duration(&cfg.recorder.ffprobe_path, &paths.media).is_none();
        if unplayable {
            self.alert(
                AlertKind::PermanentError,
                room_id,
                &format!(
                    "{host} 分片不可播放（{} 字节、认不出容器），按 🟡 保留：留在 staging 等人工处理",
                    bytes
                ),
            )
            .await;
            return Err((
                "unplayable".to_string(),
                format!("不可播放：{} 字节 / 容器无法识别 / 时长未知", bytes),
            ));
        }
        let verdict = judge_keep(true, bytes, duration, rule);
        if verdict != KeepVerdict::Keep {
            // 残片/单片过小：不硬卡（对齐 girlscam `archive_single` 单片无 min_file_size
            // 硬卡）。`min_file_size_mb` 的本意是过滤「几乎没内容」的残次品，但直播
            // 尾部常有一个刚开录就被叫停的几秒小片，直接判 artifact_rejected 会把它
            // 移进 damaged/ 甚至丢录像。这里只对**有字节、能探测到时长**的过大/过硬
            // 失败放宽：仍在成片链路上保留它（打 suspect 标 + 记事件），交给用户判断。
            // 真正 0 字节 / 缺失 / 完全探不出时长且极小的才继续按原规则处置。
            let small_but_real = matches!(
                verdict,
                KeepVerdict::TooSmall { .. } | KeepVerdict::TooShort { .. }
            );
            if small_but_real {
                tracing::warn!(
                    room = %room_id,
                    bytes,
                    ?duration,
                    reason = %verdict.reason(),
                    "残留分片过小/过短，放宽保留（不判 artifact_rejected）"
                );
                self.push_event(
                    EventLevel::Warn,
                    NotifyCategory::Storage,
                    "artifact.suspect_small",
                    room_id,
                );
                // 不 return Err：继续走归档链路，尽量产出一份能播的成品。
            } else {
                self.alert(
                    AlertKind::PermanentError,
                    room_id,
                    &format!("{host} 产物不合格：{}", verdict.reason()),
                )
                .await;
                if verdict.goes_to_damaged() {
                    let _ = std::fs::create_dir_all(layout.damaged());
                    let name = paths
                        .media
                        .file_name()
                        .map(|n| n.to_os_string())
                        .unwrap_or_else(|| "artifact".into());
                    let moved = place(&paths.media, &layout.damaged().join(name));
                    // 索引必须跟着走：留在 staging 就成了孤儿，`.idx` 里记着
                    // 分片偏移，孤零零一份谁也对不上，只会让下次清扫把它当垃圾。
                    if let Ok(placed) = &moved {
                        if paths.index.exists() {
                            let _ =
                                std::fs::rename(&paths.index, placed.dest.with_extension("idx"));
                        }
                    }
                }
                return Err(("artifact_rejected".to_string(), verdict.reason()));
            }
        }

        let vars = vigilrec_state::TemplateVars {
            platform: &room.platform,
            host,
            started_ms,
        };

        // ★ 生产调用点：HLS/DASH 成品在归档前按 `archive_merge_mode` 分组合并。
        //
        // staging 里是一个 run 的多个 part（`-P01` 起，§18-3）。这里按配置
        // 「每 N 片一组」或「按时长/体积一组」逐组零转码直拼，每组产出一个
        // archive 成品并逐片回填 `merged_into`（对齐参考实现 `merge_run`）。
        // 合并开关关闭但已经切分（>1 片）时仍强制合成一个成品，避免丢尾片。
        let part_count = self.run_part_count(room_id, paths);
        if finalize_merge_enabled(protocol) && (cfg.output.archive_merge_enabled || part_count > 1)
        {
            let (produced, had_parts) = self
                .merge_run_tail_with_retry(cfg, room, host, room_id, layout, paths)
                .await;
            if produced == 0 && had_parts {
                self.alert(
                    AlertKind::PermanentError,
                    room_id,
                    &format!("{host} 分片合并失败，已保留 staging 分片待重试"),
                )
                .await;
            }
            // 没有待合并分片 = 已全部产出（重复收尾）或源文件已清理。绝不能回退
            // 单文件归档：part0 可能已被上一轮合并消费，再归档会产出重复成品。
            if !had_parts {
                tracing::debug!(room = %room_id, "run 无待合并分片，跳过归档");
            }
            return Ok(());
        }

        let (placed_dest, placed_bytes, archive_container, keep_staging_source) = {
            // 归档前的容器对齐。录制按协议原样追加字节（红线 P8 零转码零 remux），
            // 所以 staging 里的真实容器由上游决定：HLS 可能是经典 TS 分片，
            // Direct 可能是裸 TS，FLV 就是 FLV。而用户要的归档容器是
            // `output.container`。两者不一致时必须在这里换封装——且**只准
            // `-c copy`**（18§4.3）：换封装失败就保留原容器并告警，宁可留一份
            // 能播的原始文件，也不丢录像。
            let sniffed = vigilrec_media::sniff_file(&paths.media);
            let want = vigilrec_state::normalize_container(&cfg.output.container);
            let mut archive_src = paths.media.clone();
            let mut archive_container = sniffed;
            if vigilrec_media::needs_remux(sniffed, &want) {
                let tmp = vigilrec_state::Layout::temp_beside(&paths.media, "remux");
                // `remux` 是同步阻塞调用，最长可等 `CONCAT_TIMEOUT_SECS`（30 分钟）：
                // 直接在 async 上下文里调会把 tokio worker 整个钉死，同时录制的
                // 其它房间会一起卡住。必须扔到阻塞池。
                let remuxed = {
                    let ffmpeg = cfg.recorder.ffmpeg_path.clone();
                    let src = paths.media.clone();
                    let out = tmp.clone();
                    tokio::task::spawn_blocking(move || {
                        vigilrec_media_ffmpeg::remux(
                            &ffmpeg,
                            &src,
                            &out,
                            Duration::from_secs(vigilrec_media_ffmpeg::CONCAT_TIMEOUT_SECS),
                        )
                    })
                    .await
                    .unwrap_or_else(|e| {
                        // 阻塞任务 panic 或运行时关闭。当成换封装失败处理：
                        // 保留原容器比让整个收尾链 panic 好。
                        tracing::warn!("换封装任务异常：{e}");
                        Err(vigilrec_media_ffmpeg::ConcatError::NoInput)
                    })
                };
                match remuxed {
                    Ok(_) => {
                        archive_src = tmp;
                        archive_container = vigilrec_media::ContainerKind::Mp4;
                        self.push_event(
                            EventLevel::Info,
                            NotifyCategory::Storage,
                            "artifact.remuxed",
                            room_id,
                        );
                    }
                    Err(e) => {
                        // 保留原容器：文件名后缀要跟着真实字节走，否则播放器打不开。
                        let _ = std::fs::remove_file(&tmp);
                        self.alert(
                            AlertKind::PermanentError,
                            room_id,
                            &format!("{host} 换封装失败，保留 {} 原容器：{e}", sniffed.as_str()),
                        )
                        .await;
                    }
                }
            }

            let dest = layout.archive_path_as(&vars, archive_container.as_str());
            let placed = place(&archive_src, &dest).map_err(|e| {
                (
                    "archive_failed".to_string(),
                    format!("归档失败 {}: {e}", dest.display()),
                )
            })?;
            // 换封装成功时 staging 里的原始文件已经没用了；清源统一交给
            // 下方 `cleanup_staging_after_archive`（按 keep_source 决定）。
            //
            // `keep_source=true` 的语义是「**保留一份可播放的原件**」，不是
            // 「staging 永远不许清」。源文件已经换成目标容器时，archive 里就是
            // 同一份数据的完整副本，再留着 staging 等于同一段录像存两遍、目录
            // 永远收不干净。只有「还留着原容器」（换封装失败/不需要换）的情况
            // 才需要保源。这也是「录制结束 staging 自动清理」的落点。
            let keep_staging_source =
                cfg.output.keep_source && archive_src.as_path() == paths.media.as_path();
            (
                placed.dest,
                placed.bytes,
                archive_container,
                keep_staging_source,
            )
        };

        // 索引跟着媒体走：`.idx` 留在 staging 就成了孤儿，重新扫描时
        // 会以为这一场没有分片记录。
        if paths.index.exists() {
            let idx_dest = placed_dest.with_extension("idx");
            let _ = std::fs::rename(&paths.index, &idx_dest);
        }

        // ★ 生产调用点（C-17 / §4.4）：归档已落盘，按开关清源 + 收空目录。
        //    非合并路径（direct/flv/webrtc 或未开启合并的单文件）用 `keep_source`；
        //    合并路径的清源已由 `merge_group` 按 `archive_merge_delete_parts`
        //    逐组完成，这里只处理这条单文件路径。
        // 清源按**本 run 台账**取全部 part：每个 part 的文件名时间戳是各自的
        // 开录时刻，不能再靠「同一 stem 扫目录」反推（会漏掉后续 part）。
        let mut cleanup_media: Vec<PathBuf> = self
            .run_sessions(room_id, paths)
            .map(|v| v.into_iter().map(|s| PathBuf::from(s.media_path)).collect())
            .unwrap_or_default();
        if cleanup_media.is_empty() {
            cleanup_media = collect_run_parts(&paths.media);
        }
        cleanup_staging_after_archive(layout, paths, keep_staging_source, &cleanup_media);

        let session_id = self
            .repo
            .sessions_of_room(room_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.media_path == paths.media.to_string_lossy())
            .map(|s| s.id)
            .next()
            .unwrap_or(0);
        let created_at = Self::ts_ms();
        let duration_ms = duration.map(|d| (d * 1000.0) as u64).unwrap_or(0);
        // L3b → L4 只递一个事件：路径、时长、来源分片都在里面，post 不再收
        // 一堆散参数。台账记录由同一份事件派生，避免两处各算一遍。
        let ready = ArtifactReady {
            artifact_id: artifact_id(created_at),
            room_id: room_id.to_string(),
            path: placed_dest.clone(),
            container: archive_container.as_str().to_string(),
            duration_sec: duration.unwrap_or(0.0),
            bytes: placed_bytes,
            started_at: created_at.saturating_sub(i64::try_from(duration_ms).unwrap_or(0)),
            ended_at: created_at,
            parts: self
                .run_sessions(room_id, paths)
                .unwrap_or_default()
                .iter()
                .map(session_part_ref)
                .collect(),
            meta: std::collections::BTreeMap::from([("host".to_string(), host.to_string())]),
        };
        let artifact = artifact_record_from_ready(&ready, session_id, vec![session_id], false);
        self.repo
            .commit_artifact(&artifact, &[session_id])
            .map_err(|e| ("store_failed".to_string(), format!("写产物记录失败：{e}")))?;
        self.push_event(
            EventLevel::Info,
            NotifyCategory::Storage,
            "artifact.created",
            room_id,
        );

        // 后处理按**不阻塞录制**执行：归档与产物落库已经完成，元数据/封面
        // 生成交给后台任务，房间循环立即返回继续下一场（`run_post` 内部自己
        // 把真正执行放进 `spawn_blocking`，不占 tokio worker）。
        let post_ready = ready;
        let post_path = post_ready.path.clone();
        if let Some(engine) = self.arc() {
            tokio::spawn(async move {
                let _ = engine.run_post(&post_ready, false).await;
            });
        } else {
            tracing::debug!(path = %post_path.display(), "引擎已析构，跳过后处理");
        }
        Ok(())
    }

    /// 本 run 的全部会话记录（按入口 `media_path` 反查 `run_id`）。
    ///
    /// 返回 `None` 表示台账里找不到入口文件（历史 staging / 手工文件），
    /// 调用方回落到目录扫描。
    fn run_sessions(
        &self,
        room_id: &str,
        paths: &vigilrec_state::SessionPaths,
    ) -> Option<Vec<vigilrec_state::models::SessionRecord>> {
        let sessions = self.repo.sessions_of_room(room_id).unwrap_or_default();
        let key = paths.media.to_string_lossy();
        let run_id = sessions
            .iter()
            .find(|s| s.media_path == key)
            .map(|s| s.run_id)?;
        self.repo.sessions_of_run(run_id).ok()
    }

    /// 本 run 尚未合并、已封口的 part 数（只查台账，不跑 ffprobe）。
    fn run_part_count(&self, room_id: &str, paths: &vigilrec_state::SessionPaths) -> usize {
        match self.run_sessions(room_id, paths) {
            Some(recs) => recs
                .iter()
                .filter(|s| {
                    s.merged_into.is_none()
                        && !matches!(s.status, SessionStatus::Recording | SessionStatus::Failed)
                })
                .count(),
            None => collect_run_parts(&paths.media).len(),
        }
    }

    /// 把一个 run 尚未合并的 part 组装成合并输入（对齐参考 `collect_parts`）。
    ///
    /// 以**会话台账**为准逐个取 `media_path` 并确认文件仍在：part0 可能已被
    /// 滚动合并消费删除，此时不能靠扫目录反推（扫目录以 part0 是否存在为前提）。
    /// 已 `merged_into` 的分片与仍在 `Recording` 的那片统统不进输入，重复收尾
    /// 不会产出重复成品。时长以 ffprobe 为准（历史会话可能把 CDN 绝对时间戳写进
    /// `duration_ms`），探测失败才回退会话墙钟时长。
    ///
    /// 台账完全缺失（历史 staging / 手工文件）时才退回目录扫描兜底。
    fn build_run_part_files(
        &self,
        cfg: &Config,
        room_id: &str,
        paths: &vigilrec_state::SessionPaths,
    ) -> Vec<vigilrec_capture::PartFile> {
        let mut out = Vec::new();
        let mut last_end_ms = 0i64;
        if let Some(recs) = self.run_sessions(room_id, paths) {
            // 同 run 内未合并、已封口的会话，按分片号排序。`Failed` 是已判
            // 「无可归档内容」的会话，不再参与合并。
            let mut recs: Vec<vigilrec_state::models::SessionRecord> = recs
                .into_iter()
                .filter(|s| {
                    s.merged_into.is_none()
                        && !matches!(s.status, SessionStatus::Recording | SessionStatus::Failed)
                        // 没有 `ended_at` 的已收尾片是异常，但那一片可能**还在写**
                        // （FLV 续录片的 `ended_at` 要等收尾才补）。此时把它拉进
                        // merge / remove_session 就会删掉正在录的分片。
                        && s.ended_at.is_some()
                })
                .collect();
            recs.sort_by_key(|s| (s.part_no, s.id));
            for s in recs {
                let media = PathBuf::from(&s.media_path);
                if !media.is_file() {
                    continue;
                }
                let bytes = std::fs::metadata(&media).map(|m| m.len()).unwrap_or(0);
                // 0 字节 part：阈值把前一片封口后流立刻结束，就会留下一个没
                // 写过任何数据的新 part。它没有任何内容，还会让整组 concat
                // 直接失败，必须在这里清掉并判 Failed（对齐参考「未归档:
                // 0 字节」的丢弃语义）。
                if bytes == 0 {
                    tracing::warn!(
                        media = %media.display(),
                        part_no = s.part_no,
                        "空分片（0 字节）不参与合并，已清理"
                    );
                    let _ = std::fs::remove_file(&media);
                    let _ = std::fs::remove_file(&s.index_path);
                    let _ = self.repo.set_session_status(s.id, SessionStatus::Failed);
                    continue;
                }
                let end = s.ended_at.unwrap_or(s.started_at);
                let recorded = ((end - s.started_at).max(0) as f64) / 1000.0;
                // 时长口径与协议无关：优先用容器探测值；但平台把**绝对时间戳**
                // 写进 FLV tag 时 ffprobe 会报 15175s / 30406s 这类整场绝对秒数，
                // 远超本片墙钟跨度。超过「墙钟 × 2 + 60s」的一律判为不可信，
                // 回退墙钟。HLS 因重试导致的墙钟偏大仍以探测值为准。
                let probed = probe_duration(&cfg.recorder.ffprobe_path, &media)
                    .filter(|d| d.is_finite() && *d > 0.0);
                let duration_sec = match probed {
                    Some(p) if recorded <= 0.0 => p,
                    Some(p) if p <= recorded * 2.0 + 60.0 => p,
                    _ => recorded,
                };
                // rollover 表示「这一片自己的时间轴相对前一发动了跳变」，合并时
                // 必须切组（HLS 的 `EXT-X-DISCONTINUITY`/`EXT-X-MAP` 变化）。
                let rollover = matches!(
                    s.split_reason.as_deref(),
                    Some("discontinuity" | "interrupted")
                );
                out.push(vigilrec_capture::PartFile {
                    part_no: s.part_no,
                    media,
                    index: PathBuf::from(&s.index_path),
                    session_id: s.id,
                    started_ms: s.started_at,
                    duration_sec,
                    bytes,
                    // 真实墙钟结束时刻（对齐 girlscam 用 session.ended_ms 算分组 gap）。
                    ended_ms: s.ended_at,
                    rollover,
                });
            }
        } else {
            // 台账缺失：扫目录兜底。part0 每多一片都视为连续（阈值切分产生），
            // 时间轴用前一片结束时刻接续，仅用于分组判定。
            for media in collect_run_parts(&paths.media) {
                if !media.is_file() {
                    continue;
                }
                let duration_sec =
                    probe_duration(&cfg.recorder.ffprobe_path, &media).unwrap_or(0.0);
                let bytes = std::fs::metadata(&media).map(|m| m.len()).unwrap_or(0);
                let started_ms = last_end_ms;
                last_end_ms = started_ms.saturating_add((duration_sec * 1000.0) as i64);
                let index = media.with_extension("idx");
                out.push(vigilrec_capture::PartFile {
                    part_no: parse_part_no(&media).unwrap_or(out.len() as u32),
                    media,
                    index,
                    session_id: 0,
                    started_ms,
                    duration_sec,
                    bytes,
                    ended_ms: Some(last_end_ms),
                    rollover: false,
                });
            }
        }
        out.sort_by_key(|p| (p.part_no, p.started_ms));
        out
    }

    /// 录制中滚动合并：某个 part 封口后异步把**已满组**产出成品。
    ///
    /// 与 run 结束合并共用房间级 `merge_gate`；`sealed_only=true` 保证末尾
    /// 未满组留给后续 part。运行时已关闭时 spawn 失败只丢一次合并机会，
    /// 下一片封口或最终收尾会再试。
    fn spawn_rolling_merge(
        self: &Arc<Self>,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        host: &str,
        room_id: &str,
        layout: &vigilrec_state::Layout,
        part0_media: &std::path::Path,
    ) {
        let job = MergeJob {
            cfg: cfg.clone(),
            room: room.clone(),
            host: host.to_string(),
            layout: layout.clone(),
            part0_media: part0_media.to_path_buf(),
        };
        let mut workers = self.merge_workers.lock();
        let st = workers.entry(room_id.to_string()).or_default();
        // 只保留最新上下文：同一房间的合并目标始终是「当前全部已封口片」，
        // 旧上下文被覆盖不会丢片。
        st.pending = Some(job);
        if st.running {
            return;
        }
        st.running = true;
        drop(workers);
        let engine = Arc::clone(self);
        let rid = room_id.to_string();
        tokio::spawn(async move {
            engine.run_merge_worker(rid).await;
        });
    }

    /// 每房间合并 worker：最多一个，循环消费 pending，空闲即退出。
    async fn run_merge_worker(self: Arc<Self>, room_id: String) {
        enum Step {
            Run(Box<MergeJob>),
            Stop,
        }
        loop {
            let step = {
                let mut workers = self.merge_workers.lock();
                match workers.get_mut(&room_id) {
                    None => Step::Stop,
                    Some(st) => match st.pending.take() {
                        Some(job) => Step::Run(Box::new(job)),
                        None => {
                            // 与 schedule 共用同一把锁：这里移除后，下一次
                            // schedule 会重新建状态并拉起新 worker，不会漏。
                            workers.remove(&room_id);
                            Step::Stop
                        }
                    },
                }
            };
            let MergeJob {
                cfg,
                room,
                host,
                layout,
                part0_media,
            } = match step {
                Step::Run(job) => *job,
                Step::Stop => return,
            };
            // 先排队再读台账：run 结束合并也可能正在回填/删源。
            let gate = self.merge_gate(&room_id);
            let _guard = gate.lock().await;
            let paths = vigilrec_state::SessionPaths {
                dir: part0_media
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_default(),
                media: part0_media.clone(),
                index: part0_media.with_extension("idx"),
            };
            let parts = self.build_run_part_files(&cfg, &room_id, &paths);
            if parts.is_empty() {
                continue;
            }
            self.merge_and_commit_groups(
                &cfg, &room, &host, &room_id, &layout, &paths, &parts, true,
            )
            .await;
        }
    }

    /// 消费一次 part 边界事件（L2 → L3a/L3b）：封口上一片、登记下一片、触发滚动合并。
    ///
    /// 驱动只报「哪片封口、哪片开写」，台账/合并策略都由装配层决定。事件里
    /// 的 `sealed` 带了真实结束时刻与字节数，不再靠 `part_no` 差一推断上一片。
    #[allow(clippy::too_many_arguments)]
    fn record_part_boundary(
        self: &Arc<Self>,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        host: &str,
        room_id: &str,
        layout: &vigilrec_state::Layout,
        protocol: &str,
        run_id: u64,
        boundary: &PartBoundary,
        part0_media: &std::path::Path,
    ) {
        // 1. 封口上一片（part0 的行在 run 开始时已建；续录片的行在开写时建）。
        if let Some(sealed) = &boundary.sealed {
            let existing = self.repo.sessions_of_run(run_id).ok().and_then(|v| {
                v.into_iter()
                    .find(|r| r.part_no == sealed.part_no && r.ended_at.is_none())
            });
            let id = match existing {
                Some(rec) => Some(rec.id),
                None => self
                    .repo
                    .open_session(
                        room_id,
                        &room.platform,
                        host,
                        room.profile.as_deref(),
                        protocol,
                        &sealed.media_path.to_string_lossy(),
                        &sealed.index_path.to_string_lossy(),
                        sealed.started_ms,
                        sealed.part_no,
                        Some(run_id),
                        Some(sealed.split_reason.as_str()),
                    )
                    .map(|r| r.id)
                    .map_err(|e| {
                        tracing::warn!(
                            error = %e,
                            part_no = sealed.part_no,
                            protocol,
                            "封口分片补建会话失败（该片文件仍在，合并扫描可兜底）"
                        );
                    })
                    .ok(),
            };
            if let Some(id) = id {
                // 续录片的会话行在「开写」时就建好了，当时只能先写 provisional
                // 的 threshold；真正封口时才知道它自己的 split_reason。这里必须
                // 回写，否则 rollover 会落到**下一片**上，分组在错误的位置切开。
                let _ = self.repo.update_session(id, |s| {
                    s.split_reason = Some(sealed.split_reason.as_str().to_string());
                });
                let _ = self.repo.finish_session(
                    id,
                    sealed.ended_ms,
                    sealed.bytes,
                    0,
                    SessionStatus::Completed,
                );
            }
        }
        // 2. 登记刚开写的新片（此刻还没写完，保持 Recording）。
        //    split_reason 描述的是「这一片为什么结束」；刚开写的新片还没结束，
        //    先记 threshold，等它真正被封口时再回写。
        if let Some(opened) = &boundary.opened {
            match self.repo.open_session(
                room_id,
                &room.platform,
                host,
                room.profile.as_deref(),
                protocol,
                &opened.media_path.to_string_lossy(),
                &opened.index_path.to_string_lossy(),
                opened.started_ms,
                opened.part_no,
                Some(run_id),
                Some("threshold"),
            ) {
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    error = %e,
                    part_no = opened.part_no,
                    protocol,
                    "续录分片登记会话失败（该片仍会写盘，但不在台账）"
                ),
            }
        }
        // 3. 只合并已封口的片。
        if cfg.output.archive_merge_enabled {
            self.spawn_rolling_merge(cfg, room, host, room_id, layout, part0_media);
        }
    }

    /// 分裂合并失败后的有限重试：产物已落盘前不放弃，避免 staging 越积越多。
    ///
    /// 只重试「有待合并分片但一个成品都没产出」的情况；失败通常来自 ffmpeg
    /// 临时故障/文件占用，退避 1s 再试。三次都失败就保留分片并告警，交给
    /// 下一次滚动合并（下一片封口时）或人工处理。
    async fn merge_run_tail_with_retry(
        &self,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        host: &str,
        room_id: &str,
        layout: &vigilrec_state::Layout,
        paths: &vigilrec_state::SessionPaths,
    ) -> (usize, bool) {
        let mut last = (0, false);
        for attempt in 0..3u32 {
            last = self
                .merge_run_tail(cfg, room, host, room_id, layout, paths)
                .await;
            if last.0 > 0 || !last.1 {
                break;
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        last
    }

    /// 在房间合并锁内构建 part 列表并执行 run 结束合并。
    ///
    /// 返回 `(成功产出的成品数, 是否存在待合并分片)`：`false` 表示这一轮没有
    /// 可合并的尾巴（全部已被滚动合并消费），调用方不应把它当成失败。
    async fn merge_run_tail(
        &self,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        host: &str,
        room_id: &str,
        layout: &vigilrec_state::Layout,
        paths: &vigilrec_state::SessionPaths,
    ) -> (usize, bool) {
        // 先排队再读台账：滚动合并可能正在删源/回填 merged_into，先读会拿到
        // 一批「马上就被消费掉」的分片（delete_parts=false 时会重复合并）。
        let gate = self.merge_gate(room_id);
        let _guard = gate.lock().await;
        let parts = self.build_run_part_files(cfg, room_id, paths);
        if parts.is_empty() {
            return (0, false);
        }
        let produced = self
            .merge_and_commit_groups(cfg, room, host, room_id, layout, paths, &parts, false)
            .await;
        (produced, true)
    }

    /// 按分组配置逐个成品合并、落库并触发后处理（对齐参考 `merge_run`）。
    ///
    /// **调用方必须先持有该房间的 `merge_gate` 并在此锁内构建 `parts`**：滚动
    /// 合并与 run 结束合并共用这把锁，避免同批分片被并发读取/删源。`sealed_only=true`
    /// 是录制中的滚动合并（只产出已满组，末尾未满组留给后续分片）；`false` 是 run
    /// 结束合并，处理剩余全部分片。每组独立成品：成功后 `commit_artifact` 原子写入
    /// 成品 + 回填组内会话 `merged_into`；`archive_merge_delete_parts` 决定是否删源
    /// 分片（由 [`vigilrec_capture::merge::merge_group`] 在成品校验通过后执行）。某组
    /// 失败只告警并保留该组分片，不影响其它组。返回成功产出的成品数。
    #[allow(clippy::too_many_arguments)]
    async fn merge_and_commit_groups(
        &self,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        host: &str,
        room_id: &str,
        layout: &vigilrec_state::Layout,
        paths: &vigilrec_state::SessionPaths,
        parts: &[vigilrec_capture::PartFile],
        sealed_only: bool,
    ) -> usize {
        let gap_sec = if cfg.output.archive_merge_gap_sec > 0 {
            cfg.output.archive_merge_gap_sec as f64
        } else {
            0.0
        };
        let mode = vigilrec_capture::GroupMode::from_archive_config(
            &cfg.output.archive_merge_mode,
            cfg.output.archive_merge_parts_per_group,
            cfg.output.archive_merge_max_duration_sec,
            cfg.output.archive_merge_max_size_mb,
        );
        // 合并开关关闭但发生切分时强制「全部并成一组」：用户没开分组合并，
        // 不该突然拿到多个成品；但尾片必须并进来，不能只归档 part0。
        let groups: Vec<vigilrec_capture::Group> = if cfg.output.archive_merge_enabled {
            let mut gs = vigilrec_capture::group_parts(parts, mode, gap_sec, false);
            // 滚动合并只产出已满组；末尾未满组留给后续分片（与参考
            // `sealed_only` 的 `kept_open_tail` 语义一致）。
            if sealed_only {
                if let Some(last) = gs.last() {
                    let slice = &parts[last.start..last.end];
                    let dur: f64 = slice.iter().map(|p| p.duration_sec.max(0.0)).sum();
                    let bytes: u64 = slice.iter().map(|p| p.bytes).sum();
                    if !mode.is_full(slice.len(), dur, bytes) {
                        gs.pop();
                    }
                }
            }
            gs
        } else {
            vec![vigilrec_capture::Group {
                start: 0,
                end: parts.len(),
            }]
        };

        let work_root = vigilrec_state::Layout::temp_dir_beside(&paths.media, "merge");
        let merge_cfg = vigilrec_capture::merge::MergeConfig::new(
            cfg.recorder.ffmpeg_path.clone(),
            cfg.recorder.ffprobe_path.clone(),
            mode,
            cfg.output.archive_merge_gap_sec,
            // 删除源分片由 `archive_merge_delete_parts` 决定（对齐参考：
            // 合并路径只看这个开关，非合并路径才看 `keep_source`）。
            cfg.output.archive_merge_delete_parts,
            work_root.clone(),
        )
        .with_copy(cfg.output.archive_merge_copy)
        .with_archive_container(vigilrec_state::normalize_container(&cfg.output.container))
        .with_quality(vigilrec_media_ffmpeg::quality::QualityConfig::new(
            cfg.recorder.ffmpeg_path.clone(),
            cfg.recorder.ffprobe_path.clone(),
        ));

        let mut produced = 0usize;
        let mut failed = 0usize;
        // 工作队列允许在合并遇格式不一致时把一组二分后回填，从而把
        // 「同 run 内经多次重连、混进了 h264/hevc 等不同编码」的历史分片也尽量
        // 抢救成多段可播成品，而不是整组永久留在 staging。`seq` 只是工作目录的
        // 唯一后缀，与成品文件名的时刻无关。
        let mut worklist: Vec<(Vec<vigilrec_capture::PartFile>, usize)> = groups
            .iter()
            .map(|g| (parts[g.start..g.end].to_vec(), 0usize))
            .collect();
        let mut work_seq = 0usize;
        while let Some((slice, _sub)) = worklist.pop() {
            if slice.is_empty() {
                continue;
            }
            let i = work_seq;
            work_seq += 1;
            // 成品按**组内首片**的开始时刻渲染文件名：各组时间不同，天然不撞名；
            // 同一组的分片时间轴连续，取首片时刻才是这段内容的真实起点。
            let vars = vigilrec_state::TemplateVars {
                platform: &room.platform,
                host,
                started_ms: slice[0].started_ms,
            };
            let dest = layout.archive_path_as(&vars, "mp4");
            let work = work_root.join(format!("group_{i:03}"));
            let (cfg2, dest2, work2, slice2) =
                (merge_cfg.clone(), dest.clone(), work.clone(), slice.clone());
            // 合并是同步阻塞调用（ffmpeg 最长可等几十分钟），必须离开 async 上下文。
            let outcome = tokio::task::spawn_blocking(move || {
                vigilrec_capture::merge::merge_group(&cfg2, &slice2, &dest2, &work2)
            })
            .await;
            // 中间产物（concat list / 归零片）无论成败都不留在日期目录。
            let _ = std::fs::remove_dir_all(&work);
            let outcome = match outcome {
                Ok(Ok(o)) => o,
                Ok(Err(e)) => {
                    // 组内编码/分辨率不一致（h264 ↔ hevc、不同分辨率）无法直拼：
                    // 把这一组在失配处二分后回填队列，各自单独合并，避免整组
                    // 永久卡在 staging（同 run 多次重连会混进不同编码）。
                    if let vigilrec_capture::merge::MergeError::FormatMismatch { index } = &e {
                        let at = *index;
                        if at > 0 && at < slice.len() {
                            tracing::warn!(
                                group = i,
                                at,
                                len = slice.len(),
                                "组内格式不一致，二分后分段合并"
                            );
                            worklist.push((slice[at..].to_vec(), 1));
                            worklist.push((slice[..at].to_vec(), 1));
                            continue;
                        }
                    }
                    failed += 1;
                    self.record_layer_failure("merge_failed", &format!("第 {} 组：{e}", i + 1));
                    if !sealed_only {
                        self.alert(
                            AlertKind::PermanentError,
                            room_id,
                            &format!("{host} 第 {} 组分片合并失败（分片已保留）：{e}", i + 1),
                        )
                        .await;
                    }
                    tracing::warn!(group = i, error = %e, "分片合并失败，保留 staging 分片");
                    continue;
                }
                Err(e) => {
                    failed += 1;
                    self.record_layer_failure(
                        "merge_failed",
                        &format!("第 {} 组合并任务异常：{e}", i + 1),
                    );
                    if !sealed_only {
                        self.alert(
                            AlertKind::PermanentError,
                            room_id,
                            &format!("{host} 第 {} 组合并任务异常（分片已保留）：{e}", i + 1),
                        )
                        .await;
                    }
                    tracing::warn!(group = i, error = %e, "合并任务异常，保留 staging 分片");
                    continue;
                }
            };
            let (path, bytes, duration_sec, suspect) = match outcome {
                vigilrec_capture::MergeOutcome::Merged {
                    artifact,
                    bytes,
                    duration_sec,
                    suspect,
                    ..
                } => (artifact, bytes, duration_sec, suspect),
                vigilrec_capture::MergeOutcome::Single { artifact, bytes } => {
                    let secs = slice.iter().map(|p| p.duration_sec.max(0.0)).sum();
                    (artifact, bytes, secs, false)
                }
                vigilrec_capture::MergeOutcome::Nothing => continue,
            };
            let source_sessions: Vec<u64> = slice.iter().map(|p| p.session_id).collect();
            // 容器按成品真实后缀记（单片 ffmpeg 不可用时可能保留原始 TS）。
            let container = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("mp4")
                .to_string();
            let created_at = Self::ts_ms();
            let ready = ArtifactReady {
                artifact_id: artifact_id(created_at),
                room_id: room_id.to_string(),
                path: path.clone(),
                container: container.clone(),
                duration_sec,
                bytes,
                started_at: slice.first().map(|p| p.started_ms).unwrap_or(created_at),
                ended_at: slice.last().map(|p| p.end_ms()).unwrap_or(created_at),
                parts: slice
                    .iter()
                    .map(|p| PartRef {
                        run_id: 0,
                        part_no: p.part_no,
                        media_path: p.media.clone(),
                        index_path: p.index.clone(),
                        started_ms: p.started_ms,
                        container: container.clone(),
                    })
                    .collect(),
                meta: std::collections::BTreeMap::from([
                    ("host".to_string(), host.to_string()),
                    ("suspect".to_string(), suspect.to_string()),
                ]),
            };
            let artifact = artifact_record_from_ready(
                &ready,
                slice.last().map(|p| p.session_id).unwrap_or(0),
                source_sessions.clone(),
                suspect,
            );
            if let Err(e) = self.repo.commit_artifact(&artifact, &source_sessions) {
                // 成品已落盘，只是台账写失败：告警后继续，不回滚已产出的文件。
                self.record_layer_failure("artifact_commit_failed", &e.to_string());
                self.alert(
                    AlertKind::PermanentError,
                    room_id,
                    &format!("{host} 合并成品入库失败：{e}"),
                )
                .await;
                tracing::warn!(error = %e, artifact = %artifact.path, "合并成品入库失败");
                continue;
            }
            produced += 1;
            if slice.len() > 1 {
                self.push_event(
                    EventLevel::Info,
                    NotifyCategory::Storage,
                    "artifact.merged",
                    room_id,
                );
            }
            self.push_event(
                EventLevel::Info,
                NotifyCategory::Storage,
                "artifact.created",
                room_id,
            );
            // 后处理逐组触发，不阻塞录制收尾。
            let post_ready = ready;
            if let Some(engine) = self.arc() {
                tokio::spawn(async move {
                    let _ = engine.run_post(&post_ready, false).await;
                });
            }
        }

        // 本 run 全部分组都已消费才允许收空目录；录制中的滚动合并（sealed_only）
        // 一律不删目录（老大要求：录制中不删文件夹），失败组也保留 staging。
        if failed == 0 && !sealed_only && cfg.output.archive_merge_delete_parts {
            let _ = prune_empty_dirs(&paths.dir, layout.staging());
        }
        produced
    }

    /// 跑后处理流水线（同步实现，放 `spawn_blocking`）。
    ///
    /// 只消费 [`ArtifactReady`] 事件：房间配置按 `room_id` 现查，查不到时用
    /// 最小占位配置（历史产物仍可人工重跑）。返回 [`PostOutcome`]，调用方
    /// 据此决定任务表状态。
    async fn run_post(&self, ready: &ArtifactReady, manual: bool) -> PostOutcome {
        let cfg = self.store.load_full();
        let service = self.post.clone();
        let path = ready.path.clone();
        let room =
            self.room_cfg(&cfg, &ready.room_id)
                .unwrap_or_else(|| vigilrec_config::RoomConfig {
                    platform: "generic".to_string(),
                    url: String::new(),
                    name: ready.room_id.clone(),
                    enabled: Some(true),
                    important: false,
                    profile: None,
                });
        let host = ready.meta("host").unwrap_or(room.name.as_str()).to_string();
        // P-9：从房间 profile 的 nsfw_guard 构造打码策略，域类型决定 meta.nsfw 标记。
        let profile_id = room
            .profile
            .as_deref()
            .unwrap_or(vigilrec_config::DEFAULT_PROFILE_ID);
        // 站点类型按**平台**取：抖音是常规域、Stripchat 是成人域，同一个
        // 通用 `kind` 不可能同时正确。`kind_for` 优先平台覆盖，否则回通用。
        let profile = cfg.resolve_room_profile(&room);
        let nsfw_domain = profile.kind_for(&room.platform).is_nsfw();
        // `nsfw_guard` 里三个 Option 字段的 `None` 语义是「没配，按域默认」，
        // 而域默认取决于**这个平台**的类型，所以先把 None 按 `nsfw_domain`
        // 填实再交给 `GuardPolicy::from_config`。直接传原始配置会让
        // `from_config` 的 `unwrap_or(true)` 把所有平台都按成人域处理。
        let mut guard_cfg = cfg
            .profiles
            .get(profile_id)
            .map(|p| p.nsfw_guard.clone())
            .unwrap_or_default();
        guard_cfg.blur_thumbnails = Some(guard_cfg.blur_thumbnails.unwrap_or(nsfw_domain));
        guard_cfg.require_confirm = Some(guard_cfg.require_confirm.unwrap_or(nsfw_domain));
        let guard = GuardPolicy::from_config(&guard_cfg);
        let req = RunRequest::new(path.clone())
            .with_recording(vigilrec_post::RecordingContext {
                video_path: path.to_string_lossy().to_string(),
                started_at: Self::ts_ms(),
                username: host.clone(),
            })
            .with_room_name(room.name.clone())
            .with_platform(room.platform.clone())
            .with_duration(ready.duration_sec)
            .with_guard(guard)
            .nsfw_domain(nsfw_domain);
        let req = RunRequest { manual, ..req };
        if crate::pipeline::enabled_count(&cfg) == 0 {
            // 默认配置里 `pipeline.stages` 全是 `enabled: false`，翻译出空
            // 流水线。`PostService::run` 对空流水线返 `Failed{reason:"流水线为空"}`，
            // 若在这里按失败处理，**每次录制结束都会发一条 PermanentError**，
            // 而「用户没开后处理」是最常见的正常状态。所以空流水线直接返回：
            // 不记指标、不告警，只留一条 debug。
            tracing::debug!(path = %path.display(), "未启用任何后处理节点，跳过");
            return PostOutcome::skipped(&ready.artifact_id);
        }
        let pipeline = crate::pipeline::from_config(&cfg);
        let lookup = crate::pipeline::lookup();
        let outcome = tokio::task::spawn_blocking(move || {
            let loader = || pipeline.clone();
            service.run(&req, &loader, &lookup)
        })
        .await;
        let result = match outcome {
            Ok(RunOutcome::Completed { .. }) | Ok(RunOutcome::Removed { .. }) => {
                PostOutcome::completed(&ready.artifact_id)
            }
            Ok(RunOutcome::Failed { reason, .. }) => {
                PostOutcome::failed(&ready.artifact_id, reason)
            }
            Ok(RunOutcome::Cancelled { .. }) => {
                PostOutcome::failed(&ready.artifact_id, "后处理已取消")
            }
            Ok(RunOutcome::Skipped { reason }) => PostOutcome {
                artifact_id: ready.artifact_id.clone(),
                status: PostStatus::Skipped,
                error: Some(format!("未抢到 claim：{reason}")),
            },
            Err(e) => PostOutcome::failed(&ready.artifact_id, format!("后处理任务异常：{e}")),
        };
        let ok = result.status == PostStatus::Completed;
        self.metrics.record_post(ok);
        if !result.is_ok() {
            let detail = result.error.as_deref().unwrap_or("未知原因");
            self.record_layer_failure("post_failed", detail);
            self.alert(
                AlertKind::PermanentError,
                &ready.room_id,
                &format!("{host} 后处理未完成：{detail}"),
            )
            .await;
        }
        result
    }
}

/// 落盘大小：文件取 len，目录递归求和（WebRTC 产物是目录下的多个文件）。
fn media_bytes(p: &Path) -> u64 {
    match std::fs::metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .map(|e| media_bytes(&e.path()))
                    .sum()
            })
            .unwrap_or(0),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// 从台账记录重建 [`ArtifactReady`]（启动补做 / 人工重跑用）。
fn artifact_ready_from_record(rec: &vigilrec_state::ArtifactRecord, host: &str) -> ArtifactReady {
    let started_at = rec
        .created_at
        .saturating_sub(i64::try_from(rec.duration_ms).unwrap_or(0));
    ArtifactReady {
        artifact_id: rec.id.clone(),
        room_id: rec.room_id.clone(),
        path: PathBuf::from(&rec.path),
        container: rec.container.clone(),
        duration_sec: rec.duration_ms as f64 / 1000.0,
        bytes: rec.size_bytes,
        started_at,
        ended_at: rec.created_at,
        parts: Vec::new(),
        meta: std::collections::BTreeMap::from([("host".to_string(), host.to_string())]),
    }
}

/// 从事件派生台账记录：字段只在一处映射，避免「事件口径」与「库口径」漂移。
fn artifact_record_from_ready(
    ready: &ArtifactReady,
    session_id: u64,
    source_sessions: Vec<u64>,
    suspect: bool,
) -> vigilrec_state::ArtifactRecord {
    vigilrec_state::ArtifactRecord {
        id: ready.artifact_id.clone(),
        session_id,
        room_id: ready.room_id.clone(),
        path: ready.path.to_string_lossy().to_string(),
        size_bytes: ready.bytes,
        duration_ms: (ready.duration_sec.max(0.0) * 1000.0) as u64,
        container: ready.container.clone(),
        verified: true,
        suspect,
        created_at: ready.ended_at,
        post_tasks: Vec::new(),
        source_sessions,
    }
}

/// 会话记录 → 事件里的分片引用。
fn session_part_ref(rec: &vigilrec_state::models::SessionRecord) -> PartRef {
    PartRef {
        run_id: rec.run_id,
        part_no: rec.part_no,
        media_path: PathBuf::from(&rec.media_path),
        index_path: PathBuf::from(&rec.index_path),
        started_ms: rec.started_at,
        container: rec.protocol.clone(),
    }
}

/// 录制进度采样任务：每秒把写盘账本写进运行态。
///
/// 与参考实现 `recorder {bytes, segments, gaps, duration}` 同口径。写线程是唯一
/// 知道「已写多少字节/多少片」的地方，但 `SessionWriter` 已被 `SessionRunner`
/// 独占，所以这里用 `Arc<ProgressCounters>` 句柄做旁路快照；FLV/直链这类没有
/// 分片账本的路径传 `None`，退化成「文件大小 + 墙上时钟」。
/// 进度采样要看的「当前媒体」。
///
/// - `Fixed`：一个固定文件/目录（HLS 当前 part、FLV 入口、Direct 文件）。
/// - `Current`：随分片轮转更新的当前片路径。用于 WebRTC 这类没有写线程账本、
///   且封口片会被合并转移走的会话——只量当前片，避免把已转移的片重复计入。
enum ProgressMedia {
    Fixed(PathBuf),
    Current(Arc<std::sync::Mutex<PathBuf>>),
}

fn spawn_recorder_progress(
    engine: Arc<Engine>,
    room_id: String,
    media: ProgressMedia,
    started_ms: i64,
    session_id: u64,
    progress: Option<vigilrec_capture::flv_driver::ProgressSlot>,
    finished_bytes: Option<Arc<std::sync::atomic::AtomicU64>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if engine.runtime.get(&room_id).state != "Recording" {
                break;
            }
            let (mut bytes, mut segments, mut gaps) = (0u64, 0u64, 0u64);
            let mut have_counter = false;
            if let Some(slot) = &progress {
                if let Some(p) = slot.lock().ok().and_then(|g| g.clone()) {
                    let s = p.snapshot();
                    bytes = s.bytes;
                    segments = s.fragments;
                    gaps = s.gaps;
                    have_counter = true;
                }
            }
            // FLV 每次轮转都会换写线程账本；把已封口分片的字节累加进来，
            // 否则「正在录制」每到接缝就掉回 0。
            if let Some(base) = &finished_bytes {
                bytes = base
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .saturating_add(bytes);
            }
            if !have_counter {
                // 没有写线程账本（WebRTC/Direct 等）时直接看落盘大小：
                // 文件取 len，目录递归求和。WebRTC 用 `Current` 只量当前片，
                // 已封口片由 `finished_bytes` 累加，不会被「转移走」清零。
                let p = match &media {
                    ProgressMedia::Fixed(p) => Some(p.clone()),
                    ProgressMedia::Current(m) => m.lock().ok().map(|g| g.clone()),
                };
                if let Some(p) = p {
                    bytes = bytes.saturating_add(
                        tokio::task::spawn_blocking(move || media_bytes(&p))
                            .await
                            .unwrap_or(0),
                    );
                }
            }
            // 「已录制」一律按 run 墙钟：FLV 的 tag 时间是绝对流时间，
            // 写线程的 duration 会累加成天文数字；HLS 的时长也会在重连后跳变。
            let duration_ms =
                u64::try_from(Engine::ts_ms().saturating_sub(started_ms)).unwrap_or(0);
            engine.runtime.update(&room_id, |v: &mut RoomRuntimeView| {
                v.recorder = Some(RecorderProgressView {
                    session_id,
                    bytes,
                    segments,
                    gaps,
                    duration_ms,
                });
            });
        }
    })
}

/// 一次录制的成果。
struct Recorded {
    session_id: u64,
    bytes: u64,
    fragments: u64,
    /// part0 的**最终**媒体路径。开启合并时入口即 `-P01`；关闭合并且未切分时
    /// 就是入口 `paths.media`。`finalize_and_post` 必须用它而不是入口的旧名。
    final_media: std::path::PathBuf,
}

#[async_trait]
impl RoomControl for Engine {
    async fn start(&self, room_id: &str) -> Result<(), ApiError> {
        // `start_room` 需要 `Arc<Self>`（后台任务要持有引擎），而 trait 只给 `&self`。
        // 用 `Arc::increment_strong_count` 这类手法拿 Arc 是不安全的（`forbid(unsafe_code)`），
        // 所以引擎在装配时就把自己登记进一个弱引用槽，这里取出升级。
        let arc = self
            .arc()
            .ok_or_else(|| ApiError::unavailable("录制引擎"))?;
        arc.start_room(room_id, true).await
    }

    async fn stop(&self, room_id: &str) -> Result<(), ApiError> {
        // 停止录制 = 解除武装，但保持 enabled（继续探测在线状态，不退出监控）。
        // 与参考实现一致：即便此刻没在录，stop 也返回成功并解除武装。
        self.set_armed(room_id, false);
        if let Some(h) = self.jobs.lock().remove(room_id) {
            h.cancel.cancel();
            self.push_event(
                EventLevel::Info,
                NotifyCategory::Recording,
                "room.stopping",
                room_id,
            );
        }
        Ok(())
    }

    async fn probe(&self, room_id: &str) -> Result<ProbeResult, ApiError> {
        self.probe_room(room_id).await
    }

    async fn probe_lite(&self, room_id: &str) -> Result<ProbeResult, ApiError> {
        self.probe_room_lite(room_id).await
    }

    async fn test_platform(&self, platform: &str, url: &str) -> Result<ProbeResult, ApiError> {
        self.test_platform_url(platform, url).await
    }

    async fn agora_sign_test(
        &self,
        channel: &str,
        uid: &str,
    ) -> Result<AgoraSignTestResult, ApiError> {
        // 空频道 = 用半糖在线列表第一个房间的真实频道。走完整适配器链路
        // （列表 → 详情 → real_room_id → kiwi 签发），比固定假频道更能验证实现。
        if channel.trim().is_empty() {
            return self.agora_sign_test_first_room().await;
        }
        let cfg = self.store.load_full();
        let identity_file = cfg.agora.identity_file.trim().to_string();
        if identity_file.is_empty() {
            return Err(ApiError::bad_request(
                "agora.identity_missing",
                "未配置 agora.identity_file，无法签发半糖 token",
            ));
        }
        let timeout =
            Duration::from_secs(u64::try_from(cfg.agora.sign_timeout.max(1)).unwrap_or(15));
        let ch = channel.to_string();
        let sign_uid = uid.trim().to_string();
        // kiwi 签名是同步阻塞的网络往返（8003 UDP + 9875 KCP），必须丢到阻塞池，
        // 否则会卡住整个 tokio worker，把面板与录制一起拖死。
        let started = Instant::now();
        let cred = tokio::task::spawn_blocking(move || {
            vigilrec_sources::kiwi::sign_cached(&identity_file, timeout, &ch, &sign_uid)
        })
        .await
        .map_err(|e| ApiError::unavailable(format!("签名任务失败：{e}")))?
        .map_err(|e| ApiError::bad_request("agora.sign_failed", format!("半糖签名失败：{e}")))?;
        Ok(AgoraSignTestResult {
            channel: cred.channel,
            uid: cred.uid,
            app_id: cred.app_id,
            token_prefix: cred.token.chars().take(8).collect(),
            token_len: cred.token.len(),
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }

    fn mouflon_keys(&self) -> Result<Vec<vigilrec_media::MouflonEntry>, ApiError> {
        Ok(self.mouflon.read().entries())
    }

    fn mouflon_insert(
        &self,
        pkey: &str,
        pdkey: Option<&str>,
        keystream: Option<&str>,
    ) -> Result<(), ApiError> {
        let mut keys = self.mouflon.write();
        // `pdkey` 与 `keystream` 都写（而不是只写 keystream）：keystream 优先级
        // 更高，但 pdkey 是它的来源——只留 keystream 的话，下次平台换回
        // `sha256(pdkey)` 加密方式就再也解不开了。
        if let Some(pd) = pdkey {
            keys.insert_pdkey(pkey, pd);
        }
        if let Some(hex) = keystream {
            keys.insert_keystream_hex(pkey, hex)
                .map_err(|e| ApiError::bad_request("mouflon.bad_keystream", e))?;
        }
        Ok(())
    }

    fn mouflon_remove(&self, pkey: &str) -> Result<bool, ApiError> {
        Ok(self.mouflon.write().remove(pkey))
    }

    async fn mouflon_sync(&self) -> Result<usize, ApiError> {
        self.sync_mouflon_keys()
            .await
            .map_err(|e| ApiError::bad_request("mouflon.sync_failed", e))
    }

    async fn baoyu_platforms(
        &self,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuSubPlatform>, ApiError> {
        let ctx = self.platform_ctx("baoyu")?;
        vigilrec_sources::adapters::baoyu::Baoyu::sub_platforms(&ctx)
            .await
            .map_err(|e| ApiError::bad_request("baoyu.list_failed", format!("拉取子平台失败：{e}")))
    }

    async fn baoyu_rooms(
        &self,
        plat_id: i64,
        keyword: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuRoom>, ApiError> {
        let ctx = self.platform_ctx("baoyu")?;
        vigilrec_sources::adapters::baoyu::Baoyu::sub_rooms(&ctx, plat_id, keyword)
            .await
            .map_err(|e| ApiError::bad_request("baoyu.rooms_failed", format!("拉取房间失败：{e}")))
    }

    async fn baoyu_login(&self) -> Result<bool, ApiError> {
        let ctx = self.platform_ctx("baoyu")?;
        vigilrec_sources::adapters::baoyu::Baoyu::login_now(&ctx)
            .await
            .map_err(|e| ApiError::bad_request("baoyu.login_failed", format!("登录失败：{e}")))
    }

    async fn baoyu_guest_login(&self) -> Result<bool, ApiError> {
        let ctx = self.platform_ctx("baoyu")?;
        vigilrec_sources::adapters::baoyu::Baoyu::guest_login_now(&ctx)
            .await
            .map_err(|e| {
                ApiError::bad_request("baoyu.guest_login_failed", format!("游客登录失败：{e}"))
            })
    }

    async fn baoyu_token_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::baoyu::TokenState, ApiError> {
        let ctx = self.platform_ctx("baoyu")?;
        vigilrec_sources::adapters::baoyu::Baoyu::token_state(&ctx)
            .await
            .map_err(|e| ApiError::bad_request("baoyu.state_failed", format!("读登录态失败：{e}")))
    }

    async fn bigo_rooms(
        &self,
        tab: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::bigo::BigoRoom>, ApiError> {
        let ctx = self.platform_ctx("bigo")?;
        vigilrec_sources::adapters::bigo::Bigo::list_rooms(&ctx, tab)
            .await
            .map_err(|e| ApiError::bad_request("bigo.rooms_failed", format!("拉取房间失败：{e}")))
    }

    async fn stripchat_rooms(
        &self,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<
        (
            Vec<vigilrec_sources::adapters::stripchat::StripchatRoom>,
            u64,
        ),
        ApiError,
    > {
        let ctx = self.platform_ctx("stripchat")?;
        vigilrec_sources::adapters::stripchat::Stripchat::list_rooms(&ctx, tab, limit, offset)
            .await
            .map_err(|e| {
                ApiError::bad_request("stripchat.rooms_failed", format!("拉取房间失败：{e}"))
            })
    }

    async fn fc2_rooms(
        &self,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<vigilrec_sources::adapters::fc2::Fc2Room>, u64), ApiError> {
        let ctx = self.platform_ctx("fc2")?;
        vigilrec_sources::adapters::fc2::Fc2::list_rooms(&ctx, tab, limit, offset)
            .await
            .map_err(|e| ApiError::bad_request("fc2.rooms_failed", format!("拉取房间失败：{e}")))
    }
}

impl Engine {
    /// 半糖签名自检（真实房间版）：取在线列表第一个房间，解析真实频道后签发。
    ///
    /// 直接复用适配器 `probe` + `resolve`，不在这里重写「详情 → real_room_id」
    /// 与凭据优先级——否则自检通过而正式录制走另一条路径，等于没测。
    async fn agora_sign_test_first_room(&self) -> Result<AgoraSignTestResult, ApiError> {
        const PLAT_BANTANG: i64 = 449;
        let cfg = self.store.load_full();
        let ctx = self.platform_ctx("baoyu")?;
        let rooms = vigilrec_sources::adapters::baoyu::Baoyu::sub_rooms(&ctx, PLAT_BANTANG, "")
            .await
            .map_err(|e| ApiError::unavailable(format!("拉取半糖在线列表失败：{e}")))?;
        let room = rooms
            .iter()
            .find(|r| r.online)
            .or_else(|| rooms.first())
            .ok_or_else(|| ApiError::bad_request("baoyu.no_rooms", "半糖在线列表为空"))?;
        let url = format!("baoyu://{PLAT_BANTANG}/{}", room.room_id);
        let adapter = self.adapters.for_platform("baoyu").ok_or_else(|| {
            ApiError::bad_request(
                "unknown_platform",
                format!(
                    "未知平台：baoyu（可用：{}）",
                    self.adapters.names().join("/")
                ),
            )
        })?;
        let room_cfg = vigilrec_config::RoomConfig {
            platform: "baoyu".to_string(),
            url,
            name: room.name.clone(),
            enabled: Some(true),
            important: false,
            profile: None,
        };
        let client = self.client_for(&room_cfg, &cfg);
        let profile = self.profile_for(&room_cfg, &cfg);
        let actx = self.adapter_ctx(&cfg, &room_cfg, &profile, client);
        let roomref = RoomRef {
            platform: &room_cfg.platform,
            url: &room_cfg.url,
            name: &room_cfg.name,
        };
        let started = Instant::now();
        let probe = adapter
            .probe(&actx, &roomref)
            .await
            .map_err(|e| ApiError::bad_request("probe_failed", format!("探测失败：{e}")))?;
        if !probe.live {
            return Err(ApiError::bad_request(
                "baoyu.room_offline",
                format!("半糖房间 {} 未开播", room.room_id),
            ));
        }
        let plan = adapter.resolve(&actx, &probe).await.map_err(|e| {
            ApiError::bad_request("agora.sign_failed", format!("半糖签名失败：{e}"))
        })?;
        let StreamPlan::WebRtc(w) = plan else {
            return Err(ApiError::bad_request(
                "agora.not_webrtc",
                "半糖房间返回的不是 WebRTC 流",
            ));
        };
        Ok(AgoraSignTestResult {
            channel: w.channel,
            uid: w.uid.to_string(),
            app_id: w.app_id,
            token_prefix: w.token.chars().take(8).collect(),
            token_len: w.token.len(),
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

#[async_trait]
impl PostControl for Engine {
    async fn run_artifact(&self, artifact_id: &str) -> Result<(), ApiError> {
        let artifact = self
            .repo
            .get_artifact(artifact_id)
            .map_err(|e| ApiError::internal(format!("读产物失败：{e}")))?
            .ok_or_else(|| ApiError::not_found(format!("产物不存在：{artifact_id}")))?;
        let cfg = self.store.load_full();
        let room = cfg
            .rooms
            .iter()
            .find(|r| room_id_for(&r.url) == artifact.room_id)
            .cloned()
            .unwrap_or_else(|| vigilrec_config::RoomConfig {
                platform: "generic".to_string(),
                url: String::new(),
                name: artifact.room_id.clone(),
                enabled: Some(true),
                important: false,
                profile: None,
            });
        let ready = artifact_ready_from_record(&artifact, &room.name);
        // `run_post` 要 `&self`，而 `tokio::spawn` 要求 `'static`：先把自己
        // 升级成 `Arc` 再搬进任务。拿不到（引擎已析构）就当调用失败。
        let engine = self
            .arc()
            .ok_or_else(|| ApiError::unavailable("后处理服务"))?;
        tokio::spawn(async move {
            let _ = engine.run_post(&ready, true).await;
        });
        Ok(())
    }

    /// P-7：HTTP DELETE 经此接缝进入 PostService → PostQueue 四权守卫。
    /// `delete_recording` 内含 cancel + 轮询等待，是阻塞操作，放到 blocking 线程。
    async fn delete_artifact(&self, path: &Path) -> Result<(), ApiError> {
        let post = self.post.clone();
        let target = path.to_path_buf();
        let _outcome = tokio::task::spawn_blocking(move || post.delete_recording(&target))
            .await
            .map_err(|e| ApiError::internal(format!("删除任务执行失败：{e}")))?
            .map_err(|e| {
                let msg = e.to_string();
                match e {
                    vigilrec_post::DeleteError::FileLocked => {
                        ApiError::conflict("artifact.recording", msg)
                    }
                    vigilrec_post::DeleteError::Busy(_) => ApiError::conflict("artifact.busy", msg),
                    vigilrec_post::DeleteError::Io { .. } => ApiError::internal(msg),
                }
            })?;
        // Deleted / AlreadyDeleted 都算成功，handler 随后删 repo 记录。
        Ok(())
    }
}

/// 启动收尾用的空清单源：收尾路径只构造 runner 恢复断点，不跑 `run()`。
struct FinalizeSource;

#[async_trait]
impl vigilrec_capture::PlaylistSource for FinalizeSource {
    async fn fetch(
        &self,
    ) -> Result<vigilrec_capture::FetchedPlaylist, vigilrec_media::IngestError> {
        Err(vigilrec_media::IngestError::Ended)
    }
}

/// 启动收尾用的空分片器：与 `FinalizeSource` 配套，`fetch` 永不调用。
struct FinalizeFetcher;

#[async_trait]
impl vigilrec_capture::SegmentFetcher for FinalizeFetcher {
    async fn fetch(
        &self,
        _job: &vigilrec_capture::DownloadJob,
        _limiter: &vigilrec_capture::DownloadRateLimiter,
        _cancel: &vigilrec_capture::CancelFlag,
    ) -> vigilrec_capture::SegmentOutcome {
        vigilrec_capture::SegmentOutcome::Cancelled
    }
}

/// 一次录制会话的标识信息（收尾/后处理要用，单独打包免得参数表越拉越长）。
struct SessionRef<'a> {
    cfg: &'a Arc<Config>,
    room: &'a vigilrec_config::RoomConfig,
    host: &'a str,
    room_id: &'a str,
    started_ms: i64,
    /// 录制计划声明的协议；归档前是否走零转码合并由它决定。
    protocol: &'a str,
}

/// 归档成功后清源 + 收空目录（核对表 C-17 / §4.4）。
///
/// `keep_source=true` 时源文件必须原样保留：既不删媒体/索引，也不收目录。
/// 否则先 `remove_session` 删本会话媒体与残留 `.idx`（索引若已 rename 到归档侧
/// 则按 NotFound 容忍），再 `prune_empty_dirs` 自 `<platform>/<host>/<日期>` 向上
/// 收空目录，到 staging 根为止（不含根）。清理失败只告警——产物已落盘，残缺的
/// 清理不该让整次收尾回滚。
fn cleanup_staging_after_archive(
    layout: &Layout,
    paths: &vigilrec_state::SessionPaths,
    keep_source: bool,
    run_media: &[PathBuf],
) {
    if keep_source {
        return;
    }
    // 覆盖所有 part：优先用本次 run 的台账路径（每个 part 的名字时间戳各不相同），
    // 台账缺失时才退回「同基名扫目录」的老口径。逐个删（`remove_session` 容忍缺失）。
    for media in run_media {
        let index = media.with_extension("idx");
        if let Err(e) = remove_session(media, &index) {
            tracing::warn!(
                error = %e,
                media = %media.display(),
                "归档后清源失败（产物已落盘，仅残留 staging 源文件）"
            );
        }
    }
    // part0 自身的索引（`paths.index`）若未被上面覆盖（stem 一致时已删），再补删一次。
    let _ = remove_session(&paths.media, &paths.index);
    match prune_empty_dirs(&paths.dir, layout.staging()) {
        Ok(removed) if removed > 0 => {
            tracing::debug!(removed, "已收掉 staging 空目录");
        }
        Err(e) => {
            tracing::warn!(error = %e, "收 staging 空目录失败（产物已落盘）");
        }
        Ok(_) => {}
    }
}

/// 收尾是否走「按组合同归档」。
///
/// 所有录制流程统一走这条路径：HLS/DASH 顺序追加、FLV/RTMP 轮转、Agora 收尾
/// 分段，产物都是「同 run 的多个 part」。单片时合并器会直接搬运/换封装，
/// 多片时按组产出成品。协议名参数仅为兼容调用点保留，落盘层不做协议分支。
fn finalize_merge_enabled(_protocol: &str) -> bool {
    true
}

/// 收集本次 run 落在 staging 的全部 part 媒体文件（按 part 号升序）。
///
/// 开启合并时 part0 本身即 `<stem_base>-P01`，关闭合并且未切分时是无后缀单片；
/// 这里从 `part0_media` 反推目录、stem 基名与扩展名，扫描同目录的 `-P<nn>` 兄弟文件，
/// 一并按 part 号升序拼成合并输入（时间轴连续，可直接 `-c copy` 直拼，见 §18-3）。
///
/// 只认 part0 存在时才有意义——part0 不存在时直接返回空，交给上层按「无产物」处理。
fn collect_run_parts(part0_media: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if !part0_media.is_file() {
        return out;
    }
    let dir = match part0_media.parent() {
        Some(d) => d.to_path_buf(),
        None => return vec![part0_media.to_path_buf()],
    };
    let ext = part0_media
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("mp4")
        .to_string();
    // part0 若是切分后改名的 `-P01`，先剥掉 `-P<nn>` 后缀拿到真正的 stem 基名；
    // 未切分时 part0 无后缀，基名就是文件主名本身。
    let raw_base = match part0_media.file_stem().and_then(|s| s.to_str()) {
        Some(b) => b.to_string(),
        None => return vec![part0_media.to_path_buf()],
    };
    let base = strip_part_suffix(&raw_base).to_string();
    out.push(part0_media.to_path_buf());
    // 扫描 `<base>-P<nn>.<ext>` 兄弟文件（含 part0 自身的 `-P01` 名，去重靠 set 见下）。
    let mut parts: Vec<(u32, std::path::PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|s| s.to_str()) != Some(ext.as_str()) {
                continue;
            }
            let stem = match path.file_stem().and_then(|s| s.to_str()) {
                Some(s) => s,
                None => continue,
            };
            // 形如 `<base>-P<digits>`：前缀必须精确等于 base，避免误收同名房间的别的 part。
            let rest = match stem.strip_prefix(&base).and_then(|r| r.strip_prefix("-P")) {
                Some(r) => r,
                None => continue,
            };
            if let Ok(n) = rest.parse::<u32>() {
                parts.push((n, path));
            }
        }
    }
    parts.sort_by_key(|(n, _)| *n);
    // 去重：part0 若本身就是 `-P01`，它已出现在 scanned parts 里，不要重复 push。
    let mut seen = std::collections::HashSet::new();
    seen.insert(part0_media.to_path_buf());
    for (_, p) in parts {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    }
    out
}

/// 剥掉文件名里**尾部**的 `-P<digits>` 分片后缀，返回真正的 stem 基名。
///
/// 用于 `collect_run_parts` 从改名后的 part0（`...-P01`）反推合并基名。
fn strip_part_suffix(stem: &str) -> &str {
    if let Some(idx) = stem.rfind("-P") {
        let suffix = &stem[idx + 2..];
        if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
            return &stem[..idx];
        }
    }
    stem
}

/// 从 `<stem>-P<nn>.<ext>` 文件名解析**内部** part 号（0 起）。
///
/// 文件名里的显示号从 1 起（`-P01` 即 part0），台账缺失时按 `n - 1` 兜底。
fn parse_part_no(media: &Path) -> Option<u32> {
    let stem = media.file_stem()?.to_str()?;
    let (_, suffix) = stem.rsplit_once("-P")?;
    suffix.parse::<u32>().ok().map(|n| n.saturating_sub(1))
}

/// 某平台某腿该用哪个出口。
#[derive(Debug, Clone, PartialEq, Eq)]
enum LegChoice {
    /// 没有域级覆盖 → 用全局单例腿。
    Global,
    /// 有域级覆盖 → 用这个 URL 现建客户端。
    Domain(String),
}

/// 决定某平台某腿走全局还是域级。
///
/// 判据是 `overrides_leg` 而不是「URL 是否等于全局」：把平台腿显式覆盖成与
/// 全局相同的 URL 时也该走域级客户端——那是「把这条腿钉在本域」的语义，
/// 将来全局腿热更新时它不该跟着变。
fn choose_leg(
    profile: &ResolvedProfile,
    platform: &str,
    leg: vigilrec_config::ProfileLeg,
) -> LegChoice {
    if profile.overrides_leg(platform, leg) {
        LegChoice::Domain(profile.proxy_for(platform, leg))
    } else {
        LegChoice::Global
    }
}

/// 取流计划声明的出口腿（06§3 `plan.proxy`）。
///
/// `Direct` 返回 `None`（不是第四腿，而是「不走代理」）。
fn plan_leg(plan: &StreamPlan) -> Option<vigilrec_config::ProfileLeg> {
    let leg = match plan {
        StreamPlan::Hls(p) => p.proxy,
        StreamPlan::Dash(p) => p.proxy,
        StreamPlan::Flv(p) => p.proxy,
        StreamPlan::Direct(p) => p.proxy,
        StreamPlan::WebRtc(p) => p.proxy,
        StreamPlan::Rtmp(p) => p.proxy,
        // 原生媒体 BIGO 同样按源 IP 限地域，实际走 api 腿代理（见 NativePlan.proxy）。
        StreamPlan::Native(p) => p.proxy,
    };
    profile_leg_of(leg)
}

/// `config::ProfileLeg` → `net::ProxyLeg`（两 crate 各有一份同名枚举，这里唯一转换）。
fn proxy_leg_of(leg: vigilrec_config::ProfileLeg) -> ProxyLeg {
    match leg {
        vigilrec_config::ProfileLeg::Api => ProxyLeg::Api,
        vigilrec_config::ProfileLeg::Cdn => ProxyLeg::Cdn,
        vigilrec_config::ProfileLeg::Browse => ProxyLeg::Browse,
    }
}

/// `sources::ProxyLeg` → `config::ProfileLeg`。
///
/// 适配器在计划里声明的是「这条流该走哪条腿」（06§3），域策略侧只认三腿；
/// `Direct` 不是第四腿而是「不走代理」，映射成 `None` 由调用方显式直连。
fn profile_leg_of(leg: vigilrec_sources::ProxyLeg) -> Option<vigilrec_config::ProfileLeg> {
    match leg {
        vigilrec_sources::ProxyLeg::Api => Some(vigilrec_config::ProfileLeg::Api),
        vigilrec_sources::ProxyLeg::Cdn => Some(vigilrec_config::ProfileLeg::Cdn),
        vigilrec_sources::ProxyLeg::Browse => Some(vigilrec_config::ProfileLeg::Browse),
        vigilrec_sources::ProxyLeg::Direct => None,
    }
}

/// 非空才返回 `Some`（运行态里空串会显示成一个空格）。
fn non_empty(s: &str) -> Option<String> {
    if s.trim().is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// `sources::VariantPolicy` → `media::VariantPolicy`。
///
/// 两个 crate 各有一份同名枚举（`media` 不认识 `sources`，反之亦然），
/// 这里做唯一一处转换。
fn media_variant(p: vigilrec_sources::VariantPolicy) -> vigilrec_media::m3u8::VariantPolicy {
    match p {
        vigilrec_sources::VariantPolicy::HighestBitrate => {
            vigilrec_media::m3u8::VariantPolicy::HighestBitrate
        }
        vigilrec_sources::VariantPolicy::First => vigilrec_media::m3u8::VariantPolicy::First,
        vigilrec_sources::VariantPolicy::MaxHeight(h) => {
            vigilrec_media::m3u8::VariantPolicy::MaxHeight(h)
        }
    }
}

/// `StreamPlan` → 面板要展示的标签。
fn plan_tag(plan: &StreamPlan) -> StreamPlanTag {
    match plan {
        StreamPlan::Hls(h) => StreamPlanTag {
            protocol: "hls".to_string(),
            format: "m3u8".to_string(),
            quality: match h.variant {
                vigilrec_sources::VariantPolicy::HighestBitrate => "最高码率".to_string(),
                vigilrec_sources::VariantPolicy::First => "首个变体".to_string(),
                vigilrec_sources::VariantPolicy::MaxHeight(h) => format!("≤{h}p"),
            },
        },
        StreamPlan::Dash(d) => StreamPlanTag {
            protocol: "dash".to_string(),
            format: "mpd".to_string(),
            quality: match d.variant {
                vigilrec_sources::VariantPolicy::HighestBitrate => "最高码率".to_string(),
                vigilrec_sources::VariantPolicy::First => "首个变体".to_string(),
                vigilrec_sources::VariantPolicy::MaxHeight(h) => format!("≤{h}p"),
            },
        },
        StreamPlan::Flv(_) => StreamPlanTag {
            protocol: "flv".to_string(),
            format: "flv".to_string(),
            quality: "原画".to_string(),
        },
        StreamPlan::Rtmp(_) => StreamPlanTag {
            protocol: "rtmp".to_string(),
            format: "ts".to_string(),
            quality: "原画".to_string(),
        },
        StreamPlan::Native(_) => StreamPlanTag {
            protocol: "native".to_string(),
            format: "ts".to_string(),
            quality: "原画".to_string(),
        },
        StreamPlan::Direct(d) => StreamPlanTag {
            protocol: "direct".to_string(),
            format: format!("{:?}", d.container).to_ascii_lowercase(),
            quality: "原画".to_string(),
        },
        StreamPlan::WebRtc(_) => StreamPlanTag {
            protocol: "webrtc".to_string(),
            format: "rtp".to_string(),
            quality: "原画".to_string(),
        },
    }
}

/// 直链响应状态码 → 明确错误码（对齐 girlscam `direct.rs::dial()`）。
///
/// 401/403 视为鉴权失效（→ orchestrator 暂停并提示换 Cookie）；
/// 404/410 视为资源不存在（→ upstream）；其余 4xx 视为永久错误；
/// 5xx/429 等可重试状态返回 `None`，交给分块下载器自身的重试逻辑。
fn classify_direct_status(status: u16) -> Option<(String, String)> {
    match status {
        401 | 403 => Some((
            ErrCode::AuthExpired.as_str().to_string(),
            format!("直链鉴权失败（HTTP {status}），可能 Cookie 失效"),
        )),
        404 | 410 => Some((
            "upstream".to_string(),
            format!("直链资源不存在（HTTP {status}）"),
        )),
        429 => None, // 限流：交给下载器退避重试
        s if (400..500).contains(&s) => Some((
            "download_failed".to_string(),
            format!("直链请求被拒绝（HTTP {s}）"),
        )),
        _ => None,
    }
}

/// 错误码 → 架构层 + 稳定码 + 是否可重试。
///
/// 这是「失败归口」的唯一分类表：引擎边界把 `(code, message)` 折成
/// [`LayerError`] 时只查这一张表。未知码归 `Infra` 而不是 panic——线上
/// 最怕的是「分类失败把录制进程带走」。
/// 会话「没有媒体」结束码：需要重探一次区分正常下播与真故障。
fn is_no_media_end(code: &str) -> bool {
    matches!(
        code,
        "agora.no_frame" | "agora.empty" | "stream_ended" | "offline" | "native_dead"
    )
}

fn classify_layer(code: &str) -> (Layer, &'static str, bool) {
    match code {
        // L1 接入适配：探测、解析、平台私有密钥。
        "offline" => (Layer::L1Sources, "offline", false),
        "AUTH_EXPIRED" => (Layer::L1Sources, "AUTH_EXPIRED", false),
        "rate_limited" => (Layer::L1Sources, "rate_limited", true),
        "upstream" => (Layer::L1Sources, "upstream", true),
        "unsupported" => (Layer::L1Sources, "unsupported", false),
        "network" => (Layer::L1Sources, "network", true),
        "decrypt_failed" => (Layer::L1Sources, "decrypt_failed", false),
        "probe_failed" => (Layer::L1Sources, "probe_failed", true),
        // L5 控制面：配置/调度层面根本找不到对象。
        "room_missing" | "unknown_platform" => (Layer::L5Control, "config_missing", false),
        // L2 协议取流。
        "NET_TIMEOUT" => (Layer::L2Protocol, "NET_TIMEOUT", true),
        "NET_RATE_LIMIT" => (Layer::L2Protocol, "NET_RATE_LIMIT", true),
        "NET_FORBIDDEN" => (Layer::L2Protocol, "NET_FORBIDDEN", false),
        "SEG_INVALID" => (Layer::L2Protocol, "SEG_INVALID", true),
        "CDN_DOWN" => (Layer::L2Protocol, "CDN_DOWN", true),
        "stream_ended" => (Layer::L2Protocol, "stream_ended", false),
        // 平台在播、会话却没有任何视频：这才是需要报警的「在线但取不到流」。
        "agora.no_media_live" => (Layer::L2Protocol, "no_media_live", false),
        // Agora AP/edge 选路失败：网关临时不给节点，退避重试即可恢复，
        // 不能归到 unclassified（旧行为既不退避、也每轮刷 ERROR）。
        "agora.ap_unreachable"
        | "agora.ap_empty_body"
        | "agora.ap_bad_json"
        | "agora.no_edge"
        | "agora.join_timeout" => (Layer::L2Protocol, "agora_ap", true),
        "download_failed" => (Layer::L2Protocol, "download_failed", true),
        // BIGO 原生：连续重连拿不到帧，先重探一次区分下播与真故障。
        "native_dead" => (Layer::L2Protocol, "native_dead", true),
        // 原生 TS 封装写入失败是落盘问题，不是上游。
        "native_write" => (Layer::L3aStorage, "native_write", true),
        // L3a 热落盘。
        "store_failed" => (Layer::L3aStorage, "store_failed", true),
        "io_failed" => (Layer::L3aStorage, "io_failed", true),
        "disk_low" => (Layer::L3aStorage, "disk_low", true),
        "session_failed" => (Layer::L3aStorage, "session_failed", true),
        // L3b 冷归档。
        "artifact_missing" => (Layer::L3bArchive, "artifact_missing", false),
        "artifact_rejected" => (Layer::L3bArchive, "artifact_rejected", false),
        "unplayable" => (Layer::L3bArchive, "unplayable", false),
        "merge_failed" => (Layer::L3bArchive, "merge_failed", true),
        "artifact_commit_failed" => (Layer::L3bArchive, "artifact_commit_failed", true),
        // L4 后处理。
        "post_failed" => (Layer::L4Post, "post_failed", true),
        _ => (Layer::Infra, "unclassified", false),
    }
}

/// `SourceError` → 稳定错误码（前端按码分支，不解析中文）。
fn source_error_code(e: &vigilrec_sources::SourceError) -> String {
    use vigilrec_sources::SourceError as E;
    match e {
        E::Offline => "offline",
        E::Auth(_) => ErrCode::AuthExpired.as_str(),
        E::RateLimited { .. } => "rate_limited",
        E::Upstream(_) => "upstream",
        E::Unsupported(_) => "unsupported",
        E::Network(_) => "network",
        E::Decrypt(_) => "decrypt_failed",
    }
    .to_string()
}

/// 判一个路径是不是媒体文件（后处理入队前用）。
pub fn is_media_file(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase),
        Some(ref e) if e == "mp4" || e == "flv" || e == "ts" || e == "mkv"
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod classify_direct_status_tests {
    use super::classify_direct_status;

    #[test]
    fn auth_statuses_map_to_auth_expired() {
        for s in [401u16, 403] {
            let (code, _msg) = classify_direct_status(s).unwrap();
            assert_eq!(code, "AUTH_EXPIRED", "HTTP {s} 应判为鉴权失效");
        }
    }

    #[test]
    fn gone_statuses_map_to_upstream() {
        for s in [404u16, 410] {
            let (code, _msg) = classify_direct_status(s).unwrap();
            assert_eq!(code, "upstream", "HTTP {s} 应判为资源不存在");
        }
    }

    #[test]
    fn other_4xx_is_permanent_download_failed() {
        let (code, _msg) = classify_direct_status(400).unwrap();
        assert_eq!(code, "download_failed");
    }

    #[test]
    fn retryable_and_success_statuses_return_none() {
        for s in [200u16, 204, 206, 429, 500, 502, 503] {
            assert!(
                classify_direct_status(s).is_none(),
                "HTTP {s} 不应分类，交给下载器重试"
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod classify_layer_tests {
    use super::{classify_layer, Layer};

    /// 验收口径：适配器/协议/落盘/后处理四类故障必须能定位到层。
    #[test]
    fn four_failure_classes_map_to_expected_layers() {
        for code in ["probe_failed", "network", "offline", "unsupported"] {
            assert_eq!(classify_layer(code).0, Layer::L1Sources, "{code}");
        }
        for code in ["download_failed", "NET_TIMEOUT", "SEG_INVALID", "CDN_DOWN"] {
            assert_eq!(classify_layer(code).0, Layer::L2Protocol, "{code}");
        }
        for code in ["store_failed", "io_failed", "disk_low"] {
            assert_eq!(classify_layer(code).0, Layer::L3aStorage, "{code}");
        }
        assert_eq!(classify_layer("post_failed").0, Layer::L4Post);
    }

    #[test]
    fn archive_and_control_layers_are_distinguished() {
        for code in [
            "artifact_missing",
            "artifact_rejected",
            "unplayable",
            "merge_failed",
        ] {
            assert_eq!(classify_layer(code).0, Layer::L3bArchive, "{code}");
        }
        for code in ["room_missing", "unknown_platform"] {
            assert_eq!(classify_layer(code).0, Layer::L5Control, "{code}");
        }
    }

    #[test]
    fn retryability_matches_error_semantics() {
        assert!(classify_layer("NET_TIMEOUT").2);
        assert!(!classify_layer("NET_FORBIDDEN").2);
        assert!(!classify_layer("artifact_rejected").2);
        assert!(classify_layer("merge_failed").2);
        assert!(classify_layer("post_failed").2);
    }

    /// 未知码不能 panic，归 Infra 并保留可读标识。
    #[test]
    fn unknown_code_falls_back_to_infra() {
        let (layer, code, retryable) = classify_layer("something-new");
        assert_eq!(layer, Layer::Infra);
        assert_eq!(code, "unclassified");
        assert!(!retryable);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod collect_run_parts_tests {
    use super::{collect_run_parts, strip_part_suffix};

    #[test]
    fn strip_part_suffix_removes_trailing_part_no() {
        assert_eq!(
            strip_part_suffix("alice_20260101_120000-P01"),
            "alice_20260101_120000"
        );
        assert_eq!(
            strip_part_suffix("alice_20260101_120000-P12"),
            "alice_20260101_120000"
        );
        // 无后缀原样返回。
        assert_eq!(
            strip_part_suffix("alice_20260101_120000"),
            "alice_20260101_120000"
        );
        // 非纯数字后缀不剥。
        assert_eq!(strip_part_suffix("alice-Pxy"), "alice-Pxy");
    }

    #[test]
    fn collect_run_parts_recovers_all_parts_when_part0_is_p01() {
        // 切分后 part0 被改名为 `-P01`：collect_run_parts 仍要能反推基名、
        // 收齐 `-P01/-P02/-P03` 三个分片（不重复、不乱序、不丢 part）。
        let dir = std::env::temp_dir().join(format!(
            "vigilrec_collect_run_parts_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let base = "alice_20260101_120000";
        for n in 1..=3 {
            std::fs::write(dir.join(format!("{base}-P{n:02}.mp4")), b"x").unwrap();
        }
        let part0 = dir.join(format!("{base}-P01.mp4"));
        let got = collect_run_parts(&part0);
        let names: Vec<String> = got
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                format!("{base}-P01.mp4"),
                format!("{base}-P02.mp4"),
                format!("{base}-P03.mp4"),
            ],
            "应有序且不重复：{names:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod live_state_hub_tests {
    use parking_lot::Mutex;

    use super::Engine;
    use vigilrec_capture::{RoomCache, StateHub};

    #[test]
    fn live_state_publish_bumps_generation_on_new_stream() {
        let cache = &Mutex::new(RoomCache::new());
        let hub = &Mutex::new(StateHub::new());

        assert!(Engine::publish_live_state(
            cache, hub, "r1", false, 1_000, None
        ));
        assert_eq!(hub.lock().snapshot()["r1"].generation, 1);
        assert!(!hub.lock().snapshot()["r1"].online);

        assert!(Engine::publish_live_state(
            cache,
            hub,
            "r1",
            true,
            2_000,
            Some(42)
        ));
        let live = hub.lock().snapshot()["r1"].clone();
        assert!(live.online);
        assert_eq!(live.generation, 2, "离线转开播必须换场递增世代");
        assert_eq!(live.viewers, Some(42));

        // 同一场内的探测不换世代，且订阅者能收到权威快照。
        assert!(Engine::publish_live_state(
            cache, hub, "r1", true, 3_000, None
        ));
        let (sub, first) = hub.lock().subscribe_all();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1.generation, 2);
        assert_eq!(hub.lock().drain(sub).len(), 0);
    }
}

#[cfg(test)]
mod direct_fallback_tests {
    use super::should_fall_back_to_single_connection;

    #[test]
    fn range_unavailable_falls_back() {
        assert!(should_fall_back_to_single_connection(
            "服务器不支持分块下载（无 206/Content-Range）"
        ));
        assert!(should_fall_back_to_single_connection(
            "服务器忽略了 Range 请求，无法分块下载"
        ));
    }

    #[test]
    fn real_errors_do_not_fall_back() {
        for e in [
            "服务器返回 403",
            "分块响应与原文件不一致，请重新下载",
            "拼接失败: 磁盘已满",
            "下载已取消",
        ] {
            assert!(!should_fall_back_to_single_connection(e), "不应回退: {e}");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod agora_audio_mode_tests {
    use super::agora_audio_mode;
    use vigilrec_agora::AudioMode;
    use vigilrec_config::from_str;

    #[test]
    fn production_path_defaults_to_copy_without_config() {
        // 生产路径：config 未写 agora.audio_mode（默认空串）→ Copy 零转码。
        let cfg = from_str("agora: {}\n").unwrap();
        assert_eq!(agora_audio_mode(&cfg), AudioMode::Copy);
        let cfg = from_str("agora:\n  audio_mode: ''\n").unwrap();
        assert_eq!(agora_audio_mode(&cfg), AudioMode::Copy);
        let cfg = from_str("agora:\n  audio_mode: 'garbage'\n").unwrap();
        assert_eq!(agora_audio_mode(&cfg), AudioMode::Copy);
    }

    #[test]
    fn production_path_transcodes_only_when_aac_configured() {
        let cfg = from_str("agora:\n  audio_mode: 'aac'\n").unwrap();
        assert_eq!(agora_audio_mode(&cfg), AudioMode::Aac);
        let cfg = from_str("agora:\n  audio_mode: 'copy'\n").unwrap();
        assert_eq!(agora_audio_mode(&cfg), AudioMode::Copy);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod domain_leg_tests {
    use super::*;
    use vigilrec_config::{from_str, ProfileLeg, ResolvedProfile};

    fn profile_of(yaml: &str, id: &str) -> ResolvedProfile {
        from_str(yaml).unwrap().resolve_profile(Some(id))
    }

    #[test]
    fn domain_override_takes_domain_leg() {
        let p = profile_of(
            "net:\n  proxies: {cdn: 'socks5://global-cdn:1080'}\n\
             profiles:\n  nsfw-adult:\n    kind: nsfw\n    platform_proxies:\n      stripchat:\n        cdn: 'socks5://adult:1080'\n",
            "nsfw-adult",
        );
        assert_eq!(
            choose_leg(&p, "stripchat", ProfileLeg::Cdn),
            LegChoice::Domain("socks5://adult:1080".into())
        );
        // 同平台未覆盖的腿仍走全局。
        assert_eq!(
            choose_leg(&p, "stripchat", ProfileLeg::Api),
            LegChoice::Global
        );
        // 未覆盖的平台整体走全局。
        assert_eq!(choose_leg(&p, "douyin", ProfileLeg::Cdn), LegChoice::Global);
    }

    #[test]
    fn two_domains_get_different_legs() {
        // P0-2 的核心验收：两个域对同一平台、同一腿必须解析出不同出口。
        let a = profile_of(
            "profiles:\n  nsfw-adult:\n    kind: nsfw\n    platform_proxies:\n      stripchat:\n        cdn: 'socks5://adult:1080'\n",
            "nsfw-adult",
        );
        let b = profile_of(
            "profiles:\n  fsw-main:\n    kind: fsw\n    platform_proxies:\n      stripchat:\n        cdn: 'socks5://fsw:1080'\n",
            "fsw-main",
        );
        assert_ne!(
            choose_leg(&a, "stripchat", ProfileLeg::Cdn),
            choose_leg(&b, "stripchat", ProfileLeg::Cdn)
        );
    }

    #[test]
    fn override_to_same_url_still_uses_domain_client() {
        // 显式把平台腿覆盖成与全局相同的 URL：语义是「钉死在本域」，
        // 将来全局腿热更新时不该跟着变 → 仍走域级客户端。
        let p = profile_of(
            "net:\n  proxies: {cdn: 'socks5://same:1080'}\n\
             profiles:\n  a:\n    platform_proxies:\n      stripchat:\n        cdn: 'socks5://same:1080'\n",
            "a",
        );
        assert_eq!(
            choose_leg(&p, "stripchat", ProfileLeg::Cdn),
            LegChoice::Domain("socks5://same:1080".into())
        );
    }

    #[test]
    fn plan_leg_reads_every_variant() {
        use vigilrec_sources::{
            Container, DashPlan, DirectPlan, FlvPlan, HlsPlan, StreamPlan, VariantPolicy,
            WebRtcPlan,
        };
        let hls = StreamPlan::Hls(HlsPlan {
            url: "http://x/a.m3u8".into(),
            alternates: Vec::new(),
            headers: vec![],
            proxy: vigilrec_sources::ProxyLeg::Cdn,
            mouflon: None,
            variant: VariantPolicy::First,
            key_decoder: None,
        });
        assert_eq!(plan_leg(&hls), Some(ProfileLeg::Cdn));

        let dash = StreamPlan::Dash(DashPlan {
            url: "http://x/a.mpd".into(),
            headers: vec![],
            proxy: vigilrec_sources::ProxyLeg::Api,
            variant: VariantPolicy::First,
        });
        assert_eq!(plan_leg(&dash), Some(ProfileLeg::Api));

        let flv = StreamPlan::Flv(FlvPlan {
            url: "http://x/a.flv".into(),
            headers: vec![],
            proxy: vigilrec_sources::ProxyLeg::Browse,
        });
        assert_eq!(plan_leg(&flv), Some(ProfileLeg::Browse));

        // `Direct` 不是第四腿：返回 None，调用方走显式直连客户端。
        let direct = StreamPlan::Direct(DirectPlan {
            url: "http://x/a.mp4".into(),
            headers: vec![],
            proxy: vigilrec_sources::ProxyLeg::Direct,
            container: Container::Mp4,
        });
        assert_eq!(plan_leg(&direct), None);

        let rtc = StreamPlan::WebRtc(WebRtcPlan {
            app_id: "a".into(),
            channel: "c".into(),
            token: "t".into(),
            uid: 1,
            uid_str: "1".into(),
            string_uid: false,
            proxy: vigilrec_sources::ProxyLeg::Api,
        });
        assert_eq!(plan_leg(&rtc), Some(ProfileLeg::Api));
    }

    #[test]
    fn leg_mapping_is_total() {
        assert_eq!(proxy_leg_of(ProfileLeg::Api), ProxyLeg::Api);
        assert_eq!(proxy_leg_of(ProfileLeg::Cdn), ProxyLeg::Cdn);
        assert_eq!(proxy_leg_of(ProfileLeg::Browse), ProxyLeg::Browse);
        assert_eq!(
            profile_leg_of(vigilrec_sources::ProxyLeg::Direct),
            None,
            "Direct 映射成「不走代理」而不是第四条腿"
        );
        for leg in [
            vigilrec_sources::ProxyLeg::Api,
            vigilrec_sources::ProxyLeg::Cdn,
            vigilrec_sources::ProxyLeg::Browse,
        ] {
            assert!(profile_leg_of(leg).is_some());
        }
    }
}

#[cfg(test)]
mod finalize_merge_tests {
    use super::finalize_merge_enabled;

    #[test]
    fn every_protocol_takes_finalize_merge_path() {
        for protocol in ["hls", "dash", "flv", "rtmp", "webrtc", "direct", "HLS", ""] {
            assert!(
                finalize_merge_enabled(protocol),
                "{protocol} 必须走统一分组合并归档，落盘层不做协议分支"
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod archive_cleanup_tests {
    use std::path::PathBuf;

    use super::cleanup_staging_after_archive;
    use vigilrec_config::OutputConfig;
    use vigilrec_state::{Layout, SessionPaths};

    fn fixture(root: &std::path::Path) -> (Layout, SessionPaths) {
        let staging = root.join("staging");
        let dir = staging.join("demo").join("host").join("20260101");
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("host_20260101_120000.mp4");
        let index = dir.join("host_20260101_120000.idx");
        std::fs::write(&media, b"media").unwrap();
        std::fs::write(&index, b"index").unwrap();
        let layout = Layout::new(&OutputConfig::default(), "mp4", root.to_str().unwrap())
            .with_roots(staging.to_str().unwrap(), "");
        let paths = SessionPaths {
            dir: dir.clone(),
            media,
            index,
        };
        (layout, paths)
    }

    fn temp_root(name: &str) -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join(name);
        std::fs::create_dir_all(&root).unwrap();
        (d, root)
    }

    #[test]
    fn cleanup_removes_source_and_empty_dirs_when_keep_source_false() {
        let (_guard, root) = temp_root("purge");
        let (layout, paths) = fixture(&root);
        let media = paths.media.clone();
        let index = paths.index.clone();
        let dir = paths.dir.clone();

        cleanup_staging_after_archive(&layout, &paths, false, std::slice::from_ref(&media));

        assert!(!media.exists(), "源文件必须清掉");
        assert!(!index.exists(), "残留 .idx 必须清掉");
        assert!(!dir.exists(), "会话空目录必须收掉");
        assert!(
            !dir.parent().unwrap().exists(),
            "host 级空目录也要自底向上收掉"
        );
        assert!(layout.staging().exists(), "staging 根必须保留");
    }

    #[test]
    fn cleanup_keeps_source_and_dirs_when_keep_source_true() {
        let (_guard, root) = temp_root("keep");
        let (layout, paths) = fixture(&root);
        let media = paths.media.clone();
        let index = paths.index.clone();
        let dir = paths.dir.clone();

        cleanup_staging_after_archive(&layout, &paths, true, std::slice::from_ref(&media));

        assert!(media.exists(), "keep_source=true 时源文件必须保留");
        assert!(index.exists(), "keep_source=true 时索引必须保留");
        assert!(dir.exists(), "keep_source=true 时目录必须保留");
    }
}

#[cfg(test)]
mod quota_tests {
    use super::quota_allows;
    use std::collections::BTreeMap;

    fn per(items: &[(&'static str, usize)]) -> BTreeMap<&'static str, usize> {
        items.iter().copied().collect()
    }

    #[test]
    fn new_platform_can_start_within_share() {
        let map = per(&[("a", 2), ("b", 2)]);
        assert_eq!(quota_allows(8, &map, "c"), (true, 3));
    }

    #[test]
    fn platform_below_share_can_grow() {
        let map = per(&[("a", 3), ("b", 2)]);
        assert_eq!(quota_allows(8, &map, "a"), (true, 4));
    }

    #[test]
    fn platform_over_share_cannot_borrow_while_other_has_unmet_share() {
        // a=4 已超份额 4；b=1 还差 3 个名额，a 不能再借。
        let map = per(&[("a", 4), ("b", 1)]);
        assert_eq!(quota_allows(8, &map, "a"), (false, 4));
    }

    #[test]
    fn single_platform_can_use_all_idle_slots() {
        let map = per(&[("a", 5)]);
        assert_eq!(quota_allows(8, &map, "a"), (true, 8));
    }

    #[test]
    fn idle_global_capacity_does_not_override_platform_share_for_newcomer() {
        // b 是新平台，份额 4，起一个没问题。
        let map = per(&[("a", 7)]);
        assert_eq!(quota_allows(8, &map, "b"), (true, 4));
    }

    #[test]
    fn global_cap_still_wins() {
        let map = per(&[("a", 1), ("b", 1)]);
        assert_eq!(quota_allows(2, &map, "a"), (false, 1));
    }
}

/// 平台重新解析器：把「重新探活 → resolve」包成 HLS 会话可用的
/// [`vigilrec_capture::hls::PlaylistResolver`]。
///
/// 对齐参考实现 `refresh_playlist_target` 的慢路径：先重取一次直播信息
/// （`probe`），不可播就返回 `NotRecordable`（会话正常收尾）；可播再解析出
/// 播放地址。拿到与当前相同的 URL 时由会话按「刷新失败」计数。
struct AdapterPlaylistResolver {
    adapter: Arc<dyn SourceAdapter>,
    ctx: AdapterCtx,
    platform: String,
    url: String,
    name: String,
    /// 本次录制开始时的直播房间号（BIGO `roomId`）；用于检测主播换场。
    room_id: Option<String>,
}

#[async_trait]
impl vigilrec_capture::hls::PlaylistResolver for AdapterPlaylistResolver {
    async fn re_resolve(&self) -> vigilrec_capture::PlaylistRefresh {
        let roomref = RoomRef {
            platform: &self.platform,
            url: &self.url,
            name: &self.name,
        };
        match self.adapter.probe(&self.ctx, &roomref).await {
            Ok(p) if p.live => {
                let current_room = p
                    .opaque
                    .as_ref()
                    .and_then(|d| d.0.get("room_id"))
                    .and_then(|v| v.as_str());
                if let (Some(old), Some(new)) = (self.room_id.as_deref(), current_room) {
                    if old != new {
                        return vigilrec_capture::PlaylistRefresh::RoomChanged;
                    }
                }
                match self.adapter.resolve(&self.ctx, &p).await {
                    Ok(StreamPlan::Hls(h)) => vigilrec_capture::PlaylistRefresh::Swapped(h.url),
                    Ok(other) => {
                        vigilrec_capture::PlaylistRefresh::NoUrl(other.protocol().to_string())
                    }
                    Err(e) => vigilrec_capture::PlaylistRefresh::Failed(e.to_string()),
                }
            }
            Ok(p) => {
                vigilrec_capture::PlaylistRefresh::NotRecordable(p.status.as_str().to_string())
            }
            Err(e) => vigilrec_capture::PlaylistRefresh::Failed(e.to_string()),
        }
    }
}
