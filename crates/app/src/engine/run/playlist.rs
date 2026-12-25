//! 分片类协议（HLS / DASH）的清单轮询 + 分片下载 + 切分续录。

use super::super::helpers::*;
use super::super::*;
use super::RunCtx;

use vigilrec_contract::SplitReason;
use vigilrec_task::TaskSet;

/// 抖动续录：连续可恢复中断最多续录次数。
///
/// HLS/DASH 的 `stall` / `playlist_errors` / `pending_retries` 多数是 CDN 边缘
/// 抖动或清单短暂停更，主播并没有下播。旧行为直接结束 run，调度器重新拉起
/// 就是一个小文件；这里改为 run 内续录，只有连续抖动超过预算才真正结束。
///
/// 预算按 SOOP 这类「间歇推流」源标定：主播端每 30–60s 断续一次很常见，
/// 8 次 / 180s 会在两分钟内耗尽、把一次直播切成好几个 run（= 好几个小文件）。
/// 现在放宽到 20 次 / 10 分钟；真下播走 `empty_playlists`，不靠这条预算兜底。
const JITTER_MAX_ATTEMPTS: u32 = 20;

/// 抖动续录：连续抖动累计等待上限（毫秒）。
///
/// 超过它说明不是「过程抖动」而是真断流，结束 run 交给调度器按平台退避重开，
/// 避免在主播已下播时无限续录出一个超长空洞文件。
const JITTER_MAX_GAP_MS: u64 = 600_000;

/// 单 part 实际写出这么多秒，视为链路已恢复，抖动预算清零。
const JITTER_HEALTHY_SECS: f64 = 30.0;

/// 抖动重试退避上限（毫秒）。
const JITTER_BACKOFF_MAX_MS: u64 = 15_000;

/// 过程抖动是否可续录：只认这三种「源还在、只是暂时没数据」。
///
/// `empty_playlists` 是清单连续为空（真下播），不能续录；`Cancelled` 是用户
/// 停止/磁盘低水位，也不能续录。
fn jitter_resumable(
    outcome: &vigilrec_capture::SessionOutcome,
) -> Option<vigilrec_capture::StopReason> {
    let vigilrec_capture::SessionOutcome::Stopped { reason, .. } = outcome else {
        return None;
    };
    // `Stall` 不在这里：短时 stall 已在会话内层原地等待（同一 part 继续写，
    // 不封口），能走到这里的 stall 已经超过内层预算，属于真断流，应结束 run。
    matches!(
        *reason,
        vigilrec_capture::StopReason::PlaylistErrors | vigilrec_capture::StopReason::PendingRetries
    )
    .then_some(*reason)
}

/// 分片并发配置值（`recorder.segment_concurrency`，下限 1）。
///
/// 非单连接 HLS/DASH 的外层派发许可与内层 `AdaptiveController` 共用同一数值。
/// 不把配置注入 `AdaptiveController` 时它固定按默认上限 4 建槽，配置 >4 会被
/// 悄悄截断；单连接平台不走这里（装配层另钉 1）。
fn segment_concurrency(cfg: &vigilrec_config::Config) -> usize {
    cfg.recorder.segment_concurrency.max(1) as usize
}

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

/// 构造平台重新解析器：把「重新探活 → resolve」包成 HLS 会话可用的
/// [`vigilrec_capture::hls::PlaylistResolver`]。
pub(super) fn adapter_resolver(
    adapter: &Arc<dyn SourceAdapter>,
    ctx: &AdapterCtx,
    room: &vigilrec_config::RoomConfig,
    probe: &vigilrec_sources::Probe,
) -> Arc<dyn vigilrec_capture::hls::PlaylistResolver> {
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
    })
}

