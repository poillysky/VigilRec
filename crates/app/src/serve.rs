//! 进程入口：起 HTTP 服务、等信号、优雅关闭。
//!
//! ## 为什么监听在这里而不是 `httpd`
//!
//! `httpd` 只提供 `build_router(state) -> Router`（一个纯函数），不认识
//! `TcpListener`、不认识信号、不认识 `ShutdownCoordinator`。这样它可以在测试里
//! 被 `tower::ServiceExt::oneshot` 直接驱动，不需要真开端口。
//! 监听与关闭是「进程的生命周期」，属于 `app`。
//!
//! ## 优雅关闭的四段（顺序不能换）
//!
//! 1. **先让 serve 收到关闭信号**：`with_graceful_shutdown` 之后不再 accept，
//!    但**已建立的连接会跑完**。SSE 长连接永远不「跑完」，所以后面必须有超时。
//! 2. **取消所有录制任务**：每个房间的 `CancelFlag` 拉起来，写线程才会 `flush`
//!    尾部。直接 `exit` 会丢掉最后几秒——直播录制里那几秒往往正是用户要的。
//! 3. **跑 `ShutdownCoordinator`**：按 `ShutdownPhase` 顺序收尾、关库。
//! 4. **等 serve 真正退出**，超时就放弃（连接可能是 SSE）。
//!
//! 若把第 3 步放到第 2 步之前，coordinator 会在写线程还在写的时候就去关库。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use vigilrec_config::obs::{global_process_sampler, now_wall_ms, SAMPLE_INTERVAL};
use vigilrec_config::status::Liveness;
use vigilrec_httpd::build_router;
use vigilrec_task::TaskSet;

use crate::concurrency::ShutdownPhase;
use crate::lifecycle::{ShutdownCoordinator, ShutdownReason, ShutdownReport};
use crate::wiring::Wired;

/// 关闭时留给「已建立连接跑完」的时间。
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// 关闭时留给写线程 flush 的时间。
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(20);
/// 取消录制后等写线程收尾的时间（要短于 `FLUSH_TIMEOUT`）。
pub const CANCEL_GRACE: Duration = Duration::from_millis(200);

/// 进程采样节拍：默认用 `SAMPLE_INTERVAL`（500ms），可用环境变量覆写。
///
/// 暴露成Env而不是塞进 `config.yml`：采样节拍是排障/压测旋钮，不是业务配置，
/// 不该多一个字段破坏「配置 1:1 对齐旧 Go」的红线。
pub fn process_sample_interval() -> Duration {
    std::env::var("VIGILREC_PROCESS_SAMPLE_INTERVAL_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(SAMPLE_INTERVAL)
}

/// 启动失败。
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("监听地址非法（{bind}）：{detail}")]
    BadBind { bind: String, detail: String },
    #[error("监听 {bind} 失败：{source}")]
    Bind {
        bind: String,
        #[source]
        source: std::io::Error,
    },
    #[error("HTTP 服务异常退出：{0}")]
    Serve(String),
}

/// 解析 `rpc.bind`。
///
/// 支持 `:8080`（全部网卡）、`127.0.0.1:8080`、`[::1]:8080`。
/// `:8080` 这种「只有端口」的写法 `ToSocketAddrs` 不认，要补 `0.0.0.0`。
pub fn normalize_bind(bind: &str) -> Result<String, ServeError> {
    let b = bind.trim();
    if b.is_empty() {
        return Err(ServeError::BadBind {
            bind: bind.to_string(),
            detail: "地址为空".to_string(),
        });
    }
    if let Some(port) = b.strip_prefix(':') {
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return Err(ServeError::BadBind {
                bind: bind.to_string(),
                detail: "端口必须是数字".to_string(),
            });
        }
        return Ok(format!("0.0.0.0:{port}"));
    }
    Ok(b.to_string())
}

