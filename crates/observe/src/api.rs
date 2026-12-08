//! 内建观测面的 JSON 形状（`20-执行与运维` §2.1：`GET /api/system`、`GET /api/stats`）。
//!
//! # 与 Prometheus 同源
//!
//! 两个函数都吃同一个 [`Snapshot`]，与 [`crate::prometheus::render`] 口径一致
//! （`21§1` 要求「两者数据源相同，口径必须一致」）。前端与 Grafana 对同一时刻
//! 的同一个房间必须给出一致的结论，否则运维会先怀疑录制坏了。
//!
//! # 字段命名
//!
//! 走 snake_case 且与 `20§2.1` 的表逐字段对应；`free_gb` 是**给普通用户看的**
//! 单位（GB，一位小数），Prometheus 那边给字节——两者用途不同，都保留。

use serde::Serialize;

use crate::room_state::RoomState;
use crate::snapshot::Snapshot;

/// `GET /api/system` 的响应（`20§2.1`）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SystemView {
    /// 房间总数。
    pub rooms_total: usize,
    /// 在播房间数。
    pub rooms_live: usize,
    /// 正在录制房间数。
    pub rooms_recording: usize,
    /// 处于退避/失败态的房间数（表里的 `rooms_failed`）。
    pub rooms_failed: usize,
    /// 暂停的房间数（磁盘低水位）。
    pub rooms_paused: usize,
    /// 同时录制上限（由调用方从配置传入；这里只做透传）。
    pub max_concurrent: usize,
    /// 运行时长（秒）。
    pub uptime: u64,
    /// 磁盘。
    pub disk: Vec<DiskView>,
    /// 是否有任一磁盘低水位。
    pub disk_low: bool,
    /// 告警是否启用（调用方传入）。
    pub alert_enabled: bool,
}

/// `disk` 数组的一项（`20§2.1` 的字段定义）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiskView {
    /// 用途（`staging`/`archive`）。
    pub role: String,
    /// 路径。
    pub path: String,
    /// 可用 GB（一位小数）。
    pub free_gb: f64,
    /// 总量 GB（一位小数）。
    pub total_gb: f64,
    /// 已用百分比（0..100）。
    pub used_pct: u8,
    /// 是否低于告警水位。
    pub low: bool,
    /// 探测失败时的错误串（成功为 None）。
    pub error: Option<String>,
}

/// `GET /api/stats` 的响应（`20§2.1`）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatsView {
    /// 运行时长（秒）。`20§2` 的判读表把它同时挂在 `/api/system` 与 `/api/stats`
    /// 两处，两处同源（都取快照），不会出现「两个页面两个 uptime」。
    pub uptime: u64,
    /// 房间统计。
    pub rooms: RoomsStats,
    /// 会话统计。
    pub sessions: SessionsStats,
    /// 成品统计。
    pub recordings: RecordingsStats,
    /// 后处理统计。
    pub post: PostStats,
}

/// `stats.rooms`。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RoomsStats {
    /// 总数。
    pub total: usize,
    /// 在播。
    pub live: usize,
    /// 录制中。
    pub recording: usize,
    /// 失败/退避。
    pub failed: usize,
    /// 各状态细分（键为状态字符串）。
    pub by_state: Vec<StateCount>,
}

/// 单个状态的房间数。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StateCount {
    /// 状态字符串（与 `capture::RoomPhase::as_str` 同口径）。
    pub state: String,
    /// 中文短名。
    pub label: String,
    /// 数量。
    pub count: usize,
}

/// `stats.sessions`。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionsStats {
    /// 累计会话数（调用方可从状态库填；无库时为 0）。
    pub total: u64,
    /// 活跃会话数。
    pub active: u64,
    /// 按协议细分。
    pub by_protocol: Vec<ProtocolCount>,
}

/// 单协议会话数。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProtocolCount {
    /// 协议名。
    pub protocol: String,
    /// 数量。
    pub count: u64,
}

/// `stats.recordings`。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecordingsStats {
    /// 成品总数（调用方从状态库填）。
    pub total: u64,
    /// 已完成数。
    pub finished: u64,
    /// 总字节（当前会话累计，非历史累计）。
    pub total_size: u64,
    /// 总时长（秒）。
    pub total_duration: f64,
    /// 缺口分片总数。
    pub total_gaps: u64,
}

/// `stats.post`。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PostStats {
    /// 成功数。
    pub completed: u64,
    /// 失败数。
    pub failed: u64,
}

