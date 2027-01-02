//! 接入层单测：测试代码允许 `unwrap`/`expect`（断言失败就该 panic）。
#![cfg(test)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::{header, StatusCode};
use serde_json::json;

use super::*;

use crate::app::handlers::auth::generate_token;
use crate::app::handlers::config::contains_mask;
use crate::events::BusEvent;
use crate::fs_watch::ChangeKind;
use crate::fsguard::PathGuard;
use vigilrec_config::obs::global_sampler;
use vigilrec_config::store::ConfigStore;

use crate::events::EventLevel;
use crate::RoomPhase;

fn test_state() -> Arc<AppState> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yml");
    let store = Arc::new(ConfigStore::from_config(
        path,
        vigilrec_config::Config::default(),
    ));
    let fs = PathGuard::new(vec![dir.path().to_path_buf()]);
    std::mem::forget(dir);
    Arc::new(AppState::new(store, fs))
}

#[test]
fn bridge_is_attached_so_alerts_reach_the_notification_center() {
    let st = test_state();
    assert!(
        st.notify.current().has_sink(),
        "通知中心接收端必须在装配时就挂上，否则告警只发外部渠道、前端永远收不到"
    );
}

#[tokio::test]
async fn alert_event_lands_in_the_bus_through_the_hub() {
    let st = test_state();
    let before = st.bus.lock().len();
    st.notify
        .notify(
            &vigilrec_notify::Event::new(
                vigilrec_notify::AlertKind::DiskLow,
                "剩余 3GB",
                1_700_000_000_000,
            ),
            1_700_000_000_000,
        )
        .await;
    let bus = st.bus.lock();
    assert_eq!(bus.len(), before + 1);
    let last = bus.recent(1);
    assert_eq!(last[0].message_key, "notify.disk_low");
    assert_eq!(last[0].category, crate::events::NotifyCategory::Storage);
}

#[test]
fn notify_hub_reload_keeps_sink_attached() {
    let st = test_state();
    assert!(st.notify.current().has_sink());
    let cfg = st.config.store().load_full();
    st.notify.reload(&cfg.alert);
    assert!(
        st.notify.current().has_sink(),
        "热重载后接收端必须仍在，否则改一次配置通知中心就静音"
    );
}

#[test]
fn state_starts_with_one_system_event() {
    let st = test_state();
    let bus = st.bus.lock();
    assert_eq!(bus.len(), 1);
    assert_eq!(bus.recent(1)[0].message_key, "system.started");
}

#[test]
fn frame_version_is_monotonic() {
    let st = test_state();
    let a = st.next_frame_version();
    let b = st.next_frame_version();
    assert!(b > a);
}

#[test]
fn runtime_registry_defaults_and_updates() {
    let r = RuntimeRegistry::new();
    assert_eq!(r.get("nope").state, RoomPhase::Idle);
    r.update("a", |v| {
        v.state = RoomPhase::Recording;
        v.host_name = "alice".into();
    });
    assert_eq!(r.get("a").state, RoomPhase::Recording);
    assert_eq!(r.get("a").host_name, "alice");
    assert!(r.remove("a"));
    assert!(!r.remove("a"));
    assert_eq!(r.get("a").state, RoomPhase::Idle);
}

fn mem_repo() -> Arc<vigilrec_state::repo::Repo> {
    Arc::new(vigilrec_state::repo::Repo::in_memory().unwrap())
}