/// 启动 staging 恢复（多根逐根）。
///
/// `recover()` 只碰文件系统并返回动作；这里负责把动作写回会话表。任何一步失败
/// 都只告警、不阻断启动——恢复是兜底，不是启动前置条件。
fn recover_staging(wired: &Wired) {
    let sessions = match wired.repo.list_sessions() {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "启动恢复读会话表失败，跳过 staging 恢复");
            return;
        }
    };
    let known: Vec<vigilrec_capture::KnownSession> = sessions
        .iter()
        .map(|s| vigilrec_capture::KnownSession {
            session_id: s.id,
            media_path: PathBuf::from(&s.media_path),
            index_path: PathBuf::from(&s.index_path),
            room: format!("{}/{}", s.platform, s.host_name),
            state: match s.status {
                vigilrec_state::models::SessionStatus::Recording => {
                    vigilrec_capture::SessionState::Recording
                }
                vigilrec_state::models::SessionStatus::Completed => {
                    vigilrec_capture::SessionState::Finalized
                }
                vigilrec_state::models::SessionStatus::Failed => {
                    vigilrec_capture::SessionState::Failed
                }
                // Interrupted / Paused：文件仍在，但不该再被判「正在写」。
                _ => vigilrec_capture::SessionState::Interrupted,
            },
        })
        .collect();

    for root in wired.layout.staging_roots() {
        let damaged = wired.layout.damaged_of(root);
        let (actions, report) = match vigilrec_capture::recover(root, &damaged, &known) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(root = %root.display(), error = %e, "启动 staging 恢复失败");
                continue;
            }
        };
        for action in actions {
            match action {
                vigilrec_capture::RecoveryAction::Updated {
                    session_id,
                    bytes,
                    fragments,
                    mark_interrupted,
                } => {
                    let r = wired.repo.update_session(session_id, |s| {
                        s.total_bytes = bytes;
                        s.segment_count = u64::try_from(fragments).unwrap_or(u64::MAX);
                        if mark_interrupted {
                            s.status = vigilrec_state::models::SessionStatus::Interrupted;
                        }
                    });
                    if let Err(e) = r {
                        tracing::warn!(session_id, error = %e, "启动恢复写会话失败");
                    }
                }
                vigilrec_capture::RecoveryAction::Missing { session_id, .. } => {
                    if let Err(e) = wired.repo.set_session_status(
                        session_id,
                        vigilrec_state::models::SessionStatus::Failed,
                    ) {
                        tracing::warn!(session_id, error = %e, "启动恢复标记缺失会话失败");
                    }
                }
                // 空片/孤儿已由 `recover` 搬进 damaged，这里没有库内动作。
                vigilrec_capture::RecoveryAction::Empty { .. }
                | vigilrec_capture::RecoveryAction::Orphaned { .. } => {}
            }
        }
        match vigilrec_capture::prune_staging(root) {
            Ok(n) if n > 0 => {
                tracing::debug!(root = %root.display(), removed = n, "启动恢复清空目录")
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(root = %root.display(), error = %e, "启动恢复清空目录失败"),
        }
        if report.scanned > 0 || !report.errors.is_empty() {
            tracing::info!(
                root = %root.display(),
                scanned = report.scanned,
                interrupted = report.interrupted,
                orphans = report.orphans,
                missing = report.missing,
                errors = report.errors.len(),
                "启动 staging 恢复完成"
            );
        }
    }
}

