//! 观测面接线：把运行态（配置 + 运行态注册表 + 指标 + 代理腿）折成
//! [`vigilrec_observe::Snapshot`]，再交给 `observe` 渲染成 Prometheus 文本
//! 或 `/api/system`、`/api/stats` 的 JSON（`21-可观测性与Grafana` §1）。
//!
//! # 为什么在这里折快照而不在 `observe`
//!
//! `observe` 刻意不依赖 `config`/`state`/`net`（它只做纯编码，可脱离运行时单测）。
//! 折快照需要同时读配置、运行态注册表、`PipelineMetrics`、代理降级计数与磁盘探测，
//! 这四样只有接入层才拿得到。放在这里等于把「数据源」与「编码」分开，
//! 任一侧改口径都只需改一个文件。
//!
//! # 两条观测面必须同源
//!
//! `21§1` 要求 `/metrics` 与 `/api/system`、`/api/stats` 的口径一致。三者都吃
//! 同一个 [`Snapshot`]（同一函数 [`build_snapshot`] 造），因此「Grafana 显示 3 路在录、
//! 前端显示 2 路」这类矛盾在结构上不可能出现。

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::app::AppState;
use vigilrec_observe::snapshot::{
    DiskSample, ErrorCount, FallbackCount, LayerErrorCount, NotifyCount, RetryCount, RoomSample,
    Snapshot,
};
use vigilrec_observe::RoomState;

/// `RoomPhase` → 观测侧数值状态：**穷尽类型映射**，不再把状态降级成字符串再 parse。
///
/// `observe` 刻意不依赖 `contract`（它只做纯编码），所以这层映射放在接线上；
/// 缺点是不写 `_` 兜底——新增 `RoomPhase` 变体时这里会编译失败，逼你表态。
fn observe_state(p: crate::RoomPhase) -> RoomState {
    match p {
        crate::RoomPhase::Idle => RoomState::Idle,
        crate::RoomPhase::Probing => RoomState::Probing,
        crate::RoomPhase::Resolving => RoomState::Resolving,
        crate::RoomPhase::Starting => RoomState::Starting,
        crate::RoomPhase::Recording => RoomState::Recording,
        crate::RoomPhase::Finalizing => RoomState::Finalizing,
        crate::RoomPhase::Backoff => RoomState::Backoff,
        crate::RoomPhase::Paused => RoomState::Paused,
    }
}

