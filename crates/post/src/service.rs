//! 后处理编排服务（`docs/2-分层设计/14-L5后处理层.md` §10.2，台账 P-3）。
//!
//! 把 `dag`（拓扑与增量续跑）、`queue`（三权分离）、`aimd`（并发决策）、
//! `runner`（模块进程）、`nodes`（内建节点）与 `vigilrec_state::meta`（顶层 meta）
//! 串成一条完整流水线。
//!
//! ## 编排顺序（顺序错了就是数据事故）
//!
//! ```text
//! ① try_claim（拿不到就按原因决定等/跳过）
//! ② ensure_meta + set_status(pp_waiting)
//! ③ 抢并发许可（先拿取消标志再抢，排队期间可取消）
//! ④ 锁后重读流水线（等许可期间用户可能改了配置）
//! ⑤ 读 meta → compute_dirty_nodes → build_pre_collected / build_effective_pipeline
//! ⑥ 模块存在性预检（缺失先写 pp_error 再 finish）
//! ⑦ 逐节点执行（on_node_start / on_node_done 落 meta）
//! ⑧ merge_with_prev_results → 存活路径判定
//! ⑨ 无条件 backfill 时长/分辨率 → set_pp_done
//! ```
//!
//! 关键顺序约束：
//!
//! - **③ 之前必须先拿到取消标志**：否则排队等许可期间取消不生效，用户点了取消
//!   还要等前面几个 20 分钟的转码跑完。
//! - **⑥ 必须在 ⑦ 之前**：模块缺失是配置错误，跑起来才报错会让 `pp_execution`
//!   里留下一堆半截记录。
//! - **⑧ 的存活路径判定必须在 ⑨ 之前**：`segment_merge` 可能改路径（session_dir →
//!   合并后的 mp4），也可能有模块（如 filter_short）把视频删了。路径不存在要
//!   `delete_meta`，否则 meta 指向一个永远不存在的文件，前端列表里挂着幽灵条目。
//! - **⑨ 的 backfill 无条件执行**：`segment_merge` 若因「已成功未变」被 skip，
//!   它的输出路径不会被重新算出来，时长/分辨率就永远补不上。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use vigilrec_media_ffmpeg::probe::probe_with_timeout;
use vigilrec_state::disk::now_ms;
use vigilrec_state::meta::{
    self as meta_io, extract_verified_module_outputs, MetaStatus, PpExecCode, PpExecutionEntry,
    PpNodeProgress, VideoMeta,
};

use crate::aimd::{
    judge_pressure, judge_pressure_with, next_pp_permits, PressureEma, PressureLevel,
    PressureSample, SyncSemaphore, CPU_HIGH_PP, CPU_LOW_PP,
};
use crate::constraint::audit_pipeline;
use crate::dag::{
    build_effective_pipeline, build_pre_collected, compute_dirty_nodes, group_paths_by_bundle,
    merge_with_prev_results, node_config_fingerprint, passthrough_outputs,
    ungroup_paths_from_bundle, Pipeline, PortPaths, ReadyNode, Scheduler,
};
use crate::guard::{nsfw_tag, GuardPolicy};
use crate::module::{run_builtin, ModuleInfo, PortType, RecordingContext, BUILTIN_PREFIX};
use crate::nodes::{node_infos, run_node, NodeContext, DEFAULT_FFMPEG, DEFAULT_FFPROBE};
use crate::queue::{recording_key, ClaimError, PostQueue, PpClaim};
use crate::runner::{make_cancel_flag, run_module, CancelFlag};

/// 抢 claim 时遇 `Reserved` 的最长等待（§10.2）。
pub const CLAIM_RESERVED_WAIT_MS: u64 = 5_000;
/// 抢 claim 的轮询间隔。
pub const CLAIM_POLL_MS: u64 = 20;
/// ffprobe backfill 超时。
pub const BACKFILL_PROBE_TIMEOUT_SECS: u64 = 30;
/// 单个外部模块节点的默认超时。
pub const NODE_TIMEOUT_SECS: u64 = 3_600;
/// `segment_merge` 的模块 id（存活路径判定用）。
pub const MERGE_MODULE_ID: &str = "segment_merge";
/// 节点失败后的默认重试次数（`PipelineStage.options.retry_max` 缺失时）。
pub const DEFAULT_RETRY_MAX: u32 = 0;
/// `retry_max` 上限，防止配置误写把后处理卡死。
pub const RETRY_MAX_CAP: u32 = 8;
/// 指数退避基数与封顶。
pub const RETRY_BASE_DELAY_MS: u64 = 100;
pub const RETRY_MAX_DELAY_MS: u64 = 5_000;

/// 流水线来源：等许可期间要重读，所以是个回调而不是值。
pub type PipelineLoader<'a> = &'a dyn Fn() -> Pipeline;

/// 模块查找器（`id -> ModuleInfo`，含内建节点）。
pub type ModuleLookup<'a> = &'a dyn Fn(&str) -> Option<ModuleInfo>;

/// 工具路径与录制上下文（由上层从配置与会话记录里取）。
#[derive(Clone)]
pub struct ServiceEnv {
    /// meta 根目录（`data/meta`）。
    pub meta_root: PathBuf,
    /// 模块目录（`exe_dir/modules`）。
    pub modules_dir: PathBuf,
    pub ffmpeg: String,
    pub ffprobe: String,
    /// 全局并发上限（= 逻辑核数）。
    pub max_permits: usize,
    /// 节点超时（秒）。
    pub node_timeout_secs: u64,
    /// 通知投递接缝（`18§6` 的 `notify_discord`/`notify_telegram` 用它）。
    ///
    /// `None` = 没配通知，两个通知节点退化成 `Skipped`（不算失败）。
    /// 用 `Option<Arc<dyn Notifier>>` 而不是「装配一个 `NoNotifier`」：
    /// 装配层忘了注入时应该**跳过**而不是「每次都报未配置通知」。
    pub notifier: Option<std::sync::Arc<dyn crate::notify_nodes::Notifier>>,
}

impl std::fmt::Debug for ServiceEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 刻意不打印 notifier：`dyn Notifier` 没有 Debug，且它内部持有
        // 渠道凭据，`{:?}` 落日志等于把 token 写进日志文件。
        f.debug_struct("ServiceEnv")
            .field("meta_root", &self.meta_root)
            .field("modules_dir", &self.modules_dir)
            .field("ffmpeg", &self.ffmpeg)
            .field("ffprobe", &self.ffprobe)
            .field("max_permits", &self.max_permits)
            .field("node_timeout_secs", &self.node_timeout_secs)
            .field("notifier", &self.notifier.is_some())
            .finish()
    }
}

impl ServiceEnv {
    pub fn new(meta_root: impl Into<PathBuf>, modules_dir: impl Into<PathBuf>) -> Self {
        Self {
            meta_root: meta_root.into(),
            modules_dir: modules_dir.into(),
            ffmpeg: DEFAULT_FFMPEG.to_string(),
            ffprobe: DEFAULT_FFPROBE.to_string(),
            max_permits: default_max_permits(),
            node_timeout_secs: NODE_TIMEOUT_SECS,
            notifier: None,
        }
    }

    /// 注入通知投递接缝。
    pub fn with_notifier(
        mut self,
        notifier: std::sync::Arc<dyn crate::notify_nodes::Notifier>,
    ) -> Self {
        self.notifier = Some(notifier);
        self
    }

    pub fn with_tools(mut self, ffmpeg: impl Into<String>, ffprobe: impl Into<String>) -> Self {
        self.ffmpeg = ffmpeg.into();
        self.ffprobe = ffprobe.into();
        self
    }

    pub fn with_max_permits(mut self, n: usize) -> Self {
        self.max_permits = n.max(1);
        self
    }
}

/// 默认并发上限 = 逻辑核数（§10.3 的「天花板」）。
pub fn default_max_permits() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .max(1)
}

/// 一次编排的输入。
#[derive(Debug, Clone)]
pub struct RunRequest {
    /// 载体路径（视频文件或 session_dir）。用它派生 meta 路径。
    pub path: PathBuf,
    /// 录制上下文（写进模块 stdin 的协议字段）。
    pub recording: RecordingContext,
    /// 房间标题。
    pub room_name: String,
    /// 平台标识（来自录制侧 `RoomConfig::platform`），与房间号一起构成 actor 键。
    pub platform: String,
    /// 已知录制时长（秒），`<=0` 时现探。
    pub duration: f64,
    /// 纯音频。
    pub audio_only: bool,
    /// 手动触发（跳过错峰等待）。
    pub manual: bool,
    /// 缩略图打码 / 敏感帧策略。
    pub guard: GuardPolicy,
    /// 该录制是否属于 NSFW 域（决定 meta.nsfw 标记）。
    pub nsfw_domain: bool,
}