/// 构造 `GET /api/system` 的响应。
///
/// `max_concurrent` 与 `alert_enabled` 由调用方从配置传入——本 crate 不依赖
/// `vigilrec-config`，保持「纯编码层」的可测性。
pub fn system_json(
    sn: &Snapshot,
    max_concurrent: usize,
    alert_enabled: bool,
    disk_errors: &[(String, String)],
) -> SystemView {
    let disk = sn
        .disks
        .iter()
        .map(|d| {
            let err = disk_errors
                .iter()
                .find(|(path, _)| path == &d.path)
                .map(|(_, e)| e.clone());
            DiskView {
                role: d.role.clone(),
                path: d.path.clone(),
                free_gb: round1(d.free as f64 / GB),
                total_gb: round1(d.total as f64 / GB),
                used_pct: d.used_pct(),
                low: d.low,
                error: err,
            }
        })
        .collect();

    SystemView {
        rooms_total: sn.rooms_total(),
        rooms_live: sn.rooms_live(),
        rooms_recording: sn.rooms_recording(),
        rooms_failed: sn.rooms_backoff(),
        rooms_paused: sn.rooms_paused(),
        max_concurrent,
        uptime: sn.uptime_secs,
        disk,
        disk_low: sn.disk_low(),
        alert_enabled,
    }
}

/// 构造 `GET /api/stats` 的响应。
///
/// `sessions_total` / `recordings_total` / `recordings_finished` 来自状态库
/// （`Repo`），本 crate 不依赖它，由调用方查询后传入；查不到时传 0——
/// 「没有状态库」与「库里确实 0 条」在运维语义上等价（都是「没有历史」）。
pub fn stats_json(
    sn: &Snapshot,
    sessions_total: u64,
    recordings_total: u64,
    recordings_finished: u64,
) -> StatsView {
    let by_state = sn
        .rooms_by_state()
        .into_iter()
        .map(|(state, count)| StateCount {
            state: state.as_str().to_string(),
            label: state.label().to_string(),
            count,
        })
        .collect();

    let active = sn.rooms.iter().filter(|r| r.state.holds_slot()).count() as u64;

    let by_protocol = if sn.sessions_by_protocol.is_empty() {
        vec![]
    } else {
        sn.sessions_by_protocol
            .iter()
            .map(|(p, n)| ProtocolCount {
                protocol: p.clone(),
                count: *n,
            })
            .collect()
    };

    StatsView {
        uptime: sn.uptime_secs,
        rooms: RoomsStats {
            total: sn.rooms_total(),
            live: sn.rooms_live(),
            recording: sn.rooms_recording(),
            failed: sn.rooms_backoff(),
            by_state,
        },
        sessions: SessionsStats {
            total: sessions_total,
            active,
            by_protocol,
        },
        recordings: RecordingsStats {
            total: recordings_total,
            finished: recordings_finished,
            total_size: sn.total_bytes(),
            total_duration: round1(sn.total_duration_secs()),
            total_gaps: sn.total_gaps(),
        },
        post: PostStats {
            completed: sn.post_completed,
            failed: sn.post_failed,
        },
    }
}

/// 1 GiB（表里叫 GB，实际按 1024³ 算，与 `probe_disk` 同口径）。
const GB: f64 = 1024.0 * 1024.0 * 1024.0;

/// 保留一位小数（`free_gb` 给前端显示用，多余精度只会让排版抖动）。
fn round1(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 10.0).round() / 10.0
}