/// 从运行态折一份快照。
///
/// 每一步都**只读**（配置快照、注册表克隆、原子读），不持锁跨 await，
/// 因此可以在每次 `/metrics` 抓取时现算（`21§2.3`：不做常驻采集线程）。
pub fn build_snapshot(st: &AppState) -> Snapshot {
    let cfg = st.config.store().load_full();
    let label_len = cfg.observe.room_label_len;

    let mut sn = Snapshot::new(env!("CARGO_PKG_VERSION"), "1")
        .with_room_label_len(label_len)
        .with_uptime(uptime_secs(st));

    // ---- 房间 ----
    // 配置里的房间是全集：运行态注册表可能还没有它的条目（刚启动、刚加房间），
    // 按注册表遍历会让新房间在面板上凭空消失，运维会以为配置没生效。
    let actors = st.metrics.actors();
    for room in &cfg.rooms {
        let id = vigilrec_state::models::room_id_for(&room.url);
        let view = st.runtime.get(&id);
        let state = observe_state(view.state);
        let actor = actors.iter().find(|a| a.room_id == id);
        let (bytes, segments, gaps) = match actor {
            Some(a) => (a.bytes_written, a.segments_ok, a.segments_failed),
            None => (0, 0, 0),
        };
        let mut sample = RoomSample::new(
            id.clone(),
            room.platform.clone(),
            state,
            vigilrec_sources::LiveStatus::parse(&view.live_status).is_some_and(|s| s.is_live()),
        )
        .with_counters(bytes, 0.0, segments, gaps);
        if let Some(tag) = view.stream_plan.as_ref() {
            sample = sample.with_protocol(tag.protocol.clone());
        }
        sn.push_room(sample);
    }

    // ---- 磁盘 ----
    //
    // 按域输出（12§9.1）：每个 profile 有独立的 `storage_root` 与 `disk_watermark`。
    // `DiskSample` 不带 domain 字段（它的 `role/path` 是既有契约，Prometheus 也只按
    // `path` 打 label），所以域信息靠 path 区分——不同域根不同 path，指标天然分开；
    // 同一块盘被多域共用时 `seen` 去重，避免同一路径出现两行。
    let mut seen = std::collections::BTreeSet::new();
    {
        let guard = st.lifecycle.lock();
        for d in guard.domains() {
            let watermark = d.watermark();
            let disk_paths = d
                .staging_roots()
                .iter()
                .map(|p| ("staging", p.as_path()))
                .chain(std::iter::once(("archive", d.archive())));
            for (role, path) in disk_paths {
                let raw = path.display().to_string();
                if raw.trim().is_empty() || !seen.insert(raw.clone()) {
                    continue;
                }
                match vigilrec_state::disk::probe_disk(path) {
                    Ok(space) => {
                        let level = vigilrec_state::disk::judge(space, watermark);
                        sn.push_disk(
                            DiskSample::new(role, raw, space.total, space.available)
                                .with_low(level.should_warn()),
                        );
                    }
                    Err(e) => {
                        // 探测失败的盘**仍要进快照**（`total=0/free=0`），否则面板上这块盘
                        // 直接消失，看起来像「没配这个目录」而不是「探测失败」。
                        tracing::debug!("磁盘探测失败 {raw}: {e}");
                        sn.push_disk(DiskSample::new(role, raw, 0, 0).with_low(true));
                    }
                }
            }
        }
    }

    // ---- 会话按协议 ----
    //
    // `/api/stats` 的 `sessions.by_protocol` 与 `/metrics` 的
    // `vigilrec_session_active{protocol}` 都读这一份。数据取自状态库的**真实会话
    // 记录**，按 `protocol` 聚合（BTreeMap 保证顺序稳定，Prometheus 文本不会
    // 每次抓取都换序）。未接库或读库失败时保持空数组，与 `sessions.total=0`
    // 的「没有历史」运维语义一致。
    sn.sessions_by_protocol = sessions_by_protocol(st);

    // ---- 网络与通知 ----
    sn.retries = vec![RetryCount {
        kind: "segment".into(),
        count: st.metrics.segment_retries(),
    }];
    sn.fallbacks = vec![FallbackCount {
        reason: "all".into(),
        count: st.metrics.ffmpeg_fallbacks(),
    }];
    sn.notify = notify_counts(st);
    sn.errors = error_counts(&actors);
    // 分层失败：直接读同一本 `PipelineMetrics`，与引擎累加处同源，不二次统计。
    sn.layer_errors = st
        .metrics
        .layer_errors()
        .into_iter()
        .map(|e| LayerErrorCount {
            layer: e.layer,
            code: e.code,
            retryable: e.retryable,
            count: e.count,
        })
        .collect();
    sn.probe_queue_depth = st.metrics.probe_queue_depth();
    sn.post_completed = st.metrics.post_completed();
    sn.post_failed = st.metrics.post_failed();
    sn
}

/// 从状态库的真实会话记录按 `protocol` 聚合。
///
/// 空协议（未识别的取流方式）不进聚合：给 Prometheus 多一条 `protocol=""`
/// 的序列只会让面板出现一行看不懂的标签，不如不报。读库失败同样留空——
/// 观测面不负责修库，也不该因为一次抓取失败把之前的值猜出来。
fn sessions_by_protocol(st: &AppState) -> Vec<(String, u64)> {
    let Some(repo) = st.repo.as_ref() else {
        return Vec::new();
    };
    let sessions = match repo.list_sessions() {
        Ok(sessions) => sessions,
        Err(e) => {
            tracing::debug!("列会话失败，sessions.by_protocol 留空：{e}");
            return Vec::new();
        }
    };
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for session in sessions {
        if session.protocol.trim().is_empty() {
            continue;
        }
        *counts.entry(session.protocol).or_insert(0) += 1;
    }
    counts.into_iter().collect()
}

