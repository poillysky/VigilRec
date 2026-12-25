//! 直链（MP4/TS）下载：响应头分类 + 分块续传 + 单连接回退。

use super::super::helpers::*;
use super::super::*;
use super::RunCtx;

impl Engine {
    pub(super) async fn record_direct(
        &self,
        c: &RunCtx<'_>,
        direct: &vigilrec_sources::DirectPlan,
    ) -> Result<Recorded, StreamEnd> {
        let session = self
            .repo
            .open_session(
                c.room_id,
                &c.room.platform,
                c.host,
                c.room.profile.as_deref(),
                "direct",
                &c.paths.media.to_string_lossy(),
                &c.paths.index.to_string_lossy(),
                c.started_ms,
                0,
                None,
                None,
            )
            .map_err(|e| {
                StreamEnd::storage(MediaEnd::Fatal, "store_failed", format!("建会话失败：{e}"))
                    .with_recovery(Recovery::PausePermanent)
            })?;
        self.set_state(c.room_id, RoomPhase::Recording);
        self.runtime.update(c.room_id, |v: &mut RoomRuntimeView| {
            v.current_session = Some(session.id);
        });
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
        // R-15：直链鉴权/永久错误分类（对齐 girlscam direct.rs `dial()`：401/403→Auth、
        // 404/410→Ended、其它 4xx→Permanent）。下载器把所有错误都坍缩成字符串，
        // 无法可靠区分死 Cookie，故在下载前先探一次响应头按状态码分类，命中即返回
        // 明确错误码交给 orchestrator classify_start_error 决定暂停/停止/重试。
        if let Some(head) = probe_head(
            c.client.as_ref(),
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
        let cancel_arc = Arc::new(c.cancel.clone());
        let gate = Arc::new(ConcurrencyGate::new(DEFAULT_DIRECT_CONCURRENCY, 16));
        let out_dir = c.paths.media.parent().unwrap_or(&c.paths.dir);
        let filename = c
            .paths
            .media
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("media.mp4");
        // 先下载到隐藏临时文件，探测确认含音轨后再原子改名成可见成品：
        // 可见文件一旦出现就带音轨；缺音轨源直接删除临时文件，不产出成品。
        let tmp_name = format!(".pending-{}-{filename}", session.id);
        let tmp_path = out_dir.join(&tmp_name);
        let bytes = match DirectDownloader::new()
            .download(
                c.client.clone(),
                &direct.url,
                &direct.headers,
                out_dir,
                &tmp_name,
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
                match Mp4Downloader::new()
                    .download(
                        c.client.as_ref(),
                        &direct.url,
                        &direct.headers,
                        &tmp_path,
                        limiter.as_ref(),
                        cancel_arc.as_ref(),
                    )
                    .await
                {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp_path);
                        if let Some(t) = progress_tick.as_ref() {
                            t.abort();
                        }
                        let _ = self.repo.finish_session(
                            session.id,
                            Self::ts_ms(),
                            0,
                            0,
                            SessionStatus::Failed,
                        );
                        return Err(StreamEnd::protocol(
                            MediaEnd::Fatal,
                            "download_failed",
                            format!("直链下载失败：{e}"),
                        ));
                    }
                }
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                if let Some(t) = progress_tick.as_ref() {
                    t.abort();
                }
                let _ = self.repo.finish_session(
                    session.id,
                    Self::ts_ms(),
                    0,
                    0,
                    SessionStatus::Failed,
                );
                return Err(StreamEnd::protocol(
                    MediaEnd::Fatal,
                    "download_failed",
                    format!("直链分块下载失败：{e}"),
                ));
            }
        };
        let ffprobe = c.cfg.recorder.ffprobe_path.clone();
        let probe_path = tmp_path.clone();
        let audio_missing =
            tokio::task::spawn_blocking(move || missing_audio(&ffprobe, &probe_path))
                .await
                .ok()
                .flatten();
        if let Some(reason) = audio_missing {
            let _ = std::fs::remove_file(&tmp_path);
            if let Some(t) = progress_tick.as_ref() {
                t.abort();
            }
            let _ =
                self.repo
                    .finish_session(session.id, Self::ts_ms(), 0, 0, SessionStatus::Failed);
            return Err(StreamEnd::infra(
                MediaEnd::Transient,
                "missing_audio",
                format!("直链成品缺少音频轨，拒绝产出：{reason}"),
            ));
        }
        // 统一 staging `.ts`：源已是 TS 直接落位；mp4/flv 等零转码转封装成 TS。
        let mut staged_path = tmp_path.clone();
        // 只读文件头 1KiB：整文件读入内存会把多 GB 直链成品直接顶爆（OOM）。
        let head = std::fs::File::open(&tmp_path)
            .ok()
            .map(|mut f| {
                use std::io::Read as _;
                let mut buf = [0u8; 1024];
                let n = f.read(&mut buf).unwrap_or(0);
                vigilrec_media::sniff::sniff_head(&buf[..n])
            })
            .unwrap_or(vigilrec_media::sniff::ContainerKind::Unknown);
        if head != vigilrec_media::sniff::ContainerKind::Ts {
            let remuxed = out_dir.join(format!(".remux-{}-{filename}", session.id));
            let source = tmp_path.clone();
            let out = remuxed.clone();
            let ffmpeg = c.cfg.recorder.ffmpeg_path.clone();
            let status = tokio::process::Command::new(&ffmpeg)
                .args([
                    "-y",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-fflags",
                    "+genpts",
                    "-i",
                ])
                .arg(&source)
                .args([
                    "-map",
                    "0:v:0",
                    "-map",
                    "0:a:0?",
                    "-c",
                    "copy",
                    "-f",
                    "mpegts",
                    "-flush_packets",
                    "1",
                ])
                .arg(&out)
                .output()
                .await;
            let ok = matches!(&status, Ok(o) if o.status.success());
            if !ok {
                let detail = match &status {
                    Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_string(),
                    Err(e) => e.to_string(),
                };
                let _ = std::fs::remove_file(&tmp_path);
                let _ = std::fs::remove_file(&remuxed);
                if let Some(t) = progress_tick.as_ref() {
                    t.abort();
                }
                let _ = self.repo.finish_session(
                    session.id,
                    Self::ts_ms(),
                    0,
                    0,
                    SessionStatus::Failed,
                );
                return Err(StreamEnd::storage(
                    MediaEnd::Fatal,
                    "io_failed",
                    format!("直链转 TS 失败：{detail}"),
                ));
            }
            let _ = std::fs::remove_file(&tmp_path);
            staged_path = remuxed;
            // 转封装后再确认一次音轨，绝不把缺音轨 TS 落成可见成品。
            let ffprobe = c.cfg.recorder.ffprobe_path.clone();
            let probe_path = staged_path.clone();
            let audio_missing =
                tokio::task::spawn_blocking(move || missing_audio(&ffprobe, &probe_path))
                    .await
                    .ok()
                    .flatten();
            if let Some(reason) = audio_missing {
                let _ = std::fs::remove_file(&staged_path);
                if let Some(t) = progress_tick.as_ref() {
                    t.abort();
                }
                let _ = self.repo.finish_session(
                    session.id,
                    Self::ts_ms(),
                    0,
                    0,
                    SessionStatus::Failed,
                );
                return Err(StreamEnd::infra(
                    MediaEnd::Transient,
                    "missing_audio",
                    format!("直链 TS 成品缺少音频轨，拒绝产出：{reason}"),
                ));
            }
        }
        if let Err(e) = std::fs::rename(&staged_path, &c.paths.media) {
            let _ = std::fs::remove_file(&staged_path);
            if let Some(t) = progress_tick.as_ref() {
                t.abort();
            }
            let _ =
                self.repo
                    .finish_session(session.id, Self::ts_ms(), 0, 0, SessionStatus::Failed);
            return Err(StreamEnd::storage(
                MediaEnd::Fatal,
                "io_failed",
                format!("直链成品落位失败：{e}"),
            ));
        }
        let final_bytes = std::fs::metadata(&c.paths.media)
            .map(|m| m.len())
            .unwrap_or(bytes);
        if let Some(t) = progress_tick {
            t.abort();
        }
        self.metrics.record_bytes(final_bytes);
        let _ = self.repo.finish_session(
            session.id,
            Self::ts_ms(),
            final_bytes,
            1,
            SessionStatus::Completed,
        );
        Ok(Recorded {
            session_id: session.id,
            bytes,
            fragments: 1,
            final_media: c.paths.media.clone(),
            guest_files: Vec::new(),
        })
    }
}