/// 状态字符串 → 枚举（`/api/rooms` 的 `state` 字段可直接喂进来）。
pub fn state_of(s: &str) -> RoomState {
    RoomState::from_phase_str(s).unwrap_or(RoomState::Idle)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::snapshot::{DiskSample, RoomSample};

    fn snap() -> Snapshot {
        let mut s = Snapshot::new("0.1.0", "1.0").with_uptime(3600);
        s.push_room(
            RoomSample::new("alice", "stripchat", RoomState::Recording, true)
                .with_counters(2048, 60.0, 30, 2)
                .with_protocol("hls"),
        );
        s.push_room(RoomSample::new("bob", "baoyu", RoomState::Backoff, false));
        s.push_disk(DiskSample::new(
            "staging",
            "/data/staging",
            100 * GIB,
            40 * GIB,
        ));
        s.sessions_by_protocol = vec![("hls".into(), 1)];
        s.post_completed = 3;
        s.post_failed = 1;
        s
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn system_view_has_documented_fields() {
        let v = system_json(&snap(), 20, true, &[]);
        assert_eq!(v.rooms_total, 2);
        assert_eq!(v.rooms_live, 1);
        assert_eq!(v.rooms_recording, 1);
        assert_eq!(v.rooms_failed, 1);
        assert_eq!(v.rooms_paused, 0);
        assert_eq!(v.max_concurrent, 20);
        assert_eq!(v.uptime, 3600);
        assert!(v.alert_enabled);
        assert!(!v.disk_low);
        assert_eq!(v.disk.len(), 1);
    }

    #[test]
    fn disk_gb_is_rounded_to_one_decimal() {
        let v = system_json(&snap(), 1, false, &[]);
        let d = &v.disk[0];
        assert_eq!(d.free_gb, 40.0);
        assert_eq!(d.total_gb, 100.0);
        assert_eq!(d.used_pct, 60);
        assert!(d.error.is_none());
    }

    #[test]
    fn disk_error_is_attached_by_path() {
        let v = system_json(
            &snap(),
            1,
            false,
            &[("/data/staging".into(), "权限不足".into())],
        );
        assert_eq!(v.disk[0].error.as_deref(), Some("权限不足"));
        // 其它路径的错误不应串台。
        let v2 = system_json(&snap(), 1, false, &[("/other".into(), "x".into())]);
        assert!(v2.disk[0].error.is_none());
    }

    #[test]
    fn stats_view_breaks_down_states() {
        let v = stats_json(&snap(), 9, 4, 3);
        assert_eq!(v.rooms.total, 2);
        assert_eq!(v.rooms.recording, 1);
        assert_eq!(v.rooms.failed, 1);
        assert_eq!(v.rooms.by_state.len(), 8);
        let rec = v
            .rooms
            .by_state
            .iter()
            .find(|s| s.state == "recording")
            .unwrap();
        assert_eq!(rec.count, 1);
        assert_eq!(rec.label, "录制中");
    }

    /// `active` 数的是「占着并发额度」的会话（含收尾），不是只有录制中。
    #[test]
    fn active_sessions_include_finalizing() {
        let mut s = snap();
        s.push_room(RoomSample::new(
            "carol",
            "douyin",
            RoomState::Finalizing,
            false,
        ));
        let v = stats_json(&s, 0, 0, 0);
        assert_eq!(v.sessions.active, 2);
        assert_eq!(v.rooms.recording, 1, "收尾不算录制中");
    }

    #[test]
    fn recordings_carry_totals_from_snapshot() {
        let v = stats_json(&snap(), 1, 2, 3);
        assert_eq!(v.recordings.total, 2);
        assert_eq!(v.recordings.finished, 3);
        assert_eq!(v.recordings.total_size, 2048);
        assert_eq!(v.recordings.total_duration, 60.0);
        assert_eq!(v.recordings.total_gaps, 2);
        assert_eq!(v.post.completed, 3);
        assert_eq!(v.post.failed, 1);
        assert_eq!(v.uptime, 3600);
    }

    #[test]
    fn stats_serialises_snake_case() {
        let j = serde_json::to_string(&stats_json(&snap(), 1, 2, 3)).unwrap();
        assert!(j.contains("\"total_size\":2048"));
        assert!(j.contains("\"by_state\""));
        assert!(j.contains("\"state\":\"backoff\""));
    }

    #[test]
    fn system_serialises_documented_keys() {
        let j = serde_json::to_string(&system_json(&snap(), 20, true, &[])).unwrap();
        for k in [
            "rooms_total",
            "rooms_live",
            "rooms_recording",
            "rooms_failed",
            "max_concurrent",
            "uptime",
            "disk",
            "alert_enabled",
        ] {
            assert!(j.contains(&format!("\"{k}\"")), "缺 {k}");
        }
        assert!(j.contains("\"free_gb\""));
        assert!(j.contains("\"used_pct\""));
    }

    #[test]
    fn state_of_tolerates_unknown_strings() {
        assert_eq!(state_of("recording"), RoomState::Recording);
        assert_eq!(state_of("failed"), RoomState::Backoff);
        assert_eq!(state_of("nonsense"), RoomState::Idle);
    }

    /// 两条观测面对同一快照必须给出相同的房间结论。
    #[test]
    fn api_and_prometheus_agree_on_counts() {
        let s = snap();
        let v = system_json(&s, 20, true, &[]);
        let text = crate::prometheus::render(&s);
        assert_eq!(v.rooms_recording, s.rooms_recording());
        assert!(text.contains(&format!("vigilrec_rooms_recording {}", v.rooms_recording)));
        assert!(text.contains(&format!("vigilrec_uptime_seconds {}", v.uptime)));
    }

    #[test]
    fn empty_snapshot_gives_zeroed_views() {
        let s = Snapshot::new("v", "a");
        let v = system_json(&s, 0, false, &[]);
        assert_eq!(v.rooms_total, 0);
        assert!(v.disk.is_empty());
        let st = stats_json(&s, 0, 0, 0);
        assert_eq!(st.sessions.active, 0);
        assert_eq!(st.recordings.total_size, 0);
    }
}