#[test]
fn runtime_meta_persists_in_rooms_table_and_survives_restart() {
    let repo = mem_repo();
    let r = RuntimeRegistry::new();
    r.attach_repo(repo.clone());
    r.update("room-1", |v| {
        v.host_name = "阿离".into();
        v.room_name = "今晚一起看".into();
        v.cover = Some("https://cdn.example/a.jpg".into());
    });
    assert!(
        repo.get_room("room-1").unwrap().is_some(),
        "展示字段应写入 rooms 表"
    );
    // 主播改名：旧名进历史，当前名更新。
    r.update("room-1", |v| v.host_name = "新名".into());
    let rec = repo.get_room("room-1").unwrap().unwrap();
    assert_eq!(rec.host_name, "新名");
    assert_eq!(rec.host_aliases, vec!["阿离".to_string()]);

    // 模拟进程重启：新注册表从表里恢复，没有任何运行态。
    let r2 = RuntimeRegistry::new();
    r2.attach_repo(repo);
    let v = r2.get("room-1");
    assert_eq!(v.host_name, "新名");
    assert_eq!(r2.host_aliases("room-1"), vec!["阿离".to_string()]);
    assert_eq!(v.room_name, "今晚一起看");
    assert_eq!(v.cover.as_deref(), Some("https://cdn.example/a.jpg"));
    assert_eq!(v.state, RoomPhase::Idle, "运行态不应被缓存伪造（默认空闲）");
}

#[test]
fn runtime_meta_keeps_last_known_fields_on_empty_update() {
    let repo = mem_repo();
    let r = RuntimeRegistry::new();
    r.attach_repo(repo.clone());
    r.update("room-1", |v| {
        v.host_name = "阿离".into();
        v.room_name = "今晚一起看".into();
        v.cover = Some("https://cdn.example/a.jpg".into());
    });
    // 离线探测拿不到展示字段，只更新状态：不能把上次已知封面清掉。
    r.update("room-1", |v| v.live_status = "offline".into());
    let r2 = RuntimeRegistry::new();
    r2.attach_repo(repo);
    let v = r2.get("room-1");
    assert_eq!(v.host_name, "阿离");
    assert_eq!(v.room_name, "今晚一起看");
    assert_eq!(v.cover.as_deref(), Some("https://cdn.example/a.jpg"));
}

/// 首屏状态缓存：重启后没有探测结果时，用上次状态回填并派生两级在线态。
#[test]
fn runtime_meta_restores_last_live_status_and_online_kind() {
    let repo = mem_repo();
    let r = RuntimeRegistry::new();
    r.attach_repo(repo.clone());
    r.update("room-1", |v| v.live_status = "private".into());
    assert_eq!(
        repo.get_room("room-1").unwrap().unwrap().last_live_status,
        "private"
    );

    let r2 = RuntimeRegistry::new();
    r2.attach_repo(repo);
    let v = r2.get("room-1");
    assert_eq!(v.live_status, "private", "首屏应显示上次状态");
    assert!(v.online);
    assert_eq!(v.online_kind, "private");
}

