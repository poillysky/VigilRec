use super::control::{FinalizeFetcher, FinalizeSource};
use super::helpers::*;
use super::*;

impl Engine {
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
                Err(end) => {
                    tracing::warn!(
                        session_id = sess.id,
                        code = %end.code,
                        msg = %end.message,
                        "启动收尾失败"
                    );
                    // 已经是 Completed（入库成功、只是台账回填没走到）就不该被
                    // 打成 Failed；其余情况终结成 Failed，避免下次重启又被
                    // `sessions_needing_finalize` 捞出来。
                    if let Err(e) = self.repo.update_session(
                        sess.id,
                        |r: &mut vigilrec_state::SessionRecord| {
                            if !matches!(r.status, SessionStatus::Completed) {
                                r.status = SessionStatus::Failed;
                            }
                        },
                    ) {
                        tracing::error!(
                            session_id = sess.id,
                            error = %e,
                            "启动收尾失败后标记 Failed 未落库：会话可能被反复重试"
                        );
                    }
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
                if let Err(e) = self.repo.update_task(&task.id, |t| {
                    t.status = TaskStatus::Failed;
                    t.error = Some("产物记录不存在".to_string());
                    t.updated_at = now;
                }) {
                    tracing::error!(
                        task = %task.id,
                        error = %e,
                        "后处理任务（产物记录不存在）标记 Failed 失败"
                    );
                }
                continue;
            };
            let room = match self.room_cfg(&cfg, &artifact.room_id) {
                Some(r) => r,
                None => {
                    if let Err(e) = self.repo.update_task(&task.id, |t| {
                        t.status = TaskStatus::Failed;
                        t.error = Some("房间配置已不存在".to_string());
                        t.updated_at = now;
                    }) {
                        tracing::error!(
                            task = %task.id,
                            error = %e,
                            "后处理任务（房间配置已不存在）标记 Failed 失败"
                        );
                    }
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
            let outcome = self.run_post(&ready, true).await;
            // 空流水线 / 已完成都算消费成功；失败必须落成 Failed，不能无条件
            // 标 Done 把失败任务吞掉（用户永远看不到这条后处理失败）。
            let ok = outcome.is_ok();
            let err = outcome.error.clone();
            if let Err(e) = self.repo.update_task(&task.id, |t| {
                if ok {
                    t.status = TaskStatus::Done;
                } else {
                    t.status = TaskStatus::Failed;
                    t.error = err;
                }
                t.updated_at = Self::ts_ms();
            }) {
                tracing::warn!(task = %task.id, error = %e, "启动补后处理回写任务状态失败");
            }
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
    /// 清理被中断的合并临时目录（`.tmp-*-merge-*-work`）。
    ///
    /// 这些目录里是分片拷贝（单场可达数 GB），进程被强杀时收尾跑不到就留在
    /// staging；它非空，`prune_empty_dirs` 永远删不掉，界面上表现为「清不掉的
    /// 空间文件夹」。只清 30 分钟以前的，正在合并的不会被误伤。
    pub(crate) fn sweep_staging_temps(&self) -> usize {
        let min_age = std::time::Duration::from_secs(30 * 60);
        let mut removed = 0usize;
        for root in self.layout.staging_roots() {
            removed += vigilrec_capture::finalize::sweep_stale_merge_dirs(root, min_age);
        }
        removed
    }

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
            // 只跳过「这个 run 仍在录制」的组：同一房间可能已经在另一个新 run
            // 里继续直播，旧 run 的已收尾分片若不补合并会一直压在 staging（实测
            // 重启后旧 run 留着 1.2GB+ 分片等主播下播才动）。新 run 的 part 仍
            // 在追加时其会话行还是 Recording / 无 ended_at，必须留给滚动合并。
            let still_recording = self
                .repo
                .sessions_of_run(run_id)
                .unwrap_or_default()
                .iter()
                .any(|s| s.status == vigilrec_state::models::SessionStatus::Recording);
            if still_recording {
                tracing::debug!(room_id, run_id, "run 仍在录，跳过启动补合并");
                continue;
            }
            recs.sort_by_key(|s| (s.part_no, s.id));
            // 首片可能已在历史合并里被删（或上次失败残留），不能因为首片文件
            // 不存在就把整组永久跳过：取第一条文件仍在的记录作为会话锚点。
            let Some(first) = recs.iter().find(|s| PathBuf::from(&s.media_path).is_file()) else {
                tracing::debug!(room_id, run_id, "该 run 没有可用的分片文件，跳过启动补合并");
                continue;
            };
            let media = PathBuf::from(&first.media_path);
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
                Err(end) => {
                    tracing::warn!(
                        room_id,
                        run_id,
                        code = %end.code,
                        msg = %end.message,
                        "启动补合并失败，保留分片待下次重试"
                    );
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
    ) -> Result<(), StreamEnd> {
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
        let writer = SessionWriter::spawn(writer_config(&session_cfg, &probe)).map_err(|e| {
            StreamEnd::storage(MediaEnd::Fatal, "io_failed", format!("收尾写线程失败：{e}"))
                .with_recovery(Recovery::PausePermanent)
        })?;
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
        if let Err(e) = self.repo.finish_session(
            sess.id,
            Self::ts_ms(),
            bytes,
            fragments,
            SessionStatus::Completed,
        ) {
            tracing::error!(
                session_id = sess.id,
                error = %e,
                "启动收尾写会话 Completed 失败：统计量/状态未同步"
            );
        }

        if !media.exists() {
            return Err(StreamEnd::archive(
                MediaEnd::Fatal,
                "artifact_missing",
                format!("媒体文件不存在：{}", media.display()),
            )
            .with_retryable(false)
            .with_recovery(Recovery::PausePermanent));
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
        if let Err(e) = self.repo.commit_artifact(&art, &[rec.id]) {
            tracing::error!(
                room = %room_id,
                artifact = %art.id,
                error = %e,
                "启动收尾补登记产物失败：成品已落盘但台账缺失，下次启动可能重复归档"
            );
        }
    }

    /// 收尾：判活 → 归档 → 建产物 → 后处理。
    pub(super) async fn finalize_and_post(
        &self,
        sess: &SessionRef<'_>,
        paths: &vigilrec_state::SessionPaths,
        layout: &vigilrec_state::Layout,
    ) -> Result<(), StreamEnd> {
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
            let remaining_parts = self.run_total_part_count(room_id, paths);
            if finalize_merge_enabled(protocol)
                && (cfg.output.archive_merge_enabled || remaining_parts > 0)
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
                // part0 已不在：无论尾巴是否合并成功，都要尝试收空目录。
                // 还有分片时目录非空，prune 自然不会删。
                if let Err(e) = prune_empty_dirs(&paths.dir, layout.staging_root_of(&paths.dir)) {
                    tracing::warn!(error = %e, "收 staging 空目录失败（产物已落盘）");
                }
                return Ok(());
            }
            // part0 已被改名 `-P01` 或被作为缺音轨隔离片删除：若本 run 没有剩余正常待归档片，
            // 属正常收工（或全是已判废片），收空目录后返回 Ok，绝不永久暂停房间。
            if remaining_parts == 0 {
                let _ = prune_empty_dirs(&paths.dir, layout.staging_root_of(&paths.dir));
                return Ok(());
            }
            return Err(StreamEnd::archive(
                MediaEnd::Fatal,
                "artifact_missing",
                format!("媒体文件不存在：{}", paths.media.display()),
            )
            .with_retryable(false));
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
                        if let Err(rm) = std::fs::remove_file(&tmp) {
                            tracing::warn!(tmp = %tmp.display(), error = %rm, "清理抽音轨临时文件失败");
                        }
                    }
                }
                Err(e) => {
                    if let Err(rm) = std::fs::remove_file(&tmp) {
                        tracing::warn!(tmp = %tmp.display(), error = %rm, "清理抽音轨临时文件失败");
                    }
                    tracing::warn!(error = %e, "抽音轨失败，保留原始录像");
                }
            }
        }
        let bytes = std::fs::metadata(&paths.media)
            .map(|m| m.len())
            .unwrap_or(0);
        let duration = probe_duration(&cfg.recorder.ffprobe_path, &paths.media);
        let rule = KeepRule::from_config(
            cfg.recorder.min_file_size_mb.max(cfg.output.min_archive_mb),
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
            return Err(StreamEnd::archive(
                MediaEnd::Fatal,
                "unplayable",
                format!("不可播放：{} 字节 / 容器无法识别 / 时长未知", bytes),
            )
            .with_retryable(false));
        }
        // 全平台缺音轨拒绝产出：归档最后兜底。确认无音轨时不写 archive、不建产物、
        // 不打 .suspect，直接删 staging 废片与 .idx、台账判 Failed 并收空目录；
        // 返回非暂停错误（不带 PausePermanent），交外层调度继续后续录制。
        if let Some(reason) = missing_audio(&cfg.recorder.ffprobe_path, &paths.media) {
            tracing::warn!(room = %room_id, path = %paths.media.display(), "{reason}：拒绝产出无音轨成品，已删除废片");
            self.push_event_detail(
                EventLevel::Warn,
                NotifyCategory::Recording,
                "artifact.missing_audio",
                room_id,
                &[("reason", reason.as_str())],
            );
            for s in self
                .repo
                .sessions_of_room(room_id)
                .unwrap_or_default()
                .into_iter()
                .filter(|s| {
                    s.media_path == paths.media.to_string_lossy()
                        && s.status != vigilrec_state::models::SessionStatus::Failed
                })
            {
                if let Err(e) = self.repo.finish_session(
                    s.id,
                    s.ended_at.unwrap_or_else(Self::ts_ms),
                    s.total_bytes,
                    s.segment_count,
                    vigilrec_state::models::SessionStatus::Failed,
                ) {
                    tracing::error!(session_id = s.id, error = %e, "缺音轨文件标记 Failed 失败");
                }
            }
            let _ = std::fs::remove_file(&paths.media);
            let _ = std::fs::remove_file(&paths.index);
            let _ = prune_empty_dirs(&paths.dir, layout.staging_root_of(&paths.dir));
            return Err(
                StreamEnd::archive(MediaEnd::Transient, "missing_audio", reason)
                    .with_retryable(false),
            );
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
                    let damaged = layout.damaged_of(&paths.media);
                    let _ = std::fs::create_dir_all(&damaged);
                    let name = paths
                        .media
                        .file_name()
                        .map(|n| n.to_os_string())
                        .unwrap_or_else(|| "artifact".into());
                    let moved = place(&paths.media, &damaged.join(name));
                    // 索引必须跟着走：留在 staging 就成了孤儿，`.idx` 里记着
                    // 分片偏移，孤零零一份谁也对不上，只会让下次清扫把它当垃圾。
                    if let Ok(placed) = &moved {
                        if paths.index.exists() {
                            let _ =
                                std::fs::rename(&paths.index, placed.dest.with_extension("idx"));
                        }
                    }
                }
                return Err(StreamEnd::archive(
                    MediaEnd::Fatal,
                    "artifact_rejected",
                    verdict.reason(),
                )
                .with_retryable(false)
                .with_recovery(Recovery::PausePermanent));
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
        // 合并开关关闭且已切分（>1 片）时走同一条归档管线，但按「每片一组」
        // 逐片各自归档，不再合并（开关关闭 = 不合并）。
        if finalize_merge_enabled(protocol)
            && (cfg.output.archive_merge_enabled || self.run_total_part_count(room_id, paths) > 1)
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

        // 单文件归档必须与滚动转移/滚动合并共用同一把房间 merge_gate：拿到锁后复查
        // 文件仍存在，防止并发 worker 已把 part0 转移导致二次 place 失败或重复归档。
        let single_gate = self.rooms.merge_gate(room_id);
        let _single_guard = single_gate.lock().await;
        if !paths.media.exists() {
            let _ = prune_empty_dirs(&paths.dir, layout.staging_root_of(&paths.dir));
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
                        if let Err(rm) = std::fs::remove_file(&tmp) {
                            tracing::warn!(tmp = %tmp.display(), error = %rm, "清理换封装临时文件失败");
                        }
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
                StreamEnd::infra(
                    MediaEnd::Fatal,
                    "archive_failed",
                    format!("归档失败 {}: {e}", dest.display()),
                )
                .with_recovery(Recovery::PausePermanent)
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
            .map_err(|e| {
                StreamEnd::storage(
                    MediaEnd::Fatal,
                    "store_failed",
                    format!("写产物记录失败：{e}"),
                )
                .with_recovery(Recovery::PausePermanent)
            })?;
        self.push_event(
            EventLevel::Info,
            NotifyCategory::Storage,
            "artifact.created",
            room_id,
        );
        self.hooks.on_artifact_ready(room_id, &ready);

        // 后处理按**不阻塞录制**执行：归档与产物落库已经完成，元数据/封面
        // 生成交给后台任务，房间循环立即返回继续下一场（`run_post` 内部自己
        // 把真正执行放进 `spawn_blocking`，不占 tokio worker）。
        let post_ready = ready;
        let post_path = post_ready.path.clone();
        if let Some(engine) = self.arc() {
            vigilrec_task::TaskSet::process_global().spawn("post-run", async move {
                let _ = engine.run_post(&post_ready, false).await;
            });
        } else {
            tracing::debug!(path = %post_path.display(), "引擎已析构，跳过后处理");
        }
        Ok(())
    }

    /// 分轨归档：每个发言人文件各自搬进归档目录，**不合并、不换容器**。
    ///
    /// 分轨（BIGO 多嘉宾）每路是一个独立的 MPEG-TS 序列，文件名带 `_u<uid>`
    /// （docs/03 §6）。把多路混成一个成品既不能播（不同发言人的时间轴互相穿插）
    /// 也违背「只留某个人」的初衷，所以这里逐文件归档、逐文件出产物记录。
    pub(super) async fn finalize_guest_tracks(
        self: &Arc<Self>,
        sess: &SessionRef<'_>,
        dir: &Path,
        files: &[PathBuf],
        layout: &vigilrec_state::Layout,
    ) -> Result<(), StreamEnd> {
        let SessionRef {
            cfg,
            room,
            host,
            room_id,
            started_ms,
            ..
        } = *sess;
        let vars = vigilrec_state::TemplateVars {
            platform: &room.platform,
            host,
            started_ms,
        };
        // 归档目录由模板决定；文件名保留 `_u<uid>-P<nn>`，同名不同人不能互相覆盖。
        let template_dest = layout.archive_path_as(&vars, "ts");
        let archive_dir = template_dest
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| template_dest.clone());
        let mut archived = 0usize;
        // 台账行是钩子在开录时建的，先按 staging 路径索引，归档后再按目标路径回写。
        let sessions = self.repo.sessions_of_room(room_id).unwrap_or_default();
        for file in files {
            if !file.exists() {
                continue;
            }
            let bytes = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
            if bytes == 0 {
                // 空片不落盘、不占号（docs/03 §6）。
                if let Err(rm) = std::fs::remove_file(file) {
                    tracing::warn!(file = %file.display(), error = %rm, "清理空片失败");
                }
                continue;
            }
            let duration = probe_duration(&cfg.recorder.ffprobe_path, file);
            if matches!(
                vigilrec_media::sniff_file(file),
                vigilrec_media::ContainerKind::Unknown
            ) && duration.is_none()
            {
                // 认不出容器又探不出时长：留在 staging 等人工处理，绝不搬进归档。
                tracing::warn!(path = %file.display(), bytes, "分轨文件不可播放，保留在 staging");
                self.push_event(
                    EventLevel::Warn,
                    NotifyCategory::Storage,
                    "artifact.suspect_unplayable",
                    room_id,
                );
                continue;
            }
            // 分轨缺音轨同样拒绝产出：删除废片与 .idx、台账判 Failed，跳过归档。
            if let Some(reason) = missing_audio(&cfg.recorder.ffprobe_path, file) {
                tracing::warn!(room = %room_id, path = %file.display(), "{reason}：拒绝产出无音轨分轨成品，已删除废片");
                self.push_event_detail(
                    EventLevel::Warn,
                    NotifyCategory::Recording,
                    "artifact.missing_audio",
                    room_id,
                    &[("reason", reason.as_str())],
                );
                if let Some(row) = sessions
                    .iter()
                    .find(|s| s.media_path.as_str() == file.to_string_lossy())
                {
                    let _ = self
                        .repo
                        .set_session_status(row.id, vigilrec_state::models::SessionStatus::Failed);
                }
                let _ = std::fs::remove_file(file);
                let _ = std::fs::remove_file(file.with_extension("idx"));
                continue;
            }
            let Some(name) = file.file_name() else {
                continue;
            };
            let dest = archive_dir.join(name);
            let placed = place(file, &dest).map_err(|e| {
                StreamEnd::infra(
                    MediaEnd::Fatal,
                    "archive_failed",
                    format!("分轨归档失败 {}: {e}", dest.display()),
                )
                .with_recovery(Recovery::PausePermanent)
            })?;
            if file.with_extension("idx").exists() {
                let _ = std::fs::rename(
                    file.with_extension("idx"),
                    placed.dest.with_extension("idx"),
                );
            }
            let staging = file.to_string_lossy().to_string();
            let row = sessions.iter().find(|s| s.media_path == staging);
            if let Some(row) = row {
                if let Err(e) = self.repo.update_session(row.id, |s| {
                    s.media_path = placed.dest.to_string_lossy().to_string();
                    s.index_path = placed
                        .dest
                        .with_extension("idx")
                        .to_string_lossy()
                        .to_string();
                }) {
                    tracing::error!(
                        session_id = row.id,
                        error = %e,
                        "归档后回写会话路径失败：台账仍指向 staging，后续清理可能误删"
                    );
                }
            }
            let created_at = Self::ts_ms();
            let duration_ms = duration.map(|d| (d * 1000.0) as u64).unwrap_or(0);
            let ready = ArtifactReady {
                artifact_id: artifact_id(created_at),
                room_id: room_id.to_string(),
                path: placed.dest.clone(),
                container: "ts".to_string(),
                duration_sec: duration.unwrap_or(0.0),
                bytes: placed.bytes,
                started_at: created_at.saturating_sub(i64::try_from(duration_ms).unwrap_or(0)),
                ended_at: created_at,
                parts: row.map(session_part_ref).into_iter().collect(),
                meta: std::collections::BTreeMap::from([("host".to_string(), host.to_string())]),
            };
            let session_id = row.map_or(0, |s| s.id);
            let artifact = artifact_record_from_ready(&ready, session_id, vec![session_id], false);
            self.repo
                .commit_artifact(&artifact, &[session_id])
                .map_err(|e| {
                    StreamEnd::storage(
                        MediaEnd::Fatal,
                        "store_failed",
                        format!("写分轨产物记录失败：{e}"),
                    )
                    .with_recovery(Recovery::PausePermanent)
                })?;
            self.push_event(
                EventLevel::Info,
                NotifyCategory::Storage,
                "artifact.created",
                room_id,
            );
            self.hooks.on_artifact_ready(room_id, &ready);
            if let Some(engine) = self.arc() {
                let post_ready = ready;
                vigilrec_task::TaskSet::process_global().spawn("post-run", async move {
                    let _ = engine.run_post(&post_ready, false).await;
                });
            }
            archived = archived.saturating_add(1);
        }
        // 无论是否产出过正常分轨，只要删了废片都要把空壳目录收掉（非空目录不会被删）。
        if let Err(e) = prune_empty_dirs(dir, layout.staging_root_of(dir)) {
            tracing::warn!(error = %e, "收分轨 staging 空目录失败");
        }
        Ok(())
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
        let gate = self.rooms.merge_gate(room_id);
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
    pub(super) async fn merge_and_commit_groups(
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
        // 合并开关关闭 = 不合并：每个 part 各自一组独立归档；开启时按
        // archive_merge_mode 分组（滚动合并只产出已满组，末尾未满组留给后续）。
        let groups: Vec<vigilrec_capture::Group> = if cfg.output.archive_merge_enabled {
            let mut gs = vigilrec_capture::group_parts(parts, mode, gap_sec, false);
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
            parts
                .iter()
                .enumerate()
                .map(|(i, _)| vigilrec_capture::Group {
                    start: i,
                    end: i + 1,
                })
                .collect()
        };

        let work_root = vigilrec_state::Layout::temp_dir_beside(&paths.media, "merge");
        // 合并模式：是否删源由 `archive_merge_delete_parts` 控制；单片转移模式：
        // 是否删源由 `keep_source` 取反控制（开=保留 staging 源片）。
        let delete_parts = if cfg.output.archive_merge_enabled {
            cfg.output.archive_merge_delete_parts
        } else {
            !cfg.output.keep_source
        };
        // 删源必须推迟到 `commit_artifact` 成功之后：合并层自己删源时，若台账
        // 入库失败，源片已没了但会话仍是 `merged_into=None`，下次启动会拿着
        // 不存在的分片反复重试，成品也成了无记录的孤儿。这里固定让合并层
        // 保留源（copy_to），由本函数在入库成功后显式清理。
        let merge_cfg = vigilrec_capture::merge::MergeConfig::new(
            cfg.recorder.ffmpeg_path.clone(),
            cfg.recorder.ffprobe_path.clone(),
            mode,
            cfg.output.archive_merge_gap_sec,
            false,
            work_root.clone(),
        )
        .with_copy(cfg.output.archive_merge_copy)
        .with_timeline(vigilrec_capture::TimelineMode::from_config(
            &cfg.output.archive_merge_timeline,
        ))
        .with_missing_guard(vigilrec_capture::MissingGuard::from_config(
            &cfg.output.archive_merge_missing_guard,
            cfg.output.archive_merge_missing_max_ratio,
        ))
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
                    if matches!(e, vigilrec_capture::merge::MergeError::MissingAudio) {
                        // 缺音轨组不可通过重试自愈：把对应会话判 Failed 并删废片与 .idx，
                        // 不报 PermanentError、不喂 Fatal 层失败，防止成为反复重试的毒丸。
                        for part in &slice {
                            let media = part.media.clone();
                            let index = part.index.clone();
                            if let Ok(recs) = self.repo.sessions_of_room(room_id) {
                                for r in recs.into_iter().filter(|r| {
                                    r.media_path == media.to_string_lossy()
                                        && r.status != SessionStatus::Failed
                                }) {
                                    let _ = self.repo.finish_session(
                                        r.id,
                                        r.ended_at.unwrap_or_else(Self::ts_ms),
                                        r.total_bytes,
                                        r.segment_count,
                                        SessionStatus::Failed,
                                    );
                                }
                            }
                            let _ = std::fs::remove_file(&media);
                            let _ = std::fs::remove_file(&index);
                        }
                        let _ = prune_empty_dirs(&paths.dir, layout.staging_root_of(&paths.dir));
                        tracing::warn!(group = i, "{e}：已隔离删除缺音轨分片");
                        continue;
                    }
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
                    self.record_layer_failure(&StreamEnd::archive(
                        MediaEnd::Transient,
                        "merge_failed",
                        format!("第 {} 组：{e}", i + 1),
                    ));
                    if !sealed_only {
                        self.alert(
                            AlertKind::RoomBackoff,
                            room_id,
                            &format!(
                                "{host} 第 {} 组分片合并失败（分片已保留，稍后重试）：{e}",
                                i + 1
                            ),
                        )
                        .await;
                    }
                    tracing::warn!(group = i, error = %e, "分片合并失败，保留 staging 分片");
                    continue;
                }
                Err(e) => {
                    // `spawn_blocking` 的 JoinError 有两种：任务 panic（真失败）与
                    // 任务被取消（进程/运行时关闭时 blocking 线程被中止）。后者不是
                    // 这一组的问题——分片已完整保留，下次启动会重新合并；把它当成
                    // 不可恢复错误（PermanentError）告警会在每次重启/优雅退出的
                    // 时候误报「合并任务异常：task N was cancelled」。故取消态安静
                    // 跳过：保留分片、不计数、不告警。
                    if e.is_cancelled() {
                        tracing::info!(
                            group = i,
                            "合并任务因运行时关闭取消，保留 staging 分片待下次合并"
                        );
                        continue;
                    }
                    failed += 1;
                    self.record_layer_failure(&StreamEnd::archive(
                        MediaEnd::Transient,
                        "merge_failed",
                        format!("第 {} 组合并任务异常：{e}", i + 1),
                    ));
                    if !sealed_only {
                        self.alert(
                            AlertKind::RoomBackoff,
                            room_id,
                            &format!(
                                "{host} 第 {} 组合并任务异常（分片已保留，稍后重试）：{e}",
                                i + 1
                            ),
                        )
                        .await;
                    }
                    tracing::warn!(group = i, error = %e, "合并任务异常，保留 staging 分片");
                    continue;
                }
            };
            let (path, bytes, duration_sec, mut suspect, kept_media) = match outcome {
                vigilrec_capture::MergeOutcome::Merged {
                    artifact,
                    bytes,
                    duration_sec,
                    suspect,
                    kept_media,
                    ..
                } => (artifact, bytes, duration_sec, suspect, kept_media),
                vigilrec_capture::MergeOutcome::Single {
                    artifact,
                    bytes,
                    suspect,
                    kept_media,
                    ..
                } => {
                    let secs = slice
                        .iter()
                        .filter(|p| kept_media.contains(&p.media))
                        .map(|p| p.duration_sec.max(0.0))
                        .sum();
                    (artifact, bytes, secs, suspect, kept_media)
                }
                vigilrec_capture::MergeOutcome::Nothing => {
                    // 全是空片/仅容器头的组没有成品可入库，直接按配置清掉源片。
                    if delete_parts {
                        for p in slice {
                            let _ = vigilrec_capture::remove_session(&p.media, &p.index);
                        }
                    }
                    continue;
                }
            };
            // 合并层剔除的分片（空片 / 缺音轨 / 仅容器头）不进 sources、不进
            // artifact.parts、也不删源——台账里仍须与真实成品一致：这里把它们
            // 从本组切片中剔除，入库后按 Failed 隔离删除（缺音轨口径）。
            let dropped: Vec<vigilrec_capture::PartFile> = slice
                .iter()
                .filter(|p| !kept_media.contains(&p.media))
                .cloned()
                .collect();
            let kept_slice: Vec<vigilrec_capture::PartFile> = slice
                .iter()
                .filter(|p| kept_media.contains(&p.media))
                .cloned()
                .collect();
            let slice = if kept_slice.is_empty() {
                slice
            } else {
                kept_slice
            };
            // 最小归档体积门槛（`output.min_archive_mb` 与全局 `recorder.min_file_size_mb`
            // 取更严者）：合并后的成品太小则标记可疑并记事件，保留数据不删源。
            let min_mb = cfg
                .recorder
                .min_file_size_mb
                .max(cfg.output.min_archive_mb)
                .max(0);
            let min_bytes = vigilrec_config::units::mb_to_bytes_i64(min_mb);
            if min_bytes > 0 && bytes < min_bytes {
                suspect = true;
                tracing::warn!(
                    artifact = %path.display(),
                    bytes,
                    min_bytes,
                    "合并成品低于最小归档体积，标记可疑"
                );
                self.push_event(
                    EventLevel::Warn,
                    NotifyCategory::Storage,
                    "artifact.suspect_small",
                    room_id,
                );
            }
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
                // 台账写失败：源分片仍在（合并层未删源），删掉刚落盘的成品避免
                // 下次重试再生成一份重复文件，并计失败保留 staging 待重试。
                if let Err(rm) = std::fs::remove_file(&path) {
                    tracing::warn!(
                        artifact = %path.display(),
                        error = %rm,
                        "入库失败后清理成品失败，可能残留重复文件"
                    );
                }
                let marker = vigilrec_state::suspect::marker_path(&path);
                if let Err(rm) = std::fs::remove_file(&marker) {
                    tracing::warn!(
                        marker = %marker.display(),
                        error = %rm,
                        "入库失败后清理可疑标记失败"
                    );
                }
                failed += 1;
                self.record_layer_failure(&StreamEnd::archive(
                    MediaEnd::Fatal,
                    "artifact_commit_failed",
                    e.to_string(),
                ));
                self.alert(
                    AlertKind::PermanentError,
                    room_id,
                    &format!("{host} 合并成品入库失败：{e}"),
                )
                .await;
                tracing::warn!(error = %e, artifact = %artifact.path, "合并成品入库失败，已回滚成品并保留源片");
                continue;
            }
            // 入库成功后再删源（安全顺序：先落盘+入库，最后才删 sta 源片）。
            if delete_parts {
                for p in &slice {
                    if let Err(e) = vigilrec_capture::remove_session(&p.media, &p.index) {
                        tracing::warn!(
                            media = %p.media.display(),
                            error = %e,
                            "入库后清理源分片失败（仅残留源文件）"
                        );
                    }
                }
            }
            // 合并层剔除的废片（缺音轨 / 空片 / 仅容器头）：台账判 Failed 并删除
            // 媒体与 .idx，避免留在 staging 反复参与后续合并或被误标 merged。
            for p in &dropped {
                if let Ok(recs) = self.repo.sessions_of_room(room_id) {
                    for r in recs.into_iter().filter(|r| {
                        r.media_path == p.media.to_string_lossy()
                            && r.status != SessionStatus::Failed
                    }) {
                        let _ = self.repo.finish_session(
                            r.id,
                            r.ended_at.unwrap_or_else(Self::ts_ms),
                            r.total_bytes,
                            r.segment_count,
                            SessionStatus::Failed,
                        );
                    }
                }
                let _ = std::fs::remove_file(&p.media);
                let _ = std::fs::remove_file(&p.index);
            }
            produced += 1;
            // 缺片守卫放行了这一组（warn）：成品照常入库，但缺片必须作为独立事件
            // 可见——否则用户只会看到「一集时长偏短」，无法区分断流丢片。
            let missing_frags: u64 = slice.iter().map(|p| p.missing_frags).sum();
            if missing_frags >= crate::engine::GAP_ALERT_MIN_MISSING {
                self.push_event(
                    EventLevel::Warn,
                    NotifyCategory::Storage,
                    "artifact.missing",
                    room_id,
                );
            }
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
                vigilrec_task::TaskSet::process_global().spawn("post-run", async move {
                    let _ = engine.run_post(&post_ready, false).await;
                });
            }
        }

        // 合并工作根目录（`.tmp-<pid>-merge-<stem>-work`）本身必须删：合并层只删
        // 内部 `group_xxx` 子目录，根目录留着就会在 staging 里变成清不掉的空壳
        // （实测 duocai 收尾合并后残留 `.tmp-<pid>-merge-...-P01-work`）。
        let _ = std::fs::remove_dir_all(&work_root);
        // 本 run 全部分组都已消费才允许收空目录；录制中的滚动合并（sealed_only）
        // 一律不删目录（老大要求：录制中不删文件夹），失败组也保留 staging。
        if failed == 0 && !sealed_only && delete_parts {
            let _ = prune_empty_dirs(&paths.dir, layout.staging_root_of(&paths.dir));
        }
        produced
    }

    /// 跑后处理流水线（同步实现，放 `spawn_blocking`）。
    ///
    /// 只消费 [`ArtifactReady`] 事件：房间配置按 `room_id` 现查，查不到时用
    /// 最小占位配置（历史产物仍可人工重跑）。返回 [`PostOutcome`]，调用方
    /// 据此决定任务表状态。
    pub(super) async fn run_post(&self, ready: &ArtifactReady, manual: bool) -> PostOutcome {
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
            Err(e) if e.is_cancelled() => {
                // 运行时关闭导致 blocking 任务取消，不是后处理失败。
                tracing::info!(artifact = %ready.artifact_id, "后处理任务因运行时关闭取消");
                PostOutcome::skipped(&ready.artifact_id)
            }
            Err(e) => PostOutcome::failed(&ready.artifact_id, format!("后处理任务异常：{e}")),
        };
        let ok = result.status == PostStatus::Completed;
        self.metrics.record_post(ok);
        if !result.is_ok() {
            let detail = result.error.as_deref().unwrap_or("未知原因");
            self.record_layer_failure(&StreamEnd::post(MediaEnd::Fatal, "post_failed", detail));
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

/// 分轨文件的收集：staging 目录里 `*_u<uid>-P<nn>.ts` 形态的产物。
///
/// 分轨的入口 `paths.media` 从不落盘，失败收尾时只能靠目录扫描找素材；
/// 只认带 `_u<数字>` 段且带 `-P<数字>` 的名字，避免把其它协议的残留误当分轨。
pub(super) fn collect_guest_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|e| e.to_str()) == Some("ts")
                && path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| stem.contains("_u") && stem.contains("-P"))
        })
        .collect();
    files.sort();
    files
}
