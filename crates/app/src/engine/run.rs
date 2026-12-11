use super::helpers::*;
use super::*;

use vigilrec_task::TaskSet;

/// 给单文件切分阈值加 ±10% 的稳定抖动（按房间 id）。
///
/// `max_duration` 对所有房间相同，若不动，同平台多房间会在同一秒一起切分/
/// 重解析，形成一次集中请求；按房间散开可削平这个尖峰。同一房间的各个 part
/// 用同一个值，不会在接缝处放大差异。
fn jittered_split_secs(base: i64, room_id: &str) -> i64 {
    if base <= 0 {
        return base;
    }
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    room_id.hash(&mut h);
    let pct = (h.finish() % 21) as i64 - 10;
    (base + base.saturating_mul(pct) / 100).max(1)
}

impl Engine {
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
        let token = self.next_job_token();
        {
            let mut jobs = self.rooms.jobs.lock();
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
            let (allowed, share) = quota_allows(
                max,
                platform_quota(&cfg, &room.platform, max),
                &per,
                room.platform.as_str(),
            );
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
                    token,
                },
            );
        }
        let engine = self.clone();
        let id = room_id.to_string();
        TaskSet::process_global().spawn(format!("room-run:{id}"), async move {
            let stop_check = cancel.clone();
            let result = engine.clone().run_room(&id, cancel, force, token).await;
            // 无论成功/失败/取消，都要释放同平台启动许可（正常路径已在
            // 进入 Recording 时提前释放；按 token 只释放本场的，幂等兜底）。
            engine.rooms.release_start_if(&id, token);
            // 记录本场结束时刻：平台下播状态常滞后数十秒，若不冷却，调度会
            // 把同一场直播反复重开成一堆碎文件。用户主动 stop 不算。
            if !stop_check.is_cancelled() {
                engine.rooms.note_session_end(&id);
            }
            // 只摘自己的句柄：stop 后立刻重开时，旧任务仍在收尾，不能把新任务的
            // 句柄删掉（否则 is_running 变假 → 调度再开一场，且 stop 取消不了）。
            {
                let mut jobs = engine.rooms.jobs.lock();
                if jobs.get(&id).map(|h| h.token) == Some(token) {
                    jobs.remove(&id);
                }
            }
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
                    let streak = engine.rooms.bump_no_media(&id);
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
                        // FC2 死 token：起录撞并发 control WS 的陪跑死 token，子清单
                        // /分片全 403、0 字节收尾；退避后再起录通常即拿到活 token
                        // 成功，属自愈型瞬时错误。走软失败（Backoff + WARN，不写面板
                        // 红字、不 5 分钟冷却），避免闪红 PermanentError。
                        | "fc2.dead_token"
                ) {
                    // 平台接口偶发失败 / AP 临时不给节点：这些会自愈，**不写
                    // 面板错误**（否则一条过期红字会一直挂着），只记 WARN 和
                    // 软失败时刻，由调度器按连续次数指数退避。
                    let streak = engine.rooms.bump_resolve_fail(&id);
                    engine.rooms.note_soft_error(&id);
                    // 软失败不写面板红字（避免过期错误一直挂着），但运行态必须
                    // 如实标成 Backoff：否则「在线 + 已武装」的房间在退避期间
                    // 会一直显示「等待开播」，看起来像卡死。
                    engine.runtime.update(&id, |v: &mut RoomRuntimeView| {
                        v.state = "Backoff".to_string();
                    });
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
                engine.rooms.reset_no_media(&id);
                engine.rooms.reset_resolve_fail(&id);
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
        token: u64,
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
        // 同平台启动串行：每平台一把容量 1 的许可，不同平台天然并行。
        // 许可在本场进入 `Recording` 时释放（见 `set_state`），因此下一场一定
        // 等上一场真正开始录制；失败/取消/超时由收尾与看门狗释放，避免卡死。
        let platform = room.platform.clone();
        self.set_state(room_id, "Starting");
        let sem = self.rooms.platform_start_sem(&platform);
        let permit = tokio::select! {
            p = sem.acquire_owned() => p.map_err(|e| {
                ("start_queue_closed".to_string(), format!("启动队列已关闭：{e}"))
            })?,
            _ = cancel.cancelled() => return Ok(()),
        };
        // 同平台最小间隔（`recorder.start_gate_seconds`）：上一场进入录制后
        // 至少隔这么久再开下一场。不同平台各自计时，互不影响。
        //
        // FC2 单 Cookie 并发 control WS 有上限（超限者拿「陪跑死 token」→ 子清单/
        // 分片全 403，见 `fc2_ws_keepalive` 模块注释）。即便闸门把那场挡进排队，
        // 冷启时若多场在本处「加载」阶段挤在一起、几乎同时逼近 `Recording`，
        // 排队者紧接着获准、再同时进入，仍会短时超上限产生头几秒 403 瞬态。
        // 故对 fc2 额外抬高启动间隔到 `FC2_MIN_START_GAP_MS`，让各房像真实观战
        // 一样「一个一个」拉开进入录制——逐个拿到活 token，一起录不打架。
        if !self.rooms.is_split_continue(room_id) {
            let mut gate_ms = cfg.recorder.start_gate_seconds.max(0).saturating_mul(1_000);
            if platform == "fc2" {
                gate_ms =
                    gate_ms.max(vigilrec_sources::adapters::fc2_ws_keepalive::FC2_MIN_START_GAP_MS);
            }
            loop {
                let waited =
                    Self::ts_ms().saturating_sub(self.rooms.last_platform_release(&platform));
                let wait = gate_ms.saturating_sub(waited);
                if wait <= 0 {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(
                        u64::try_from(wait).unwrap_or(0),
                    )) => {}
                    _ = cancel.cancelled() => return Ok(()),
                }
            }
        }
        self.rooms
            .stash_start_permit(room_id, &platform, permit, token);
        {
            // 兜底：启动阶段异常卡住时强制放行同平台下一场。
            let eng = self.clone();
            let id = room_id.to_string();
            TaskSet::process_global().spawn("start-permit-release", async move {
                tokio::time::sleep(Duration::from_millis(START_HANDOFF_TIMEOUT_MS)).await;
                eng.rooms.release_start_if(&id, token);
            });
        }
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        let ctx = self.adapter_ctx(&cfg, &room, &profile, client.clone());
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };

        // FC2：control WS 守护必须在**探测之前**建立。
        // probe 内部（`stream_missing`→`fetch_playlist`）若此时无守护会自开一条短
        // control WS、拿到即关；紧接着 resolve/acquire 再开第二条 WS，两条同 cookie
        // 的 control WS 并发重叠 → 服务端按多连接（4512）互踢，或给后来者「陪跑死
        // token」（master 200、子清单/分片全 403）。先 acquire 守护，probe/resolve
        // 全程复用守护独占的 WS，从探测起就不打架。非 fc2 平台返回 None，零成本。
        let _fc2_keepalive =
            vigilrec_sources::adapters::fc2_ws_keepalive::Fc2Keepalive::acquire_for_url(
                &ctx, &room.url,
            )
            .await;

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
        if !force || probe.live() {
            self.set_live(
                room_id,
                probe.status,
                probe.flags.contains(vigilrec_sources::ProbeFlags::POINT),
            );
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
        if !probe.live() {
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
                self.rooms.clear_no_publisher(room_id);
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
        if probe.live() {
            if let Some(learning) = self.schedule.get() {
                learning.record(room_id, Self::ts_ms());
            }
        }

        self.set_state(room_id, "Resolving");
        // FC2 守护已在探测前建立（见上方 acquire_for_url），resolve 的清单请求
        // 直接走守护常开的 WS，不再自开第二条把 token 弄死。
        let plan = match adapter.resolve(&ctx, &probe).await {
            Ok(p) => p,
            // 探测与解析之间主播正好下播 / 房间被平台回收：这是正常下线，
            // 不是错误。按离线收尾，避免每轮开始录制都刷一次「分层错误」。
            Err(SourceError::Offline) => {
                self.set_live(room_id, LiveStatus::Offline, false);
                self.push_event(
                    EventLevel::Info,
                    NotifyCategory::Recording,
                    "room.offline",
                    room_id,
                );
                self.rooms.clear_no_publisher(room_id);
                self.clear_error(room_id);
                self.rooms.reset_resolve_fail(room_id);
                return Ok(());
            }
            Err(e) => {
                let code = source_error_code(&e);
                return Err((code, format!("解析失败：{e}")));
            }
        };
        // 解析成功：上游连续失败计数清零（后续若会话失败是另一类问题）。
        self.rooms.reset_resolve_fail(room_id);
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
        // 该房间实际落根（多 staging 根按 `<platform>/<host>` 稳定哈希）。
        // 水位按**根**判：一根满只停落在这根上的房间；archive 单根共享，满了才全局停。
        let disk_root = layout.root_for(&room.platform, &host).to_path_buf();

        if self.rooms.disk_low_archive() || self.rooms.disk_low_at(&disk_root) {
            let why = if self.rooms.disk_low_archive() {
                "archive 根磁盘低水位".to_string()
            } else {
                format!("staging 根 {} 磁盘低水位", disk_root.display())
            };
            self.alert(
                AlertKind::PermanentError,
                room_id,
                &format!("{why}，暂停新录制"),
            )
            .await;
            return Err(("disk_low".to_string(), why));
        }
        // 录制中周期复查：**只**看本房间落根的 staging 是否到 Stop。
        // archive 是全局单根、满了只由调度侧停新会话，绝不在这里掐在录会话——
        // 那会在 archive 短暂低水位时把全机在录房间集体 cancel（见
        // `disk_guard.rs` 模块注释「为什么不在这里停录制」）。
        // staging 根满了则本房间已写不进去，此时受控收尾比裸写错误更稳。
        let wd_cancel = cancel.clone();
        let wd_engine = Arc::clone(&self);
        let wd_root = disk_root.clone();
        let _disk_wd = DiskWatchdog(
            TaskSet::process_global().spawn("disk-watchdog", async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(10));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    if wd_cancel.is_cancelled() {
                        return;
                    }
                    if wd_engine.rooms.disk_low_at(&wd_root) {
                        tracing::error!(
                            root = %wd_root.display(),
                            "staging 磁盘低水位，取消本房间录制以安全收尾"
                        );
                        wd_cancel.cancel();
                        return;
                    }
                }
            }),
        );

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
        let agora_refresh: vigilrec_agora::session::TokenRefresh = {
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
                            Ok(vigilrec_agora::session::SessionPlan {
                                app_id: p.app_id,
                                channel: p.channel,
                                token: p.token,
                                uid: p.uid,
                                uid_str: p.uid_str,
                                string_uid: p.string_uid,
                            })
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

        // FC2 control WS 守护已在上面 `resolve` 之前 acquire（`_fc2_keepalive`），
        // 此处 guard 仍在作用域内、存活到本场录制结束，无需重复获取。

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
                                    // 整条 run 没有任何媒体落盘（P01 文件从未创建）：
                                    // 判 Failed，不能留下「录制成功但 0 字节」的假成功。
                                    let status = if rec.id == session.id && r.bytes == 0 {
                                        SessionStatus::Failed
                                    } else {
                                        SessionStatus::Completed
                                    };
                                    let _ = self
                                        .repo
                                        .finish_session(rec.id, now, bytes, fragments, status);
                                }
                            }
                        }
                        // `final_media` 取 part0 的最终路径：关闭合并时驱动会在
                        // 首次切分前把 part0 改名 `-P01`，入口 `paths.media` 已失效。
                        let part0_final = result
                            .as_ref()
                            .ok()
                            .and_then(|r| r.parts.first())
                            .map(|p| p.media_path.clone())
                            .unwrap_or_else(|| paths.media.clone());
                        result.map(|r| Recorded {
                            session_id: session.id,
                            bytes: r.bytes,
                            fragments: r.fragments,
                            final_media: part0_final,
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
                        // `final_media` 取 part0 的最终路径（关闭合并切分后 part0
                        // 可能已改名 `-P01`，入口 `paths.media` 会失效）。
                        let part0_final = result
                            .as_ref()
                            .ok()
                            .and_then(|r| r.parts.first())
                            .map(|p| p.media_path.clone())
                            .unwrap_or_else(|| paths.media.clone());
                        result.map(|r| Recorded {
                            session_id: session.id,
                            bytes: r.bytes,
                            fragments: r.fragments,
                            final_media: part0_final,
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
                        let progress_slot: vigilrec_bigo::native_driver::ProgressSlot =
                            Arc::new(std::sync::Mutex::new(None));
                        let finished_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
                        let hook_finished = Arc::clone(&finished_bytes);
                        let on_part: Option<vigilrec_bigo::native_driver::PartHook> =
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
                        let refresh: Option<vigilrec_bigo::native_driver::NativeRefresh> = {
                            let refresh_engine = Arc::clone(&self);
                            let refresh_room_id = room_id.to_string();
                            Some(std::sync::Arc::new(move || {
                                let engine = Arc::clone(&refresh_engine);
                                let rid = refresh_room_id.clone();
                                let fut: std::pin::Pin<
                                    Box<
                                        dyn std::future::Future<
                                                Output = vigilrec_bigo::native_driver::NativeRefreshOutcome,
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
                                            return vigilrec_bigo::native_driver::NativeRefreshOutcome::Ended;
                                        }
                                    }
                                    match engine.plan_for(&rid).await {
                                        Ok(StreamPlan::Native(plan))
                                            if plan.channel.sid == refresh_sid
                                                && plan.owner_uid == refresh_uid =>
                                        {
                                            vigilrec_bigo::native_driver::NativeRefreshOutcome::Channel(
                                                plan.channel,
                                            )
                                        }
                                        // 换房、下播或已切回网页播放：本场原生录制收尾，
                                        // 交给下一轮编排重新决策，绝不私自续接别的房间。
                                        Ok(_) => {
                                            vigilrec_bigo::native_driver::NativeRefreshOutcome::Ended
                                        }
                                        Err((code, _))
                                            if code == "room_offline"
                                                || code == "offline"
                                                || code == "room_not_found" =>
                                        {
                                            vigilrec_bigo::native_driver::NativeRefreshOutcome::Ended
                                        }
                                        Err((code, msg)) => {
                                            vigilrec_bigo::native_driver::NativeRefreshOutcome::Failed(
                                                format!("{code}: {msg}"),
                                            )
                                        }
                                    }
                                });
                                fut
                            }))
                        };
                        let job = vigilrec_bigo::native_driver::NativeJob {
                            channel: native.channel.clone(),
                            owner_uid: native.owner_uid,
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
                            let r = vigilrec_bigo::native_driver::record_native(job).await;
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
                        // `final_media` 取 part0 的最终路径（关闭合并切分后 part0
                        // 可能已改名 `-P01`，入口 `paths.media` 会失效）。
                        let part0_final = result
                            .as_ref()
                            .ok()
                            .and_then(|r| r.parts.first())
                            .map(|p| p.media_path.clone())
                            .unwrap_or_else(|| paths.media.clone());
                        result.map(|r| Recorded {
                            session_id: session.id,
                            bytes: r.bytes,
                            fragments: r.fragments,
                            final_media: part0_final,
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
                        let agora_hook: vigilrec_agora::session::PartHook =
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
                        let agora_plan = vigilrec_agora::session::SessionPlan {
                            app_id: rtc_plan.app_id.clone(),
                            channel: rtc_plan.channel.clone(),
                            token: rtc_plan.token.clone(),
                            uid: rtc_plan.uid,
                            uid_str: rtc_plan.uid_str.clone(),
                            string_uid: rtc_plan.string_uid,
                        };
                        let job =
                            vigilrec_agora::session::AgoraJob::new(agora_plan, &paths.dir, &host)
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
                            let r = vigilrec_agora::session::record(job).await;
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
                // 0 字节 / 0 分片的会话（典型 FC2 死 token）：根本没有素材可归档，
                // 直接跳过 finalize——否则 0 字节空文件进 finalize 会被判
                // `unplayable` 并弹一条红色「不可恢复错误」（finalize.rs 的空容器
                // 兜底），把一次本可自愈的退避刷成用户可见的硬错误红条。
                let had_any_media = paths.media.exists()
                    && std::fs::metadata(&paths.media)
                        .map(|m| m.len() > 0)
                        .unwrap_or(false);
                if had_any_media {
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
                } else {
                    tracing::debug!(room_id, context = %message, "0 字节会话，跳过 finalize 直接退避");
                }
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
                    self.set_live(room_id, LiveStatus::Offline, false);
                    self.rooms.reset_no_media(room_id);
                    self.clear_error(room_id);
                    self.rooms.note_no_publisher(room_id);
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
                        self.rooms.reset_no_media(room_id);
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
        self.rooms.reset_no_media(room_id);
        self.clear_error(room_id);
        self.rooms.clear_no_publisher(room_id);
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
        if let Some(spec) = &hls.keys.mouflon {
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
        .with_cdn(
            std::sync::Arc::new(vigilrec_sources::cdn::cdn_candidates_for),
            racer.clone(),
        )
        .with_alternates(hls.alternates.clone());
        if let Some(resolver) = resolver {
            source = source.with_resolver(resolver);
        }
        let source = Arc::new(source);
        let fetcher = Arc::new(
            HttpSegmentFetcher::new(client.clone(), headers.clone(), hls.keys.decoder)
                .with_downloader(segment_downloader_for(cfg, room))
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
    /// 密钥表、没有 `EXT-X-KEY`（`keys.decoder: None` 下 `key_spec` 恒 `None`）。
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
                .with_downloader(segment_downloader_for(cfg, room)),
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
            jittered_split_secs(cfg.recorder.max_duration, room_id),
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
        // 本会话实际落根：多 staging 根下按 `<platform>/<host>` 稳定哈希。
        let disk_root = layout.root_for(&room.platform, host).to_path_buf();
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
                TaskSet::process_global().spawn(
                    format!("part-cancel-bridge:{room_id}"),
                    async move {
                        outer.cancelled().await;
                        inner.cancel();
                    },
                )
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
                            // staging 根到 Stop：本轮不再等 run 自然结束，直接取消让它
                            // 把手里剩下的写完再收工（Cancelled 走 Completed 落库）。
                            // archive 低水位不在这里处理：那是全局单根，只由调度侧
                            // 停新会话，掐在录会话会在低水位抖动时误杀全机录制。
                            if self.rooms.disk_low_at(&disk_root)
                            {
                                tracing::warn!(
                                    room_id,
                                    part_no,
                                    "staging 磁盘低水位，优雅收尾当前 part"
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
                                    TaskSet::process_global().spawn(
                                        format!("meta-refresh:{rid}"),
                                        async move {
                                            if let Err((code, msg)) =
                                                engine.refresh_room_meta(&rid).await
                                            {
                                                tracing::debug!(room_id = %rid, %code, error = %msg, "录制期刷新元数据失败");
                                            }
                                        },
                                    );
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
                self.rooms.set_split_continue(room_id, true);
                continue;
            }
            // 非切分：run 真正结束，跳出循环。
            break;
        }
        // run 结束：清掉续录标记（此后再开录必须重新排队等闸门）。
        self.rooms.set_split_continue(room_id, false);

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
        // —— 起录 0 分片退避 ——
        // 全程一帧没录到（`total_fragments == 0` 且 `total_bytes == 0`）：典型是
        // FC2「死 token」——起录撞上并发 control WS 拿到的陪跑死 token，master
        // 壳能解析（甚至能看到 from_seq），但其下发的子清单/分片全部 403，重解析
        // 又拿回同一 URL，最终以 PlaylistErrors 收尾。此时若返回 Ok(Recorded{0})，
        // 外层把它当"正常录到媒体"清零所有计数，30s 冷却后立刻重开 → 又撞死 token
        // → 无限 0 字节循环（每轮都刷一条 unplayable）。改为走错误通道让外层按
        // `no_media_live` 指数退避，把"秒停重试"变成"退避重试"。
        // 仅在非主动取消时触发（用户 stop / 磁盘低水位优雅收尾不算）。
        let cancelled = interrupt_reason.as_deref() == Some("cancelled");
        if total_fragments == 0 && total_bytes == 0 && !cancelled {
            let reason = interrupt_reason.as_deref().unwrap_or("no_fragments");
            // FC2 死 token 是**自愈型瞬时错误**：起录撞上并发 control WS 的陪跑死
            // token，子清单/分片全 403，但退避后再起录通常就拿到活 token 成功。
            // 用独立码 `fc2.dead_token` 走软失败通道（面板只显示 Backoff、只打 WARN、
            // 不写红字 PermanentError、不触发 5 分钟离线冷却），避免退避那一瞬在面板
            // 闪一条红条。非 fc2 平台沿用 `no_media_live`（可能是主播真下播）。
            let code = if room.platform == "fc2" {
                "fc2.dead_token".to_string()
            } else {
                "no_media_live".to_string()
            };
            return Err((
                code,
                format!("起录一帧未录到（{reason}），疑似死 token，退避重试"),
            ));
        }
        Ok(Recorded {
            session_id: session_id_first,
            bytes: total_bytes,
            fragments: total_fragments,
            final_media: part0_final,
        })
    }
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

    pub(super) fn run_sessions(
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
    pub(super) fn run_part_count(
        &self,
        room_id: &str,
        paths: &vigilrec_state::SessionPaths,
    ) -> usize {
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
    pub(super) fn build_run_part_files(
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
        let mut workers = self.rooms.merge_workers.lock();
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
        TaskSet::process_global().spawn(format!("merge-worker:{rid}"), async move {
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
                let mut workers = self.rooms.merge_workers.lock();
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
            let gate = self.rooms.merge_gate(&room_id);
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
                // 同时同步 media/index 路径：关闭合并时驱动会在首次切分前把
                // part0 改名成 `-P01`，台账必须跟着走，否则清理/合并找不到文件。
                let sealed_media = sealed.media_path.to_string_lossy().to_string();
                let sealed_index = sealed.index_path.to_string_lossy().to_string();
                let _ = self.repo.update_session(id, |s| {
                    s.split_reason = Some(sealed.split_reason.as_str().to_string());
                    s.media_path = sealed_media;
                    s.index_path = sealed_index;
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
    TaskSet::process_global().spawn(format!("recorder-progress:{room_id}"), async move {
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
            Ok(p) if p.live() => {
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

#[cfg(test)]
mod split_jitter_tests {
    use super::jittered_split_secs;

    #[test]
    fn jitter_is_stable_per_room_and_within_ten_percent() {
        let base = 600;
        for room in ["a", "b", "c", "room-123"] {
            let v = jittered_split_secs(base, room);
            assert!((540..=660).contains(&v), "{room} 抖动越界：{v}");
            assert_eq!(v, jittered_split_secs(base, room), "同房间必须稳定");
        }
        assert_ne!(
            jittered_split_secs(base, "a"),
            jittered_split_secs(base, "b"),
            "不同房间应错开切分点"
        );
        assert_eq!(jittered_split_secs(0, "a"), 0, "0 表示不切分，不能抖动成 1");
    }
}