/// 跑起来，直到收到关闭信号。
pub async fn serve(wired: Arc<Wired>) -> Result<ShutdownReport, ServeError> {
    // 进程级任务集：本函数起的每条常驻任务都登记在这里，退出时打得出来。
    let tasks = TaskSet::process_global();
    let cfg = wired.store.load_full();
    let bind = normalize_bind(&cfg.rpc.bind)?;
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(|source| ServeError::Bind {
            bind: bind.clone(),
            source,
        })?;
    let local = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| bind.clone());
    tracing::info!(
        addr = %local,
        staging = %wired.layout.staging().display(),
        archive = %wired.layout.archive().display(),
        rooms = cfg.rooms.len(),
        "vigilrecd 已启动"
    );
    // 性能/账号初始化：确保多彩本机设备号在启动时完成生成或旧身份迁移固化
    // （写入 data/secrets/duocai_device_uuid.txt，之后永久复用；不打印值避免泄漏凭据）。
    let _ = vigilrec_sources::adapters::duocai_agora::persisted_device_uuid();

    // 启动 staging 恢复：截断尾部半包、按索引修统计、把孤儿/空片搬 damaged、
    // 清空目录。必须在 finalize/录制之前跑完（docs/03 §5.1）。
    recover_staging(&wired);

    // 重启收尾：上次进程遗留的 Recording/Interrupted 会话先走完归档。
    // running_ids 里的房间正由本进程录制（或已在启动早期拉起），一律跳过。
    let startup_sessions = wired.repo.sessions_needing_finalize().unwrap_or_default();
    // running_ids 过滤：在录房间的媒体与 meta 由录制层持有，启动收尾一个字节都不碰。
    // 把这些房间的媒体路径记下来，孤立清理时对它们保守保留（媒体可能还没落盘）。
    let running_ids = wired.engine.running_ids();
    let protected_videos: Vec<PathBuf> = startup_sessions
        .iter()
        .filter(|s| running_ids.contains(&s.room_id))
        .map(|s| PathBuf::from(&s.media_path))
        .collect();
    let pending = wired.engine.filter_running_sessions(startup_sessions);

    // 启动 meta 修复：崩溃可能留下缺失/损坏的 meta，后处理依赖它。
    // 只对已经从 running_ids 过滤掉的遗留会话动手——正在录的房间 meta 由录制层写，
    // 碰了会和活跃写线程抢同一个文件。
    let meta_root = wired.layout.state_dir().join("meta");
    let legacy_videos: Vec<PathBuf> = pending
        .iter()
        .map(|s| PathBuf::from(&s.media_path))
        .collect();
    let rebuilt = vigilrec_state::reconcile::rebuild_meta_for_videos(&meta_root, &legacy_videos);
    if rebuilt.rebuilt > 0 || rebuilt.failed > 0 {
        tracing::info!(
            checked = rebuilt.checked,
            rebuilt = rebuilt.rebuilt,
            failed = rebuilt.failed,
            "启动 meta 修复完成"
        );
    }

    // S-7：启动期孤立 meta 清理接进扫描路径。protected_videos 来自 running_ids 过滤，
    // 在录房间即便媒体暂时不存在也保守保留；其余按 §8.3 只认 video_path 存在性。
    let orphan = vigilrec_state::reconcile::cleanup_orphan_meta_protecting(
        &meta_root,
        i64::try_from(now_wall_ms()).unwrap_or(0),
        &protected_videos,
    );
    if orphan.deleted > 0 || orphan.tmp_removed > 0 || !orphan.errors.is_empty() {
        tracing::info!(
            scanned = orphan.scanned,
            deleted = orphan.deleted,
            tmp_removed = orphan.tmp_removed,
            empty_dirs = orphan.empty_dirs,
            errors = orphan.errors.len(),
            "启动孤立 meta 清理完成"
        );
    }

    // 启动收尾 + 补合并一定放后台，且不能同步 await：
    //
    // 收尾链路会跑 ffmpeg 直拼 + 成品质量抽检（`blackdetect` 全解码），一个
    // 1GB 级成品就要几分钟。同步 await 会把 `axum::serve` 挡在启动流程后面：
    // 端口已经 bind（TCP 能连上），但没有任何 accept，所有请求包括 `/healthz`
    // 都只能干等，前端与探针表现为「服务假死」。
    //
    // 两件事放同一个任务里顺序执行：先收尾遗留会话（`sessions_needing_finalize`），
    // 再补合并「run 已收尾但未合并」的分片。合并侧由房间级 `merge_gate` 串行化，
    // 与录制中的滚动合并不会并发碰同一批分片。
    tasks.spawn("startup-finalize", {
        let engine = wired.engine.clone();
        async move {
            let finalized = engine.finalize_startup_sessions(pending).await;
            if !finalized.is_empty() {
                tracing::info!(count = finalized.len(), "启动收尾完成");
            }
            let n = engine.merge_pending_runs().await;
            if n > 0 {
                tracing::info!(count = n, "启动补合并完成");
            }
            // 被强杀时遗留的合并临时目录（非空，空目录清理管不到）在这里收掉，
            // 否则界面上会一直挂着「清不掉的空间文件夹」。
            let swept = engine.sweep_staging_temps();
            if swept > 0 {
                tracing::warn!(count = swept, "启动清理遗留合并临时目录完成");
            }
        }
    });

    // 启动后处理任务恢复（对齐参考实现 recovery.rs 4a/4b）：
    // 4a 把上次进程崩溃时停在 Running、心跳已超时的任务重排回 Pending（不清 cursor，
    //    已完成节点不重跑）；
    // 4b 给「成品已落盘、但没有任何任务」的死链补一条 Pending 任务（只补文件确实还在
    //    的，避免僵尸失败任务）。
    // 之后立刻消费所有 Pending：反查房间跑一遍 run_post 并标 Done/Failed——否则补出来
    // 的任务没人消费，又变成新的僵尸。放后台，别阻塞 HTTP 起来。
    tasks.spawn("startup-post-recover", {
        let engine = wired.engine.clone();
        let repo = wired.repo.clone();
        async move {
            let now = i64::try_from(now_wall_ms()).unwrap_or(0);
            // STALE：心跳超 5 分钟没更新的 Running 判死。
            const STALE_MS: i64 = 5 * 60 * 1000;
            match repo.requeue_stale_tasks(now, STALE_MS) {
                Ok(ids) if !ids.is_empty() => {
                    tracing::info!(count = ids.len(), "启动重排超时任务完成")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "启动重排超时任务失败"),
            }
            match repo.backfill_artifact_tasks(now) {
                Ok(ids) if !ids.is_empty() => {
                    tracing::info!(count = ids.len(), "启动补建后处理任务完成")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "启动补建后处理任务失败"),
            }
            let n = engine.resume_pending_post_tasks().await;
            if n > 0 {
                tracing::info!(count = n, "启动补后处理完成");
            }
        }
    });

    // 编排循环：进程起来就开始 reconcile，不等 HTTP 请求。
    //
    // 用独立的 `CancelFlag` 而不是 `engine.stop_all()` 一起停：先停调度（不再
    // 开新录），再停录制（flush 已开的），顺序反了会在关闭过程中又开一场新的。
    let scheduler_cancel = vigilrec_capture::CancelFlag::new();
    let mut scheduler_task = tasks.spawn("scheduler", {
        let sched = wired.scheduler.clone();
        let cancel = scheduler_cancel.clone();
        async move { sched.run(cancel).await }
    });

    // 进程级采样：本进程 / ffmpeg 子进程 / 后处理插件分账（17§13.1）。
    // 这是 ProcessSampler 进入生产的唯一驱动点；接入层只读它写下的 last()。
    // 用独立的 CancelFlag 关闭，和调度循环分开：采样只是读 /proc，不需要
    // 走「先停调度再停录制」的顺序，关闭时直接拉 flag 即可。
    let process_cancel = vigilrec_capture::CancelFlag::new();
    let mut process_task = tasks.spawn("process-sampler", {
        let sampler = global_process_sampler().clone();
        let cancel = process_cancel.clone();
        async move {
            let mut tick = tokio::time::interval(process_sample_interval());
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tick.tick() => {
                        let at = i64::try_from(now_wall_ms()).unwrap_or(0);
                        // sysinfo 刷新是阻塞的，丢到 blocking 池，别堵住 async worker。
                        let s = sampler.clone();
                        let _ = tokio::task::spawn_blocking(move || { s.sample(at); }).await;
                    }
                }
            }
        }
    });

    // 磁盘生命周期循环（L15-4）：探域水位 + 按留存策略清扫。
    //
    // 与调度循环共用 `scheduler_cancel`：关闭时「先停调度再停录制」的顺序对
    // 磁盘循环同样成立——它只读状态库、只删无主文件，跟着调度一起停即可，
    // 不需要独立阶段（它没有正在写的分片要 flush）。
    let mut disk_task = tasks.spawn("disk-guard", {
        let wired = wired.clone();
        let cancel = scheduler_cancel.clone();
        async move { crate::disk_guard::run(wired, cancel).await }
    });

    // 后处理自适应并发（AIMD，对齐参考 `girlscam` post worker_loop 的负载采样 →
    // observe_pressure）。采样走全局 `LoadSampler`（已在别处驱动/可按需快照），
    // 每次快照喂给 PostService：CPU 高压乘性退避、内存临界压到 1、宽裕时加性增。
    // `adaptive_concurrency` 关闭则本任务空转（不采样、不改并发）。跟调度一起停。
    let mut aimd_task = tasks.spawn("post-aimd", {
        let post = wired.post.clone();
        let store = wired.store.clone();
        let cancel = scheduler_cancel.clone();
        async move {
            let sampler = vigilrec_config::obs::global_sampler().clone();
            let mut tick = tokio::time::interval(SAMPLE_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tick.tick() => {
                        let cfg = store.load_full();
                        // `post.workers` 热更新：上限变化时重置信号量；关闭自适应时
                        // 恢复配置值，避免之前被 AIMD 压低的许可永远不回升。
                        post.set_max_permits(cfg.post.workers.max(1) as usize);
                        if !cfg.post.adaptive_concurrency {
                            post.restore_configured_permits();
                            continue;
                        }
                        let snap = sampler.snapshot();
                        // LoadSample.cpu 是 0..1 比例 → PressureSample 要 0..100。
                        // mem 是「已用」比例 → mem_available_ratio = 1 - used。
                        let cpu_pct = (snap.cpu * 100.0) as f32;
                        let mem_avail = (1.0 - snap.mem).clamp(0.0, 1.0) as f32;
                        let sample =
                            vigilrec_post::PressureSample::new(cpu_pct, mem_avail);
                        let (before, after) = post.observe_pressure_with(
                            sample,
                            cfg.post.cpu_high_pct as f32,
                            cfg.post.cpu_low_pct as f32,
                        );
                        if before != after {
                            tracing::info!(
                                before,
                                after,
                                cpu = %format!("{:.0}%", cpu_pct),
                                "后处理并发自适应调整"
                            );
                        }
                    }
                }
            }
        }
    });

    // PX-6 周期代理探测：低频探测三腿 → 出口漂移告警 + `/api/proxy/status` 缓存。
    //
    // 只探「配置了代理」的腿：直连腿没有「出口被换掉」的风险，探它纯属对外
    // 多发请求。首轮 `interval` 立即触发，重启后状态页马上就有最近一次结果。
    // 跟调度一起停：它只读配置、发诊断请求，没有要 flush 的本地状态。
    let mut proxy_probe_task = tasks.spawn("proxy-probe", {
        let st = wired.state.clone();
        let cancel = scheduler_cancel.clone();
        async move {
            // 开关关闭就整条不进循环：`periodic_probe: false` 时后台探测彻底停，
            // 只剩手工探活与业务真实失败告警。
            if !st.config.store().load_full().net.periodic_probe {
                // 关掉周期探测就没有新的水位来源，清回 Normal，避免上次的降档一直挂着。
                vigilrec_net::set_network_pressure(
                    vigilrec_net::NetworkPressure::Normal,
                );
                cancel.cancelled().await;
                return;
            }
            let mut tick =
                tokio::time::interval(vigilrec_httpd::proxy_api::periodic_probe_interval());
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tick.tick() => {
                        // 三腿取「最差」水位：任何一条腿崩了，录制侧都不该把并发开满。
                        let mut levels: Vec<vigilrec_net::NetworkPressure> = Vec::new();
                        for leg in vigilrec_net::ProxyLeg::ALL {
                            if st.legs.configured(leg).is_direct() {
                                continue;
                            }
                            let out = vigilrec_httpd::proxy_api::probe_leg(&st, leg, false, None).await;
                            levels.push(vigilrec_net::NetworkPressure::from_probe(
                                out.ok,
                                out.latency_ms,
                            ));
                            if !out.ok {
                                tracing::warn!(
                                    leg = leg.as_str(),
                                    failure = %out.failure,
                                    "周期代理探测失败"
                                );
                            }
                        }
                        if !levels.is_empty() {
                            let level = vigilrec_net::worst_network_pressure(levels);
                            if vigilrec_net::set_network_pressure(level) {
                                tracing::info!(
                                    pressure = ?level,
                                    "网络压力水位变化：录制侧分片并发按水位否决"
                                );
                            }
                        } else {
                            // 所有腿都改成直连后不再有探测样本，水位必须清回 Normal。
                            vigilrec_net::set_network_pressure(
                                vigilrec_net::NetworkPressure::Normal,
                            );
                        }
                    }
                }
            }
        }
    });

    // 平台插件检查更新：启动立即检查一次，之后按 check_interval_hours 周期检查；
    // 未配置 plugins.index_url 或 auto_update=false 时不做网络请求（手动检查仍可用）。
    tasks.spawn("platform-plugins", {
        let st = wired.state.clone();
        let store = wired.store.clone();
        let cancel = scheduler_cancel.clone();
        async move {
            loop {
                if cancel.is_cancelled() {
                    break;
                }
                let cfg = store.load_full();
                let url = cfg.plugins.index_url.trim().to_string();
                if !url.is_empty() && cfg.plugins.auto_update {
                    if let Some(plugins) = st.plugins.clone() {
                        let http: Arc<dyn vigilrec_net::HttpClient> =
                            st.legs.client(vigilrec_net::ProxyLeg::Api);
                        match plugins.update_from_index(&url, &http).await {
                            Ok(rep) => tracing::info!(
                                checked = rep.checked,
                                updated = rep.updated.len(),
                                skipped = rep.skipped,
                                failed = rep.failed.len(),
                                "平台插件检查完成"
                            ),
                            Err(e) => tracing::warn!(
                                error = %e,
                                "平台插件检查失败，保留本地旧版/内置 1.0.0"
                            ),
                        }
                    }
                }
                let hours = cfg.plugins.check_interval_hours;
                if hours == 0 {
                    cancel.cancelled().await;
                    break;
                }
                let sleep = Duration::from_secs(hours.saturating_mul(3600).max(60));
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(sleep) => {}
                }
            }
        }
    });

    let mut app = build_router(wired.state.clone());
    // 转推端点（L7-9）**必须在鉴权层外**——播放器 `<video src>`、ffplay 与
    // Rex 模块不能带自定义登录头。路由常驻挂载，handler 内按当前配置热判断
    // `relay.enabled`（关闭返回 503）；`relay.token` 非空时校验 query/header。
    // 独立 `relay.bind` 监听仍在启动时按配置决定是否拉起。
    if cfg.relay.enabled {
        let bind = cfg.relay.effective_bind();
        match crate::relay::start_listener(wired.relay.clone(), &bind).await {
            Ok(port) => tracing::info!(port, bind = %bind, "转推端点已启动"),
            Err(e) => {
                // 绑不上不阻断启动：录制是主功能，转推是可选附加。
                tracing::warn!(bind = %bind, "转推端点绑定失败，转推不可用：{e}");
            }
        }
    }
    app = app.merge(crate::relay::stream_router(wired.relay.clone()));
    // 关闭信号通道：serve 等它，信号处理也等它。
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        // 接收端被 drop 时这里也会返回，等于「不等了，直接关」。
        let _ = rx.await;
    });
    let mut server_task = tasks.spawn("http-serve", async move { server.await });

    // 等信号；期间若 serve 自己退出（端口被抢、内部错误），直接返回。
    let reason = tokio::select! {
        r = wait_for_signal() => r,
        joined = &mut server_task => {
            let detail = match joined {
                Ok(Ok(())) => "服务在收到信号前自行退出".to_string(),
                Ok(Err(e)) => e.to_string(),
                Err(e) => format!("服务任务 panic：{e}"),
            };
            scheduler_cancel.cancel();
            process_cancel.cancel();
            return Err(ServeError::Serve(detail));
        }
    };
    tracing::info!(reason = reason.as_str(), "收到关闭信号，开始优雅关闭");

    // 关停静音代理降级：下面会主动取消在途请求，连接是被**我们自己**掐断的，
    // `connect`/`timeout` 失败属于预期。不静音的话每次重启都会在事件流里留一条
    // 「代理质量下降」（且落盘持久化，重启后仍可见），纯噪音。
    wired.engine.mute_proxy_degrade();

    // 第 0 段：先广播组取消。常驻任务各自有 `CancelFlag`，但「兜底计时器」这类
    // 短命任务没有自己的取消源（例：`start-permit-release` 要睡满 60 秒才放行
    // 同平台下一场）。不广播的话，关闭前任何一次开录都会在退出清单里留下一条
    // 睡着的任务，把「退出时登记表为空」这条判据变成噪声。
    tasks.cancel();

    // 第 1 段：停止 accept（已建立的连接继续跑）。
    let _ = tx.send(());

    // 第 2 段：先停调度（不再开新录），再取消已开的录制。
    scheduler_cancel.cancel();
    // 进程采样跟着一起停：它没有写盘任务，取消后回收句柄即可。
    process_cancel.cancel();
    if tokio::time::timeout(DRAIN_TIMEOUT, &mut process_task)
        .await
        .is_err()
    {
        tracing::warn!("进程采样任务未在超时内退出");
        process_task.abort();
    }
    if tokio::time::timeout(DRAIN_TIMEOUT, &mut scheduler_task)
        .await
        .is_err()
    {
        tracing::warn!("编排循环未在超时内退出");
        scheduler_task.abort();
    }
    // 磁盘循环同样在 `scheduler_cancel` 上，这里只是回收任务句柄。
    if tokio::time::timeout(DRAIN_TIMEOUT, &mut disk_task)
        .await
        .is_err()
    {
        tracing::warn!("磁盘生命周期循环未在超时内退出");
        disk_task.abort();
    }
    // AIMD 采样任务同在 `scheduler_cancel` 上，回收句柄即可（无正在写的状态）。
    if tokio::time::timeout(DRAIN_TIMEOUT, &mut aimd_task)
        .await
        .is_err()
    {
        tracing::warn!("后处理自适应并发循环未在超时内退出");
        aimd_task.abort();
    }
    // 周期代理探测同在 `scheduler_cancel` 上，回收句柄即可。
    if tokio::time::timeout(DRAIN_TIMEOUT, &mut proxy_probe_task)
        .await
        .is_err()
    {
        tracing::warn!("周期代理探测未在超时内退出");
        proxy_probe_task.abort();
    }
    let stopped = wired.engine.stop_all();
    if stopped > 0 {
        tracing::info!(rooms = stopped, "已取消在跑的录制任务");
        tokio::time::sleep(CANCEL_GRACE).await;
    }

    // 第 3 段：按阶段收尾。
    let report = build_coordinator(&wired).run(reason);
    tracing::info!(summary = %report.summary(), "关闭完成");

    // 第 4 段：等 serve 真正退出。SSE 连接会拖到超时，这是预期行为。
    if tokio::time::timeout(DRAIN_TIMEOUT, &mut server_task)
        .await
        .is_err()
    {
        tracing::warn!(
            secs = DRAIN_TIMEOUT.as_secs(),
            "HTTP 连接未在超时内排空，放弃等待"
        );
        server_task.abort();
    }

    // 第 5 段：等登记任务真正退出。`stop_all` 只落取消标志，房间任务还要封片、
    // flush 写队列、跑收尾 ffmpeg；`CANCEL_GRACE` 只够让它们在调度点醒来。
    // 按 docs/01 §11.1 的关闭顺序：取消标志 → 组内统一预算等待 → 超预算才 abort。
    // 不等这一步，「退出时仍有登记任务」会把「正在正常收尾」误报成异常。
    let outcome = tasks.shutdown(DRAIN_TIMEOUT).await;
    if outcome.aborted.is_empty() {
        if outcome.finished > 0 {
            tracing::info!(
                finished = outcome.finished,
                elapsed_ms = outcome.elapsed_ms,
                "关闭时收拢残留任务"
            );
        }
    } else {
        tracing::warn!(
            aborted = ?outcome.aborted,
            elapsed_ms = outcome.elapsed_ms,
            "任务未在关闭预算内退出，已中止"
        );
    }

    // 退出前枚举登记表：残留任务意味着某条链没走完自己的收尾。这条日志是
    // 「进程退出可枚举所有在跑任务」的落点，排障从这里开始而不是猜。
    let leftover = vigilrec_task::all_tasks();
    if leftover.is_empty() {
        tracing::info!("退出时登记表为空，无残留任务");
    } else {
        let names: Vec<String> = leftover
            .iter()
            .map(|t| format!("{}:{}#{}", t.group, t.name, t.id))
            .collect();
        tracing::warn!(
            count = leftover.len(),
            tasks = %names.join(", "),
            "退出时仍有登记任务"
        );
    }
    Ok(report)
}

