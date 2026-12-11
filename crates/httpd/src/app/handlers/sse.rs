//! SSE 帧构造：首帧快照与各类增量帧。

use axum::http::StatusCode;
use serde_json::json;

use crate::events::{format_sse, BusEvent, SseEvent, VersionedFrame};
use crate::fs_watch::FsChange;
use crate::state::{build_snapshot, AppSnapshot};

use super::super::state::AppState;

// ------------------------------------------------------------------- SSE

/// 构造首帧快照事件。
///
/// 帧号（`next_frame_version()`）只放在**外层** `VersionedFrame::version`；
/// 载荷里的 `config_version` 是乐观锁号。两者不可互换：前端用帧号丢旧帧，
/// 用锁号回传给 `PUT /api/config`。早期版本让载荷也装帧号，导致前端把 1565
/// 当成锁号回传，写接口每次都 409。
pub fn snapshot_frame(st: &AppState) -> VersionedFrame<AppSnapshot> {
    let cfg = st.config.store().load_full();
    let bus = st.bus.lock();
    let frame_version = st.next_frame_version();
    let config_version = st.config.version();
    VersionedFrame {
        version: frame_version,
        payload: build_snapshot(&cfg, Some(&bus), config_version),
    }
}

/// 把一条总线事件转成 SSE 帧。
pub fn bus_frame(e: &BusEvent) -> String {
    let data = serde_json::to_string(e).unwrap_or_else(|_| "{}".into());
    format_sse(SseEvent::Event, Some(e.seq), &data)
}

/// 构造心跳帧。
pub fn heartbeat_frame(at_ms: i64) -> String {
    format_sse(
        SseEvent::Heartbeat,
        None,
        &json!({ "at_ms": at_ms }).to_string(),
    )
}

/// 构造 rooms 增量帧。
///
/// `version` 必须由调用方从 [`AppState::next_frame_version`] 取，不得传
/// `config.version()`：后者是 REST 乐观锁号，与 SSE 帧号是两套空间。
pub fn rooms_frame(version: u64, rooms: &[(String, crate::RoomRuntimeView)]) -> String {
    let data = json!({
        "version": version,
        "rooms": rooms
            .iter()
            .map(|(id, rt)| json!({ "id": id, "runtime": rt }))
            .collect::<Vec<_>>(),
    });
    format_sse(SseEvent::Rooms, None, &data.to_string())
}

/// 构造 settings 增量帧（脱敏口径与首帧快照一致）。
pub fn settings_frame(st: &AppState) -> String {
    let cfg = st.config.store().load_full();
    let version = st.next_frame_version();
    let snapshot = build_snapshot(&cfg, None, st.config.version());
    let data = json!({ "version": version, "settings": snapshot.settings }).to_string();
    format_sse(SseEvent::Settings, None, &data)
}

/// 构造 platforms 增量帧。
pub fn platforms_frame(st: &AppState) -> String {
    let cfg = st.config.store().load_full();
    let version = st.next_frame_version();
    let snapshot = build_snapshot(&cfg, None, st.config.version());
    let data = json!({ "version": version, "platforms": snapshot.platforms }).to_string();
    format_sse(SseEvent::Platforms, None, &data)
}

/// 构造 fs-change 增量帧。
///
/// `fs-change` 在契约里不是 versioned 状态帧，但仍统一从
/// [`AppState::next_frame_version`] 取号：同一条 SSE 上出现的所有 `version`
/// 必须来自同一空间，否则前端那份共用水位线会被 REST 号污染。
pub fn fs_change_frame(st: &AppState, changes: &[FsChange]) -> String {
    let data = json!({
        "version": st.next_frame_version(),
        "changes": changes,
    })
    .to_string();
    format_sse(SseEvent::FsChange, None, &data)
}

/// 取状态码对应的标准名（测试与日志用）。
pub fn status_name(code: StatusCode) -> &'static str {
    code.canonical_reason().unwrap_or("Unknown")
}

/// 构造 204 响应。
pub fn no_content() -> StatusCode {
    StatusCode::NO_CONTENT
}
