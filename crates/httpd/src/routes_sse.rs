//! SSE 事件流与通知中心（契约 §4、16§12.8）。
//!
//! # 为什么是「首帧全量 + 增量」
//!
//! 前端连上后第一件事必须拿到完整状态：只推增量的话，连上之前发生的变更永远补
//! 不回来（房间已经开录了，前端还显示未开播）。所以首帧推 `snapshot`（四切片 +
//! 版本号），之后只推 diff。
//!
//! # 断线续传
//!
//! `EventSource` 会自动重连并带上 `Last-Event-ID`。收到它时从该序号之后补发，
//! 而不是重推整份快照——重推会让前端把已渲染的列表整段重画，滚动位置丢失。
//!
//! # 为什么不用 `axum::response::sse`
//!
//! axum 的 `Sse`/`Event` 会自己拼 `event:`/`id:`/`data:` 前缀，而帧文本由
//! [`crate::events::format_sse`] 统一生成（同一份代码既服务 SSE 又服务
//! `/api/events/history` 的测试断言）。两处都拼一遍就会出现 `data: data: {...}`。
//! 所以这里直接产 `text/event-stream` 的字节流，帧文本原样下发。

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures::stream::Stream;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::app::{
    bus_frame, fs_change_frame, heartbeat_frame, platforms_frame, rooms_frame, settings_frame,
    snapshot_frame, AppState,
};
use crate::error::ApiResult;
use crate::events::{NotifyCategory, SSE_HEARTBEAT_SECS};

/// SSE 轮询间隔（毫秒）。
///
/// 事件总线是内存 `VecDeque`，没有通知机制，只能定时拉。**50ms** 是「操作后 UI
/// 立刻有反应」与「不空转烧 CPU」的折中：更快没有观感收益，更慢会让「点开始录制」
/// 到列表变化之间出现可感知延迟。
const SSE_POLL_MS: u64 = 50;

/// SSE 查询参数。
#[derive(Debug, Deserialize)]
pub struct SseQuery {
    /// `EventSource` 不支持自定义头，鉴权 token 只能走 query。
    token: Option<String>,
    /// 只订阅指定房间（逗号分隔；空 = 全部）。
    rooms: Option<String>,
}

/// 组装路由（SSE 与通知中心）。
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/events", get(events_handler))
        .route("/api/events/clear", post(clear_events))
        .route("/api/notifications", get(list_notifications))
        .route("/api/notifications", delete(clear_notifications))
        .route("/api/notifications/read", post(mark_notifications_read))
}

/// `GET /api/events`：SSE 流。
pub async fn events_handler(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<SseQuery>,
) -> Response {
    let _ = q.token;
    let rooms = parse_rooms(q.rooms.as_deref());
    let last_id = crate::events::parse_last_event_id(
        headers.get("last-event-id").and_then(|v| v.to_str().ok()),
    );

    let stream = build_stream(st, rooms, last_id);
    let mut resp = Body::from_stream(stream).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    // 关掉中间代理的缓冲，否则事件会攒成一坨在连接关闭时才到。
    h.insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    *resp.status_mut() = StatusCode::OK;
    resp
}

fn parse_rooms(raw: Option<&str>) -> Option<Vec<String>> {
    let list: Vec<String> = raw?
        .split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .collect();
    if list.is_empty() {
        None
    } else {
        Some(list)
    }
}

/// 按配置房间清单取运行态快照（带 `get()` 的 meta 兜底）。
///
/// 不直接用 `RuntimeRegistry::snapshot()`：它刻意不清理已删房间的残留记录，
/// 会把僵尸 id 一起推给前端（前端看到未知 id 每帧都会重拉 `/api/rooms`）。
/// 未过 `get()` 也没有 meta 兜底，离线房间的 host_name/room_name/cover 会被
/// 空值覆盖，列表退回 id 前 8 位。
fn rooms_snapshot(st: &AppState) -> std::collections::BTreeMap<String, crate::RoomRuntimeView> {
    let cfg = st.config.store().load_full();
    let mut out = std::collections::BTreeMap::new();
    for r in &cfg.rooms {
        let id = vigilrec_state::models::room_id_for(&r.url);
        out.insert(id.clone(), st.runtime.get(&id));
    }
    out
}