impl RunRequest {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            recording: RecordingContext::default(),
            room_name: String::new(),
            platform: String::new(),
            duration: 0.0,
            audio_only: false,
            manual: false,
            guard: GuardPolicy::default(),
            nsfw_domain: false,
        }
    }

    pub fn with_recording(mut self, r: RecordingContext) -> Self {
        self.recording = r;
        self
    }

    pub fn with_room_name(mut self, n: impl Into<String>) -> Self {
        self.room_name = n.into();
        self
    }

    pub fn with_platform(mut self, p: impl Into<String>) -> Self {
        self.platform = p.into();
        self
    }

    pub fn with_duration(mut self, sec: f64) -> Self {
        self.duration = sec;
        self
    }

    pub fn audio_only(mut self) -> Self {
        self.audio_only = true;
        self
    }

    pub fn manual(mut self) -> Self {
        self.manual = true;
        self
    }

    pub fn with_guard(mut self, guard: GuardPolicy) -> Self {
        self.guard = guard;
        self
    }

    pub fn nsfw_domain(mut self, yes: bool) -> Self {
        self.nsfw_domain = yes;
        self
    }
}

/// 一次编排的结局。
#[derive(Debug, Clone, PartialEq)]
pub enum RunOutcome {
    /// 全部节点成功。
    Completed {
        /// 存活路径（可能被 `segment_merge` 改过）。
        path: String,
        /// 实际执行的节点数（不含跳过）。
        ran: usize,
        /// 因配置未变而跳过的节点数。
        skipped: usize,
    },
    /// 有节点失败。
    Failed {
        path: String,
        reason: String,
        ran: usize,
    },
    /// 用户取消。
    Cancelled { path: String },
    /// 载体被模块删掉了（如 `filter_short` 判太短），meta 已清。
    Removed { path: String },
    /// 没抢到 claim（被别人处理 / 正在删 / 维护扫描占位）。
    Skipped { reason: &'static str },
}

impl RunOutcome {
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Completed { .. } | Self::Removed { .. })
    }

    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Completed { path, .. }
            | Self::Failed { path, .. }
            | Self::Cancelled { path }
            | Self::Removed { path } => Some(path),
            Self::Skipped { .. } => None,
        }
    }
}

/// 把一次后处理折算成 `ActorMetrics`，登记进进程级指标账本。
///
/// 后处理不产生分片，但「执行了几个节点 / 是否整体成功 / 耗时」与录制侧的
/// segment 语义同构；用同一份 per-actor 明细，诊断日志才能把「录制正常但
/// 后处理总失败」的房间一并捞出来。
fn record_post_actor(req: &RunRequest, ok: bool, ran: usize, started_ms: u64) {
    let platform = if req.platform.is_empty() {
        "post"
    } else {
        req.platform.as_str()
    };
    let room = if req.room_name.is_empty() {
        req.recording.username.as_str()
    } else {
        req.room_name.as_str()
    };
    if room.is_empty() {
        return;
    }
    let mut actor = vigilrec_config::ActorMetrics::new(platform, room);
    actor.segments_ok = u64::try_from(ran).unwrap_or(0);
    actor.segments_failed = if ok { 0 } else { 1 };
    actor.last_round_ms = now_ms().saturating_sub(started_ms);
    let metrics = vigilrec_config::metrics::global();
    metrics.upsert_actor(actor);
    if !ok {
        metrics.log_diagnosis();
    }
}

/// 房间录制被移除/取消时清掉 per-actor 明细，避免诊断日志里留幽灵条目。
fn forget_post_actor(req: &RunRequest) {
    let platform = if req.platform.is_empty() {
        "post"
    } else {
        req.platform.as_str()
    };
    let room = if req.room_name.is_empty() {
        req.recording.username.as_str()
    } else {
        req.room_name.as_str()
    };
    if !room.is_empty() {
        vigilrec_config::metrics::global().forget_actor(platform, room);
    }
}

/// 后处理服务。
///
/// 可变状态全在 `PostQueue` 与 `SyncSemaphore` 里，本结构只是把依赖捆起来。
pub struct PostService {
    env: ServiceEnv,
    queue: Arc<PostQueue>,
    sem: Arc<SyncSemaphore>,
    /// 当前配置的并发上限（`post.workers`，热更新会改它；`env.max_permits` 只是
    /// 启动初值）。AIMD 以它为天花板，关闭自适应时恢复到它。
    base_permits: AtomicUsize,
    ema: parking_lot::Mutex<PressureEma>,
}

impl std::fmt::Debug for PostService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostService")
            .field("env", &self.env)
            .field("queue", &self.queue)
            .field("permits", &self.sem.permits())
            .field("base_permits", &self.configured_permits())
            .finish()
    }
}

impl PostService {
    pub fn new(env: ServiceEnv) -> Self {
        let permits = env.max_permits;
        Self {
            env,
            queue: Arc::new(PostQueue::new()),
            sem: SyncSemaphore::new(permits),
            base_permits: AtomicUsize::new(permits.max(1)),
            ema: parking_lot::Mutex::new(PressureEma::default()),
        }
    }

    /// 当前配置的并发上限（`post.workers`）。
    pub fn configured_permits(&self) -> usize {
        self.base_permits.load(Ordering::Relaxed).max(1)
    }

    /// 热更新 `post.workers`：上限变化时把信号量重置到新配置值。
    ///
    /// 返回是否发生变化；值没变时不动信号量，避免覆盖 AIMD 当前已调低的上限。
    pub fn set_max_permits(&self, n: usize) -> bool {
        let n = n.max(1);
        let old = self.base_permits.swap(n, Ordering::Relaxed);
        if old == n {
            return false;
        }
        self.sem.set_permits(n);
        true
    }

    /// 把信号量恢复到配置上限（关闭自适应并发时调用，清掉 AIMD 压低的许可）。
    pub fn restore_configured_permits(&self) {
        self.sem.set_permits(self.configured_permits());
    }

    pub fn queue(&self) -> &Arc<PostQueue> {
        &self.queue
    }

    pub fn env(&self) -> &ServiceEnv {
        &self.env
    }

    /// 当前并发上限。
    pub fn permits(&self) -> usize {
        self.sem.permits()
    }

    /// 当前在跑的后处理数。
    pub fn running(&self) -> usize {
        self.sem.in_use()
    }

    /// 喂一次压力采样并按 AIMD 调整并发，返回 `(调整前, 调整后)`。
    ///
    /// `running` 取真实占用：`next_pp_permits` 在 `Comfortable` 档只在
    /// `running >= current` 时增长，传 0 会让并发永远不涨。
    pub fn observe_pressure(&self, sample: PressureSample) -> (usize, usize) {
        self.observe_pressure_with(sample, CPU_HIGH_PP, CPU_LOW_PP)
    }

    /// 同 [`Self::observe_pressure`]，但 CPU 迟滞带阈值由调用方（配置）给定，
    /// 供 app 装配层把 `post.cpu_high_pct`/`cpu_low_pct` 接进来。
    pub fn observe_pressure_with(
        &self,
        sample: PressureSample,
        cpu_high: f32,
        cpu_low: f32,
    ) -> (usize, usize) {
        let smoothed = self.ema.lock().observe(sample);
        let level = judge_pressure_with(smoothed, cpu_high, cpu_low);
        let running = self.sem.in_use();
        let current = self.sem.permits();
        let next = next_pp_permits(level, current, running, self.configured_permits());
        self.sem.set_permits(next);
        (current, next)
    }

    /// 当前压力档（不调整，只观测；未采样时按 `Normal`）。
    pub fn pressure_level(&self) -> PressureLevel {
        match self.ema.lock().current() {
            Some(s) => judge_pressure(s),
            None => PressureLevel::Normal,
        }
    }

