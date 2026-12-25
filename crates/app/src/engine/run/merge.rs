//! part 边界记账与滚动合并：把「驱动封口/开写某片」折成台账 + 成品。

use super::super::helpers::*;
use super::super::*;

use vigilrec_task::TaskSet;

/// 删除隔离判死分片的媒体与 `.idx`，并向上收掉因此变空的目录（到 `stop` 为止、不含 `stop`）。
fn purge_failed_part_files(media: &Path, index: &Path, dir: &Path, stop: &Path) {
    if let Err(e) = std::fs::remove_file(media) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(media = %media.display(), error = %e, "删除隔离废片失败");
        }
    }
    if let Err(e) = std::fs::remove_file(index) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(index = %index.display(), error = %e, "删除隔离废片索引失败");
        }
    }
    let _ = vigilrec_capture::prune_empty_dirs(dir, stop);
}

/// 去掉分片命名末尾的 `-P01` 编号后缀（用于 part0 改名后找回同基名台账行）。
fn strip_part_no_suffix(stem: &str) -> &str {
    match stem.rsplit_once("-P") {
        Some((head, num)) if num.len() >= 2 && num.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => stem,
    }
}

impl Engine {
    pub(crate) fn run_sessions(
        &self,
        room_id: &str,
        paths: &vigilrec_state::SessionPaths,
    ) -> Option<Vec<vigilrec_state::models::SessionRecord>> {
        let sessions = self.repo.sessions_of_room(room_id).unwrap_or_default();
        let key = paths.media.to_string_lossy();
        let run_id = sessions
            .iter()
            .find(|s| s.media_path == key)
            .map(|s| s.run_id)
            .or_else(|| {
                // part0 被改名 `-P01` 后台账 media_path 已更新，按同目录去 `-P` 基名找回 run_id。
                let stem = paths.media.file_stem()?.to_string_lossy();
                let base = strip_part_no_suffix(&stem);
                let dir = paths.media.parent()?;
                sessions
                    .iter()
                    .find(|s| {
                        let p = Path::new(&s.media_path);
                        p.parent() == Some(dir)
                            && p.file_stem().is_some_and(|st| {
                                strip_part_no_suffix(&st.to_string_lossy()) == base
                            })
                    })
                    .map(|s| s.run_id)
            })?;
        self.repo.sessions_of_run(run_id).ok()
    }