/// 拉取三路状态变化，追加成 SSE 帧；返回是否有帧产出。
///
/// - `rooms`：运行态注册表的变化不写 config（开录/停录/观众数变化），单独按
///   运行态指纹比对；
/// - `settings` / `platforms`：配置落盘后 `config.version()` 单调涨，一次变更
///   同时推两帧，前端按各自切片合并；
/// - `fs-change`：配置写入与文件监听共用的变更队列，逐条推一次。
fn poll_state_frames(
    st: &AppState,
    seen_config_version: &mut u64,
    seen_rooms: &mut String,
    seen_epoch: &mut u64,
    fs_cursor: &mut u64,
    out: &mut Vec<u8>,
) -> bool {
    let mut emitted = false;
    // 其它标签页清空了事件/通知：补发一份 snapshot，让所有连接一起落地。
    let epoch = st.bus.lock().epoch();
    if epoch != *seen_epoch {
        *seen_epoch = epoch;
        out.extend_from_slice(snapshot_sse(st).as_bytes());
        emitted = true;
    }
    let cfg_version = st.config.version();
    if cfg_version != *seen_config_version {
        *seen_config_version = cfg_version;
        out.extend_from_slice(settings_frame(st).as_bytes());
        out.extend_from_slice(platforms_frame(st).as_bytes());
        emitted = true;
    }
    let runtime = rooms_snapshot(st);
    let fingerprint = serde_json::to_string(&runtime).unwrap_or_default();
    if fingerprint != *seen_rooms {
        *seen_rooms = fingerprint;
        let rooms: Vec<(String, crate::RoomRuntimeView)> = runtime.into_iter().collect();
        out.extend_from_slice(rooms_frame(st.next_frame_version(), &rooms).as_bytes());
        emitted = true;
    }
    let changes = st.fs_changes_since(fs_cursor);
    if !changes.is_empty() {
        out.extend_from_slice(fs_change_frame(st, &changes).as_bytes());
        emitted = true;
    }
    emitted
}

/// SSE 订阅守卫：流被 drop（客户端断开）时自动退订 StateHub，避免死订阅泄漏。
struct SubGuard {
    hub: Arc<parking_lot::Mutex<vigilrec_capture::StateHub>>,
    sub: Option<vigilrec_capture::Subscription>,
}

impl SubGuard {
    fn drain(&self) -> Vec<(String, vigilrec_capture::RoomLiveState)> {
        match self.sub {
            Some(sub) => self.hub.lock().drain(sub),
            None => Vec::new(),
        }
    }
}

impl Drop for SubGuard {
    fn drop(&mut self) {
        if let Some(sub) = self.sub.take() {
            self.hub.lock().unsubscribe(sub);
        }
    }
}

/// 把当前全量快照编码成一帧 SSE `snapshot`。
fn snapshot_sse(st: &AppState) -> String {
    let frame = snapshot_frame(st);
    let data = serde_json::to_string(&frame).unwrap_or_else(|_| "{}".into());
    crate::events::format_sse(crate::events::SseEvent::Snapshot, None, &data)
}