    /// 跑一条录制的后处理（§10.2 的 `run_postprocess_for_path`）。
    pub fn run(
        &self,
        req: &RunRequest,
        load_pipeline: PipelineLoader<'_>,
        lookup: ModuleLookup<'_>,
    ) -> RunOutcome {
        let key = self.key_of(&req.path);
        let path_str = req.path.to_string_lossy().to_string();
        let started_ms = now_ms();

        // ① 抢 claim
        let claim = match self.claim_with_wait(&key, &path_str) {
            Ok(c) => c,
            Err(reason) => return RunOutcome::Skipped { reason },
        };

        // ② 置 pp_waiting
        let _ = meta_io::ensure_meta(&self.env.meta_root, &req.path, req.recording.started_at);
        let _ = meta_io::set_status(&self.env.meta_root, &req.path, MetaStatus::PpWaiting);

        // ③ 抢并发许可（取消标志已由 claim 建好）
        let cancel = claim.cancel_flag().unwrap_or_else(make_cancel_flag);
        let Some(_permit) = self.sem.acquire_cancellable(Some(&cancel)) else {
            // 排队期间被取消：必须写回 pp_error，否则 meta 卡 pp_waiting 被反复重触发
            self.fail_meta(&req.path, "后处理已取消");
            drop(claim);
            return RunOutcome::Cancelled { path: path_str };
        };
        self.queue.mark_running(&key, now_ms() as i64);

        // ④ 锁后重读流水线
        let pipeline = load_pipeline();
        if pipeline.nodes.is_empty() {
            self.fail_meta(&req.path, "后处理流水线为空");
            drop(claim);
            return RunOutcome::Failed {
                path: path_str,
                reason: "流水线为空".to_string(),
                ran: 0,
            };
        }

        // ⑤ 增量续跑准备
        let prev = meta_io::read_meta(&self.env.meta_root, &req.path)
            .map(|m| m.pp_execution)
            .unwrap_or_default();
        let exists = |p: &str| Path::new(p).is_file();
        let dirty = compute_dirty_nodes(&pipeline, &prev, &exists);
        let pre = build_pre_collected(&pipeline, &prev, &dirty, &exists);
        let effective = build_effective_pipeline(&pipeline, &dirty);
        let skipped = pipeline.nodes.len().saturating_sub(effective.nodes.len());

        // ⑥ 模块存在性预检
        if let Some(missing) = first_missing_module(&effective, lookup) {
            self.fail_meta(&req.path, &format!("模块缺失：{missing}"));
            drop(claim);
            return RunOutcome::Failed {
                path: path_str,
                reason: format!("模块缺失：{missing}"),
                ran: 0,
            };
        }

        // ⑦ 逐节点执行
        let ctx = self.node_context(req);
        let result = self.execute(&req.path, &effective, &pre, lookup, &ctx, &cancel);

        match result {
            ExecResult::Cancelled => {
                let _ = meta_io::set_status(&self.env.meta_root, &req.path, MetaStatus::PpError);
                forget_post_actor(req);
                drop(claim);
                RunOutcome::Cancelled { path: path_str }
            }
            ExecResult::Failed { reason, ran } => {
                let _ = meta_io::set_status(&self.env.meta_root, &req.path, MetaStatus::PpError);
                record_post_actor(req, false, ran, started_ms);
                drop(claim);
                RunOutcome::Failed {
                    path: path_str,
                    reason,
                    ran,
                }
            }
            ExecResult::Finished {
                ran,
                current,
                failure,
            } => {
                // ⑧ 合并历史 + 存活路径判定
                let final_entries = merge_with_prev_results(&pipeline, &current, &prev, &exists);
                let surviving = surviving_path(&current, &path_str);
                if !Path::new(&surviving).exists() {
                    // 被模块删了：清 meta，别留幽灵条目
                    let _ = meta_io::delete_meta(&self.env.meta_root, &req.path);
                    forget_post_actor(req);
                    drop(claim);
                    return RunOutcome::Removed { path: surviving };
                }

                // ⑨ 无条件 backfill 时长/分辨率
                self.backfill(&req.path);

                // 空即成功：全部节点被禁用或增量跳过时 `current` 里一条记录都没有，
                // 用 `all_succeeded`（空返 false）会把「什么都不用做」判成失败。
                let ok = final_entries.iter().all(|e| e.is_success());
                let _ = meta_io::set_pp_done(&self.env.meta_root, &req.path, final_entries);
                self.write_nsfw(req);
                let _ = meta_io::set_status(
                    &self.env.meta_root,
                    &req.path,
                    if ok {
                        MetaStatus::Finish
                    } else {
                        MetaStatus::PpError
                    },
                );
                drop(claim);
                record_post_actor(req, ok, ran, started_ms);
                if ok {
                    RunOutcome::Completed {
                        path: surviving,
                        ran,
                        skipped,
                    }
                } else {
                    RunOutcome::Failed {
                        path: surviving,
                        reason: failure.unwrap_or_else(|| "有节点未成功".to_string()),
                        ran,
                    }
                }
            }
        }
    }

    /// 取消某条录制（支持传合并后的视频路径）。
    pub fn cancel(&self, key_or_path: &str) -> bool {
        let root = self.env.meta_root.clone();
        let resolve = move |p: &str| {
            let meta = meta_io::meta_path_for(&root, Path::new(p));
            if meta.exists() {
                Some(meta.to_string_lossy().to_string())
            } else {
                None
            }
        };
        self.queue.cancel(key_or_path, &resolve)
    }

    /// 已验证的模块产物（`module_outputs`，前端只看它）。
    pub fn module_outputs(&self, video: &Path, module_id: &str) -> Vec<String> {
        let Some(meta) = meta_io::read_meta(&self.env.meta_root, video) else {
            return Vec::new();
        };
        extract_verified_module_outputs(&meta.pp_execution, module_id)
    }

    /// 读 meta（便捷封装）。
    pub fn read_meta(&self, video: &Path) -> Option<VideoMeta> {
        meta_io::read_meta(&self.env.meta_root, video)
    }

    /// 某条录制的 claim 键。
    pub fn key_of(&self, path: &Path) -> String {
        let meta = meta_io::meta_path_for(&self.env.meta_root, path);
        recording_key(Some(&meta), path)
    }

    /// 经 PostQueue 四权守卫删除一条成品（HTTP `DELETE /api/artifacts/{id}` 入口）。
    ///
    /// 与 handler 里直接 `remove_file` 不同：先登记删除意图、再抢执行权，等待期间
    /// `cancel` 正在跑的后处理；后处理没退出就报 `Busy` 而不是硬删，避免和模块写盘
    /// 打架。侧车预览图与 meta 由 [`crate::listing::delete_recording`] 一并清理。
    ///
    /// `locked` 判定固定放行：HTTP 删的是已归档成品（artifact 记录是录制完成后才写入
    /// 的），不是 capture 侧正在写的活跃会话文件；「录制中拒删」由会话层保证。真正的
    /// 并发保护来自 PostQueue 的 intent / claim / cancel / busy 四权。
    pub fn delete_recording(
        &self,
        path: &Path,
    ) -> Result<crate::queue::DeleteOutcome, crate::listing::DeleteError> {
        crate::listing::delete_recording(
            &self.queue,
            &self.env.meta_root,
            path,
            crate::listing::DeleteConfig::default(),
            &|_| false,
        )
    }

    // ---------------------------------------------------------------- 内部