    /// 本 run 的 part 总数（含已归档/已合并的历史片；只查台账，不跑 ffprobe）。
    ///
    /// 单片转移模式下 part0 可能已被立即转移消费，不能用 `paths.media` 是否
    /// 还存在判断是否发生过切分。
    pub(crate) fn run_total_part_count(
        &self,
        room_id: &str,
        paths: &vigilrec_state::SessionPaths,
    ) -> usize {
        match self.run_sessions(room_id, paths) {
            // `Failed` 是已隔离判死的废片（缺音轨/空片等），没有可归档内容，
            // 不计入待归档片数；否则「单片缺音轨删除后只剩 1 条 Failed 行」会被
            // 当成还有待归档片，落进 artifact_missing 永久错误。
            Some(recs) => recs
                .iter()
                .filter(|s| s.status != SessionStatus::Failed)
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
    pub(crate) fn build_run_part_files(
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
                    if let Err(e) = std::fs::remove_file(&media) {
                        tracing::warn!(media = %media.display(), error = %e, "清理空分片失败");
                    }
                    if let Err(e) = std::fs::remove_file(&s.index_path) {
                        tracing::warn!(index = %s.index_path, error = %e, "清理空分片索引失败");
                    }
                    if let Err(e) = self.repo.set_session_status(s.id, SessionStatus::Failed) {
                        tracing::error!(
                            session_id = s.id,
                            part_no = s.part_no,
                            error = %e,
                            "空分片标记 Failed 失败：会话状态未同步"
                        );
                    }
                    continue;
                }
                let end = s.ended_at.unwrap_or(s.started_at);
                let recorded = ((end - s.started_at).max(0) as f64) / 1000.0;
                // 合并前可播预检：ffprobe 明确判「不可播且不是空片」= 半截 / 缺 moov。
                // 这种片会让合并侧按 `UnplayablePart` 拒掉**整组**，于是每次启动都
                // 重试一遍、源片永久滞留 staging。这里先判 failed 并剔除，同组其余
                // 可播片照常归档（空洞由清单时间轴保留）。
                let (playability, probed_media_secs) =
                    vigilrec_capture::classify_media(&cfg.recorder.ffprobe_path, &media, bytes);
                if playability == vigilrec_capture::PartPlayability::Broken {
                    tracing::warn!(
                        media = %media.display(),
                        part_no = s.part_no,
                        bytes,
                        "半截分片不可播（缺 moov / 被截断）：剔除并判 failed，不拖累同组其余分片"
                    );
                    if let Err(e) = self.repo.set_session_status(s.id, SessionStatus::Failed) {
                        tracing::error!(
                            session_id = s.id,
                            part_no = s.part_no,
                            error = %e,
                            "不可播分片标记 Failed 失败：会话状态未同步"
                        );
                    }
                    continue;
                }
                // 后台音轨预检（本函数在 spawn_blocking 中执行）：明确无音轨的片判 Failed
                // 隔离并立即删除媒体与 .idx（台账保留 Failed 记录），不留死文件、不进合并组。
                if let Some(reason) = missing_audio(&cfg.recorder.ffprobe_path, &media) {
                    tracing::warn!(media = %media.display(), part_no = s.part_no, "{reason}：判 failed 并删除隔离废片");
                    if let Err(e) = self.repo.set_session_status(s.id, SessionStatus::Failed) {
                        tracing::error!(session_id = s.id, error = %e, "缺音轨分片标记 Failed 失败");
                    }
                    let dir = media.parent().unwrap_or(&paths.dir);
                    let stop = paths
                        .dir
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| paths.dir.clone());
                    purge_failed_part_files(&media, &PathBuf::from(&s.index_path), dir, &stop);
                    continue;
                }
                // 时长口径与协议无关：优先用容器探测值；但平台把**绝对时间戳**
                // 写进 FLV tag 时 ffprobe 会报 15175s / 30406s 这类整场绝对秒数，
                // 远超本片墙钟跨度。超过「墙钟 × 2 + 60s」的一律判为不可信，
                // 回退墙钟。HLS 因重试导致的墙钟偏大仍以探测值为准。
                let probed = probed_media_secs.filter(|d| d.is_finite() && *d > 0.0);
                let duration_sec = match probed {
                    Some(p) if recorded <= 0.0 => p,
                    Some(p) if p <= recorded * 2.0 + 60.0 => p,
                    _ => recorded,
                };
                // rollover 表示「这一片自己的时间轴相对前一发动了跳变」，合并时
                // 必须切组（真换轨/换编码；HLS 的 `EXT-X-DISCONTINUITY` 已不再产生该动因）。
                let rollover = matches!(
                    s.split_reason.as_deref(),
                    Some("discontinuity" | "interrupted")
                );
                // 抖动续录：允许更长的墙钟缺口并组，但不跨 rollover。
                let jitter = s.split_reason.as_deref() == Some("jitter");
                // 清单累计位置：`.idx` 首行的 `timeline_start_ms`（`docs/02` §4.3）。
                // 只读首行——24h 单文件会话的台账有几万行，合并只要 part 起点。
                // 旧台账没有该字段 / 非 HLS 协议时是 `None`，合并侧自动回落墙钟口径。
                let index = PathBuf::from(&s.index_path);
                let timeline_start_ms = vigilrec_capture::read_index_head(&index)
                    .ok()
                    .flatten()
                    .and_then(|m| m.timeline_start_ms);
                out.push(vigilrec_capture::PartFile {
                    part_no: s.part_no,
                    media,
                    index,
                    session_id: s.id,
                    started_ms: s.started_at,
                    duration_sec,
                    bytes,
                    // 真实墙钟结束时刻（对齐 girlscam 用 session.ended_ms 算分组 gap）。
                    ended_ms: s.ended_at,
                    rollover,
                    jitter,
                    // 缺片守卫的输入：声明片数 = 实到 + 缺口（`docs/03` §4.3）。
                    declared_frags: s.segment_count.saturating_add(s.missing_seqs),
                    missing_frags: s.missing_seqs,
                    timeline_start_ms,
                });
            }
        } else {
            // 台账缺失：扫目录兜底。part0 每多一片都视为连续（阈值切分产生），
            // 时间轴用前一片结束时刻接续，仅用于分组判定。
            for media in collect_run_parts(&paths.media) {
                if !media.is_file() {
                    continue;
                }
                if vigilrec_media::audio::audio_track_present_file(&media) == Some(false) {
                    tracing::warn!(media = %media.display(), "目录兜底发现明确无音轨废片，删除并跳过");
                    let _ = std::fs::remove_file(&media);
                    let _ = std::fs::remove_file(media.with_extension("idx"));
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
                    jitter: false,
                    // 扫目录兜底拿不到缺口台账：声明片数未知，守卫不触发。
                    declared_frags: 0,
                    missing_frags: 0,
                    // 同上：没有会话台账就没有清单累计位置，合并侧回落墙钟口径。
                    timeline_start_ms: None,
                });
            }
        }
        out.sort_by_key(|p| (p.part_no, p.started_ms));
        out
    }

    /// 录制中分片转移：`archive_merge_enabled=true` 时把已满组滚动合并产出成品；
    /// 关闭时（单片转移模式）把刚封口的 part 立即各自归档转移。
    ///
    /// 与 run 结束合并共用房间级 `merge_gate`；`sealed_only=true` 保证末尾
    /// 未满组留给后续 part。运行时已关闭时 spawn 失败只丢一次合并机会，
    /// 下一片封口或最终收尾会再试。
    pub(super) fn spawn_rolling_merge(
        self: &Arc<Self>,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
        host: &str,
        room_id: &str,
        layout: &vigilrec_state::Layout,
        part0_media: &std::path::Path,
    ) {
        // 进程正在关闭时不再拉起新的滚动合并 worker：此时录制收尾还会触发
        // 分片边界回调，继续 spawn 会在任务集关闭后启动任务并刷告警，残留合并
        // 交给下次启动的补合并处理。
        if TaskSet::process_global().is_stopping() {
            tracing::debug!(room = %room_id, "进程正在关闭，跳过滚动合并调度");
            return;
        }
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
            // 分片预检含 ffprobe 子进程：放到 spawn_blocking 跑，不占 async worker。
            let engine = std::sync::Arc::clone(&self);
            let cfg_c = cfg.clone();
            let rid_c = room_id.clone();
            let paths_c = paths.clone();
            let parts: Vec<vigilrec_capture::PartFile> = match tokio::task::spawn_blocking(
                move || -> Vec<vigilrec_capture::PartFile> {
                    engine.build_run_part_files(&cfg_c, &rid_c, &paths_c)
                },
            )
            .await
            {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!(room = %room_id, error = %e, "滚动合并分片预检任务异常，跳过本轮");
                    continue;
                }
            };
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
    pub(super) fn record_part_boundary(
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
        _cancel: &CancelFlag,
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
                let part_no_s = sealed.part_no.to_string();
                if let Err(e) = self.repo.update_session(id, |s| {
                    s.split_reason = Some(sealed.split_reason.as_str().to_string());
                    s.media_path = sealed_media;
                    s.index_path = sealed_index;
                    // 续片开写行登记的是 provisional `prev.ended+1`；封口必须用本片
                    // 真实首帧时刻回写，否则 preserved 时间轴会把开写延迟算成断流空洞。
                    s.started_at = sealed.started_ms;
                }) {
                    let err_s = e.to_string();
                    tracing::error!(
                        room_id,
                        part_no = sealed.part_no,
                        error = %e,
                        "封口分片台账回写失败：split_reason/路径未同步，合并分组可能错位"
                    );
                    self.push_event_detail(
                        EventLevel::Error,
                        NotifyCategory::Recording,
                        "room.part.ledger_failed",
                        room_id,
                        &[
                            ("part_no", part_no_s.as_str()),
                            ("stage", "update"),
                            ("error", err_s.as_str()),
                        ],
                    );
                }
                if let Err(e) = self.repo.finish_session(
                    id,
                    sealed.ended_ms,
                    sealed.bytes,
                    0,
                    SessionStatus::Completed,
                ) {
                    let err_s = e.to_string();
                    tracing::error!(
                        room_id,
                        part_no = sealed.part_no,
                        error = %e,
                        "封口分片台账收尾失败：会话仍为未结束，恢复时可能重复处理"
                    );
                    self.push_event_detail(
                        EventLevel::Error,
                        NotifyCategory::Recording,
                        "room.part.ledger_failed",
                        room_id,
                        &[
                            ("part_no", part_no_s.as_str()),
                            ("stage", "finish"),
                            ("error", err_s.as_str()),
                        ],
                    );
                }
                // 音轨兜底：热路径只做纯 Rust 头探测（零 ffprobe 子进程、不卡收流）。
                // 明确无音轨时分片判 Failed 隔离、立即删除媒体与 .idx，不调
                // 主 cancel；继续登记下一片录制。头部判不出的交后台 spawn_blocking 预检。
                if vigilrec_media::audio::audio_track_present_file(&sealed.media_path)
                    == Some(false)
                {
                    let reason = format!("媒体缺少音轨：{}", sealed.media_path.display());
                    tracing::warn!(
                        room_id,
                        part_no = sealed.part_no,
                        path = %sealed.media_path.display(),
                        "{reason}：判 failed 并删除隔离废片，继续录制后续分片"
                    );
                    if let Err(e) = self.repo.set_session_status(id, SessionStatus::Failed) {
                        tracing::error!(
                            room_id,
                            part_no = sealed.part_no,
                            error = %e,
                            "缺音轨分片标记 Failed 失败"
                        );
                    }
                    self.push_event_detail(
                        EventLevel::Warn,
                        NotifyCategory::Recording,
                        "room.part.missing_audio",
                        room_id,
                        &[("reason", reason.as_str())],
                    );
                    let stop = layout.staging_root_of(&sealed.media_path);
                    let dir = sealed.media_path.parent().unwrap_or(stop);
                    purge_failed_part_files(&sealed.media_path, &sealed.index_path, dir, stop);
                } else {
                    self.hooks.on_part_sealed(room_id, sealed);
                }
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
        // 3. 只处理已封口的片：合并模式凑满组滚动合并；单片转移模式每片封口即转移。
        //    分轨（`native_guest`）**恒不合并**：不同发言人的时间轴互相穿插，拼起来
        //    既不能播也毁掉「只留某个人」的用途（docs/03 §6）。
        if protocol != "native_guest" {
            self.spawn_rolling_merge(cfg, room, host, room_id, layout, part0_media);
        }
    }
}