/// 旧 `room_meta.json` 只迁移进空记录，之后不再覆盖表里的新数据。
#[test]
fn legacy_room_meta_json_is_migrated_once() {
    let dir = std::env::temp_dir().join(format!(
        "vigilrec-roommeta-migrate-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("room_meta.json");
    std::fs::write(
            &path,
            r#"{"room-1":{"host_name":"阿离","room_name":"标题","cover":"https://cdn/x.jpg","last_live_status":"live"}}"#,
        )
        .unwrap();
    let repo = mem_repo();
    let r = RuntimeRegistry::new();
    r.attach_repo(repo);
    r.import_legacy_meta(&path);
    let v = r.get("room-1");
    assert_eq!(v.host_name, "阿离");
    assert_eq!(v.cover.as_deref(), Some("https://cdn/x.jpg"));

    // 表里已有数据后再次导入：不能把更新的值覆盖回去。
    r.update("room-1", |v| v.host_name = "新人".into());
    r.import_legacy_meta(&path);
    assert_eq!(r.get("room-1").host_name, "新人");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn runtime_snapshot_is_a_copy() {
    let r = RuntimeRegistry::new();
    r.update("a", |v| v.state = RoomPhase::Idle);
    let snap = r.snapshot();
    r.update("a", |v| v.state = RoomPhase::Recording);
    assert_eq!(snap["a"].state, RoomPhase::Idle);
    assert_eq!(r.get("a").state, RoomPhase::Recording);
}

#[test]
fn noop_control_reports_unavailable() {
    let c = NoopControl;
    let err = futures::executor::block_on(c.start("x")).unwrap_err();
    assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(err.message.contains("录制引擎"));
}

#[test]
fn masked_payload_is_detected_recursively() {
    let v = json!({ "a": { "b": [ { "c": "***" } ] } });
    assert!(contains_mask(&v));
    // 等长密码掩码同样是纯星号串（如 2 位密码 → `**`）。
    assert!(contains_mask(&json!({ "a": "**" })));
    // 含星号的真实密码不能被误判成掩码。
    assert!(!contains_mask(&json!({ "a": "p***w0rd!" })));
    assert!(!contains_mask(&json!({ "a": 1 })));
}

#[test]
fn tokens_are_unique_and_long_enough() {
    let a = generate_token().expect("CSPRNG 应可用");
    let b = generate_token().expect("CSPRNG 应可用");
    assert_ne!(a, b);
    assert_eq!(a.len(), 48);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn snapshot_frame_carries_version_and_rooms() {
    let st = test_state();
    let frame = snapshot_frame(&st);
    assert!(frame.version >= 1);
    assert!(frame.payload.events.len() <= crate::state::SNAPSHOT_EVENT_LIMIT);
}

/// 帧号与乐观锁号必须分居两层，且不能相等地被混用。
#[test]
fn snapshot_keeps_frame_version_out_of_payload() {
    let st = test_state();
    // 先把帧号推高，制造两个空间数值不同的局面。
    for _ in 0..5 {
        st.next_frame_version();
    }
    let frame = snapshot_frame(&st);
    assert!(frame.version >= 6, "外层是帧号");
    assert_eq!(
        frame.payload.config_version,
        st.config.version(),
        "载荷里必须是乐观锁号"
    );
    // 把外层帧号当锁号回传应当被拒——这正是修复前每次都 409 的原因。
    let wrong = frame.version;
    let right = frame.payload.config_version;
    assert_ne!(wrong, right, "两个空间在此刻必须不同，否则测不出混用");
}

#[test]
fn bus_and_heartbeat_frames_are_well_formed() {
    let mut e = BusEvent::new(
        EventLevel::Info,
        crate::events::NotifyCategory::System,
        "x",
        5,
    );
    e.seq = 5;
    let f = bus_frame(&e);
    // 有 seq 时 `id:` 在前（契约 §4：`Last-Event-ID` 依赖它做断线续传）。
    assert!(f.starts_with("id: 5\nevent: event\n"));
    assert!(f.contains("data: "));
    assert!(f.ends_with("\n\n"));

    let h = heartbeat_frame(7);
    assert!(h.starts_with("event: heartbeat\n"));
    assert!(h.contains("\"at_ms\":7"));
}

#[test]
fn rooms_frame_lists_runtime_objects() {
    let rt = crate::RoomRuntimeView {
        state: RoomPhase::Recording,
        ..Default::default()
    };
    let f = rooms_frame(3, &[("r1".to_string(), rt)]);
    assert!(f.contains("\"version\":3"));
    assert!(f.contains("\"id\":\"r1\""));
    assert!(f.contains("Recording"));
}

/// 对外 JSON 形状锁：`state` 仍是**裸字符串**（`"Recording"` / `"Idle"`）。
///
/// `RoomRuntimeView` 的 `state` 从 `String` 换成 `RoomPhase` 后，序列化口径
/// 必须一个字节都不变，否则前端 `runtime.state === 'Recording'` 立刻失效。
/// 同时锁住字段名集合（枚举化不该顺手改字段）。
#[test]
fn runtime_state_serializes_as_legacy_string() {
    let rec = crate::RoomRuntimeView {
        state: RoomPhase::Recording,
        ..Default::default()
    };
    let v = serde_json::to_value(&rec).unwrap();
    assert_eq!(v["state"], json!("Recording"), "必须是原字符串");

    // 默认值 = 空闲（重启后首屏语义）。
    let d = serde_json::to_value(crate::RoomRuntimeView::default()).unwrap();
    assert_eq!(d["state"], json!("Idle"));

    // 字段名集合不变（`Option` 的两个字段为 `None` 时不出现，与改造前一致）。
    let mut keys: Vec<String> = d
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "armed",
            "cover",
            "current_session",
            "host_name",
            "last_error",
            "live_status",
            "notify_enabled",
            "online",
            "online_kind",
            "room_name",
            "room_type",
            "state",
            "stream_plan",
        ]
    );

    // 反序列化容错：未知旧值落 Idle，不 panic（回滚/降级不炸整份快照）。
    let unknown: RoomPhase = serde_json::from_value(json!("stopped")).unwrap();
    assert_eq!(unknown, RoomPhase::Idle);
}

#[test]
fn state_frames_share_one_version_space() {
    let st = test_state();
    // 所有状态帧的 version 必须来自 next_frame_version：config.version()
    // 是 REST 乐观锁号，混进来会让前端共用水位线错乱。
    let base = st.next_frame_version();
    let snap = snapshot_frame(&st);
    assert_eq!(snap.version, base + 1, "外层是帧号");
    assert_eq!(
        snap.payload.config_version,
        st.config.version(),
        "载荷里必须是乐观锁号，不能是帧号"
    );

    let rooms = rooms_frame(st.next_frame_version(), &[]);
    let settings = settings_frame(&st);
    let platforms = platforms_frame(&st);
    st.publish_fs_change(PathBuf::from("config.yml"), ChangeKind::Modified);
    let changes = st.drain_fs_changes();
    let fs = fs_change_frame(&st, &changes);

    for (frame, want, kind) in [
        (&rooms, base + 2, "event: rooms\n"),
        (&settings, base + 3, "event: settings\n"),
        (&platforms, base + 4, "event: platforms\n"),
        (&fs, base + 5, "event: fs-change\n"),
    ] {
        assert!(frame.starts_with(kind), "{frame}");
        assert!(frame.contains(&format!("\"version\":{want}")), "{frame}");
    }
}

#[test]
fn fs_change_frame_reports_published_changes_once() {
    let st = test_state();
    st.publish_fs_change(PathBuf::from("data/a.mp4"), ChangeKind::Created);
    st.publish_fs_change(PathBuf::from("data/b.mp4"), ChangeKind::Removed);
    let changes = st.drain_fs_changes();
    assert_eq!(changes.len(), 2);
    // 每条变更只推一次。
    assert!(st.drain_fs_changes().is_empty());

    let frame = fs_change_frame(&st, &changes);
    assert!(frame.contains("event: fs-change\n"));
    assert!(frame.contains("\"kind\":\"created\""));
    assert!(frame.contains("\"kind\":\"removed\""));
    assert!(frame.contains("data/a.mp4"));
}

#[test]
fn token_extraction_prefers_authorization_header() {
    let req = Request::builder()
        .header(header::AUTHORIZATION, "Bearer abc")
        .uri("/api/x?token=zzz")
        .body(axum::body::Body::empty())
        .expect("req");
    assert_eq!(token_from_request(&req).as_deref(), Some("abc"));
}

#[test]
fn token_extraction_falls_back_to_query_for_sse() {
    let req = Request::builder()
        .uri("/api/events?token=t0k3n")
        .body(axum::body::Body::empty())
        .expect("req");
    assert_eq!(token_from_request(&req).as_deref(), Some("t0k3n"));
}

#[test]
fn token_extraction_accepts_custom_header() {
    let req = Request::builder()
        .header("x-auth-token", "  hdr  ")
        .uri("/api/x")
        .body(axum::body::Body::empty())
        .expect("req");
    assert_eq!(token_from_request(&req).as_deref(), Some("hdr"));
}

#[test]
fn token_extraction_returns_none_without_any_source() {
    let req = Request::builder()
        .uri("/api/x")
        .body(axum::body::Body::empty())
        .expect("req");
    assert!(token_from_request(&req).is_none());
}

#[test]
fn sampler_reports_memory_bytes() {
    // 采样器从 sysinfo 取内存，各平台都该给出非零总量；给 0 时面板显示未知。
    let s = global_sampler().snapshot();
    assert!(s.mem_total == 0 || s.mem_total > 1024 * 1024);
    assert!(s.mem_used <= s.mem_total);
}