    fn claim_with_wait(&self, key: &str, path: &str) -> Result<PpClaim, &'static str> {
        let deadline = now_ms() + CLAIM_RESERVED_WAIT_MS;
        loop {
            match self.queue.try_claim(key, path, now_ms() as i64) {
                Ok(c) => return Ok(c),
                Err(ClaimError::Reserved(_)) => {
                    // 维护扫描占位是短暂的，等一等别把这次触发吞掉
                    if now_ms() >= deadline {
                        return Err("maintenance");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(CLAIM_POLL_MS));
                }
                Err(ClaimError::AlreadyClaimed(_)) => return Err("already-claimed"),
                Err(ClaimError::RemovalRequested(_)) => return Err("removal-requested"),
                Err(ClaimError::Removing(_)) => return Err("removing"),
            }
        }
    }

    fn fail_meta(&self, path: &Path, reason: &str) {
        tracing::warn!(path = %path.display(), reason, "后处理失败");
        let _ = meta_io::set_status(&self.env.meta_root, path, MetaStatus::PpError);
    }

    /// 按域与策略写回 meta.nsfw（FSW 域写 None，清掉历史误标）。
    fn write_nsfw(&self, req: &RunRequest) {
        let nsfw = nsfw_tag(req.guard, req.nsfw_domain);
        if let Some(mut meta) = meta_io::read_meta(&self.env.meta_root, &req.path) {
            if meta.nsfw != nsfw {
                meta.nsfw = nsfw;
                let _ = meta_io::write_meta(&self.env.meta_root, &mut meta, &req.path);
            }
        }
    }

    fn node_context(&self, req: &RunRequest) -> NodeContext {
        let ctx = NodeContext::new(req.recording.clone())
            .with_tools(self.env.ffmpeg.clone(), self.env.ffprobe.clone())
            .with_room_name(req.room_name.clone())
            .with_duration(req.duration)
            .with_guard(req.guard);
        if req.audio_only {
            ctx.audio_only()
        } else {
            ctx
        }
    }

    fn execute(
        &self,
        path: &Path,
        pipeline: &Pipeline,
        pre: &crate::dag::Collected,
        lookup: ModuleLookup<'_>,
        ctx: &NodeContext,
        cancel: &CancelFlag,
    ) -> ExecResult {
        let passthrough: std::collections::HashSet<String> = pipeline
            .nodes
            .iter()
            .filter(|n| !n.enabled)
            .map(|n| n.node_id.clone())
            .collect();
        let mut sched = match Scheduler::new(pipeline, passthrough, pre) {
            Ok(s) => s,
            Err(e) => {
                return ExecResult::Failed {
                    reason: format!("流水线图不合法：{e}"),
                    ran: 0,
                }
            }
        };
        let source = path.to_string_lossy().to_string();
        sched.seed_root(vec![source]);

        // P-12 红线 3 运行时兜底：静态审计本轮 pipeline 的 ffmpeg 参数，
        // 任何节点把转码参数塞进 params 都当场拦下，不让写错的参数真正跑起来。
        // 按 node_id 索引，命中节点记 Error 并跳过，兄弟节点照常调度。
        let mut audit_by_node: BTreeMap<String, String> = BTreeMap::new();
        for finding in audit_pipeline(pipeline) {
            audit_by_node
                .entry(finding.node_id.clone())
                .or_insert_with(|| {
                    format!(
                        "参数 {} = {}：{}",
                        finding.param,
                        finding.value,
                        finding.violation.describe()
                    )
                });
        }

        let mut current: Vec<PpExecutionEntry> = Vec::new();
        let mut ran = 0usize;
        let mut failures: Vec<String> = Vec::new();

        while let Some(node) = sched.next_ready() {
            if cancel.load(Ordering::SeqCst) {
                return ExecResult::Cancelled;
            }
            // 禁用/跳过节点：透传，不算「跑过」
            if node.passthrough {
                let outs = passthrough_outputs(&node.inputs);
                let _ = sched.complete(&node.node_id, outs);
                continue;
            }
            ran += 1;
            let entry = self.begin_node(path, pipeline, &node);
            // 红线 3 运行时拦截：命中转码参数的节点不进入模块/内建节点执行，
            // 直接产出 Error（静态违规重试无意义），由下方统一落 pp_execution 并
            // 空输出推进调度器，兄弟节点不受影响。
            let outcome = if let Some(reason) = audit_by_node.get(&node.node_id) {
                NodeRunOutcome {
                    code: PpExecCode::Error,
                    message: Some(format!("零转码红线运行时拦截：{reason}")),
                    outputs: Vec::new(),
                }
            } else {
                // 失败节点按 retry_max 退避重试；重试耗尽后记录 Error 并继续调度兄弟节点，
                // 不再「一败即退」把其它分支也拖死。
                run_node_with_retry(
                    retry_max_of(&node),
                    cancel,
                    || self.run_one(&node, lookup, ctx, cancel),
                    sleep_cancellable,
                )
            };
            let code = outcome.code;
            let grouped = group_paths_by_bundle(&outcome.outputs);
            let _ = meta_io::pp_execution_finish(
                &self.env.meta_root,
                path,
                &node.module_id,
                &node.node_id,
                code,
                grouped.clone(),
                now_ms() as i64,
            );
            let mut done = entry;
            done.finished_at = Some(now_ms() as i64);
            done.result = Some(code);
            done.outputs = grouped;
            current.push(done);

            if matches!(code, PpExecCode::Cancelled) {
                return ExecResult::Cancelled;
            }
            if matches!(code, PpExecCode::Error) {
                failures.push(format!(
                    "节点 {}：{}",
                    node.node_id,
                    outcome
                        .message
                        .clone()
                        .unwrap_or_else(|| "执行失败".to_string())
                ));
            }
            // 失败节点没有输出：空输出会在 Scheduler::complete 里终止该分支，
            // 但其它已就绪的兄弟节点仍然照常执行。
            let outs = if matches!(code, PpExecCode::Error) {
                Vec::new()
            } else {
                port_paths(&outcome.outputs, node.inputs.len())
            };
            for ready in sched.complete(&node.node_id, outs) {
                let _ = ready;
            }
        }
        ExecResult::Finished {
            ran,
            current,
            failure: if failures.is_empty() {
                None
            } else {
                Some(failures.join("; "))
            },
        }
    }

    /// 落 `pp_execution` 起点 + `pp_progress`，返回待收尾的记录。
    fn begin_node(&self, path: &Path, pipeline: &Pipeline, node: &ReadyNode) -> PpExecutionEntry {
        let started = now_ms() as i64;
        let fp = pipeline
            .node(&node.node_id)
            .map(node_config_fingerprint)
            .unwrap_or_default();
        let mut entry =
            PpExecutionEntry::new(node.module_id.clone(), node.node_id.clone(), started)
                .with_fingerprint(fp);
        entry.inputs = node.inputs.clone();
        let _ = meta_io::pp_execution_start(&self.env.meta_root, path, entry.clone());
        let _ = meta_io::set_pp_progress(
            &self.env.meta_root,
            path,
            PpNodeProgress {
                module_id: node.module_id.clone(),
                node_id: node.node_id.clone(),
                mod_done: 0.0,
            },
        );
        entry
    }

    fn run_one(
        &self,
        node: &ReadyNode,
        lookup: ModuleLookup<'_>,
        ctx: &NodeContext,
        cancel: &CancelFlag,
    ) -> NodeRunOutcome {
        let flat = ungroup_paths_from_bundle(&node.inputs);
        // 内建节点参数是「节点级」而不是「录制级」的：同一个管道里
        // `extract_cover` 可能想 3s 取帧、`audio_convert` 想 mp3 192k，
        // 共享一个 ctx 会让这些参数彼此覆盖。这里按节点 params 派生一份。
        let builtin_ctx = node_ctx_for(node, ctx);
        // 内建处理节点走进程内
        if let Some(out) = run_node(&node.module_id, &builtin_ctx, &flat) {
            return NodeRunOutcome {
                code: out.code,
                message: out.message,
                outputs: out.outputs,
            };
        }
        // 通知节点（`18§6`）：走注入的 Notifier，输入原样透传。
        if let Some(out) = crate::notify_nodes::run_notify_node(
            &node.module_id,
            ctx,
            &flat,
            self.env.notifier.as_deref(),
        ) {
            return NodeRunOutcome {
                code: out.code,
                message: out.message,
                outputs: out.outputs,
            };
        }
        // `__builtin__` 虚拟节点（录制输入 / bundle 拆分）
        if node.module_id.starts_with(BUILTIN_PREFIX) {
            if let Some(out) = run_builtin(&node.module_id, &flat) {
                let outputs = out.output_paths().to_vec();
                return NodeRunOutcome {
                    code: out.code,
                    message: out.message,
                    outputs,
                };
            }
        }
        if lookup(&node.module_id).is_none() {
            return NodeRunOutcome {
                code: PpExecCode::Error,
                message: Some(format!("模块缺失：{}", node.module_id)),
                outputs: Vec::new(),
            };
        }
        let Some(exe) = self.module_exe(&node.module_id) else {
            return NodeRunOutcome {
                code: PpExecCode::Error,
                message: Some(format!("模块文件不存在：{}", node.module_id)),
                outputs: Vec::new(),
            };
        };
        let mut params = node.params.clone();
        // `retry_max` 是编排控制参数（来自 PipelineStage.options），不是模块协议字段。
        params.remove("retry_max");
        let input = crate::module::ModuleInput {
            inputs: flat,
            params,
            exe_dir: self.env.modules_dir.to_string_lossy().to_string(),
            max_tmp_mb: 0,
            recording: ctx.recording.clone(),
        };
        let timeout = std::time::Duration::from_secs(self.env.node_timeout_secs);
        match run_module(
            &exe,
            Some(&input),
            &self.env.ffmpeg,
            &self.env.ffprobe,
            timeout,
            cancel,
            &mut |_| {},
        ) {
            Ok(run) => {
                // 成功时不写失败原因：`failure_reason` 恒有值（退到退出码），
                // 成功节点挂个「模块退出码 0」会让人以为出过问题。
                let message = if run.code.is_success() {
                    None
                } else {
                    Some(run.failure_reason())
                };
                NodeRunOutcome {
                    code: run.code,
                    message,
                    outputs: run.output_paths().to_vec(),
                }
            }
            Err(e) => NodeRunOutcome {
                code: PpExecCode::Error,
                message: Some(format!("{}: {e}", node.module_id)),
                outputs: Vec::new(),
            },
        }
    }

    /// 在 `modules_dir` 里按 `{id}-{platform}-{version}` 找可执行文件。
    ///
    /// 不能用 `modules_dir.join(id)`：真实文件名带平台与版本段，直接拼必然找不到。
    fn module_exe(&self, module_id: &str) -> Option<PathBuf> {
        let entries = std::fs::read_dir(&self.env.modules_dir).ok()?;
        let mut best: Option<(String, PathBuf)> = None;
        for e in entries.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            let Some(name) = crate::module::name_from_filename(&p) else {
                continue;
            };
            if name != module_id {
                continue;
            }
            let ver = crate::module::version_from_filename(&p).unwrap_or_default();
            match &best {
                Some((v, _)) if crate::module::compare_versions(&ver, v).is_le() => {}
                _ => best = Some((ver, p)),
            }
        }
        best.map(|(_, p)| p)
    }

    fn backfill(&self, path: &Path) {
        if !path.is_file() {
            return;
        }
        let Some(mut meta) = meta_io::read_meta(&self.env.meta_root, path) else {
            return;
        };
        if meta.video_duration_secs.is_some() && meta.video_resolution.is_some() {
            return;
        }
        let timeout = std::time::Duration::from_secs(BACKFILL_PROBE_TIMEOUT_SECS);
        let Ok(probe) = probe_with_timeout(&self.env.ffprobe, path, timeout) else {
            return;
        };
        if meta.video_duration_secs.is_none() {
            meta.video_duration_secs = probe.playable_duration();
        }
        if meta.video_resolution.is_none() {
            meta.video_resolution = probe.resolution_str();
        }
        let _ = meta_io::write_meta(&self.env.meta_root, &mut meta, path);
    }
}

enum ExecResult {
    Finished {
        ran: usize,
        current: Vec<PpExecutionEntry>,
        /// 重试耗尽后的节点失败原因（已汇总，供 RunOutcome 直接回传）。
        failure: Option<String>,
    },
    Failed {
        reason: String,
        ran: usize,
    },
    Cancelled,
}