/// 构造 SSE 字节流。
fn build_stream(
    st: Arc<AppState>,
    rooms: Option<Vec<String>>,
    last_id: Option<u64>,
) -> impl Stream<Item = Result<Bytes, Infallible>> {
    // 状态通道走 StateHub：每个 SSE 连接自己订阅，首帧是订阅时的权威快照。
    // 事件流水仍走 EventBus，两条通道互不顶替。
    let (subscription, first_live) = {
        let mut hub = st.state_hub.lock();
        match rooms.clone() {
            Some(list) => hub.subscribe_rooms(list),
            None => hub.subscribe_all(),
        }
    };
    let subscription = SubGuard {
        hub: st.state_hub.clone(),
        sub: Some(subscription),
    };

    // 首轮要发的帧：首连推快照，重连不推；房间状态首帧由 StateHub 提供。
    let mut initial: Vec<String> = Vec::new();
    if last_id.is_none() {
        initial.push(snapshot_sse(&st));
    }
    if !first_live.is_empty() {
        let version = st.next_frame_version();
        initial.push(crate::events::live_rooms_frame(version, &first_live));
    }

    // 重连时从 `last_id` 之后补发；首连则从当前水位开始（历史事件由前端另调
    // `/api/events/history`，首帧塞 1024 条在慢链路上会拖到超时）。
    let cursor = match last_id {
        Some(after) => after,
        None => st.bus.lock().last_seq(),
    };

    let heartbeat_ms = SSE_HEARTBEAT_SECS * 1000;
    let now0 = vigilrec_config::obs::now_wall_ms();
    // 自更新的进度**不首连补发**：进度帧是瞬时状态，新连接拿到一条五分钟前的
    // `downloading 40%` 会让前端显示一个永远不动的进度条。所以水位对齐到当前值。
    let update_seq0 = st.update.latest_seq();
    // 状态帧水位：首帧快照已带全量，之后只推真正变化的切片。
    let seen_config_version = st.config.version();
    let seen_rooms = serde_json::to_string(&rooms_snapshot(&st)).unwrap_or_default();
    let seen_epoch = st.bus.lock().epoch();
    let fs_cursor = st.fs_changes_cursor();

    futures::stream::unfold(
        (
            st,
            cursor,
            rooms,
            initial,
            now0,
            update_seq0,
            subscription,
            seen_config_version,
            seen_rooms,
            seen_epoch,
            fs_cursor,
        ),
        move |(
            st,
            mut cursor,
            rooms,
            initial,
            mut last_beat_ms,
            mut update_seq,
            sub,
            mut seen_config_version,
            mut seen_rooms,
            mut seen_epoch,
            mut fs_cursor,
        )| async move {
            let mut out: Vec<u8> = Vec::new();
            for frame in initial {
                out.extend_from_slice(frame.as_bytes());
                last_beat_ms = vigilrec_config::obs::now_wall_ms();
            }
            {
                let bus = st.bus.lock();
                for e in bus.since(cursor) {
                    cursor = e.seq;
                    if !room_matches(&rooms, &e) {
                        continue;
                    }
                    out.extend_from_slice(bus_frame(&e).as_bytes());
                }
            }
            let live = sub.drain();
            if !live.is_empty() {
                let version = st.next_frame_version();
                out.extend_from_slice(crate::events::live_rooms_frame(version, &live).as_bytes());
                last_beat_ms = vigilrec_config::obs::now_wall_ms();
            }
            if poll_state_frames(
                &st,
                &mut seen_config_version,
                &mut seen_rooms,
                &mut seen_epoch,
                &mut fs_cursor,
                &mut out,
            ) {
                last_beat_ms = vigilrec_config::obs::now_wall_ms();
            }
            // 自更新进度：单独一条通路（它不是「发生了一件事」，而是持续变化的状态）。
            if let Some((seq, p)) = st.update.take_after(update_seq) {
                update_seq = seq;
                out.extend_from_slice(
                    crate::events::format_sse(
                        crate::events::SseEvent::UpdateProgress,
                        None,
                        &serde_json::to_string(&p).unwrap_or_else(|_| "{}".into()),
                    )
                    .as_bytes(),
                );
            }
            if out.is_empty() {
                // 没有新事件：睡一个轮询周期再查一次。
                tokio::time::sleep(Duration::from_millis(SSE_POLL_MS)).await;
                {
                    // 必须在下一次 `poll_state_frames` 前释放总线锁：它内部会
                    // 读 `bus.epoch()` / 构造 snapshot，parking_lot 不可重入，
                    // 持有到后面会自锁死整条空闲 SSE 连接。
                    let bus = st.bus.lock();
                    for e in bus.since(cursor) {
                        cursor = e.seq;
                        if !room_matches(&rooms, &e) {
                            continue;
                        }
                        out.extend_from_slice(bus_frame(&e).as_bytes());
                    }
                }
                let live = sub.drain();
                if !live.is_empty() {
                    let version = st.next_frame_version();
                    out.extend_from_slice(
                        crate::events::live_rooms_frame(version, &live).as_bytes(),
                    );
                    last_beat_ms = vigilrec_config::obs::now_wall_ms();
                }
                if poll_state_frames(
                    &st,
                    &mut seen_config_version,
                    &mut seen_rooms,
                    &mut seen_epoch,
                    &mut fs_cursor,
                    &mut out,
                ) {
                    last_beat_ms = vigilrec_config::obs::now_wall_ms();
                }
            }
            if out.is_empty() {
                // 仍无事件：只在距上次心跳超过 `SSE_HEARTBEAT_SECS` 时才发。
                // 每轮都发（50ms 一次）等于把空闲连接变成每秒 20 帧的噪音。
                let now = vigilrec_config::obs::now_wall_ms();
                if now.saturating_sub(last_beat_ms) >= heartbeat_ms {
                    out.extend_from_slice(
                        heartbeat_frame(i64::try_from(now).unwrap_or(0)).as_bytes(),
                    );
                    last_beat_ms = now;
                }
            }
            Some((
                Ok(Bytes::from(out)),
                (
                    st,
                    cursor,
                    rooms,
                    Vec::new(),
                    last_beat_ms,
                    update_seq,
                    sub,
                    seen_config_version,
                    seen_rooms,
                    seen_epoch,
                    fs_cursor,
                ),
            ))
        },
    )
}

fn room_matches(rooms: &Option<Vec<String>>, e: &crate::events::BusEvent) -> bool {
    match rooms {
        None => true,
        Some(list) => match &e.room {
            // 系统级事件（无 room）对任何订阅都要推：否则只订阅单房间的客户端
            // 永远看不到「磁盘不足」「代理不通」这类全局告警。
            None => true,
            Some(r) => list.iter().any(|x| x == r),
        },
    }
}