/// 错误计数（按 `room + code`）：`21§2.1` 的 `vigilrec_errors_total`。
///
/// 只从 actor 的失败分片数折算——录制热路径**不逐错误打点**（那会在每个分片
/// 失败时抢同一批原子变量），面板需要的是「哪一路在持续出错」这个量级。
fn error_counts(actors: &[vigilrec_config::metrics::ActorMetrics]) -> Vec<ErrorCount> {
    actors
        .iter()
        .filter(|a| a.segments_failed > 0)
        .map(|a| ErrorCount {
            room_id: a.room_id.clone(),
            code: "SEG_INVALID".into(),
            count: a.segments_failed,
        })
        .collect()
}

/// 通知投递计数（成功/失败）。
///
/// `DispatchStats` 只有总量（不分渠道），所以聚成一条 `channel="all"` 的记录：
/// 编造按渠道的细分数字会让「Discord 挂了但 Telegram 正常」这种排障场景
/// 看到假数据，比没有更糟。
fn notify_counts(st: &AppState) -> Vec<NotifyCount> {
    let s = st.notify.current().stats();
    vec![NotifyCount {
        channel: "all".into(),
        ok: s.sent,
        failed: s.failed,
    }]
}

/// 运行秒数。
///
/// `started_ms` 与 `now_wall_ms()` 都是**毫秒**，这里必须除 1000：指标名是
/// `vigilrec_uptime_seconds`，把毫秒当秒报出去会让「重启后 3 分钟」显示成
/// 「重启后 5 小时」，`ProcessDown` 的 `for: 2m` 也会形同虚设。
fn uptime_secs(st: &AppState) -> u64 {
    let now = i64::try_from(vigilrec_config::obs::now_wall_ms()).unwrap_or(0);
    u64::try_from(now.saturating_sub(st.started_ms)).unwrap_or(0) / 1000
}

/// 磁盘探测错误（给 `/api/system` 的 `error` 字段用）。
///
/// 与 [`build_snapshot`] 里那次探测分开做：`/api/system` 要错误**文本**，
/// 指标只需要「低不低」。两次探测之间磁盘几乎不会变，多读一次 statvfs
/// 比让 `Snapshot` 带上 `String`（进而让 `render` 也得处理它）划算。
pub fn disk_errors(st: &AppState) -> Vec<(String, String)> {
    let cfg = st.config.store().load_full();
    let mut out = Vec::new();
    for path in [cfg.output.staging.clone(), cfg.output.archive.clone()] {
        if path.trim().is_empty() {
            continue;
        }
        if let Err(e) = vigilrec_state::disk::probe_disk(std::path::Path::new(&path)) {
            out.push((path, e.to_string()));
        }
    }
    out
}

/// `GET /api/system` 的响应体。
pub fn system_view(st: &Arc<AppState>) -> vigilrec_observe::api::SystemView {
    let cfg = st.config.store().load_full();
    let sn = build_snapshot(st);
    let alert_enabled = !cfg.alert.channels.is_empty() || !cfg.alert.webhook.trim().is_empty();
    vigilrec_observe::api::system_json(
        &sn,
        cfg.recorder.max_concurrent.max(0) as usize,
        alert_enabled,
        &disk_errors(st),
    )
}