/// 组装关闭协调器。
fn build_coordinator(wired: &Wired) -> ShutdownCoordinator {
    let liveness: Arc<Liveness> = wired.state.liveness.clone();
    let repo = wired.repo.clone();
    ShutdownCoordinator::new()
        .with_liveness(liveness)
        .on(ShutdownPhase::StopProbing, || Ok(()))
        .on(ShutdownPhase::StopFetching, || Ok(()))
        .on(ShutdownPhase::FlushWrites, move || {
            // redb 每次写都是事务提交，这里只是把 WAL 收干净。
            // 真正的写线程 flush 由 `stop_all` + `CANCEL_GRACE` 完成。
            let _ = &repo;
            Ok(())
        })
        .on(ShutdownPhase::Finalize, || Ok(()))
        .on(ShutdownPhase::CommitState, || Ok(()))
}

/// 等 Ctrl-C 或 SIGTERM。
async fn wait_for_signal() -> ShutdownReason {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "SIGTERM 监听注册失败，只等 Ctrl-C");
                let _ = tokio::signal::ctrl_c().await;
                return ShutdownReason::Signal;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => ShutdownReason::Signal,
            _ = term.recv() => ShutdownReason::Signal,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        ShutdownReason::Signal
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::fs;
    use vigilrec_state::meta::{meta_path_for, write_meta, VideoMeta};
    use vigilrec_state::reconcile::cleanup_orphan_meta_protecting;

    #[test]
    fn bare_port_becomes_all_interfaces() {
        assert_eq!(normalize_bind(":8080").unwrap(), "0.0.0.0:8080");
    }

    #[test]
    fn explicit_host_is_kept() {
        assert_eq!(
            normalize_bind("127.0.0.1:18080").unwrap(),
            "127.0.0.1:18080"
        );
        assert_eq!(normalize_bind("[::1]:9000").unwrap(), "[::1]:9000");
    }

    #[test]
    fn bad_binds_are_rejected() {
        assert!(normalize_bind("").is_err());
        assert!(normalize_bind(":abc").is_err());
        assert!(normalize_bind(":").is_err());
    }

    #[test]
    fn timeouts_leave_room_for_flush() {
        // `Duration` 的比较不是 const fn，只能运行时断言。
        assert!(FLUSH_TIMEOUT >= DRAIN_TIMEOUT);
        assert!(CANCEL_GRACE < FLUSH_TIMEOUT);
    }

    #[test]
    fn startup_orphan_cleanup_protects_running_media_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let now = i64::try_from(now_wall_ms()).unwrap_or(0);

        // 在录房间：媒体还没落盘，video_path 指向不存在路径 → 必须保守保留
        let running_video = root.join("running_20240101_120000.mp4");
        let mut running_meta = VideoMeta::new(1, running_video.to_string_lossy().to_string());
        write_meta(root, &mut running_meta, &running_video).unwrap();

        // 真孤立：不在保护集合，媒体不存在 → 删除
        let ghost_video = root.join("ghost_20240101_130000.mp4");
        let mut ghost_meta = VideoMeta::new(2, ghost_video.to_string_lossy().to_string());
        write_meta(root, &mut ghost_meta, &ghost_video).unwrap();

        let report =
            cleanup_orphan_meta_protecting(root, now, std::slice::from_ref(&running_video));
        assert_eq!(report.deleted, 1, "只删不在保护集合里的孤立 meta");
        assert_eq!(report.kept, 1);
        assert!(meta_path_for(root, &running_video).exists());
        assert!(!meta_path_for(root, &ghost_video).exists());
    }

    #[test]
    fn startup_orphan_cleanup_keeps_conservative_cases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let now = i64::try_from(now_wall_ms()).unwrap_or(0);

        // 解析失败 → 无法判定归属，保留
        fs::write(root.join("broken.json"), b"{not json").unwrap();
        // 缺 video_path 的老 meta → 无法判定，保留
        fs::write(
            root.join("old.json"),
            r#"{"meta_version":2,"status":"finish","started_at":1,"size_bytes":0,
                "segments_downloaded":0,"segments_failed":0}"#,
        )
        .unwrap();
        // video_path 存在 → 保留
        let alive = root.join("alive_20240101_120000.mp4");
        fs::write(&alive, b"data").unwrap();
        let mut m = VideoMeta::new(3, alive.to_string_lossy().to_string());
        write_meta(root, &mut m, &alive).unwrap();

        let report = cleanup_orphan_meta_protecting(root, now, &[]);
        assert_eq!(report.kept, 3, "判据不变：解析失败/缺路径/路径存在都保留");
        assert_eq!(report.deleted, 0);
        assert!(root.join("broken.json").exists());
        assert!(root.join("old.json").exists());
    }
}
