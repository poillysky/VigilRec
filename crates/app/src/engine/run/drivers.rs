//! 「驱动 + 片回调」三条链：FLV 直拉、RTMP、BIGO 原生。
//!
//! 三者共同点：驱动器自己管切分与续连，engine 只登记 part 边界（经
//! [`Engine::record_part_boundary`]）并在结束后补齐最后一片的台账。

use super::super::helpers::*;
use super::super::*;
use super::RunCtx;

use vigilrec_capture::flv_driver::{FlvRefresh, FlvResolver};

/// 构造 FLV 重连地址刷新器（与 HLS `adapter_resolver` 同一路径）。
///
/// FLV 直链有时效/会换 CDN，长录断线后不能拿旧地址硬重试：
/// 1. 快路径 `refresh_stream()` 直接换址（平台支持时）；
/// 2. 慢路径 `probe()` → `resolve()` 重新拿 `StreamPlan::Flv`；
/// 3. 平台确认不可播 → `NotRecordable`，交给驱动正常收尾。
pub(super) fn adapter_flv_resolver(
    adapter: &Arc<dyn SourceAdapter>,
    ctx: &AdapterCtx,
    room: &vigilrec_config::RoomConfig,
    probe: &vigilrec_sources::Probe,
) -> Arc<dyn FlvResolver> {
    Arc::new(AdapterFlvResolver {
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
    })
}

struct AdapterFlvResolver {
    adapter: Arc<dyn SourceAdapter>,
    ctx: AdapterCtx,
    platform: String,
    url: String,
    name: String,
    /// 本次录制开始时的直播房间号（BIGO `roomId`）；用于检测主播换场。
    room_id: Option<String>,
}

#[async_trait]
impl FlvResolver for AdapterFlvResolver {
    async fn re_resolve(&self) -> FlvRefresh {
        let roomref = RoomRef {
            platform: &self.platform,
            url: &self.url,
            name: &self.name,
        };
        if let Some(plan) = self.adapter.refresh_stream(&self.ctx, &roomref).await {
            return match plan {
                StreamPlan::Flv(f) => FlvRefresh::Swapped {
                    url: f.url,
                    headers: f.headers,
                },
                other => FlvRefresh::NoUrl(other.protocol().to_string()),
            };
        }
        match self.adapter.probe(&self.ctx, &roomref).await {
            Ok(p) if p.live() => {
                let current_room = p
                    .opaque
                    .as_ref()
                    .and_then(|d| d.0.get("room_id"))
                    .and_then(|v| v.as_str());
                if let (Some(old), Some(new)) = (self.room_id.as_deref(), current_room) {
                    if old != new {
                        return FlvRefresh::NotRecordable("主播已换场次".to_string());
                    }
                }
                match self.adapter.resolve(&self.ctx, &p).await {
                    Ok(StreamPlan::Flv(f)) => FlvRefresh::Swapped {
                        url: f.url,
                        headers: f.headers,
                    },
                    Ok(other) => FlvRefresh::NoUrl(other.protocol().to_string()),
                    Err(e) => FlvRefresh::Failed(e.to_string()),
                }
            }
            Ok(p) => refresh_from_unavailable_probe(&p),
            Err(e) => FlvRefresh::Failed(e.to_string()),
        }
    }
}

/// 探测结果非在播时决定刷新动作：`unknown` / `rate_limited` 属于暂时判不了
/// （网络抖动、风控限流），只能让 FLV 驱动继续用旧地址在预算内重试，不能当成
/// 「平台确认不可播」把正在录的流直接结束；只有明确离线/受限/需登录等才是
/// 真正的 `NotRecordable`。
fn refresh_from_unavailable_probe(p: &vigilrec_sources::Probe) -> FlvRefresh {
    match p.status {
        vigilrec_sources::LiveStatus::Unknown | vigilrec_sources::LiveStatus::RateLimited => {
            FlvRefresh::Failed(format!("平台状态暂不可判定：{}", p.status.as_str()))
        }
        _ => FlvRefresh::NotRecordable(p.status.as_str().to_string()),
    }
}

