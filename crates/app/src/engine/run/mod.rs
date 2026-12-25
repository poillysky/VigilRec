//! 录制主链：启动 / 探测 / 解析 / 取流编排 / 收尾。
//!
//! 本模块只做**阶段编排**，各协议的取流实现拆在同级子模块：
//!
//! - [`playlist`]：HLS / DASH 的清单轮询 + 分片下载 + 切分续录；
//! - [`drivers`]：FLV / RTMP / BIGO 原生三条「驱动 + 片回调」链；
//! - [`webrtc`]：Agora 信令取流与 token 续期；
//! - [`direct`]：直链分块下载；
//! - [`merge`]：part 边界记账与滚动合并；
//! - [`progress`]：录制进度采样。
//!
//! 阶段之间只传不可变上下文（[`RunCtx`]）与阶段结果（[`Recorded`] /
//! `StreamEnd`），不共享 `Engine` 的可变字段；房间运行态仍在 `RoomState`。
//!
//! 会话结束用 `vigilrec_contract::StreamEnd`（类别 + 原始码 + 消息）而不是
//! `(code, message)`：类别由产生点给出，`engine/lifecycle` 不再查表。

use super::helpers::*;
use super::*;

use vigilrec_task::TaskSet;

mod direct;
mod drivers;
mod merge;
mod playlist;
mod progress;
#[cfg(test)]
mod stage_tests;
mod webrtc;

/// 阶段边界上的「起录 0 分片」判定只看错误码；完整错误串见
/// [`playlist::zero_fragment_error`]。
#[cfg(test)]
fn playlist_zero_fragment_code(
    code: &str,
    kind: MediaEnd,
    fragments: u64,
    bytes: u64,
    cancelled: bool,
    reason: Option<&str>,
) -> Option<String> {
    playlist::zero_fragment_error(code, kind, fragments, bytes, cancelled, reason).map(|e| e.code)
}

/// 一次 run 的阶段上下文：全部是不可变引用或按需克隆的句柄。
///
/// 阶段函数拿它 + `&Engine` 就够，不再各自拉十来个位置参数；后续加字段
/// （例如自定义 Hook 表）只改这一处。
pub(super) struct RunCtx<'a> {
    pub(super) cfg: &'a Arc<Config>,
    pub(super) room: &'a vigilrec_config::RoomConfig,
    pub(super) paths: &'a vigilrec_state::SessionPaths,
    pub(super) layout: &'a vigilrec_state::Layout,
    pub(super) client: Arc<dyn HttpClient>,
    pub(super) room_id: &'a str,
    pub(super) host: &'a str,
    pub(super) started_ms: i64,
    pub(super) cancel: CancelFlag,
}