// -------------------------------------------------------------- notifications

/// 通知查询参数。
#[derive(Debug, Deserialize)]
pub struct NotifyQuery {
    /// 分类过滤。
    category: Option<String>,
    /// 只看未读。
    unread: Option<bool>,
}

/// `GET /api/notifications`
pub async fn list_notifications(
    State(st): State<Arc<AppState>>,
    Query(q): Query<NotifyQuery>,
) -> Json<Value> {
    let category = q.category.as_deref().and_then(parse_category);
    let bus = st.bus.lock();
    let items = bus.list_notifications(category, q.unread.unwrap_or(false));
    Json(json!({
        "notifications": items,
        "unread": bus.unread(),
    }))
}

fn parse_category(raw: &str) -> Option<NotifyCategory> {
    NotifyCategory::all()
        .iter()
        .copied()
        .find(|c| c.as_str() == raw)
}

/// `POST /api/notifications/read`
#[derive(Debug, Deserialize)]
pub struct MarkReadBody {
    /// 指定通知 id；省略或空数组 = 全部已读。
    ids: Option<Vec<String>>,
}

pub async fn mark_notifications_read(
    State(st): State<Arc<AppState>>,
    Json(body): Json<MarkReadBody>,
) -> ApiResult<Json<Value>> {
    let mut bus = st.bus.lock();
    let marked = match body.ids {
        Some(ids) if !ids.is_empty() => ids.iter().filter(|id| bus.mark_read(id)).count(),
        _ => {
            bus.mark_all_read();
            0
        }
    };
    Ok(Json(json!({ "marked": marked, "unread": bus.unread() })))
}

/// `DELETE /api/notifications`
pub async fn clear_notifications(State(st): State<Arc<AppState>>) -> Json<Value> {
    let mut bus = st.bus.lock();
    bus.clear_notifications();
    Json(json!({ "ok": true, "unread": bus.unread() }))
}

/// `POST /api/events/clear`（对齐参考 `girlscam/handlers.rs clear_events`）
///
/// 清空内存事件流水（保留通知、seq 单调）。返回清空后的缓冲条数（必为 0）。
pub async fn clear_events(State(st): State<Arc<AppState>>) -> Json<Value> {
    let mut bus = st.bus.lock();
    bus.clear_events();
    Json(json!({ "ok": true, "cleared": bus.len() }))
}

/// 供测试：判定房间过滤。
pub fn event_matches_rooms(rooms: &[String], event: &crate::events::BusEvent) -> bool {
    let filter = if rooms.is_empty() {
        None
    } else {
        Some(rooms.to_vec())
    };
    room_matches(&filter, event)
}

/// 供测试：解析 `rooms` query。
pub fn rooms_from_query(raw: Option<&str>) -> Option<Vec<String>> {
    parse_rooms(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{BusEvent, EventLevel};

    fn ev(room: Option<&str>) -> BusEvent {
        let mut e = BusEvent::new(EventLevel::Info, NotifyCategory::Recording, "x", 1);
        e.room = room.map(str::to_string);
        e
    }

    #[test]
    fn room_filter_passes_everything_when_unset() {
        assert!(event_matches_rooms(&[], &ev(Some("a"))));
        assert!(event_matches_rooms(&[], &ev(None)));
    }

    #[test]
    fn room_filter_matches_subscribed_room() {
        assert!(event_matches_rooms(&["a".into()], &ev(Some("a"))));
        assert!(!event_matches_rooms(&["a".into()], &ev(Some("b"))));
    }

    #[test]
    fn room_filter_always_passes_global_events() {
        // 全局告警不能被单房间订阅过滤掉。
        assert!(event_matches_rooms(&["a".into()], &ev(None)));
    }

    #[test]
    fn rooms_query_splits_and_trims() {
        assert_eq!(
            rooms_from_query(Some(" a , b ,, ")),
            Some(vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(rooms_from_query(Some("")), None);
        assert_eq!(rooms_from_query(Some("  ")), None);
        assert_eq!(rooms_from_query(None), None);
    }

    #[test]
    fn category_parsing_is_exhaustive() {
        for c in NotifyCategory::all() {
            assert_eq!(parse_category(c.as_str()), Some(c));
        }
        assert_eq!(parse_category("nope"), None);
    }

    #[test]
    fn sse_poll_is_fast_enough_for_ui() {
        const { assert!(SSE_POLL_MS <= 100) };
    }

    #[test]
    fn heartbeat_interval_matches_doc() {
        assert_eq!(SSE_HEARTBEAT_SECS, 15);
    }
}