/// `GET /api/stats` 的响应体。
///
/// 三个历史量（会话总数、成品总数、已完成数）来自状态库；没接库时传 0——
/// 「没有状态库」与「库里确实 0 条」在运维语义上等价（都是「没有历史」）。
pub fn stats_view(st: &Arc<AppState>) -> vigilrec_observe::api::StatsView {
    let sn = build_snapshot(st);
    let (total, finished) = match st.repo.as_ref() {
        Some(repo) => recording_totals(repo),
        None => (0, 0),
    };
    let sessions_total = match st.repo.as_ref() {
        Some(repo) => repo.session_count().unwrap_or(0),
        None => 0,
    };
    vigilrec_observe::api::stats_json(&sn, sessions_total, total, finished)
}

/// 成品统计（总数、已完成数）。
fn recording_totals(repo: &vigilrec_state::repo::Repo) -> (u64, u64) {
    match repo.list_artifacts() {
        Ok(items) => {
            let total = items.len() as u64;
            // 「已完成」= 通过完整性校验且未被判可疑。DB 的 `verified` 是
            // 归档时写进去的终态，比另建一个 status 字段更少一处不一致。
            let finished = items.iter().filter(|a| a.verified && !a.suspect).count() as u64;
            (total, finished)
        }
        Err(e) => {
            tracing::debug!("读成品列表失败：{e}");
            (0, 0)
        }
    }
}