struct NodeRunOutcome {
    code: PpExecCode,
    message: Option<String>,
    outputs: Vec<String>,
}

/// 按节点 `params` 派生内建节点上下文。
///
/// `at_sec` → `cover_at_sec`，`codec/bitrate` → 音频目标，`keep_original` →
/// 保留源文件。外部模块的 `params` 仍走模块协议（`ModuleInput.params`），
/// 两边互不污染；只认 [`BUILTIN_NODE_PARAMS`] 里的键，避免参数静默无效。
fn node_ctx_for(node: &ReadyNode, base: &NodeContext) -> NodeContext {
    let mut ctx = base.clone();
    if let Some(v) = node.params.get("at_sec").and_then(|v| v.as_f64()) {
        if v.is_finite() && v >= 0.0 {
            ctx = ctx.with_cover_at(v);
        }
    }
    let codec = node
        .params
        .get("codec")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let bitrate = node
        .params
        .get("bitrate")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(codec) = codec {
        let br = bitrate.unwrap_or(&ctx.audio_bitrate).to_string();
        ctx = ctx.with_audio(codec, br);
    } else if let Some(bitrate) = bitrate {
        ctx.audio_bitrate = bitrate.to_string();
    }
    if node
        .params
        .get("keep_original")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        ctx = ctx.keeping_original();
    }
    ctx
}

/// 内建节点真正消费的节点级参数白名单（与 `nodes.rs` 的 `node_infos` 一致）。
pub const BUILTIN_NODE_PARAMS: &[&str] = &["at_sec", "codec", "bitrate", "keep_original"];

/// 从 `PipelineStage.options.retry_max`（经 config→DAG 翻译落在 `node.params`）读重试次数。
///
/// 缺省 0：保持旧行为，不重试；配置误写非法值也退到缺省，不把流水线卡住。
fn retry_max_of(node: &ReadyNode) -> u32 {
    let Some(v) = node.params.get("retry_max") else {
        return DEFAULT_RETRY_MAX;
    };
    let parsed = match v {
        serde_json::Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_i64().and_then(|x| u64::try_from(x).ok())),
        serde_json::Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    parsed
        .unwrap_or(DEFAULT_RETRY_MAX as u64)
        .min(RETRY_MAX_CAP as u64) as u32
}

/// 第 `attempt` 次失败后的退避时长（attempt 从 0 起）：100ms、200ms、400ms……
fn retry_delay(attempt: u32) -> std::time::Duration {
    let shift = attempt.min(16);
    let ms = RETRY_BASE_DELAY_MS
        .saturating_mul(1u64 << shift)
        .min(RETRY_MAX_DELAY_MS);
    std::time::Duration::from_millis(ms)
}

fn cancelled_node_outcome() -> NodeRunOutcome {
    NodeRunOutcome {
        code: PpExecCode::Cancelled,
        message: Some("后处理已取消".to_string()),
        outputs: Vec::new(),
    }
}

/// 带指数退避的单节点执行。
///
/// 只对 `Error` 重试；`Done`/`Ok`/`Skipped`/`Cancelled` 都直接返回。
/// `backoff` 单独注入，测试里可以只记录延迟序列而不真的 sleep。
fn run_node_with_retry<F, S>(
    retry_max: u32,
    cancel: &CancelFlag,
    mut run: F,
    mut backoff: S,
) -> NodeRunOutcome
where
    F: FnMut() -> NodeRunOutcome,
    S: FnMut(std::time::Duration, &CancelFlag),
{
    let mut attempt = 0u32;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return cancelled_node_outcome();
        }
        let outcome = run();
        if !matches!(outcome.code, PpExecCode::Error) {
            return outcome;
        }
        if attempt >= retry_max || cancel.load(Ordering::SeqCst) {
            return if cancel.load(Ordering::SeqCst) {
                cancelled_node_outcome()
            } else {
                outcome
            };
        }
        tracing::warn!(
            attempt,
            retry_max,
            message = ?outcome.message,
            "节点执行失败，退避后重试"
        );
        let delay = retry_delay(attempt);
        attempt += 1;
        backoff(delay, cancel);
        if cancel.load(Ordering::SeqCst) {
            return cancelled_node_outcome();
        }
    }
}

/// 可被取消打断的 sleep：分段轮询，取消后立即返回。
fn sleep_cancellable(duration: std::time::Duration, cancel: &CancelFlag) {
    let deadline = vigilrec_config::clock::mono() + duration;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        let left = deadline.saturating_duration_since(vigilrec_config::clock::mono());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(std::time::Duration::from_millis(10)));
    }
}

/// 把扁平输出按「单端口多文件」重新分组。
///
/// 内建节点与模块都不声明端口分组（stdout 只给一串路径），而 `Scheduler::complete`
/// 要按端口分发。约定：全部落到端口 0（多文件视为同端口多路径，符合
/// `PortType` 里 `MediaBundle` 的语义）。
fn port_paths(outputs: &[String], _input_ports: usize) -> PortPaths {
    if outputs.is_empty() {
        Vec::new()
    } else {
        vec![(0, outputs.to_vec())]
    }
}

/// 找出第一个缺失的模块 id。
///
/// 只查启用且非内建/非 `__builtin__` 的节点：内建节点没有可执行文件，查了必然误报。
pub fn first_missing_module(pipeline: &Pipeline, lookup: ModuleLookup<'_>) -> Option<String> {
    for node in &pipeline.nodes {
        if !node.enabled {
            continue;
        }
        if node.module_id.starts_with(BUILTIN_PREFIX) || is_builtin_node(&node.module_id) {
            continue;
        }
        if lookup(&node.module_id).is_none() {
            return Some(node.module_id.clone());
        }
    }
    None
}

/// 是否是 `nodes` 模块里的内建处理节点。
pub fn is_builtin_node(module_id: &str) -> bool {
    node_infos().iter().any(|i| i.id == module_id)
        || crate::notify_nodes::node_infos()
            .iter()
            .any(|i| i.id == module_id)
}

/// 存活路径：有 `segment_merge` 的成功输出就用它，否则就是原路径。
///
/// 按 §10.2 原文「有 segment_merge 输出用输出路径否则原 video_path」——**只有
/// `segment_merge` 能改载体路径**。别顺手挑「最后一个成功节点的产物」：`gen_srt`
/// 产出的是 `.srt`、`extract_cover` 产出的是 `.jpg`，挑到它们会让 meta 的
/// `video_path` 指向字幕，列表里点开是文本文件。
pub fn surviving_path(current: &[PpExecutionEntry], original: &str) -> String {
    current
        .iter()
        .rev()
        .filter(|e| e.module_id == MERGE_MODULE_ID && e.is_success())
        .flat_map(|e| e.outputs.iter().flatten())
        .find(|p| Path::new(p).is_file())
        .cloned()
        .unwrap_or_else(|| original.to_string())
}

/// 端口类型兼容性快捷判断（供上层配流水线时校验）。
pub fn port_types_compatible(from: PortType, to: PortType) -> bool {
    from.is_compatible_with(to)
}

/// 空参数表（`BTreeMap`，保证指纹稳定）。
pub fn default_params() -> BTreeMap<String, serde_json::Value> {
    BTreeMap::new()
}

