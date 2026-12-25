//! Agora（WebRTC）取流：信令会话 + token 续期 + 分片封口记账。

use super::super::helpers::*;
use super::super::*;
use super::RunCtx;

impl Engine {
    /// Agora 的产物形态与另外三条链不同：视频是 Annex-B 裸流、音频是 Ogg，
    /// 驱动器收尾时已经用 ffmpeg `-c:v copy` 封成了 mp4。所以这里把成品搬到
    /// `paths.media`，后面走同一套 `finalize_and_post`——嗅探会认出它已经是
    /// mp4，不会再换封装。
    pub(super) async fn record_webrtc(
        self: &Arc<Self>,
        c: &RunCtx<'_>,
        rtc_plan: &vigilrec_sources::WebRtcPlan,
        adapter: &Arc<dyn SourceAdapter>,
        adapter_ctx: &AdapterCtx,
        probe: &vigilrec_sources::Probe,
    ) -> Result<Recorded, StreamEnd> {
        // Agora token 有效期约 60s：到期前由 record 层触发这里重新解析房间，
        // 拿一枚新签发的 token（capture 不认识平台适配器）。
        let agora_refresh: vigilrec_agora::session::TokenRefresh = {
            let adapter = Arc::clone(adapter);
            let ctx = adapter_ctx.clone();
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

        let session = self.repo.open_session(
            c.room_id,
            &c.room.platform,
            c.host,
            c.room.profile.as_deref(),
            "webrtc",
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
                // 与 FLV 同理：WebRTC 链没有 playlists 状态机，进入录制要显式置位。
                self.set_state(c.room_id, RoomPhase::Recording);
                // 每封口一片就当场登记台账并拉起滚动合并。缺了这一步，
                // Agora 的片要等主播下播、`record()` 返回后才出现，
                // “每 N 片自动合并转移”永远不会在录制过程中发生。
                let hook_engine = Arc::clone(self);
                let hook_cfg = c.cfg.clone();
                let hook_room = c.room.clone();
                let hook_host = c.host.to_string();
                let hook_room_id = c.room_id.to_string();
                let hook_layout = c.layout.clone();
                let hook_run_id = session.id;
                let hook_part0 = c.paths.media.clone();
                let hook_cancel = c.cancel.clone();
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
                            hook_sealed.fetch_add(s.bytes, std::sync::atomic::Ordering::Relaxed);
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
                            &hook_cancel,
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
                let job = vigilrec_agora::session::AgoraJob::new(agora_plan, &c.paths.dir, c.host)
                    // 音频模式从 config 来：默认 Copy 零转码，
                    // 只有 agora.audio_mode 显式写 aac 才转 AAC。
                    .with_audio_mode(agora_audio_mode(c.cfg))
                    // 云代理可用性探测开关（docs/02 §1.2 表 16 `agora.cloud_proxy`）。
                    .with_cloud_proxy(c.cfg.agora.cloud_proxy)
                    .with_segment_limits(
                        u64::try_from(c.cfg.recorder.max_duration.max(0)).unwrap_or(0),
                        u64::try_from(c.cfg.recorder.max_size_mb.max(0)).unwrap_or(0),
                    )
                    .with_output(c.paths.media.clone(), c.started_ms)
                    .with_progress_path(Arc::clone(&cur_part))
                    .with_token_refresh(agora_refresh)
                    .with_http(c.client.clone())
                    .with_cancel(c.cancel.clone())
                    .with_tools(
                        c.cfg.recorder.ffmpeg_path.clone(),
                        c.cfg.recorder.ffprobe_path.clone(),
                    )
                    .with_part_hook(agora_hook);
                let result = {
                    let progress_tick = self.arc().map(|arc| {
                        super::progress::spawn_recorder_progress(
                            arc,
                            c.room_id.to_string(),
                            ProgressMedia::Current(Arc::clone(&cur_part)),
                            c.started_ms,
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
                        // 裸流/Ogg 与隐藏工作目录由 `agora::session::record` 在后台 mux
                        // 排空后统一清理（超时未归零时保留，避免边删边读）。
                        if r.streamed {
                            // 每片已在封口时由 `record_part_boundary` 登记并
                            // 触发滚动合并；这里只上报本次 run 的结果，
                            // 不能再重复登记会话行。
                            // 收尾兜底：末片为空或回调没来得及封口时，
                            // 把本 run 仍处于 Recording 的行一并收口，
                            // 否则合并扫描会一直看到“未封口片”。
                            let mut part0_real: Option<std::path::PathBuf> = None;
                            if let Ok(rows) = self.repo.sessions_of_run(session.id) {
                                for rec in rows {
                                    if rec.part_no == 0 {
                                        part0_real =
                                            Some(std::path::PathBuf::from(&rec.media_path));
                                    }
                                    if rec.ended_at.is_none() {
                                        let _ = self.repo.finish_session(
                                            rec.id,
                                            Self::ts_ms(),
                                            0,
                                            0,
                                            SessionStatus::Completed,
                                        );
                                    }
                                }
                            }
                            Ok(Recorded {
                                session_id: session.id,
                                bytes: r.video_bytes + r.audio_bytes,
                                fragments: u64::from(r.part_count),
                                // part0 改名 `-P01` 后用台账真实路径，避免收尾拿旧名误报文件不存在。
                                final_media: part0_real.unwrap_or_else(|| c.paths.media.clone()),
                                guest_files: Vec::new(),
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
                                    c.room_id,
                                    &c.room.platform,
                                    c.host,
                                    c.room.profile.as_deref(),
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
                                fragments: u64::try_from(r.segments.len()).unwrap_or(u64::MAX),
                                final_media: c.paths.media.clone(),
                                guest_files: Vec::new(),
                            })
                        } else if let Some(out) = &r.output {
                            if let Some(parent) = c.paths.media.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            if let Err(e) = std::fs::rename(out, &c.paths.media) {
                                Err(StreamEnd::storage(
                                    MediaEnd::Fatal,
                                    "io_failed",
                                    format!("搬移 Agora 成品失败：{e}"),
                                )
                                .with_recovery(Recovery::PausePermanent))
                            } else {
                                Ok(Recorded {
                                    session_id: session.id,
                                    bytes: r.video_bytes + r.audio_bytes,
                                    fragments: u64::from(u32::try_from(r.parts.len()).unwrap_or(0)),
                                    final_media: c.paths.media.clone(),
                                    guest_files: Vec::new(),
                                })
                            }
                        } else {
                            Err(StreamEnd::infra(
                                MediaEnd::StreamEnded,
                                "agora.empty",
                                "Agora 会话结束但没有成品",
                            ))
                        }
                    }
                    Err(e) => Err(e.clone()),
                };
                // part0 可能已在上面的分段循环里用「下一片开始时刻」收尾，
                // 不能再拿 now 覆盖（否则它的墙钟时长会变成整场时长）。
                // Err 时 `settled` 没有 Recorded，也不能把它当 Completed：
                // 本 run 仍未封口的行（streamed 模式可能已有多片）一并收口，
                // 成功 Completed，失败 Failed（已有字节取台账 rec.total_bytes）。
                let ok = settled.is_ok();
                let (ok_bytes, ok_frags) = match settled.as_ref() {
                    Ok(r) => (r.bytes, r.fragments),
                    Err(_) => (0, 0),
                };
                if let Ok(rows) = self.repo.sessions_of_run(session.id) {
                    for rec in rows.into_iter().filter(|r| r.ended_at.is_none()) {
                        let (bytes, fragments) = if ok {
                            (ok_bytes, ok_frags)
                        } else {
                            (rec.total_bytes, rec.segment_count)
                        };
                        let _ = self.repo.finish_session(
                            rec.id,
                            Self::ts_ms(),
                            bytes,
                            fragments,
                            if ok {
                                SessionStatus::Completed
                            } else {
                                SessionStatus::Failed
                            },
                        );
                    }
                }
                settled
            }
        }
    }
}