/// 状态字符串 → 观测面枚举（前端 `state` 字段与 `capture` 同口径）。
pub fn state_of(s: &str) -> RoomState {
    vigilrec_observe::api::state_of(s)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::app::AppState;
    use crate::fsguard::PathGuard;
    use vigilrec_config::store::ConfigStore;
    use vigilrec_config::Config;

    fn state() -> Arc<AppState> {
        state_with(|_| {})
    }

    fn state_with(f: impl FnOnce(&mut Config)) -> Arc<AppState> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        let mut cfg = Config::default();
        cfg.normalize();
        f(&mut cfg);
        let store = ConfigStore::from_config(path, cfg);
        let fs = PathGuard::new(vec![dir.path().to_path_buf()]);
        std::mem::forget(dir);
        Arc::new(AppState::new(Arc::new(store), fs))
    }

    /// 接了真实状态库的 AppState（会话统计要读库）。
    fn state_with_repo(repo: Arc<vigilrec_state::Repo>) -> Arc<AppState> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        let mut cfg = Config::default();
        cfg.normalize();
        let store = ConfigStore::from_config(path, cfg);
        let fs = PathGuard::new(vec![dir.path().to_path_buf()]);
        std::mem::forget(dir);
        Arc::new(AppState::new(Arc::new(store), fs).with_repo(repo))
    }

    /// 开一条真实会话记录（状态库的 `open_session` 落库）。
    fn open_session(repo: &vigilrec_state::Repo, protocol: &str, at: i64) {
        repo.open_session(
            "alice",
            "stripchat",
            "alice",
            None,
            protocol,
            "/media/alice.mp4",
            "/media/alice.idx",
            at,
            1,
            None,
            None,
        )
        .expect("open session");
    }

    #[test]
    fn snapshot_has_one_room_entry_per_configured_room() {
        let st = state();
        let sn = build_snapshot(&st);
        let cfg = st.config.store().load_full();
        assert_eq!(sn.rooms.len(), cfg.rooms.len());
    }

    #[test]
    fn snapshot_carries_uptime_and_version() {
        let st = state();
        let sn = build_snapshot(&st);
        assert_eq!(sn.version, env!("CARGO_PKG_VERSION"));
        // 刚装配时 uptime 是 0 或极小值。
        assert!(sn.uptime_secs < 60);
    }

    #[test]
    fn snapshot_disk_entries_are_unique() {
        let st = state();
        let sn = build_snapshot(&st);
        let mut paths: Vec<&str> = sn.disks.iter().map(|d| d.path.as_str()).collect();
        let before = paths.len();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(paths.len(), before, "staging==archive 时不该重复统计");
    }

    #[test]
    fn room_state_defaults_to_idle_without_runtime() {
        let st = state();
        let sn = build_snapshot(&st);
        for r in &sn.rooms {
            assert_eq!(r.state, RoomState::Idle);
        }
    }

    #[test]
    fn runtime_state_is_reflected_in_snapshot() {
        let st = state();
        let cfg = st.config.store().load_full();
        let Some(room) = cfg.rooms.first() else {
            return; // 默认配置没有房间，本用例跳过
        };
        let id = vigilrec_state::models::room_id_for(&room.url);
        st.runtime.update(&id, |v| {
            v.state = crate::RoomPhase::Recording;
            v.live_status = "live".into();
        });
        let sn = build_snapshot(&st);
        let found = sn.rooms.iter().find(|r| r.room_id == id).expect("房间在册");
        assert_eq!(found.state, RoomState::Recording);
        assert!(found.live);
    }

    #[test]
    fn system_view_reports_max_concurrent_from_config() {
        let st = state();
        let v = system_view(&st);
        let cfg = st.config.store().load_full();
        assert_eq!(
            v.max_concurrent,
            cfg.recorder.max_concurrent.max(0) as usize
        );
    }

    #[test]
    fn stats_view_without_repo_reports_zero_history() {
        let st = state();
        let v = stats_view(&st);
        assert_eq!(v.recordings.total, 0);
        assert_eq!(v.sessions.total, 0);
    }

    #[test]
    fn prometheus_and_api_agree() {
        let st = state();
        let sn = build_snapshot(&st);
        let text = vigilrec_observe::prometheus::render(&sn);
        let v = system_view(&st);
        // 房间数在两次快照之间不会变（无并发写入），可以逐字比对；
        // uptime 会随时钟走，只断言两条面都给出了这个指标而不是比数值。
        assert!(text.contains(&format!("vigilrec_rooms_recording {}", v.rooms_recording)));
        assert!(text.contains("vigilrec_uptime_seconds "));
        assert!(v.uptime < 60, "uptime 必须是秒：{}", v.uptime);
    }

    #[test]
    fn notify_counts_always_have_one_series() {
        let st = state();
        let sn = build_snapshot(&st);
        assert_eq!(sn.notify.len(), 1);
        assert_eq!(sn.notify[0].channel, "all");
    }

    #[test]
    fn error_counts_only_list_failing_rooms() {
        let st = state();
        let sn = build_snapshot(&st);
        assert!(sn.errors.is_empty(), "没有 actor 时不该有错误条目");
    }

    #[test]
    fn snapshot_counts_real_sessions_by_protocol() {
        let repo = Arc::new(vigilrec_state::Repo::in_memory().expect("in-memory repo"));
        for (i, protocol) in ["hls", "hls", "flv", "direct", ""].iter().enumerate() {
            open_session(&repo, protocol, 1000 + i as i64);
        }
        let st = state_with_repo(repo);
        let sn = build_snapshot(&st);
        // 按协议聚合、字典序稳定；空协议不进序列。
        assert_eq!(
            sn.sessions_by_protocol,
            vec![("direct".into(), 1), ("flv".into(), 1), ("hls".into(), 2),]
        );
    }

    #[test]
    fn stats_view_exposes_real_sessions_by_protocol() {
        let repo = Arc::new(vigilrec_state::Repo::in_memory().expect("in-memory repo"));
        open_session(&repo, "hls", 1000);
        open_session(&repo, "hls", 2000);
        open_session(&repo, "webrtc", 3000);
        let st = state_with_repo(repo);
        let v = stats_view(&st);
        assert_eq!(v.sessions.total, 3);
        assert_eq!(
            v.sessions.by_protocol,
            vec![
                vigilrec_observe::api::ProtocolCount {
                    protocol: "hls".into(),
                    count: 2,
                },
                vigilrec_observe::api::ProtocolCount {
                    protocol: "webrtc".into(),
                    count: 1,
                },
            ]
        );
    }
}