/// 本阶段（取流）产出的 staging 容器后缀。
///
/// 只决定**临时文件**的扩展名；归档容器的最终判定在 finalize（嗅探真实字节）。
/// 纯函数，单测覆盖全部 `StreamPlan` 变体。
fn staging_container_for(_plan: &StreamPlan) -> &'static str {
    // 全部平台统一以 MPEG-TS 作为 staging 热落盘容器：单一可见文件、append-only、
    // 崩溃恢复只需对齐 188 字节整包；归档时统一零转码 remux 成 faststart MP4。
    "ts"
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
        // 校验全部通过才武装：并发/配额 409 的失败请求不能留下 armed 副作用。
        // 手动开始 = 用户明确要录：武装该房间（探测到在播会继续自动录）。
        self.set_armed(room_id, true);
        let engine = self.clone();
        let id = room_id.to_string();
        TaskSet::process_global().spawn(format!("room-run:{id}"), async move {
            let stop_check = cancel.clone();
            let result = engine.clone().run_room(&id, cancel, force, token).await;
            // 无论成功/失败/取消，都要释放同平台启动许可（正常路径已在
            // 进入 Recording 时提前释放；按 token 只释放本场的，幂等兜底）。
            engine.rooms.release_start_if(&id, token);
            // 只认自己的句柄：stop_all 清空 jobs 后可能已有新一场开录，旧任务的
            // 收尾不能写任何房间状态/事件/告警（否则会把新一场打回 Idle 或写旧错误）。
            if engine.rooms.jobs.lock().get(&id).map(|h| h.token) != Some(token) {
                tracing::info!(
                    room_id = %id,
                    token,
                    "旧录制任务收尾时句柄已不属于本场，跳过状态回写与告警"
                );
                return;
            }
            // 记录本场结束时刻：平台下播状态常滞后数十秒，若不冷却，调度会
            // 把同一场直播反复重开成一堆碎文件。用户主动 stop 不算。
            if !stop_check.is_cancelled() {
                engine.rooms.note_session_end(&id);
            }
            // 收尾期间的房间状态写都在本场句柄仍占位时进行（start_room 的
            // room_busy 检查会挡住并发新开录）；最后统一摘句柄并落最终态。
            let mut final_phase = RoomPhase::Idle;
            if let Err(end) = result {
                match lifecycle::decide(end.kind, None) {
                    lifecycle::Action::LiveNoMedia => {
                        // 平台在播但暂时拿不到视频：这是**可恢复**状态（旧地址过期、
                        // 平台状态滞后、CDN 抖动），不能报 PermanentError（「不可恢复
                        // 错误」）。保留错误快照与 WARN 日志 + 轻量退避告警，由调度器
                        // 冷却后自动重探恢复。
                        engine.rooms.note_no_media(&id);
                        let streak = engine.rooms.bump_no_media(&id);
                        if streak == 1 {
                            engine.set_error(&id, &end.code, &end.message);
                            engine.record_layer_failure(&end);
                            let host = engine.runtime.get(&id).host_name;
                            engine
                                .alert(
                                    AlertKind::RoomBackoff,
                                    &id,
                                    &format!(
                                        "{host} 在线但暂未取到视频流，自动重试：{}",
                                        end.message
                                    ),
                                )
                                .await;
                        } else {
                            engine.set_error_quiet(&id, &end.code, &end.message);
                            tracing::warn!(
                                streak,
                                code = %end.code,
                                "主播在线但无视频流，继续重试（不重复报警）"
                            );
                        }
                    }
                    lifecycle::Action::AuthPaused => {
                        // 录制中凭据失效（Cookie 过期 / 直链 403）：平台不会自己好，
                        // 无限退避只会静默空转。连续 N 次就告警并暂停该房间的自动
                        // 重试，等人更新 Cookie 后手动恢复（对齐 docs/04 §2.3）。
                        let streak = engine.rooms.bump_auth_fail(&id);
                        engine.set_error(&id, &end.code, &end.message);
                        engine.record_layer_failure(&end);
                        let host = engine.runtime.get(&id).host_name;
                        if streak == 1 {
                            engine
                                .alert(
                                    AlertKind::CookieInvalid,
                                    &id,
                                    &format!(
                                        "{host} 鉴权失效（Cookie/Token 过期）：{}",
                                        end.message
                                    ),
                                )
                                .await;
                        }
                        if streak >= AUTH_FAIL_PAUSE_STREAK {
                            // 暂停 = 取消武装：调度器不再自动开录，手动「开始录制」可恢复。
                            engine.set_armed(&id, false);
                            engine
                                .alert(
                                    AlertKind::CookieInvalid,
                                    &id,
                                    &format!(
                                        "{host} 连续 {streak} 次鉴权失败，已暂停自动重试；\
                                 请在配置里更新 Cookie/Token 后手动开始"
                                    ),
                                )
                                .await;
                            tracing::warn!(
                                streak,
                                code = %end.code,
                                "鉴权连续失败达阈值，暂停该房间自动重试"
                            );
                        }
                    }
                    lifecycle::Action::Retry => {
                        // 平台接口偶发失败 / AP 临时不给节点：这些会自愈，**不写
                        // 面板错误**（否则一条过期红字会一直挂着），只记 WARN 和
                        // 软失败时刻，由调度器按连续次数指数退避。
                        let streak = engine.rooms.bump_resolve_fail(&id);
                        engine.rooms.note_soft_error(&id);
                        // 软失败不写面板红字（避免过期错误一直挂着），但运行态必须
                        // 如实标成 Backoff：否则「在线 + 已武装」的房间在退避期间
                        // 会一直显示「等待开播」，看起来像卡死。
                        final_phase = RoomPhase::Backoff;
                        tracing::warn!(
                            streak,
                            code = %end.code,
                            context = %end.message,
                            "上游/AP 暂时不可用，退避重试（不写面板错误）"
                        );
                    }
                    lifecycle::Action::Fail => {
                        // 权限拒绝（鲍鱼游客 1003 换号后仍 1003 / 非普通房）：短重试只会
                        // 反复烧游客号，解除武装并进入 5 分钟重开冷却；面板错误只写一次。
                        if end.code == "permission_denied" {
                            engine.set_armed(&id, false);
                            engine.rooms.note_no_media(&id);
                            let streak = engine.rooms.bump_no_media(&id);
                            if streak == 1 {
                                engine.set_error(&id, &end.code, &end.message);
                            } else {
                                engine.set_error_quiet(&id, &end.code, &end.message);
                            }
                            engine.record_layer_failure(&end);
                        } else {
                            // HLS 起录 0 分片走 Fatal 且码为 `no_media_live`：同样纳入
                            // 5 分钟重开冷却，避免无流房间每 30 秒重开/重复告警。
                            if end.code == "no_media_live" || end.code == "agora.no_media_live" {
                                engine.rooms.note_no_media(&id);
                            }
                            engine.set_error(&id, &end.code, &end.message);
                            engine.record_layer_failure(&end);
                        }
                    }
                    // `run_room` 已把这两种动作转成 `Ok`（正常收尾），这里不会命中；
                    // 留分支是为了让「所有动作都有归属」在类型层成立。
                    lifecycle::Action::Offline | lifecycle::Action::EmptyChannel => {}
                }
                // `active_rooms` 已在 run_room 进入录制时 +1、离开录制时 -1；
                // 这里不能再减一次（失败早退没 +1 会把别房的计数减掉）。
            } else {
                // 正常录到媒体：连续异常计数清零（错误已在 run_room 内清）。
                engine.rooms.reset_no_media(&id);
                engine.rooms.reset_resolve_fail(&id);
                engine.rooms.reset_auth_fail(&id);
            }
            engine.push_event(
                EventLevel::Info,
                NotifyCategory::Recording,
                "room.stopped",
                &id,
            );
            // 摘句柄与落最终态在同一把锁里：旧任务的 Idle 不会覆盖新一场。
            let mut jobs = engine.rooms.jobs.lock();
            if jobs.get(&id).map(|h| h.token) == Some(token) {
                jobs.remove(&id);
                engine.runtime.update(&id, |v: &mut RoomRuntimeView| {
                    v.state = final_phase;
                    v.current_session = None;
                    // 正常下播走 `Action::Offline` early return，没经过
                    // `set_state(Finalizing)`；这里兜底清掉实时进度，否则
                    // 前端「总速度」会永远挂着上一场的平均值。
                    v.recorder = None;
                });
            }
            drop(jobs);
        });
        Ok(())
    }

    /// 录制主体已经失败时，Err 分支对已落盘素材补做归档；归档再失败
    /// 不能静默吞掉：staging 会残留且用户无感知。记 ERROR 日志 + 错误事件，
    /// 保留原始失败原因继续上抛（由任务层按原类别退避/告警）。
    fn report_finalize_error(&self, room_id: &str, end: &StreamEnd) {
        tracing::error!(
            room_id,
            layer = end.layer.as_str(),
            code = %end.code,
            error = %end.message,
            "失败路径补做归档仍失败，staging 素材保留待重试"
        );
        self.push_event_detail(
            EventLevel::Error,
            NotifyCategory::Recording,
            "room.finalize_failed",
            room_id,
            &[
                ("code", end.code.as_str()),
                ("message", end.message.as_str()),
            ],
        );
    }

    /// 后台任务主体：探测 → 解析 → 取流 → 收尾 → 归档 → 后处理。
    ///
    /// `force` 语义见 [`Self::start_room`]：手动开录时探测离线也继续尝试。
    ///
    /// 返回的 [`StreamEnd`] 自带类别（由本阶段各产生点给出），`start_room`
    /// 直接拿去 `lifecycle::decide`，不再按原始码反查。
    async fn run_room(
        self: Arc<Self>,
        room_id: &str,
        cancel: CancelFlag,
        force: bool,
        token: u64,
    ) -> Result<(), StreamEnd> {
        let cfg = self.store.load_full();
        let room = self.room_cfg(&cfg, room_id).ok_or_else(|| {
            StreamEnd::control(
                MediaEnd::Fatal,
                "room_missing",
                format!("房间不存在：{room_id}"),
            )
            .with_retryable(false)
            .with_metric_code("config_missing")
            .with_recovery(Recovery::PausePermanent)
        })?;
        let adapter = self.adapters.for_platform(&room.platform).ok_or_else(|| {
            StreamEnd::control(
                MediaEnd::Fatal,
                "unknown_platform",
                format!("未知平台：{}", room.platform),
            )
            .with_retryable(false)
            .with_metric_code("config_missing")
            .with_recovery(Recovery::PausePermanent)
        })?;
        // 同平台启动串行：每平台一把容量 1 的许可，不同平台天然并行。
        // 许可在本场进入 `Recording` 时释放（见 `set_state`），因此下一场一定
        // 等上一场真正开始录制；失败/取消/超时由收尾与看门狗释放，避免卡死。
        let platform = room.platform.clone();
        self.set_state(room_id, RoomPhase::Starting);
        let sem = self.rooms.platform_start_sem(&platform);
        let permit = tokio::select! {
            p = sem.acquire_owned() => p.map_err(|e| {
                StreamEnd::infra(
                    MediaEnd::Fatal,
                    "start_queue_closed",
                    format!("启动队列已关闭：{e}"),
                )
            })?,
            _ = cancel.cancelled() => return Ok(()),
        };
        // 同平台最小间隔（`recorder.start_gate_seconds`）：上一场进入录制后
        // 至少隔这么久再开下一场。不同平台各自计时，互不影响。平台特有的
        // 抬升（FC2 的 control WS 并发上限）由 Hook 决定，主链不认平台名。
        if !self.rooms.is_split_continue(room_id) {
            let base_ms = cfg.recorder.start_gate_seconds.max(0).saturating_mul(1_000);
            let gate_ms = self.hooks.start_gate_ms(&platform, base_ms);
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
            //
            // 必须同时观察进程级取消：这条计时器睡满 60 秒才动作，关闭时若不
            // 提前醒，退出清单里就会留一条「睡着的任务」（见 serve.rs 关闭第 0 段）。
            let eng = self.clone();
            let id = room_id.to_string();
            TaskSet::process_global().spawn("start-permit-release", async move {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(START_HANDOFF_TIMEOUT_MS)) => {
                        eng.rooms.release_start_if(&id, token);
                    }
                    _ = TaskSet::process_global().cancelled() => {}
                }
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

        // 探测前需要独占长连接的平台（FC2 control WS）由 Hook 先建好守护，
        // 保证 probe/resolve 全程复用同一条 WS。其它平台返回空 guard，零成本。
        let _probe_guard = self.hooks.before_probe(&ctx, &room.url).await;

        self.set_state(room_id, RoomPhase::Probing);
        // 复用调度器刚刚拿到的探测结果（5 秒内一次性）；没有则现探。
        let probe = match self.take_cached_probe(room_id) {
            Some(p) => {
                tracing::debug!(room_id, "复用最近一次调度探测结果");
                p
            }
            None => match adapter.probe(&ctx, &roomref).await {
                Ok(p) => p,
                Err(e) => {
                    return Err(source_error_end(&e, format!("探测失败：{e}")));
                }
            },
        };
        self.remember_source_id(room_id, &probe);
        self.hooks.on_probe(room_id, &probe);
        // 探测已成功（含复用调度器缓存）：清掉上一轮残留的旧错误快照，避免
        // 进入解析/录制时面板还挂着「网络异常」等过期红字。
        self.clear_error(room_id);
        // 手动开录不要把「探测离线」直接写回面板：平台状态可能滞后，真实结论
        // 交给下面的解析/进房。自动开录（force=false）仍按探测状态即时显示。
        if !force || probe.live() {
            self.set_live(
                room_id,
                probe.resolved(),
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
            // 平台无标题时回落主播名，避免标题列永久「检测中…」。
            let title = probe.display_title();
            if !title.is_empty() {
                v.room_name = title;
            }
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
                let wait = probe.resolved().backoff().unwrap_or(Duration::ZERO);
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

        self.set_state(room_id, RoomPhase::Resolving);
        // 守护已在探测前由 Hook 建立（见上方 `before_probe`），resolve 的清单
        // 请求直接走守护常开的 WS，不再自开第二条把 token 弄死。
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
                return Err(source_error_end(&e, format!("解析失败：{e}")));
            }
        };
        // 解析成功只代表拿到地址，不代表能录到流（RTMP 常见「拿得到 URL 但 6 轮空流
        // rtmp_idle」）。这里不清零软失败计数：否则每次重开 streak 都回到 1，永远升不到
        // 调度器的 60s→120s→240s→300s 指数退避。留到「真正录到媒体正常收尾」（run 外层
        // Ok 分支）或「确认离线」时才清零。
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
            return Err(StreamEnd::storage(MediaEnd::Fatal, "disk_low", why));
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

        self.set_state(room_id, RoomPhase::Starting);
        let started_ms = Self::ts_ms();
        // 落盘后缀按协议定：FLV 直链写 `.flv`，TS 直链写 `.ts`，
        // HLS 与 MP4 直链写 `.mp4`。HLS 的真实字节可能是经典 TS 分片也可能
        // 是 fMP4 分片（同一平台不同线路会变），启动时无从得知，收尾时用
        // `sniff_file` 判真实容器再决定要不要 `-c copy` 换封装（见
        // `finalize_and_post`）。staging 名字只是临时中转，归档名才是给用户看的。
        let staging_container = staging_container_for(&plan);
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
        // WebRTC（Agora）实时封装的 `.ts` 分片由 Agora TS hub 在首帧写入时
        // 创建日期目录；这里提前建会在首帧前留下空壳目录。
        if !matches!(&plan, StreamPlan::WebRtc(_)) {
            if let Err(e) = std::fs::create_dir_all(&paths.dir) {
                return Err(StreamEnd::storage(
                    MediaEnd::Fatal,
                    "io_failed",
                    format!("创建会话目录失败 {}: {e}", paths.dir.display()),
                )
                .with_recovery(Recovery::PausePermanent));
            }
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

        // 探测前的独占连接守护由 Hook 建立（`_probe_guard`），此处仍在作用域内、
        // 存活到本场录制结束，无需重复获取。
        let run_ctx = RunCtx {
            cfg: &cfg,
            room: &room,
            paths: &paths,
            layout: &layout,
            client,
            room_id,
            host: &host,
            started_ms,
            cancel: cancel.clone(),
        };
        let outcome = match &plan {
            StreamPlan::Hls(hls) => {
                let resolver = playlist::adapter_resolver(&adapter, &ctx, &room, &probe);
                self.record_hls(&run_ctx, hls, Some(resolver)).await
            }
            StreamPlan::Dash(dash) => self.record_dash(&run_ctx, dash).await,
            StreamPlan::Direct(direct) => self.record_direct(&run_ctx, direct).await,
            StreamPlan::Flv(flv) => {
                let resolver = drivers::adapter_flv_resolver(&adapter, &ctx, &room, &probe);
                self.record_flv(&run_ctx, flv, Some(resolver)).await
            }
            StreamPlan::Rtmp(rtmp) => self.record_rtmp(&run_ctx, rtmp, &profile).await,
            StreamPlan::Native(native) => self.record_native(&run_ctx, native, &profile).await,
            // 分轨驱动按 uid 分多路落盘（docs/04 §4）；绝不能拿网页混流顶替，
            // 混流会毁掉「只留某个人」这个唯一用途。
            StreamPlan::NativeGuest(guest) => {
                self.record_native_guest(&run_ctx, guest, &profile).await
            }
            StreamPlan::WebRtc(rtc_plan) => {
                self.record_webrtc(&run_ctx, rtc_plan, &adapter, &ctx, &probe)
                    .await
            }
        };

        self.metrics.room_stopped();
        let recorded = match outcome {
            Ok(r) => r,
            Err(end) => {
                // 0 字节 / 0 分片的会话（典型 FC2 死 token）：根本没有素材可归档，
                // 直接跳过 finalize——否则 0 字节空文件进 finalize 会被判
                // `unplayable` 并弹一条红色「不可恢复错误」（finalize.rs 的空容器
                // 兜底），把一次本可自愈的退避刷成用户可见的硬错误红条。
                let had_any_media = if plan.protocol() == "native_guest" {
                    // 分轨的入口 `paths.media` 从不落盘，素材在各 `_u<uid>` 文件里。
                    !crate::engine::finalize::collect_guest_files(&paths.dir).is_empty()
                } else {
                    let direct = paths.media.exists()
                        && std::fs::metadata(&paths.media)
                            .map(|m| m.len() > 0)
                            .unwrap_or(false);
                    // 关闭合并 + 已切分：part0 已被改名 `-P01`，入口旧名
                    // `paths.media` 不存在——不能因此把已落盘的 part 判成无素材。
                    direct
                        || std::fs::read_dir(&paths.dir)
                            .map(|rd| {
                                rd.flatten().any(|e| {
                                    let p = e.path();
                                    p.is_file()
                                        && p.extension() == paths.media.extension()
                                        && e.metadata().map(|m| m.len() > 0).unwrap_or(false)
                                })
                            })
                            .unwrap_or(false)
                };
                if had_any_media {
                    // 已落盘的部分仍然要归档：中途断流的素材不能因为最后一段失败就丢掉。
                    let session_ref = SessionRef {
                        cfg: &cfg,
                        room: &room,
                        host: &host,
                        room_id,
                        started_ms,
                        protocol: plan.protocol(),
                    };
                    if plan.protocol() == "native_guest" {
                        let files = crate::engine::finalize::collect_guest_files(&paths.dir);
                        if let Err(fe) = self
                            .finalize_guest_tracks(&session_ref, &paths.dir, &files, &layout)
                            .await
                        {
                            self.report_finalize_error(room_id, &fe);
                        }
                    } else {
                        // Err 路径没有 `recorded.final_media`：关闭合并 + 已切分时
                        // part0 被改名 `-P01`，要先按目录找回真实路径再 finalize。
                        let mut final_paths = paths.clone();
                        if !final_paths.media.exists() {
                            if let Some(media) = std::fs::read_dir(&paths.dir).ok().and_then(|rd| {
                                rd.flatten().map(|e| e.path()).find(|p| {
                                    p.is_file()
                                        && p.file_name()
                                            .and_then(|n| n.to_str())
                                            .map(|n| n.contains("-P01."))
                                            .unwrap_or(false)
                                })
                            }) {
                                final_paths.index = media.with_extension("idx");
                                final_paths.media = media;
                            }
                        }
                        if let Err(fe) = self
                            .finalize_and_post(&session_ref, &final_paths, &layout)
                            .await
                        {
                            self.report_finalize_error(room_id, &fe);
                        }
                    }
                } else {
                    tracing::debug!(room_id, context = %end.message, "0 字节会话，跳过 finalize 直接退避");
                    // 会话目录可能只剩空壳目录（例如 Agora 中途失败后中间产物已清，
                    // 或 0 字节会话）：不进 finalize 就没人清，文件页会挂着空平台/房间
                    // 目录。自日期目录向上清到该 staging 根为止。
                    if let Err(e) = vigilrec_capture::prune_empty_dirs(
                        &paths.dir,
                        layout.staging_root_of(&paths.dir),
                    ) {
                        tracing::debug!(
                            room_id,
                            dir = %paths.dir.display(),
                            error = %e,
                            "0 字节会话清理空目录失败"
                        );
                    }
                }
                // 类别已由产生点给出（`end.kind`），这里不再按码反查。
                // 只有「媒体层没流了」需要重探平台：算正常下播还是真故障，
                // 取决于平台此刻是否仍报在播；网络/鉴权/解码类不必重探。
                let still_live = if end.kind == MediaEnd::StreamEnded {
                    match self.probe_status(room_id).await {
                        // 大厅/群秀在开录前是允许的，这里同样算「本该有流」。
                        Ok(s) => Some(s.is_live() || s == LiveStatus::GroupShow),
                        Err(end) => {
                            // 探测不通时不硬判：按离线收尾，下一轮调度探测会把
                            // 真故障重新暴露出来。
                            tracing::warn!(
                                code = %end.code,
                                error = %end.message,
                                "会话结束但探测失败，按离线处理"
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                match lifecycle::decide(end.kind, still_live) {
                    lifecycle::Action::EmptyChannel => {
                        // 频道里连发布者都没有：主播没开播/刚下播，属于正常情况。
                        // 不打错误、不报警，只做冷却，避免对空频道反复进房。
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
                        tracing::info!(code = %end.code, "频道内没有发布者，按未开播处理");
                        return Ok(());
                    }
                    lifecycle::Action::Offline => {
                        // 媒体层没流了、平台也确认离线：正常下播，素材照常归档，
                        // 只留一条 info，不进错误通道。
                        self.push_event(
                            EventLevel::Info,
                            NotifyCategory::Recording,
                            "room.offline",
                            room_id,
                        );
                        self.rooms.reset_no_media(room_id);
                        self.clear_error(room_id);
                        tracing::info!(code = %end.code, "主播已下线/不可录，结束本次录制");
                        return Ok(());
                    }
                    lifecycle::Action::LiveNoMedia => {
                        // 平台说在播却拿不到视频：交给任务层按连续次数决定是否报警。
                        // 类别必须是 `LiveNoMedia`（而不是 `Fatal`），否则任务层会把它
                        // 当一次性真故障，丢掉 streak 与 5 分钟冷却。
                        return Err(StreamEnd::protocol(
                            MediaEnd::LiveNoMedia,
                            "agora.no_media_live",
                            end.message,
                        )
                        .with_retryable(false)
                        .with_metric_code("no_media_live"));
                    }
                    // 软失败 / 鉴权失效：会话层不写面板错误，交给 `start()` 的
                    // 收尾按连续次数退避、告警与暂停。类别原样上抛，任务层据此分派。
                    lifecycle::Action::Retry | lifecycle::Action::AuthPaused => {
                        return Err(end);
                    }
                    lifecycle::Action::Fail => {
                        self.alert(
                            AlertKind::PermanentError,
                            room_id,
                            &format!("{host} 录制失败：{}", end.message),
                        )
                        .await;
                        return Err(end);
                    }
                }
            }
        };

        self.hooks.on_run_end(room_id, &recorded);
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
        self.set_state(room_id, RoomPhase::Finalizing);
        // 归档用 part0 的**最终**路径（切分时 part0 已被改名为 `-P01`，
        // 入口 `paths.media` 的旧名已不存在）。索引名随媒体名走。
        let final_paths = vigilrec_state::SessionPaths {
            dir: paths.dir.clone(),
            media: recorded.final_media.clone(),
            index: recorded.final_media.with_extension("idx"),
        };
        let session_ref = SessionRef {
            cfg: &cfg,
            room: &room,
            host: &host,
            room_id,
            started_ms,
            protocol: plan.protocol(),
        };
        if recorded.guest_files.is_empty() {
            self.finalize_and_post(&session_ref, &final_paths, &layout)
                .await
                // 收尾/归档错误的层、可重试标记与恢复策略都由 finalize 侧（产生点）
                // 随 `StreamEnd` 给出，这里只负责继续上抛。
                ?;
        } else {
            // 分轨逐文件归档：不合并、不换容器（docs/03 §6）。
            let files = recorded.guest_files.clone();
            self.finalize_guest_tracks(&session_ref, &paths.dir, &files, &layout)
                .await?;
        }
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
}