/// 从模块列表构造查找器用的 map。
pub fn module_map(infos: Vec<ModuleInfo>) -> BTreeMap<String, ModuleInfo> {
    let mut m = BTreeMap::new();
    for i in infos {
        m.insert(i.id.clone(), i);
    }
    m
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::dag::{NodeInputRef, PipelineNode};
    use crate::nodes::{NODE_EXTRACT_COVER, NODE_GEN_SRT};

    /// 建一个「由录制输入直接喂」的节点。
    ///
    /// 必须连虚拟根 `"0"`：拓扑排序只收「被连到或连出去」的节点，孤立节点被排除，
    /// 队列里就一个节点都没有。
    fn node(id: &str, module: &str) -> PipelineNode {
        PipelineNode::new(id, module).with_input(0, NodeInputRef::new(crate::dag::ROOT_NODE_ID, 0))
    }

    fn service(dir: &Path) -> PostService {
        PostService::new(ServiceEnv::new(dir.join("meta"), dir.join("modules")).with_max_permits(2))
    }

    fn lookup_all(infos: Vec<ModuleInfo>) -> impl Fn(&str) -> Option<ModuleInfo> {
        let map = module_map(infos);
        move |id: &str| map.get(id).cloned()
    }

    #[test]
    fn default_max_permits_is_at_least_one() {
        assert!(default_max_permits() >= 1);
    }

    /// 节点级参数派生：四个键各自落到 NodeContext，不再共享录制级 ctx。
    #[test]
    fn node_params_derive_builtin_context() {
        let base = NodeContext::new(RecordingContext::default());
        let mut params = std::collections::BTreeMap::new();
        params.insert("at_sec".into(), serde_json::json!(3.5));
        params.insert("codec".into(), serde_json::json!("libmp3lame"));
        params.insert("bitrate".into(), serde_json::json!("192k"));
        params.insert("keep_original".into(), serde_json::json!(true));
        let node = ReadyNode {
            node_id: "n1".into(),
            module_id: NODE_EXTRACT_COVER.into(),
            inputs: Vec::new(),
            params,
            passthrough: false,
        };
        let ctx = node_ctx_for(&node, &base);
        assert_eq!(ctx.cover_at_sec, Some(3.5));
        assert_eq!(ctx.audio_codec, "libmp3lame");
        assert_eq!(ctx.audio_bitrate, "192k");
        assert!(ctx.keep_original);
        // 基座不被污染。
        assert_eq!(base.audio_codec, "aac");
        assert_eq!(base.cover_at_sec, None);
        // 非法值不生效。
        let mut bad = node.clone();
        bad.params.insert("at_sec".into(), serde_json::json!(-1));
        let ctx = node_ctx_for(&bad, &base);
        assert_eq!(ctx.cover_at_sec, None);
    }

    #[test]
    fn env_builders() {
        let env = ServiceEnv::new("/m", "/mods")
            .with_tools("/ff", "/fp")
            .with_max_permits(0);
        assert_eq!(env.ffmpeg, "/ff");
        assert_eq!(env.ffprobe, "/fp");
        assert_eq!(env.max_permits, 1, "0 被钳到 1");
    }

    #[test]
    fn request_builders() {
        let r = RunRequest::new("/a.mp4")
            .with_room_name("t")
            .with_duration(12.5)
            .audio_only()
            .manual();
        assert_eq!(r.path, PathBuf::from("/a.mp4"));
        assert_eq!(r.room_name, "t");
        assert!((r.duration - 12.5).abs() < 1e-9);
        assert!(r.audio_only);
        assert!(r.manual);
    }

    #[test]
    fn run_request_carries_guard_and_nsfw_domain() {
        let guard = GuardPolicy {
            blur_thumbnails: true,
            skip_sensitive_frames: true,
            blur_radius: 20,
            require_confirm: true,
        };
        let r = RunRequest::new("/a.mp4")
            .with_guard(guard)
            .nsfw_domain(true);
        assert_eq!(r.guard, guard);
        assert!(r.nsfw_domain);
        assert_eq!(nsfw_tag(r.guard, r.nsfw_domain), Some(true));
        assert_eq!(nsfw_tag(r.guard, false), None);
    }

    #[test]
    fn write_nsfw_marks_nsfw_domain_in_meta() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        let root = dir.path().join("meta");
        let mut meta = VideoMeta::new(1, video.to_string_lossy().to_string());
        meta_io::write_meta(&root, &mut meta, &video).unwrap();

        let guard = GuardPolicy {
            blur_thumbnails: true,
            skip_sensitive_frames: false,
            blur_radius: 12,
            require_confirm: true,
        };
        let req = RunRequest::new(&video).with_guard(guard).nsfw_domain(true);
        svc.write_nsfw(&req);
        let got = meta_io::read_meta(&root, &video).unwrap();
        assert_eq!(got.nsfw, Some(true));

        // FSW 域要清掉历史误标。
        let req = RunRequest::new(&video).nsfw_domain(false);
        svc.write_nsfw(&req);
        let got = meta_io::read_meta(&root, &video).unwrap();
        assert_eq!(got.nsfw, None);
    }

    #[test]
    fn outcome_predicates() {
        assert!(RunOutcome::Completed {
            path: "/a".into(),
            ran: 1,
            skipped: 0
        }
        .is_success());
        assert!(RunOutcome::Removed { path: "/a".into() }.is_success());
        assert!(!RunOutcome::Cancelled { path: "/a".into() }.is_success());
        assert!(!RunOutcome::Skipped { reason: "x" }.is_success());
        assert_eq!(RunOutcome::Skipped { reason: "x" }.path(), None);
        assert_eq!(
            RunOutcome::Completed {
                path: "/a".into(),
                ran: 1,
                skipped: 0
            }
            .path(),
            Some("/a")
        );
    }

    #[test]
    fn first_missing_module_skips_disabled_and_builtin() {
        let mut p = Pipeline::new();
        let mut disabled = node("n1", "ghost");
        disabled.enabled = false;
        p.push(disabled);
        p.push(node("n2", NODE_GEN_SRT));
        assert_eq!(first_missing_module(&p, &lookup_all(vec![])), None);

        p.push(node("n3", "ghost"));
        assert_eq!(
            first_missing_module(&p, &lookup_all(vec![])),
            Some("ghost".to_string())
        );
    }

    #[test]
    fn first_missing_module_skips_virtual_builtin() {
        let mut p = Pipeline::new();
        p.push(node("n1", crate::module::BUILTIN_UNPACK));
        assert_eq!(first_missing_module(&p, &lookup_all(vec![])), None);
    }

    #[test]
    fn builtin_node_detection() {
        assert!(is_builtin_node(NODE_GEN_SRT));
        assert!(is_builtin_node(crate::nodes::NODE_AUDIO_CONVERT));
        assert!(!is_builtin_node("my_cover"));
        assert!(!is_builtin_node(crate::module::BUILTIN_UNPACK));
    }

    #[test]
    fn claim_conflict_returns_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let req = RunRequest::new(dir.path().join("a.mp4"));
        let key = svc.key_of(&req.path);
        let _held = svc.queue.try_claim(&key, "/x", 1).unwrap();
        let p = Pipeline::new();
        let out = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        assert!(matches!(
            out,
            RunOutcome::Skipped {
                reason: "already-claimed"
            }
        ));
    }

    #[test]
    fn empty_pipeline_fails_with_error_meta() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video);
        let p = Pipeline::new();
        let out = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        assert!(matches!(out, RunOutcome::Failed { .. }));
        let meta = svc.read_meta(&video).unwrap();
        assert_eq!(meta.status, MetaStatus::PpError, "空流水线要落 pp_error");
    }

    #[test]
    fn missing_module_fails_before_running_anything() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video);
        let mut p = Pipeline::new();
        p.push(node("n1", "ghost_module"));
        let out = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        match out {
            RunOutcome::Failed { reason, ran, .. } => {
                assert_eq!(ran, 0, "缺模块要在跑之前就失败");
                assert!(reason.contains("ghost_module"));
            }
            other => panic!("期望 Failed，实得 {other:?}"),
        }
        let meta = svc.read_meta(&video).unwrap();
        assert_eq!(meta.status, MetaStatus::PpError);
        assert!(meta.pp_execution.is_empty(), "预检失败不该留执行记录");
    }

    #[test]
    fn builtin_node_runs_in_process_and_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("alice_20240101_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video)
            .with_recording(RecordingContext {
                video_path: video.to_string_lossy().to_string(),
                started_at: 1_704_067_200_000,
                username: "alice".to_string(),
            })
            .with_room_name("show")
            .with_duration(60.0);
        let mut p = Pipeline::new();
        p.push(node("n1", NODE_GEN_SRT));
        let out = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        match out {
            RunOutcome::Completed { ran, skipped, .. } => {
                assert_eq!(ran, 1);
                assert_eq!(skipped, 0);
            }
            other => panic!("期望 Completed，实得 {other:?}"),
        }
        assert!(dir.path().join("alice_20240101_120000.srt").is_file());
        let meta = svc.read_meta(&video).unwrap();
        assert_eq!(meta.status, MetaStatus::Finish);
        assert_eq!(meta.pp_execution.len(), 1);
        assert_eq!(meta.pp_execution[0].result, Some(PpExecCode::Ok));
    }

    #[test]
    fn second_run_skips_unchanged_node() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video).with_duration(10.0);
        let mut p = Pipeline::new();
        p.push(node("n1", NODE_GEN_SRT));
        let first = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        assert!(matches!(first, RunOutcome::Completed { ran: 1, .. }));
        // 第二次：配置未变 + 输出还在 → 全部跳过
        let second = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        match second {
            RunOutcome::Completed { ran, skipped, .. } => {
                assert_eq!(ran, 0, "未变的节点不该重跑");
                assert_eq!(skipped, 1);
            }
            other => panic!("期望 Completed，实得 {other:?}"),
        }
    }

    #[test]
    fn deleted_output_makes_node_dirty_again() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video).with_duration(10.0);
        let mut p = Pipeline::new();
        p.push(node("n1", NODE_GEN_SRT));
        assert!(matches!(
            svc.run(&req, &|| p.clone(), &lookup_all(vec![])),
            RunOutcome::Completed { ran: 1, .. }
        ));
        // 删掉产物 → 下次必须重跑（否则把不存在路径当真实数据喂下游）
        std::fs::remove_file(dir.path().join("a.srt")).unwrap();
        match svc.run(&req, &|| p.clone(), &lookup_all(vec![])) {
            RunOutcome::Completed { ran, .. } => assert_eq!(ran, 1),
            other => panic!("期望 Completed，实得 {other:?}"),
        }
        assert!(dir.path().join("a.srt").is_file());
    }

    #[test]
    fn vanished_source_removes_meta() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video).with_duration(5.0);
        let mut p = Pipeline::new();
        p.push(node("n1", NODE_GEN_SRT));
        assert!(matches!(
            svc.run(&req, &|| p.clone(), &lookup_all(vec![])),
            RunOutcome::Completed { .. }
        ));
        // 模拟「有模块把视频删了」
        std::fs::remove_file(&video).unwrap();
        std::fs::remove_file(dir.path().join("a.srt")).unwrap();
        let out = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        assert!(matches!(out, RunOutcome::Removed { .. }), "实得 {out:?}");
        assert!(svc.read_meta(&video).is_none(), "被删的载体不该留 meta");
    }

    #[test]
    fn claim_is_released_after_run() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video).with_duration(5.0);
        let mut p = Pipeline::new();
        p.push(node("n1", NODE_GEN_SRT));
        let _ = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        let key = svc.key_of(&video);
        assert!(!svc.queue.is_busy(&key), "跑完必须释放 claim");
        assert!(svc.queue.task(&key).is_none(), "完成即移除内存任务");
    }

    #[test]
    fn cancel_unknown_key_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        assert!(!svc.cancel("/nope.mp4"));
    }

    #[test]
    fn pressure_observation_adjusts_permits() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        assert_eq!(svc.permits(), 2);
        // 临界压力 → 降到 1
        let (before, after) = svc.observe_pressure(PressureSample::new(99.0, 0.5));
        assert_eq!(before, 2);
        assert_eq!(after, 1);
        assert_eq!(svc.permits(), 1);
        // 舒适但没跑满 → 不涨
        let (_, after2) = svc.observe_pressure(PressureSample::new(10.0, 0.9));
        assert_eq!(after2, 1, "running=0 时 Comfortable 不增长");
    }

    #[test]
    fn workers_hot_update_and_adaptive_off_restore_permits() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        assert_eq!(svc.configured_permits(), 2);
        // 热改 worker 数：上限与信号量同步到新值。
        assert!(svc.set_max_permits(4));
        assert_eq!(svc.permits(), 4);
        // 自适应把上限压低。
        let (_, after) = svc.observe_pressure(PressureSample::new(99.0, 0.5));
        assert_eq!(after, 1);
        assert_eq!(svc.permits(), 1);
        // 关闭自适应后恢复到配置的 worker 数。
        svc.restore_configured_permits();
        assert_eq!(svc.permits(), 4);
        // 相同值不重复重置，避免覆盖 AIMD 当前上限。
        assert!(!svc.set_max_permits(4));
    }

    #[test]
    fn pressure_level_defaults_to_normal() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        assert_eq!(svc.pressure_level(), PressureLevel::Normal);
    }

    #[test]
    fn module_outputs_only_verified_and_present() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let mut meta = meta_io::ensure_meta(&svc.env.meta_root, &video, 1).unwrap();
        let cover = dir.path().join("a.jpg");
        std::fs::write(&cover, b"img").unwrap();
        let mut e = PpExecutionEntry::new("extract_cover", "n1", 1);
        e.result = Some(PpExecCode::Ok);
        e.outputs = vec![vec![cover.to_string_lossy().to_string()]];
        meta.pp_execution.push(e);
        meta_io::write_meta(&svc.env.meta_root, &mut meta, &video).unwrap();

        assert_eq!(svc.module_outputs(&video, "extract_cover").len(), 1);
        // 删掉文件 → 不再返回（UI 不撒谎）
        std::fs::remove_file(&cover).unwrap();
        assert!(svc.module_outputs(&video, "extract_cover").is_empty());
    }

    #[test]
    fn surviving_path_prefers_merge_output() {
        let dir = tempfile::tempdir().unwrap();
        let merged = dir.path().join("merged.mp4");
        std::fs::write(&merged, b"x").unwrap();
        let mut e = PpExecutionEntry::new(MERGE_MODULE_ID, "n1", 1);
        e.result = Some(PpExecCode::Ok);
        e.outputs = vec![vec![merged.to_string_lossy().to_string()]];
        let got = surviving_path(&[e], "/orig.mp4");
        assert_eq!(got, merged.to_string_lossy());
    }

    #[test]
    fn surviving_path_ignores_failed_merge() {
        let dir = tempfile::tempdir().unwrap();
        let merged = dir.path().join("merged.mp4");
        std::fs::write(&merged, b"x").unwrap();
        let mut e = PpExecutionEntry::new(MERGE_MODULE_ID, "n1", 1);
        e.result = Some(PpExecCode::Error);
        e.outputs = vec![vec![merged.to_string_lossy().to_string()]];
        // 失败节点的输出不能当存活路径
        assert_eq!(surviving_path(&[e], "/orig.mp4"), "/orig.mp4");
    }

    #[test]
    fn surviving_path_skips_missing_files() {
        let mut e = PpExecutionEntry::new(MERGE_MODULE_ID, "n1", 1);
        e.result = Some(PpExecCode::Ok);
        e.outputs = vec![vec!["/nope/ghost.mp4".to_string()]];
        assert_eq!(surviving_path(&[e], "/orig.mp4"), "/orig.mp4");
    }

    #[test]
    fn surviving_path_never_returns_sidecar_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let srt = dir.path().join("a.srt");
        std::fs::write(&srt, b"1\n").unwrap();
        let mut e = PpExecutionEntry::new(NODE_GEN_SRT, "n1", 1);
        e.result = Some(PpExecCode::Ok);
        e.outputs = vec![vec![srt.to_string_lossy().to_string()]];
        // 字幕不是载体：挑到它会让 meta.video_path 指向文本文件
        assert_eq!(surviving_path(&[e], "/orig.mp4"), "/orig.mp4");
    }

    #[test]
    fn surviving_path_falls_back_to_original() {
        assert_eq!(surviving_path(&[], "/orig.mp4"), "/orig.mp4");
    }

    #[test]
    fn port_compat_helper() {
        assert!(port_types_compatible(
            PortType::VideoFile,
            PortType::AnyFile
        ));
        assert!(!port_types_compatible(
            PortType::ImageFile,
            PortType::SessionDir
        ));
    }

    #[test]
    fn module_map_indexes_by_id() {
        let infos = node_infos();
        let m = module_map(infos.clone());
        assert_eq!(m.len(), infos.len());
        assert!(m.contains_key(NODE_GEN_SRT));
    }

    #[test]
    fn chain_of_two_builtins_runs_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video).with_duration(20.0);
        let mut p = Pipeline::new();
        p.push(node("n1", NODE_GEN_SRT));
        let n2 = node("n2", NODE_EXTRACT_COVER).with_input(0, NodeInputRef::new("n1", 0));
        p.push(n2);
        let out = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        match out {
            RunOutcome::Completed { ran, .. } => assert_eq!(ran, 2, "两个节点都要跑"),
            other => panic!("期望 Completed，实得 {other:?}"),
        }
        let meta = svc.read_meta(&video).unwrap();
        assert_eq!(meta.pp_execution.len(), 2);
        assert_eq!(meta.pp_execution[0].module_id, NODE_GEN_SRT);
    }

    #[test]
    fn progress_is_cleared_after_each_node() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video).with_duration(5.0);
        let mut p = Pipeline::new();
        p.push(node("n1", NODE_GEN_SRT));
        let _ = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        assert!(svc.read_meta(&video).unwrap().pp_progress.is_none());
    }

    #[test]
    fn disabled_node_is_passthrough_and_not_ran() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video).with_duration(5.0);
        let mut p = Pipeline::new();
        let mut n1 = node("n1", NODE_GEN_SRT);
        n1.enabled = false;
        p.push(n1);
        let out = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        // 禁用节点透传，不算「跑过」，但流水线要正常结束
        assert!(out.is_success(), "实得 {out:?}");
        assert!(!dir.path().join("a.srt").exists(), "禁用节点不该产出");
    }

    #[test]
    fn tasks_are_empty_after_run() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video).with_duration(5.0);
        let mut p = Pipeline::new();
        p.push(node("n1", NODE_GEN_SRT));
        let _ = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        assert!(svc.queue.tasks().is_empty());
    }

    #[test]
    fn backfill_fills_duration_when_probe_missing() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        // 不是真媒体，ffprobe 会失败 → backfill 保持 None 但不报错
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"not-media").unwrap();
        let _ = meta_io::ensure_meta(&svc.env.meta_root, &video, 1).unwrap();
        svc.backfill(&video);
        let meta = svc.read_meta(&video).unwrap();
        assert!(meta.video_duration_secs.is_none(), "探不出就别编");
    }

    #[test]
    fn module_exe_matches_versioned_filename() {
        let dir = tempfile::tempdir().unwrap();
        let mods = dir.path().join("modules");
        std::fs::create_dir_all(&mods).unwrap();
        for v in ["1.0.0", "2.0.0"] {
            let p = mods.join(format!("cover-linux-x86_64-{v}"));
            std::fs::write(&p, b"#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perm = std::fs::metadata(&p).unwrap().permissions();
                perm.set_mode(0o755);
                std::fs::set_permissions(&p, perm).unwrap();
            }
        }
        let svc = PostService::new(ServiceEnv::new(dir.path().join("meta"), &mods));
        let found = svc.module_exe("cover").unwrap();
        assert!(
            found.to_string_lossy().ends_with("2.0.0"),
            "同 id 要选高版本，实得 {}",
            found.display()
        );
        assert!(svc.module_exe("nope").is_none());
    }

    #[test]
    fn retry_uses_exponential_backoff_and_reads_retry_max() {
        let mut n = crate::dag::ReadyNode {
            node_id: "n1".into(),
            module_id: "flaky".into(),
            inputs: Vec::new(),
            params: std::collections::BTreeMap::new(),
            passthrough: false,
        };
        n.params
            .insert("retry_max".to_string(), serde_json::json!(2));
        assert_eq!(retry_max_of(&n), 2, "PipelineStage.options 的 JSON number");
        n.params
            .insert("retry_max".to_string(), serde_json::json!("3"));
        assert_eq!(retry_max_of(&n), 3, "字符串数字也要收");
        n.params
            .insert("retry_max".to_string(), serde_json::json!(-1));
        assert_eq!(retry_max_of(&n), 0, "非法值退到默认 0");

        let cancel = make_cancel_flag();
        let attempts = std::cell::Cell::new(0usize);
        let mut sleeps = Vec::new();
        let outcome = run_node_with_retry(
            2,
            &cancel,
            || {
                let i = attempts.get();
                attempts.set(i + 1);
                if i < 2 {
                    NodeRunOutcome {
                        code: PpExecCode::Error,
                        message: Some("boom".to_string()),
                        outputs: Vec::new(),
                    }
                } else {
                    NodeRunOutcome {
                        code: PpExecCode::Ok,
                        message: None,
                        outputs: vec!["/ok".to_string()],
                    }
                }
            },
            |d, _| sleeps.push(d),
        );
        assert_eq!(attempts.get(), 3, "首次 + 2 次重试");
        assert_eq!(
            sleeps,
            vec![
                std::time::Duration::from_millis(100),
                std::time::Duration::from_millis(200),
            ],
            "退避必须指数增长"
        );
        assert_eq!(outcome.code, PpExecCode::Ok);
    }

    #[cfg(unix)]
    #[test]
    fn failed_node_does_not_abort_sibling_nodes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let mods = dir.path().join("modules");
        std::fs::create_dir_all(&mods).unwrap();
        let exe = mods.join("flaky-linux-x86_64-1.0.0");
        std::fs::write(
            &exe,
            b"#!/bin/sh\necho '{\"code\":\"error\",\"message\":\"boom\",\"outputs\":[]}'\n",
        )
        .unwrap();
        let mut perm = std::fs::metadata(&exe).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&exe, perm).unwrap();

        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video).with_duration(10.0);
        let mut p = Pipeline::new();
        p.push(node("n1", "flaky").with_param("retry_max", serde_json::json!(0)));
        p.push(node("n2", NODE_GEN_SRT));

        let mut info = node_infos()[0].clone();
        info.id = "flaky".to_string();
        let out = svc.run(&req, &|| p.clone(), &lookup_all(vec![info]));
        match out {
            RunOutcome::Failed { reason, ran, .. } => {
                assert!(reason.contains("boom"), "实得 {reason}");
                assert_eq!(ran, 2, "失败节点和兄弟节点都要执行");
            }
            other => panic!("期望 Failed，实得 {other:?}"),
        }
        assert!(
            dir.path().join("a.srt").is_file(),
            "兄弟节点不能因为前一个节点失败被跳过"
        );
        let meta = svc.read_meta(&video).unwrap();
        assert_eq!(meta.status, MetaStatus::PpError);
        let codes: Vec<_> = meta.pp_execution.iter().map(|e| e.result).collect();
        assert!(codes.contains(&Some(PpExecCode::Error)));
        assert!(codes.contains(&Some(PpExecCode::Ok)));
    }

    /// P-12：节点 params 里写错 ffmpeg 转码参数时，运行前审计必须记 Error 并跳过该节点，
    /// 不能真的拉起模块；兄弟节点照常执行。
    #[test]
    fn transcode_params_are_rejected_at_runtime_and_siblings_still_run() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let mods = dir.path().join("modules");
        std::fs::create_dir_all(&mods).unwrap();
        let exe = mods.join("flaky-linux-x86_64-1.0.0");
        let marker = dir.path().join("flaky-ran");
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\ntouch '{}'\necho '{{\"code\":\"ok\",\"outputs\":[]}}'\n",
                marker.display()
            ),
        )
        .unwrap();
        let mut perm = std::fs::metadata(&exe).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&exe, perm).unwrap();

        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video).with_duration(10.0);
        let mut p = Pipeline::new();
        p.push(node("n1", "flaky").with_param(
            "ffmpeg_args",
            serde_json::json!("-i a.mp4 -c:v libx264 b.mp4"),
        ));
        p.push(node("n2", NODE_GEN_SRT));

        let mut info = node_infos()[0].clone();
        info.id = "flaky".to_string();
        let out = svc.run(&req, &|| p.clone(), &lookup_all(vec![info]));
        match out {
            RunOutcome::Failed { reason, ran, .. } => {
                assert!(reason.contains("libx264"), "实得 {reason}");
                assert_eq!(ran, 2, "拦截节点与兄弟节点都进入调度");
            }
            other => panic!("期望 Failed，实得 {other:?}"),
        }
        assert!(
            !marker.exists(),
            "命中转码参数的节点必须被跳过，不能真的拉起模块"
        );
        assert!(
            dir.path().join("a.srt").is_file(),
            "兄弟节点不能被拦截节点拖死"
        );
        let meta = svc.read_meta(&video).unwrap();
        let by_node: BTreeMap<_, _> = meta
            .pp_execution
            .iter()
            .map(|e| (e.node_id.as_str(), e.result))
            .collect();
        assert_eq!(by_node.get("n1"), Some(&Some(PpExecCode::Error)));
        assert_eq!(by_node.get("n2"), Some(&Some(PpExecCode::Ok)));
    }

    /// P-12：合规的 `-c copy` 参数不能被运行时审计误伤，节点照常执行。
    #[test]
    fn copy_only_ffmpeg_params_pass_runtime_audit() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, b"x").unwrap();
        let req = RunRequest::new(&video).with_duration(10.0);
        let mut p = Pipeline::new();
        p.push(
            node("n1", NODE_GEN_SRT)
                .with_param("ffmpeg_args", serde_json::json!("-i a.mp4 -c copy b.mp4")),
        );

        let out = svc.run(&req, &|| p.clone(), &lookup_all(vec![]));
        assert!(out.is_success(), "实得 {out:?}");
        assert!(dir.path().join("a.srt").is_file());
        let meta = svc.read_meta(&video).unwrap();
        assert_eq!(meta.pp_execution[0].result, Some(PpExecCode::Ok));
    }

    /// P-7：`PostService::delete_recording` 是 HTTP DELETE 的生产入口，必须走
    /// PostQueue 四权守卫删掉载体 + 侧车 + meta，不能只 remove_file。
    #[test]
    fn service_delete_recording_removes_video_sidecar_and_meta() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("p7_20240112_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        let cover = dir.path().join("p7_20240112_120000.jpg");
        std::fs::write(&cover, b"img").unwrap();
        write_meta_for_test(&svc, &video, |m| m.status = MetaStatus::Finish);

        let out = svc.delete_recording(&video).unwrap();
        assert_eq!(out, crate::queue::DeleteOutcome::Deleted);
        assert!(!video.exists(), "载体删掉");
        assert!(!cover.exists(), "侧车图一起删");
        assert!(
            !meta_io::meta_path_for(&svc.env().meta_root, &video).exists(),
            "meta 删掉"
        );
    }

    /// P-7：后处理占着 claim 时，生产入口必须经四权守卫先 cancel 后处理、
    /// 等它退出再删；不能在它写盘时硬删。
    #[test]
    fn service_delete_recording_cancels_running_postprocess_then_proceeds() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service(dir.path());
        let video = dir.path().join("p7_busy_20240113_120000.mp4");
        std::fs::write(&video, b"x").unwrap();
        write_meta_for_test(&svc, &video, |m| m.status = MetaStatus::PpRunning);

        let key = svc.key_of(&video);
        let held = svc
            .queue()
            .try_claim(&key, video.to_string_lossy().to_string(), 1)
            .unwrap();
        let flag = held.cancel_flag().unwrap();

        // claim 释放前另一个线程才删文件：模拟后处理收到 cancel 后退出。
        let v2 = video.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            std::fs::remove_file(&v2).unwrap();
            drop(held);
        });

        let out = svc.delete_recording(&video).unwrap();
        handle.join().unwrap();
        assert!(
            flag.load(std::sync::atomic::Ordering::SeqCst),
            "等待删除许可期间必须请求取消后处理"
        );
        assert!(matches!(
            out,
            crate::queue::DeleteOutcome::Deleted | crate::queue::DeleteOutcome::AlreadyDeleted
        ));
        assert!(!meta_io::meta_path_for(&svc.env().meta_root, &video).exists());
    }

    fn write_meta_for_test(svc: &PostService, video: &Path, f: impl FnOnce(&mut VideoMeta)) {
        let mut m = meta_io::ensure_meta(&svc.env().meta_root, video, 1_700_000_000_000).unwrap();
        f(&mut m);
        meta_io::write_meta(&svc.env().meta_root, &mut m, video).unwrap();
    }
}