impl Engine {
    /// HLS 全链：清单轮询 + 分片下载 + 解密 + 写盘。
    pub(super) async fn record_hls(
        &self,
        c: &RunCtx<'_>,
        hls: &vigilrec_sources::HlsPlan,
        resolver: Option<Arc<dyn vigilrec_capture::hls::PlaylistResolver>>,
    ) -> Result<Recorded, StreamEnd> {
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
                    c.room_id,
                );
                tracing::warn!(pkey = %spec.pkey, room = %c.room_id, "MOUFLON 未知 pkey，分片可能解不开");
            }
        }
        // 清单与分片共用同一个竞速器：首选 TLD 记忆跨两类请求生效。
        // ECH 取 Cdn 腿那份通道池（只在直连全 TLD 失败后兜底）。**每次取新开录
        // 时现读当前快照**：`net.ech_hosts` 热重载后这一场就用新池。
        let ech_pool = self.ech.current();
        let racer = Arc::new(vigilrec_net::CdnRacer::new(
            vigilrec_net::CdnHttp::Shared(c.client.clone()),
            ech_pool
                .for_leg(vigilrec_net::ProxyLeg::Cdn)
                .map(|e| (**e).clone()),
            Vec::new(),
        ));
        // 开播初期档位等待（D-02）：窗口内等目标档位，超时就近降级并发事件。
        let quality_wait = vigilrec_capture::hls::QualityWait {
            window_ms: u64::try_from(c.cfg.recorder.quality_wait_secs.max(0))
                .unwrap_or(0)
                .saturating_mul(1000),
            poll_ms: u64::try_from(c.cfg.recorder.quality_wait_poll_secs.max(1))
                .unwrap_or(1)
                .saturating_mul(1000),
        };
        // 事件回调只拿事件总线与房间号：录制主循环里 `&self` 活不到 'static。
        let bus = self.bus.clone();
        let room_id = c.room_id.to_string();
        let mut source = HttpPlaylistSource::new(
            c.client.clone(),
            hls.url.clone(),
            headers.clone(),
            media_variant(hls.variant),
        )
        .with_mouflon(keys)
        .with_cdn(
            std::sync::Arc::new(vigilrec_sources::cdn::cdn_candidates_for),
            racer.clone(),
        )
        .with_quality_wait(quality_wait)
        .with_quality_notice(move |outcome| {
            let vigilrec_capture::hls::QualityOutcome::Downgraded {
                target,
                actual,
                waited_ms,
            } = outcome
            else {
                return;
            };
            let ev = BusEvent::new(
                EventLevel::Warn,
                NotifyCategory::Platform,
                "hls.quality_downgraded",
                Engine::ts_ms(),
            )
            .with_room(&room_id)
            .with_detail("target", &target)
            .with_detail("actual", &actual)
            .with_detail("waited_ms", &waited_ms.to_string());
            bus.lock().publish(ev);
        })
        .with_alternates(hls.alternates.clone());
        if let Some(resolver) = resolver {
            source = source.with_resolver(resolver);
        }
        let source = Arc::new(source);
        let mut fetcher =
            HttpSegmentFetcher::new(c.client.clone(), headers.clone(), hls.keys.decoder)
                .with_downloader(segment_downloader_for(c.cfg, c.room))
                .with_racer(racer);
        if hls.single_connection {
            // 平台要求「一条长连接顺序拉片」（SOOP 对齐官方 APK，docs/04 §4）：
            // 自适应并发钉成 1，不做多连接抢带宽。明文 HTTP + 单连接实测
            // 比 4 路并发快（62 vs 40 Mbps），且没有并发争抢导致的抖动。
            fetcher = fetcher.with_adaptive_controller(Arc::new(
                vigilrec_capture::hls::AdaptiveController::with_bounds(1, 1),
            ));
        } else {
            // 非单连接：自适应并发初始值/上限对齐 `recorder.segment_concurrency`，
            // 否则默认固定 4 会把配置 >4 的并发上限悄悄截断。
            fetcher = fetcher.with_adaptive_concurrency(segment_concurrency(c.cfg));
        }
        let fetcher = Arc::new(fetcher);
        self.run_playlist_session(c, "hls", source, fetcher, headers, hls.single_connection)
            .await
    }

    /// DASH（MPD）全链：清单展开 + 分片下载 + 写盘。
    ///
    /// 与 [`Self::record_hls`] 共用 [`Self::run_playlist_session`]：MPD 展开成
    /// 同形清单之后，两种协议在下载层没有区别（21§7「复用 §09-6.5 分片下载
    /// 引擎」）。差别只有三处：清单源换成 [`HttpDashSource`]、没有 MOUFLON
    /// 密钥表、没有 `EXT-X-KEY`（`keys.decoder: None` 下 `key_spec` 恒 `None`）。
    pub(super) async fn record_dash(
        &self,
        c: &RunCtx<'_>,
        dash: &vigilrec_sources::DashPlan,
    ) -> Result<Recorded, StreamEnd> {
        let headers = dash.headers.clone();
        let source = Arc::new(HttpDashSource::new(
            c.client.clone(),
            dash.url.clone(),
            headers.clone(),
            media_variant(dash.variant),
        ));
        let fetcher = Arc::new(
            HttpSegmentFetcher::new(c.client.clone(), headers.clone(), None)
                .with_downloader(segment_downloader_for(c.cfg, c.room))
                .with_adaptive_concurrency(segment_concurrency(c.cfg)),
        );
        self.run_playlist_session(c, "dash", source, fetcher, headers, false)
            .await
    }

    /// 分片类协议（HLS / DASH）的公共录制主循环。
    ///
    /// 两者只在「清单怎么来」上不同：HLS 是解析 `m3u8`，DASH 是把 MPD 展开成
    /// 同形清单。下载、重排、保序写盘、缺口记账、会话记账全部相同，所以这段
    /// 必须是同一个函数——复制一份出来只会让以后修 bug 修一处漏一处。
    async fn run_playlist_session(
        &self,
        c: &RunCtx<'_>,
        protocol: &str,
        source: Arc<dyn vigilrec_capture::PlaylistSource>,
        fetcher: Arc<dyn vigilrec_capture::SegmentFetcher>,
        headers: Vec<(String, String)>,
        single_connection: bool,
    ) -> Result<Recorded, StreamEnd> {
        let room_id = c.room_id;
        let session_cfg = SessionConfig {
            // 单连接模式（SOOP 对齐 APK）只允许一个分片在飞，顺序拉片。
            seg_job_permits: if single_connection {
                1
            } else {
                segment_concurrency(c.cfg)
            },
            write_queue: c.cfg.record.write_queue.max(1) as usize,
            patch_tfdt: true,
            limit_kbps: 0,
            // 停滞判死（`recorder.stall_timeout`，秒）与清单轮询间隔
            // （`record.poll_interval_ms`）都只作用于原生 HLS/DASH 会话。
            stall_timeout_ms: u64::try_from(c.cfg.recorder.stall_timeout.max(1))
                .unwrap_or(45)
                .saturating_mul(1000),
            // CDN 持续报错时提前判死重连（`recorder.stall_err_divisor`，0/1 关闭）。
            stall_err_divisor: u32::try_from(c.cfg.recorder.stall_err_divisor.max(0))
                .unwrap_or(u32::MAX),
            poll_interval_ms: u64::try_from(c.cfg.record.poll_interval_ms.max(1)).unwrap_or(1200),
            empty_round_limit: u32::try_from(c.cfg.record.empty_round_limit.max(1))
                .unwrap_or(u32::MAX),
            pending_limit: u32::try_from(c.cfg.record.pending_limit.max(1)).unwrap_or(u32::MAX),
            segment_fail_limit: u32::try_from(c.cfg.record.segment_fail_limit.max(1))
                .unwrap_or(u32::MAX),
            ..SessionConfig::default()
        };
        // 单文件切分阈值（§18-3）：`recorder.max_duration`/`max_size_mb`。
        // 两项都为 0 时 `SplitLimits::unlimited()` 为真，tracker 永不封口，
        // 行为与旧版单文件完全一致——切分是「按配置开启」而非默认改变。
        let limits = vigilrec_capture::SplitLimits::from_config(
            jittered_split_secs(c.cfg.recorder.max_duration, room_id),
            c.cfg.recorder.max_size_mb,
        );

        // part 0 沿用入口传进来的 `paths`（无 `-P` 后缀，兼容旧归档命名与
        // `finalize_and_post` 的 `paths.media` 判定）；后续 part 用
        // `<stem>-P<nn>` 口径（`layout.rs` §「开合并且会切分」）。所有 part
        // 共用同一个会话目录 `paths.dir`，容器后缀沿用 part 0 的扩展名。
        let container = c
            .paths
            .media
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("mp4")
            .to_string();
        // 本会话实际落根：多 staging 根下按 `<platform>/<host>` 稳定哈希。
        let disk_root = c.layout.root_for(&c.room.platform, c.host).to_path_buf();
        let mut tracker = vigilrec_capture::RunTracker::new(
            // run_id 先用 0 占位，首次 `open_session` 拿到真实 id 后再回填。
            0,
            c.started_ms,
            limits,
        );

        // 首轮取消转发任务在每次 part 重建 runner 时重挂（runner 的 cancel
        // flag 由自身创建，故每 part 单独 bridge）。
        let mut part_no: u32 = 0;
        // 跨 part 累计的秒数，续录时用于让 `OrderedSegments` 的时长基线连续。
        let mut accumulated_sec: f64 = 0.0;
        // 各 part 已写出的最后 seq，作为下一 part 的 `resume_from`。
        let mut resume_after: Option<u64> = None;
        // 跨 part 累计的**清单时间轴**位置（ms），作为下一 part 的
        // `with_timeline_base`：同一 run 内 `timeline_start_ms` 必须单调接续，
        // 否则合并侧的 `preserved` 偏移会把 part 之间的空洞算成 0。
        let mut resume_timeline_ms: u64 = 0;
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
        let mut cur_paths = c.paths.clone();
        // part0 文件名的 stem 基名（去掉可能已有的 `-P01` 后缀）。切分后的
        // 续录 part 都在此基名上追加 `-P<nn>`，保证同一 run 前缀完全一致。
        let raw_stem: String = c
            .paths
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
        // 抖动续录预算：连续抖动次数 + 本轮连续抖动的起始时刻。
        let mut jitter_attempts: u32 = 0;
        let mut jitter_window_start: Option<tokio::time::Instant> = None;
        // 下一个 part 的封口动因（阈值切分默认，抖动续录时改 jitter）。
        let mut next_split_reason: &'static str = SplitReason::Threshold.as_str();

        loop {
            // —— 新开一个 part：建会话台账 ——
            // 每个 part 的墙钟起点：part0 = 入口时间，续录 part = 切分时预生成的
            // 时刻（与文件名时间戳严格一致）。判停基线与合并分组都依赖它。
            let part_started_ms = if part_no == 0 {
                c.started_ms
            } else {
                pending_started_ms.take().unwrap_or_else(Self::ts_ms)
            };
            let split_reason = if part_no == 0 {
                None
            } else {
                // 续录 part 的成因：阈值切分，或过程抖动续录（jitter）。
                Some(next_split_reason)
            };
            next_split_reason = SplitReason::Threshold.as_str();
            let session = self
                .repo
                .open_session(
                    room_id,
                    &c.room.platform,
                    c.host,
                    c.room.profile.as_deref(),
                    protocol,
                    &cur_paths.media.to_string_lossy(),
                    &cur_paths.index.to_string_lossy(),
                    part_started_ms,
                    part_no,
                    run_id,
                    split_reason,
                )
                .map_err(|e| {
                    StreamEnd::storage(MediaEnd::Fatal, "store_failed", format!("建会话失败：{e}"))
                        .with_recovery(Recovery::PausePermanent)
                })?;
            if run_id.is_none() {
                run_id = Some(session.id);
                session_id_first = session.id;
                part0_session_id = Some(session.id);
                tracker = vigilrec_capture::RunTracker::new(session.id, c.started_ms, limits);
                self.set_state(room_id, RoomPhase::Recording);
                self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
                    v.current_session = Some(session.id);
                });
            }

            // —— 组装本 part 的写线程与 runner ——
            let writer_cfg = writer_config(&session_cfg, &cur_paths.media);
            let writer = vigilrec_capture::ts_writer::TsWriter::spawn(
                writer_cfg,
                c.cfg.recorder.ffmpeg_path.clone(),
                vigilrec_capture::ts_writer::TsInputKind::Auto,
            )
            .map_err(|e| {
                StreamEnd::storage(
                    MediaEnd::Fatal,
                    "io_failed",
                    format!("打开写线程失败 {}: {e}", cur_paths.media.display()),
                )
                .with_recovery(Recovery::PausePermanent)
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
                super::progress::spawn_recorder_progress(
                    arc,
                    room_id.to_string(),
                    ProgressMedia::Fixed(cur_paths.media.clone()),
                    c.started_ms,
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
                runner = runner
                    .with_timeline_base(resume_timeline_ms)
                    .resume_from(resume_after, accumulated_sec);
            }

            // —— 每个 part 单独挂取消 bridge ——
            let handle = runner.cancel_flag();
            let bridge = {
                let inner = handle.clone();
                let outer = c.cancel.clone();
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
                    u64::try_from(c.cfg.record.poll_interval_ms.max(1))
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
            // 清单时间轴终值必须在 `finish()` 拿走 runner 之前取，切分续录要接着用。
            let part_timeline_ms = runner.timeline_ms();
            // 本 part 已录时长同理：tracker 是值语义，runner 里的那份只改自己，
            // 外层 tracker 从未 add_fragment，必须从 runner 现读（否则恒 0）。
            let part_duration_sec = runner.part_duration_sec();
            // 抖动续录要从「本片最后写出的 seq」继续；非封口结束时 outcome 里
            // 没有 last_seq，必须在 finish() 前从这里取。
            let part_last_seq = runner.last_seq();
            // 首个媒体片缺音轨会被 runner 提前拦截并置位；必须在 finish 消耗前取出。
            let audio_missing = runner.audio_missing_error();
            let summary = runner.finish();
            bridge.abort();

            total_missing += part_missing;
            total_gaps += u64::from(part_gaps);

            let mut sealed_reason: Option<&'static str> = None;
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
                    // runner 首片缺音轨复用了内部 cancel 退出，不能当用户手动停止：
                    // 标成 missing_audio 让循环外走可退避错误返回，而不是 Ok(0 片) 清零失败线。
                    interrupt_reason = Some(if audio_missing.is_some() {
                        "missing_audio".to_string()
                    } else {
                        "cancelled".to_string()
                    });
                    (*fragments, *bytes, None, false)
                }
                vigilrec_capture::SessionOutcome::SplitSealed {
                    fragments,
                    bytes,
                    last_seq,
                    reason,
                } => {
                    sealed_reason = Some(*reason);
                    (*fragments, *bytes, Some(*last_seq), true)
                }
            };
            let bytes = summary.as_ref().map(|s| s.bytes).unwrap_or(bytes);
            total_fragments += fragments;
            total_bytes += bytes;
            finished_bytes.store(total_bytes, std::sync::atomic::Ordering::Relaxed);

            // —— 抖动续录判定 ——
            // `stall` / `playlist_errors` / `pending_retries` 多为 CDN 边缘抖动，
            // 主播并未下播。旧行为直接结束 run，调度器重开就是一个小文件；这里
            // 在预算内 run 内续录，只有连续抖动超预算才真正结束本场。
            let jitter_reason = if sealed {
                None
            } else {
                jitter_resumable(&outcome)
            };
            let mut resume_jitter = false;
            if let Some(reason) = jitter_reason {
                // 本片已正常写出足够内容：链路恢复，抖动预算清零。
                if fragments > 0 && part_duration_sec >= JITTER_HEALTHY_SECS {
                    jitter_attempts = 0;
                    jitter_window_start = None;
                }
                let within_budget = jitter_window_start
                    .is_none_or(|t| t.elapsed().as_millis() < u128::from(JITTER_MAX_GAP_MS));
                if !c.cancel.is_cancelled()
                    && jitter_attempts < JITTER_MAX_ATTEMPTS
                    && within_budget
                {
                    jitter_attempts += 1;
                    jitter_window_start.get_or_insert_with(tokio::time::Instant::now);
                    let backoff_ms =
                        (1_000u64 << jitter_attempts.min(4)).min(JITTER_BACKOFF_MAX_MS);
                    tracing::warn!(
                        room_id,
                        part_no,
                        reason = reason.as_str(),
                        attempts = jitter_attempts,
                        backoff_ms,
                        "过程抖动（主播未下播）：run 内续录，不结束本场"
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                            resume_jitter = true;
                        }
                        _ = c.cancel.cancelled() => {}
                    }
                }
            }
            // 0 分片/0 字节的抖动 part 没有可归档内容：删文件、台账判 failed，
            // 用同一 part 号重开（不产生空编号，也不进合并组）。
            let jitter_empty = resume_jitter && (fragments == 0 || bytes == 0);
            if jitter_empty {
                let _ = std::fs::remove_file(&cur_paths.media);
                let _ = std::fs::remove_file(&cur_paths.index);
                pending_started_ms = Some(part_started_ms);
            }

            // 音轨兜底：part 收工只做纯 Rust 头探测（不跑 ffprobe、不卡热路径）。
            // 明确无音轨时该 part 判 Failed 隔离、立即删除媒体与 .idx，继续切/录下一 part，
            // 不因局部静音段中断整场录制，也不在 staging 留死文件。首片起录就无音轨仍由 runner 的 audio_missing 提前拦截。
            let part_missing_audio = audio_missing.is_some()
                || (cur_paths.media.is_file()
                    && std::fs::metadata(&cur_paths.media)
                        .map(|m| m.len())
                        .unwrap_or(0)
                        > 0
                    && vigilrec_media::audio::audio_track_present_file(&cur_paths.media)
                        == Some(false));
            if part_missing_audio {
                let reason = format!("媒体缺少音轨：{}", cur_paths.media.display());
                tracing::warn!(
                    room_id,
                    part_no,
                    path = %cur_paths.media.display(),
                    "{reason}：判 failed 并删除隔离废片，继续后续分片录制"
                );
                let _ = std::fs::remove_file(&cur_paths.media);
                let _ = std::fs::remove_file(&cur_paths.index);
                self.push_event_detail(
                    EventLevel::Warn,
                    NotifyCategory::Recording,
                    "room.part.missing_audio",
                    room_id,
                    &[("reason", reason.as_str())],
                );
            }

            // —— 结算本 part 的会话台账 ——
            // 抖动空片没有任何可归档内容：判 `failed`，这样合并侧会按已判死
            // 过滤掉它，不会把同一路径下的新片重复计入。
            let ended_at = Self::ts_ms();
            let part_status = if jitter_empty || part_missing_audio {
                SessionStatus::Failed
            } else {
                SessionStatus::Completed
            };
            let _ = self
                .repo
                .finish_session(session.id, ended_at, bytes, fragments, part_status);
            let _ = self.repo.update_session(session.id, |s| {
                s.missing_seqs = part_missing;
                s.gap_count = u64::from(part_gaps);
            });

            // —— 判断是否封口续录 ——
            if jitter_empty {
                // 同一 part 号重开：不 seal、不推进序号，仅按预算重试。
                // 重开出的这一片仍是「抖动续录」，必须继续标 `jitter`
                // （part_no>0 时），否则合并分组会用常规 gap 阈值把它切出去。
                if part_no > 0 {
                    next_split_reason = SplitReason::Jitter.as_str();
                }
                interrupt_reason = None;
                // 空片不产出任何素材，不能计入本场总量（否则 UI/台账虚高）。
                total_fragments = total_fragments.saturating_sub(fragments);
                total_bytes = total_bytes.saturating_sub(bytes);
                finished_bytes.store(total_bytes, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            if sealed || resume_jitter {
                let last_seq = last_seq.or(part_last_seq).unwrap_or(0);
                // 先取本 part 已录时长（seal 会清零），累计给下一 part 续录基线。
                accumulated_sec += part_duration_sec;
                tracker.seal(Self::ts_ms());

                // 首次切分：part0 之前按「单片」口径 `<host>_<ts>_<seq:06>` 落盘，
                // 一旦确认发生切分，就把 part0 就地改名为 `-P01`（文档 §18 表
                // 「开启合并 + 发生切分」口径），并同步会话台账的 media/index 路径。
                if !part0_renamed {
                    part0_renamed = true;
                    // part0 可能已在缺音轨分支被判 Failed 并删除：此时没有文件可改名，
                    // 跳过改名与台账回写（否则 rename 必败 → io_failed + PausePermanent
                    // 把房间永久暂停）。剩余分片由后续 part 正常归档。
                    if cur_paths.media.exists() {
                        // part0 已按 staging 模板渲染，直接在此基名上追加 `-P01`。
                        let stem = vigilrec_state::layout::session_stem_from(&part_base, Some(1));
                        let media = cur_paths.dir.join(format!("{stem}.{container}"));
                        let index = cur_paths.dir.join(format!("{stem}.idx"));
                        if let Err(e) = std::fs::rename(&cur_paths.media, &media) {
                            return Err(StreamEnd::storage(
                                MediaEnd::Fatal,
                                "io_failed",
                                format!(
                                    "part0 改名为 -P01 失败 {} -> {}: {e}",
                                    cur_paths.media.display(),
                                    media.display()
                                ),
                            )
                            .with_recovery(Recovery::PausePermanent));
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
                }

                resume_after = Some(last_seq);
                resume_timeline_ms = part_timeline_ms;
                part_no += 1;
                // 续录 part 的路径：文件名里的时间戳换成**这个 part 自己的开录
                // 时刻**（不能沿用 part0 的 run 起点），后缀仍是 `-P<part:02>`；
                // 同一时刻同时写进会话台账，保证文件名与 `started_at` 严格一致。
                let next_started_ms = Self::ts_ms();
                pending_started_ms = Some(next_started_ms);
                let next_base = vigilrec_state::layout::restamp_stem(&part_base, next_started_ms)
                    .unwrap_or_else(|| {
                        vigilrec_state::layout::session_stem(c.host, next_started_ms, None)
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
                    return Err(StreamEnd::storage(
                        MediaEnd::Fatal,
                        "io_failed",
                        format!("创建 part 目录失败 {}: {e}", cur_paths.dir.display()),
                    )
                    .with_recovery(Recovery::PausePermanent));
                }
                // —— 滚动合并：已满组立即产出成品，不阻塞下一分片录制 ——
                //
                // 与 run 结束合并共用房间级串行锁（`merge_gates`），避免同批
                // 分片被并发读取/删源。只处理已满组，末尾未满组留待后续
                // （对齐参考 `sealed_only=true`）。
                if run_id.is_some() {
                    if let Some(engine) = self.arc() {
                        engine.spawn_rolling_merge(
                            c.cfg,
                            c.room,
                            c.host,
                            room_id,
                            c.layout,
                            &part0_final,
                        );
                    }
                }
                // 标记本次续录：下一 part 的 `open_session` 前，编排器若需再
                // 走 `try_start`（例如 part 间发生重建），跳过 `start_gate`。
                // 抖动续录也属于「同一场还在录」，同样跳过启动闸门。
                self.rooms.set_split_continue(room_id, true);
                next_split_reason = if sealed {
                    sealed_reason.unwrap_or(SplitReason::Threshold.as_str())
                } else {
                    SplitReason::Jitter.as_str()
                };
                // 抖动已被 run 内续录吸收：不算一次「run 结束」，清掉中断标记，
                // 避免最终收尾时误记 task_restart / interrupted 事件。
                interrupt_reason = None;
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
        if total_missing >= crate::engine::GAP_ALERT_MIN_MISSING {
            self.alert(
                AlertKind::RecordingGapsGrowing,
                room_id,
                &format!(
                    "{} 本轮出现 {} 处空洞（缺 {} 片）",
                    c.room.name, total_gaps, total_missing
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
        if interrupt_reason.as_deref() == Some("missing_audio") {
            return Err(StreamEnd::infra(
                MediaEnd::Transient,
                "missing_audio",
                "媒体缺少音轨，拒绝产出无音频文件（交调度退避重开）".to_string(),
            ));
        }
        let cancelled = interrupt_reason.as_deref() == Some("cancelled");
        let (code, kind) = self.hooks.zero_fragment_end(&c.room.platform);
        if let Some(err) = zero_fragment_error(
            code,
            kind,
            total_fragments,
            total_bytes,
            cancelled,
            interrupt_reason.as_deref(),
        ) {
            return Err(err);
        }
        Ok(Recorded {
            session_id: session_id_first,
            bytes: total_bytes,
            fragments: total_fragments,
            final_media: part0_final,
            guest_files: Vec::new(),
        })
    }
}

/// 「起录 0 分片」判定：全程一帧没录到且不是主动取消 → 折成错误码交给外层退避。
///
/// 全程一帧没录到（`fragments == 0` 且 `bytes == 0`）：典型是
/// FC2「死 token」——起录撞上并发 control WS 拿到的陪跑死 token，master
/// 壳能解析（甚至能看到 from_seq），但其下发的子清单/分片全部 403，重解析
/// 又拿回同一 URL，最终以 PlaylistErrors 收尾。此时若返回 Ok(Recorded{0})，
/// 外层把它当"正常录到媒体"清零所有计数，30s 冷却后立刻重开 → 又撞死 token
/// → 无限 0 字节循环（每轮都刷一条 unplayable）。改为走错误通道让外层按
/// `no_media_live` 指数退避，把"秒停重试"变成"退避重试"。
/// 仅在非主动取消时触发（用户 stop / 磁盘低水位优雅收尾不算）。
pub(super) fn zero_fragment_error(
    code: &str,
    kind: MediaEnd,
    fragments: u64,
    bytes: u64,
    cancelled: bool,
    reason: Option<&str>,
) -> Option<StreamEnd> {
    if cancelled || fragments > 0 || bytes > 0 {
        return None;
    }
    let reason = reason.unwrap_or("no_fragments");
    // 类别由阶段 Hook（错误码的产生点）一并给出：FC2 死 token 是自愈型瞬时错误，
    // 其余平台按真故障收口，这里不再按码字符串反查。
    Some(StreamEnd::infra(
        kind,
        code,
        format!("起录一帧未录到（{reason}），疑似死 token，退避重试"),
    ))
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
        // 轻量路径：适配器能凭已缓存的媒体凭据直接换址时只打一次换址接口
        // （pandatv 的 `v1/live/url`），省掉完整 probe。不支持/无凭据时返回
        // None，回退下面的「probe → resolve」慢路径。
        if let Some(StreamPlan::Hls(h)) = self.adapter.refresh_stream(&self.ctx, &roomref).await {
            return vigilrec_capture::PlaylistRefresh::Swapped(h.url);
        }
        self.slow_resolve().await
    }

    /// 跳过轻量换址，直接完整 `probe → resolve`。
    ///
    /// 清单停更（stall）时用：轻量路径复用缓存里的调度参数，常拿回同一个
    /// 地址；完整 probe 会重取播放页并重新 assign，等价用户手动重启。
    async fn re_resolve_fresh(&self) -> vigilrec_capture::PlaylistRefresh {
        self.slow_resolve().await
    }
}

impl AdapterPlaylistResolver {
    /// 「probe → resolve」慢路径（完整解析）。
    async fn slow_resolve(&self) -> vigilrec_capture::PlaylistRefresh {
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
    use super::{jittered_split_secs, segment_concurrency};

    #[test]
    fn segment_concurrency_uses_config_and_never_zero() {
        let mut cfg = vigilrec_config::Config::default();
        cfg.recorder.segment_concurrency = 8;
        assert_eq!(segment_concurrency(&cfg), 8, "配置 >4 不能被默认 4 截断");
        cfg.recorder.segment_concurrency = 2;
        assert_eq!(segment_concurrency(&cfg), 2);
        cfg.recorder.segment_concurrency = 0;
        assert_eq!(segment_concurrency(&cfg), 1, "非法 0 回落下限 1");
    }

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

    #[test]
    fn only_transient_stops_are_resumed_in_run() {
        use super::jitter_resumable;
        use vigilrec_capture::{SessionOutcome, StopReason};

        let stopped = |reason| SessionOutcome::Stopped {
            reason,
            fragments: 1,
            bytes: 1,
        };
        for r in [StopReason::PlaylistErrors, StopReason::PendingRetries] {
            assert_eq!(
                jitter_resumable(&stopped(r)),
                Some(r),
                "{r:?} 应 run 内续录"
            );
        }
        // stall 已在内层原地等待（同一 part 继续写）；能冒到这里的 stall 是
        // 超过内层预算的真断流，不再 run 内续录。
        assert_eq!(
            jitter_resumable(&stopped(StopReason::Stall)),
            None,
            "stall 由内层吸收，冒到外层按真断流结束"
        );
        assert_eq!(
            jitter_resumable(&stopped(StopReason::EmptyPlaylists)),
            None,
            "清单连续为空是真下播，不能续录"
        );
        assert_eq!(
            jitter_resumable(&SessionOutcome::Cancelled {
                fragments: 1,
                bytes: 1
            }),
            None,
            "用户取消不能续录"
        );
        assert_eq!(
            jitter_resumable(&SessionOutcome::Ended {
                fragments: 1,
                bytes: 1
            }),
            None,
            "正常下播不能续录"
        );
    }
}