impl Engine {
    /// FLV 直拉（HTTP-FLV）：驱动内部按 `max_duration`/`max_size_mb` 轮转切分。
    pub(super) async fn record_flv(
        self: &Arc<Self>,
        c: &RunCtx<'_>,
        flv: &vigilrec_sources::FlvPlan,
        resolver: Option<Arc<dyn FlvResolver>>,
    ) -> Result<Recorded, StreamEnd> {
        // FLV 没有分片表，但会话记账的形状要与 HLS 一致，
        // 否则 `finalize_and_post` 得维护两套。
        let session = self.repo.open_session(
            c.room_id,
            &c.room.platform,
            c.host,
            c.room.profile.as_deref(),
            "flv",
            &c.paths.media.to_string_lossy(),
            &c.paths.index.to_string_lossy(),
            c.started_ms,
            0,
            None,
            None,
        );
        match session {
            Err(e) => {
                Err(
                    StreamEnd::storage(MediaEnd::Fatal, "store_failed", format!("建会话失败：{e}"))
                        .with_recovery(Recovery::PausePermanent),
                )
            }
            Ok(session) => {
                self.runtime.update(c.room_id, |v: &mut RoomRuntimeView| {
                    v.current_session = Some(session.id);
                });
                // FLV 没有分片状态机，必须在这里显式进入 Recording：
                // 否则整场停留在 Starting，监控页显示「连接中…」且进度采样
                // 任务立刻退出，「正在录制/已录制」两列永远为空。
                self.set_state(c.room_id, RoomPhase::Recording);
                // FLV 的切分发生在驱动内部（`rotate_now`），engine 只登记
                // part0 一条会话。不在这里挂回调，P02.. 就一直"不在台账里"：
                // `build_run_part_files` 只能看到一片（`parts_per_group` 永远
                // 凑不满 → 每组都只归档一片）、`remove_session` 也永远删不到
                // 它们（staging 收不干净）。回调同步写一次库，开销可忽略。
                let hook_engine = Arc::clone(self);
                let hook_cfg = c.cfg.clone();
                let hook_room = c.room.clone();
                let hook_host = c.host.to_string();
                let hook_room_id = c.room_id.to_string();
                let hook_layout = c.layout.clone();
                let hook_run_id = session.id;
                let hook_part0 = c.paths.media.clone();
                let hook_cancel = c.cancel.clone();
                let progress_slot: vigilrec_capture::flv_driver::ProgressSlot =
                    Arc::new(std::sync::Mutex::new(None));
                let finished_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let hook_finished = Arc::clone(&finished_bytes);
                let on_part: Option<vigilrec_capture::flv_driver::PartHook> =
                    Some(Box::new(move |b: &PartBoundary| {
                        if let Some(sealed) = &b.sealed {
                            hook_finished
                                .fetch_add(sealed.bytes, std::sync::atomic::Ordering::Relaxed);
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
                            &hook_cancel,
                        );
                    }));
                let job = vigilrec_capture::flv_driver::FlvJob {
                    client: c.client.clone(),
                    url: flv.url.clone(),
                    headers: flv.headers.clone(),
                    ffmpeg_path: c.cfg.recorder.ffmpeg_path.clone(),
                    ts_output: true,
                    resolver,
                    media: c.paths.media.clone(),
                    max_duration_sec: c.cfg.recorder.max_duration,
                    max_size_mb: c.cfg.recorder.max_size_mb,
                    max_retries: c.cfg.recorder.max_retries,
                    rw_timeout_sec: c.cfg.recorder.flv.rw_timeout_sec,
                    buf_size_kb: c.cfg.recorder.flv.buf_size_kb,
                    reconnect_delay_max: c.cfg.recorder.flv.reconnect_delay_max,
                    started_ms: c.started_ms,
                    on_part,
                    progress: Some(progress_slot.clone()),
                    cancel: c.cancel.clone(),
                };
                let result = {
                    let progress_tick = self.arc().map(|arc| {
                        super::progress::spawn_recorder_progress(
                            arc,
                            c.room_id.to_string(),
                            ProgressMedia::Fixed(c.paths.media.clone()),
                            c.started_ms,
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
                            .sessions_of_room(c.room_id)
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
                    .unwrap_or_else(|| c.paths.media.clone());
                result.map(|r| Recorded {
                    session_id: session.id,
                    bytes: r.bytes,
                    fragments: r.fragments,
                    final_media: part0_final,
                    guest_files: Vec::new(),
                })
            }
        }
    }

    /// RTMP：ffmpeg -c copy 拉流 → mpegts，原样落盘为 .ts。
    pub(super) async fn record_rtmp(
        self: &Arc<Self>,
        c: &RunCtx<'_>,
        rtmp: &vigilrec_sources::RtmpPlan,
        profile: &ResolvedProfile,
    ) -> Result<Recorded, StreamEnd> {
        // 会话记账形状与 FLV 一致，收尾走同一套 finalize_and_post 换封装为 mp4。
        let session = self.repo.open_session(
            c.room_id,
            &c.room.platform,
            c.host,
            c.room.profile.as_deref(),
            "rtmp",
            &c.paths.media.to_string_lossy(),
            &c.paths.index.to_string_lossy(),
            c.started_ms,
            0,
            None,
            None,
        );
        match session {
            Err(e) => {
                Err(
                    StreamEnd::storage(MediaEnd::Fatal, "store_failed", format!("建会话失败：{e}"))
                        .with_recovery(Recovery::PausePermanent),
                )
            }
            Ok(session) => {
                self.runtime.update(c.room_id, |v: &mut RoomRuntimeView| {
                    v.current_session = Some(session.id);
                });
                // RTMP 没有 playlists 状态机，进入录制要显式置位（同 FLV/WebRTC）。
                self.set_state(c.room_id, RoomPhase::Recording);
                let hook_engine = Arc::clone(self);
                let hook_cfg = c.cfg.clone();
                let hook_room = c.room.clone();
                let hook_host = c.host.to_string();
                let hook_room_id = c.room_id.to_string();
                let hook_layout = c.layout.clone();
                let hook_run_id = session.id;
                let hook_part0 = c.paths.media.clone();
                let hook_cancel = c.cancel.clone();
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
                            &hook_cancel,
                        );
                    }));
                let proxy_leg = match &rtmp.proxy {
                    vigilrec_sources::ProxyLeg::Direct => None,
                    vigilrec_sources::ProxyLeg::Api => Some(vigilrec_config::ProfileLeg::Api),
                    vigilrec_sources::ProxyLeg::Cdn => Some(vigilrec_config::ProfileLeg::Cdn),
                    vigilrec_sources::ProxyLeg::Browse => Some(vigilrec_config::ProfileLeg::Browse),
                };
                // RTMP 不吃 HTTP 代理栈，必须把同一腿的代理交给驱动起隧道；
                // 这里不走 `AdapterCtx::proxy_for`，因为平台级 `use_proxy=false`
                // 是「允许走代理」的开关而非「协议是否必需代理」——Hot51 没代理
                // 直接不可用，不能因为开关被短路成直连。
                let rtmp_proxy = proxy_leg
                    .map(|leg| profile.proxy_for(&c.room.platform, leg))
                    .unwrap_or_default();
                let job = vigilrec_capture::rtmp_driver::RtmpJob {
                    ffmpeg_path: c.cfg.recorder.ffmpeg_path.clone(),
                    url: rtmp.url.clone(),
                    proxy: rtmp_proxy,
                    media: c.paths.media.clone(),
                    rw_timeout_sec: c.cfg.recorder.flv.rw_timeout_sec,
                    max_duration_sec: c.cfg.recorder.max_duration,
                    max_size_mb: c.cfg.recorder.max_size_mb,
                    started_ms: c.started_ms,
                    on_part,
                    // 断流重签：CDN 对同一 sign 的重复连接会拒，必须重新
                    // 解析房间拿新 sign，才能在同一个 part 内续写。
                    refresh: {
                        let refresh_engine = Arc::clone(self);
                        let refresh_room_id = c.room_id.to_string();
                        let f: vigilrec_capture::rtmp_driver::RtmpRefresh =
                            std::sync::Arc::new(move || {
                                let engine = Arc::clone(&refresh_engine);
                                let rid = refresh_room_id.clone();
                                let fut: std::pin::Pin<
                                    Box<
                                        dyn std::future::Future<Output = Result<String, String>>
                                            + Send,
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
                    cancel: c.cancel.clone(),
                };
                let result = {
                    let progress_tick = self.arc().map(|arc| {
                        super::progress::spawn_recorder_progress(
                            arc,
                            c.room_id.to_string(),
                            ProgressMedia::Fixed(c.paths.media.clone()),
                            c.started_ms,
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
                            .sessions_of_room(c.room_id)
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
                    .unwrap_or_else(|| c.paths.media.clone());
                result.map(|r| Recorded {
                    session_id: session.id,
                    bytes: r.bytes,
                    fragments: r.fragments,
                    final_media: part0_final,
                    guest_files: Vec::new(),
                })
            }
        }
    }

    /// BIGO 原生原画：直接订阅 Native TCP，经 `NativeTsMux` 封装成
    /// MPEG-TS 落盘，全程零转码、零 remux。
    ///
    /// 会话记账与 RTMP/FLV 一致，收尾仍由 `finalize_and_post` 按目标容器做
    /// `-c copy`。
    pub(super) async fn record_native(
        self: &Arc<Self>,
        c: &RunCtx<'_>,
        native: &vigilrec_sources::NativePlan,
        profile: &ResolvedProfile,
    ) -> Result<Recorded, StreamEnd> {
        let session = self.repo.open_session(
            c.room_id,
            &c.room.platform,
            c.host,
            c.room.profile.as_deref(),
            "native",
            &c.paths.media.to_string_lossy(),
            &c.paths.index.to_string_lossy(),
            c.started_ms,
            0,
            None,
            None,
        );
        match session {
            Err(e) => {
                Err(
                    StreamEnd::storage(MediaEnd::Fatal, "store_failed", format!("建会话失败：{e}"))
                        .with_recovery(Recovery::PausePermanent),
                )
            }
            Ok(session) => {
                self.runtime.update(c.room_id, |v: &mut RoomRuntimeView| {
                    v.current_session = Some(session.id);
                });
                self.set_state(c.room_id, RoomPhase::Recording);
                let hook_engine = Arc::clone(self);
                let hook_cfg = c.cfg.clone();
                let hook_room = c.room.clone();
                let hook_host = c.host.to_string();
                let hook_room_id = c.room_id.to_string();
                let hook_layout = c.layout.clone();
                let hook_run_id = session.id;
                let hook_part0 = c.paths.media.clone();
                let hook_cancel = c.cancel.clone();
                let progress_slot: vigilrec_bigo::native_driver::ProgressSlot =
                    Arc::new(std::sync::Mutex::new(None));
                let finished_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let hook_finished = Arc::clone(&finished_bytes);
                let on_part: Option<vigilrec_bigo::native_driver::PartHook> =
                    Some(Box::new(move |b: &PartBoundary| {
                        if let Some(sealed) = &b.sealed {
                            hook_finished
                                .fetch_add(sealed.bytes, std::sync::atomic::Ordering::Relaxed);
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
                            &hook_cancel,
                        );
                    }));
                let refresh_sid = native.channel.sid;
                let refresh_uid = native.owner_uid;
                let refresh: Option<vigilrec_bigo::native_driver::NativeRefresh> = {
                    let refresh_engine = Arc::clone(self);
                    let refresh_room_id = c.room_id.to_string();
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
                                Ok(_) => vigilrec_bigo::native_driver::NativeRefreshOutcome::Ended,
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
                    media: c.paths.media.clone(),
                    max_duration_sec: c.cfg.recorder.max_duration,
                    max_size_mb: c.cfg.recorder.max_size_mb,
                    max_retries: c.cfg.recorder.max_retries,
                    reconnect_delay_max: c.cfg.recorder.flv.reconnect_delay_max,
                    started_ms: c.started_ms,
                    on_part,
                    progress: Some(progress_slot.clone()),
                    refresh,
                    media_proxy: plan_leg(&StreamPlan::Native(native.clone()))
                        .map(|leg| profile.proxy_for(&c.room.platform, leg))
                        .filter(|p| !p.is_empty()),
                    cancel: c.cancel.clone(),
                };
                let result = {
                    let progress_tick = self.arc().map(|arc| {
                        super::progress::spawn_recorder_progress(
                            arc,
                            c.room_id.to_string(),
                            ProgressMedia::Fixed(c.paths.media.clone()),
                            c.started_ms,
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
                            .sessions_of_room(c.room_id)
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
                    .unwrap_or_else(|| c.paths.media.clone());
                result.map(|r| Recorded {
                    session_id: session.id,
                    bytes: r.bytes,
                    fragments: r.fragments,
                    final_media: part0_final,
                    guest_files: Vec::new(),
                })
            }
        }
    }

    /// BIGO 多嘉宾房分轨：每个发言人一路独立 MPEG-TS，不混音、不合并
    /// （docs/04 §4、docs/03 §6）。
    ///
    /// 与单流的差别只有落盘组织：票据、代理腿、断线重解析完全复用；
    /// 台账每路一个 run（`part_no=0` 会重复，共用 run 会互相覆盖）。
    pub(super) async fn record_native_guest(
        self: &Arc<Self>,
        c: &RunCtx<'_>,
        guest: &vigilrec_sources::NativeGuestPlan,
        profile: &ResolvedProfile,
    ) -> Result<Recorded, StreamEnd> {
        // 命名：同 run 共用 `<host>_<时间>` 前缀，`_u<uid>` 标识发言人。
        let stem = c
            .paths
            .media
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("live")
            .to_string();
        let stem = vigilrec_state::layout::strip_part_suffix(&stem).to_string();
        let dir = c
            .paths
            .media
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default();
        let namer: vigilrec_bigo::GuestNamer = {
            let dir = dir.clone();
            let stem = stem.clone();
            Arc::new(move |uid: u32, part_no: u32, started_ms: i64| {
                let base = format!("{stem}_u{uid}");
                let base = vigilrec_state::layout::restamp_stem(&base, started_ms).unwrap_or(base);
                dir.join(format!("{base}-P{:02}.ts", part_no.saturating_add(1)))
            })
        };
        self.set_state(c.room_id, RoomPhase::Recording);

        // 每路开一条台账会话行，并作为该路的 `run_id`。
        let first_session = Arc::new(std::sync::Mutex::new(0u64));
        let on_track: vigilrec_bigo::GuestTrackHook = {
            let engine = Arc::clone(self);
            let room = c.room.clone();
            let host = c.host.to_string();
            let room_id = c.room_id.to_string();
            let first = Arc::clone(&first_session);
            Box::new(
                move |uid: u32, media: std::path::PathBuf, started_ms: i64| match engine
                    .repo
                    .open_session(
                        &room_id,
                        &room.platform,
                        &host,
                        room.profile.as_deref(),
                        "native_guest",
                        &media.to_string_lossy(),
                        &media.with_extension("idx").to_string_lossy(),
                        started_ms,
                        0,
                        None,
                        None,
                    ) {
                    Ok(session) => {
                        if let Ok(mut guard) = first.lock() {
                            if *guard == 0 {
                                *guard = session.id;
                            }
                        }
                        engine.runtime.update(&room_id, |v: &mut RoomRuntimeView| {
                            v.current_session = Some(session.id);
                        });
                        session.id
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, uid, "分轨会话登记失败（文件仍会写盘）");
                        0
                    }
                },
            )
        };

        let hook_engine = Arc::clone(self);
        let hook_cfg = c.cfg.clone();
        let hook_room = c.room.clone();
        let hook_host = c.host.to_string();
        let hook_room_id = c.room_id.to_string();
        let hook_layout = c.layout.clone();
        let hook_part0 = c.paths.media.clone();
        let hook_cancel = c.cancel.clone();
        let finished_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let hook_finished = Arc::clone(&finished_bytes);
        let on_part: Option<vigilrec_bigo::native_driver::PartHook> =
            Some(Box::new(move |b: &PartBoundary| {
                if let Some(sealed) = &b.sealed {
                    hook_finished.fetch_add(sealed.bytes, std::sync::atomic::Ordering::Relaxed);
                }
                // 分轨每路一个 run：run_id 只能从边界里取（调用方事先不知道 uid）。
                let run_id = b
                    .opened
                    .as_ref()
                    .map(|opened| opened.run_id)
                    .or_else(|| b.sealed.as_ref().map(|sealed| sealed.run_id))
                    .unwrap_or(0);
                hook_engine.record_part_boundary(
                    &hook_cfg,
                    &hook_room,
                    &hook_host,
                    &hook_room_id,
                    &hook_layout,
                    "native_guest",
                    run_id,
                    b,
                    &hook_part0,
                    &hook_cancel,
                );
            }));

        let refresh_sid = guest.channel.sid;
        let refresh_uid = guest.owner_uid;
        let refresh_kind = guest.kind;
        let refresh: Option<vigilrec_bigo::native_driver::NativeRefresh> = {
            let refresh_engine = Arc::clone(self);
            let refresh_room_id = c.room_id.to_string();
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
                    let lite =
                        tokio::time::timeout(Duration::from_secs(3), engine.probe_room_lite(&rid))
                            .await;
                    if let Ok(Ok(p)) = lite {
                        if !p.live {
                            return vigilrec_bigo::native_driver::NativeRefreshOutcome::Ended;
                        }
                    }
                    match engine.plan_for(&rid).await {
                        Ok(StreamPlan::NativeGuest(plan))
                            if plan.channel.sid == refresh_sid
                                && plan.owner_uid == refresh_uid
                                && plan.kind == refresh_kind =>
                        {
                            vigilrec_bigo::native_driver::NativeRefreshOutcome::Channel(
                                plan.channel,
                            )
                        }
                        // 换房、下播、房型变化（语音↔混合）都收尾，交给下一轮重新决策。
                        Ok(_) => vigilrec_bigo::native_driver::NativeRefreshOutcome::Ended,
                        Err((code, _))
                            if code == "room_offline"
                                || code == "offline"
                                || code == "room_not_found" =>
                        {
                            vigilrec_bigo::native_driver::NativeRefreshOutcome::Ended
                        }
                        Err((code, msg)) => {
                            vigilrec_bigo::native_driver::NativeRefreshOutcome::Failed(format!(
                                "{code}: {msg}"
                            ))
                        }
                    }
                });
                fut
            }))
        };

        let job = vigilrec_bigo::GuestJob {
            channel: guest.channel.clone(),
            owner_uid: guest.owner_uid,
            hybrid: matches!(guest.kind, vigilrec_sources::GuestKind::Hybrid),
            namer,
            max_duration_sec: c.cfg.recorder.max_duration,
            max_size_mb: c.cfg.recorder.max_size_mb,
            on_part,
            on_track: Some(on_track),
            refresh,
            media_proxy: plan_leg(&StreamPlan::NativeGuest(guest.clone()))
                .map(|leg| profile.proxy_for(&c.room.platform, leg))
                .filter(|p| !p.is_empty()),
            cancel: c.cancel.clone(),
        };
        let result = vigilrec_bigo::record_native_guest(job).await?;
        if result.tracks.is_empty() {
            // 一路都没收到媒体：按「媒体流结束」上抛，交给引擎重探平台。
            return Err(StreamEnd::protocol(
                MediaEnd::StreamEnded,
                "native_guest_empty",
                "BIGO 多嘉宾房没有收到任何发言人的媒体",
            ));
        }
        let mut files = Vec::new();
        let mut bytes = 0u64;
        let mut frames = 0u64;
        for track in &result.tracks {
            bytes = bytes.saturating_add(track.bytes);
            frames = frames.saturating_add(track.frames);
            for part in &track.parts {
                files.push(part.media_path.clone());
            }
        }
        files.sort();
        files.dedup();
        let session_id = first_session.lock().map(|guard| *guard).unwrap_or(0);
        tracing::info!(
            room = %c.room_id,
            tracks = result.tracks.len(),
            files = files.len(),
            bytes,
            frames,
            "BIGO 多嘉宾分轨结束"
        );
        Ok(Recorded {
            session_id,
            bytes,
            fragments: u64::try_from(files.len()).unwrap_or(u64::MAX),
            final_media: files
                .first()
                .cloned()
                .unwrap_or_else(|| c.paths.media.clone()),
            guest_files: files,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_and_rate_limited_probe_stay_retryable() {
        for status in [
            vigilrec_sources::LiveStatus::Unknown,
            vigilrec_sources::LiveStatus::RateLimited,
        ] {
            let p = vigilrec_sources::Probe::offline("x", status);
            assert!(
                matches!(refresh_from_unavailable_probe(&p), FlvRefresh::Failed(_)),
                "status={status:?} 必须按可重试刷新失败处理，不能提前结束录制"
            );
        }
        let offline = vigilrec_sources::Probe::offline("x", vigilrec_sources::LiveStatus::Offline);
        assert!(matches!(
            refresh_from_unavailable_probe(&offline),
            FlvRefresh::NotRecordable(_)
        ));
    }
}
