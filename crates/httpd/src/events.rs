//! 事件总线 + SSE 协议 + 通知中心（`docs/2-分层设计/16-L7接入层.md` §12.8/§12.9、
//! `docs/1-架构/04-数据模型与API契约.md` §4，台账 L7-2/L7-7/L7-11）。
//!
//! # 三条独立的通道，别混
//!
//! | 通道 | 语义 | 丢了会怎样 |
//! |---|---|---|
//! | `snapshot` / `rooms` / `settings` / `platforms` | **状态**，有版本号，可整体重建 | 下次快照补回，无害 |
//! | `event` | **流水**，无版本号，只增 | 永久丢失，只能靠日志 |
//! | 通知（`NotificationStore`） | **流水 + 未读态**，服务端持久 | 用户漏看告警 |
//!
//! 混在一起的后果是：把通知塞进状态通道会让「版本号」语义崩掉（通知只增不减，
//! 版本号永远在涨，客户端每次都得重画）；把状态塞进流水通道则断线重连后无法补。
//!
//! # 版本号为什么必须是服务端单调递增的
//!
//! 客户端可能同时收到「自己请求的响应」与「推送的增量」，两者到达顺序不保证。
//! 用时间戳会有同毫秒并列、时钟回拨两类问题；用内容哈希则无法比较先后。
//! 只有服务端单调递增的 `u64` 能给出确定的偏序：`incoming.version <= local.version`
//! 一律丢弃。**服务端也必须在写状态时就地取号**（不是发的时候），否则两个并发
//! 修改会拿到同一个号，客户端丢掉后者，状态永远落后一版。

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;

use serde_json::json;

use crate::event_store::EventStore;

/// SSE 事件类型（`04§4` 的 `event:` 字段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SseEvent {
    /// 首帧全量。
    Snapshot,
    /// 房间增量。
    Rooms,
    /// 平台矩阵变更。
    Platforms,
    /// 设置变更。
    Settings,
    /// 事件流水。
    Event,
    /// 自更新/下载进度。
    UpdateProgress,
    /// 文件监听变更。
    FsChange,
    /// 心跳。
    Heartbeat,
}

impl SseEvent {
    /// `event:` 字段值。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Rooms => "rooms",
            Self::Platforms => "platforms",
            Self::Settings => "settings",
            Self::Event => "event",
            Self::UpdateProgress => "update-progress",
            Self::FsChange => "fs-change",
            Self::Heartbeat => "heartbeat",
        }
    }

    /// 是否带版本号（参与「防旧覆盖」比较）。
    pub fn is_versioned(self) -> bool {
        matches!(
            self,
            Self::Snapshot | Self::Rooms | Self::Platforms | Self::Settings
        )
    }

    /// 全部变体。
    pub fn all() -> [Self; 8] {
        [
            Self::Snapshot,
            Self::Rooms,
            Self::Platforms,
            Self::Settings,
            Self::Event,
            Self::UpdateProgress,
            Self::FsChange,
            Self::Heartbeat,
        ]
    }
}

/// 事件级别。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum EventLevel {
    /// 调试。
    Debug,
    /// 信息。
    Info,
    /// 警告。
    Warn,
    /// 错误。
    Error,
}

impl EventLevel {
    /// 字符串形式。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    /// 是否值得弹通知（`Debug` 不弹）。
    pub fn is_notifiable(self) -> bool {
        !matches!(self, Self::Debug)
    }
}

/// 通知分类（前端按它做过滤 tab）。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum NotifyCategory {
    /// 录制相关。
    Recording,
    /// 后处理相关。
    PostProcess,
    /// 磁盘/资源。
    Storage,
    /// 网络/代理。
    Network,
    /// 平台/凭据。
    Platform,
    /// 系统/更新。
    System,
}

impl NotifyCategory {
    /// 字符串形式。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::PostProcess => "post",
            Self::Storage => "storage",
            Self::Network => "network",
            Self::Platform => "platform",
            Self::System => "system",
        }
    }

    /// 全部变体。
    pub fn all() -> [Self; 6] {
        [
            Self::Recording,
            Self::PostProcess,
            Self::Storage,
            Self::Network,
            Self::Platform,
            Self::System,
        ]
    }
}

/// 一条事件流水。
///
/// 序列化给前端时字段名保持 snake_case（与 `04§4` 的 `event` data 一致）；
/// `seq` 与 `at_ms` 都带出去——前端按 `seq` 去重、按 `at_ms` 排序，缺一个就会
/// 出现「同一事件重复出现」或「顺序乱跳」。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BusEvent {
    /// 全局递增序号（服务端分配）。
    pub seq: u64,
    /// 时刻（墙钟毫秒）。
    pub at_ms: i64,
    /// 级别。
    pub level: EventLevel,
    /// 分类。
    pub category: NotifyCategory,
    /// i18n key（**不存成品文案**：后端不知道前端语言）。
    pub message_key: String,
    /// 插值参数。
    pub detail: BTreeMap<String, String>,
    /// 关联房间。
    pub room: Option<String>,
    /// 关联会话。
    pub session: Option<u64>,
}

impl BusEvent {
    /// 新建（`seq` 由总线分配，这里先置 0）。
    pub fn new(level: EventLevel, category: NotifyCategory, message_key: &str, at_ms: i64) -> Self {
        Self {
            seq: 0,
            at_ms,
            level,
            category,
            message_key: message_key.to_string(),
            detail: BTreeMap::new(),
            room: None,
            session: None,
        }
    }

    /// 带房间。
    pub fn with_room(mut self, room: &str) -> Self {
        self.room = Some(room.to_string());
        self
    }

    /// 带会话。
    pub fn with_session(mut self, session: u64) -> Self {
        self.session = Some(session);
        self
    }

    /// 带一个插值参数。
    pub fn with_detail(mut self, key: &str, value: &str) -> Self {
        self.detail.insert(key.to_string(), value.to_string());
        self
    }
}

/// 通知（带未读态与去重键）。
///
/// 需要 `Deserialize`：`data/notifications.json` 重启后要原样读回（含已读态）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Notification {
    /// 稳定 id（`seq` 的十进制串）。
    pub id: String,
    /// 底层事件。
    pub event: BusEvent,
    /// 是否已读。
    pub read: bool,
    /// 是否静默（只存不弹）。
    ///
    /// 「只存不弹」是必要的：批量探测里 200 个房间全部离线不该弹 200 条 toast，
    /// 但用户事后翻通知中心时要能看见它们。
    pub silent: bool,
    /// 去重键：同键同 `dedupe_window_ms` 内只留一条。
    pub dedupe_key: Option<String>,
}

/// 事件缓冲容量（契约 §4：`EventBus` buffer = 1024）。
///
/// 不是无限缓冲：事件生产者是录制线程，消费者可能一个都没连。容量用完丢最旧
/// 并计 `backlog`——阻塞生产者等于让录制卡在没人看的日志上。
pub const EVENT_BUFFER_CAP: usize = 1024;

/// 通知去重窗口（毫秒）。
pub const NOTIFY_DEDUPE_WINDOW_MS: i64 = 60_000;

/// 通知保留上限。
pub const NOTIFY_KEEP: usize = 500;

/// 事件总线（`16§12.8` 的 EventBus）。
///
/// 溢出策略是**丢最旧并计数**而不是阻塞：生产者是录制/后处理线程，阻塞它们
/// 等于让录制卡在一条没人看的日志上。`backlog` 计数器让监控能发现「一直在丢」。
#[derive(Debug)]
pub struct EventBus {
    next_seq: u64,
    buffer: VecDeque<BusEvent>,
    capacity: usize,
    backlog: u64,
    notifications: VecDeque<Notification>,
    unread: usize,
    next_notify_id: u64,
    /// 清空操作的代数：`clear_events` / `clear_notifications` 自增，SSE 据此
    /// 给其它标签页补发一份 snapshot（否则它们还显示已经清掉的列表）。
    epoch: u64,
    /// 落盘句柄；`None` = 纯内存（测试与未显式挂载的实例）。
    store: Option<EventStore>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(1024)
    }
}

impl EventBus {
    /// 新建；容量为 0 时回落 1024（0 会让所有事件立刻被丢）。
    pub fn new(capacity: usize) -> Self {
        Self {
            next_seq: 1,
            buffer: VecDeque::new(),
            capacity: if capacity == 0 { 1024 } else { capacity },
            backlog: 0,
            notifications: VecDeque::new(),
            unread: 0,
            next_notify_id: 1,
            epoch: 0,
            store: None,
        }
    }

    /// 挂载落盘：载回历史事件与通知（含已读态），并把「挂载前本次启动已产生
    /// 的事件」接到历史之后（保持 `seq` 全局单调）。
    ///
    /// 失败只降级为纯内存，不影响服务启动——日志能力比启动可靠性次要。
    pub fn attach_persistence(&mut self, dir: &Path) {
        let mut store = match EventStore::open(dir) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("事件落盘初始化失败（降级为纯内存）：{e}");
                return;
            }
        };
        let mut history = store.load_events(self.capacity);
        let pending: Vec<BusEvent> = self.buffer.drain(..).collect();
        let mut remap = std::collections::HashMap::new();
        if history.is_empty() {
            // 首次启动：本次缓冲就是全部历史，`seq` 已按 1..N 分配，原样追加
            for ev in pending {
                if history.len() >= self.capacity {
                    history.pop_front();
                }
                history.push_back(ev);
                let last = history.back().expect("刚 push 过");
                if let Err(e) = store.append_event(last, &history) {
                    tracing::warn!("事件落盘失败（内存继续）：{e}");
                }
            }
        } else {
            let base = history
                .back()
                .map(|e| e.seq)
                .unwrap_or(0)
                .max(self.next_seq.saturating_sub(1));
            let mut next = base.saturating_add(1);
            for mut ev in pending {
                remap.insert(ev.seq, next);
                ev.seq = next;
                next = next.saturating_add(1);
                if history.len() >= self.capacity {
                    history.pop_front();
                }
                history.push_back(ev);
                let last = history.back().expect("刚 push 过");
                if let Err(e) = store.append_event(last, &history) {
                    tracing::warn!("事件落盘失败（内存继续）：{e}");
                }
            }
            self.next_seq = next;
        }

        let mut notifications = store.load_notifications();
        let pending_notifications: Vec<Notification> = self.notifications.drain(..).collect();
        if notifications.is_empty() {
            notifications = pending_notifications.into_iter().collect();
        } else {
            let mut next_id = notifications
                .iter()
                .filter_map(|n| n.id.parse::<u64>().ok())
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            for mut n in pending_notifications {
                if let Some(seq) = remap.get(&n.event.seq) {
                    n.event.seq = *seq;
                }
                n.id = next_id.to_string();
                next_id = next_id.saturating_add(1);
                notifications.push_back(n);
            }
        }
        while notifications.len() > NOTIFY_KEEP {
            notifications.pop_front();
        }
        self.unread = notifications
            .iter()
            .filter(|n| !n.read && !n.silent)
            .count();
        self.next_notify_id = notifications
            .iter()
            .filter_map(|n| n.id.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        self.buffer = history;
        self.notifications = notifications;
        self.store = Some(store);
        self.persist_notifications();
    }

    /// 追加一条事件到落盘文件（内存已更新；失败不阻断）。
    fn persist_last_event(&mut self) {
        let Some(store) = self.store.as_mut() else {
            return;
        };
        let Some(last) = self.buffer.back() else {
            return;
        };
        if let Err(e) = store.append_event(last, &self.buffer) {
            tracing::warn!("事件落盘失败（内存继续）：{e}");
        }
    }

    /// 整体重写通知落盘（≤ `NOTIFY_KEEP` 条，成本低）。
    fn persist_notifications(&self) {
        let Some(store) = self.store.as_ref() else {
            return;
        };
        if let Err(e) = store.save_notifications(&self.notifications) {
            tracing::warn!("通知落盘失败（内存继续）：{e}");
        }
    }

    /// 已分配的最后一个序号。
    pub fn last_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    /// 因溢出被丢弃的事件数。
    pub fn backlog(&self) -> u64 {
        self.backlog
    }

    /// 当前缓冲条数。
    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// 发布一条事件，返回分配到的 `seq`。
    pub fn publish(&mut self, mut event: BusEvent) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        event.seq = seq;
        if self.buffer.len() >= self.capacity {
            self.buffer.pop_front();
            self.backlog = self.backlog.saturating_add(1);
        }
        self.buffer.push_back(event);
        self.persist_last_event();
        seq
    }

    /// 取 `after` 之后的事件（SSE 断线补发）。
    ///
    /// `after == 0` 表示「我要全部缓冲」。补发能力有上限（只有 `capacity` 条），
    /// 所以断线太久的客户端拿不全——这正是首帧 `snapshot` 存在的理由。
    pub fn since(&self, after: u64) -> Vec<BusEvent> {
        self.buffer
            .iter()
            .filter(|e| e.seq > after)
            .cloned()
            .collect()
    }

    /// 最近 N 条（按时间正序）。
    pub fn recent(&self, limit: usize) -> Vec<BusEvent> {
        let skip = self.buffer.len().saturating_sub(limit);
        self.buffer.iter().skip(skip).cloned().collect()
    }

    /// 发布事件并同时落一条通知。
    ///
    /// 返回 `(seq, notification_id)`。`Debug` 级事件**不落通知**（用户不需要
    /// 「缓存命中」这类噪音占据未读红点）。
    /// 窗口内同键：更新时间与计数参数，不新增一条。
    ///
    /// **窗口是滑动的**（以最后一次出现为准）。固定窗口的话，一条每 30 秒重复
    /// 的「代理不通」会每分钟新建一条，用户看到的红点数字一直涨却全是同一件事；
    /// 滑动合并让它始终是一条、带递增的 `repeat` 计数。
    pub fn publish_notifiable(
        &mut self,
        event: BusEvent,
        silent: bool,
        dedupe_key: Option<&str>,
        now_ms: i64,
    ) -> (u64, Option<String>) {
        let level = event.level;
        let seq = self.publish(event.clone());
        if !level.is_notifiable() {
            return (seq, None);
        }
        if let Some(key) = dedupe_key {
            if let Some(existing) = self.notifications.iter_mut().find(|n| {
                n.dedupe_key.as_deref() == Some(key)
                    && now_ms.saturating_sub(n.event.at_ms) <= NOTIFY_DEDUPE_WINDOW_MS
            }) {
                // 窗口内同键：更新时间与计数参数，不新增一条
                existing.event.at_ms = now_ms;
                existing.event.detail.insert(
                    "repeat".to_string(),
                    (existing
                        .event
                        .detail
                        .get("repeat")
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(1)
                        + 1)
                    .to_string(),
                );
                let id = existing.id.clone();
                self.persist_notifications();
                return (seq, Some(id));
            }
        }
        let id = self.next_notify_id.to_string();
        self.next_notify_id = self.next_notify_id.saturating_add(1);
        let mut event = event;
        event.seq = seq;
        if !silent {
            self.unread = self.unread.saturating_add(1);
        }
        self.notifications.push_back(Notification {
            id: id.clone(),
            event,
            read: false,
            silent,
            dedupe_key: dedupe_key.map(|s| s.to_string()),
        });
        while self.notifications.len() > NOTIFY_KEEP {
            let dropped = self.notifications.pop_front();
            if let Some(n) = dropped {
                if !n.read && !n.silent {
                    self.unread = self.unread.saturating_sub(1);
                }
            }
        }
        self.persist_notifications();
        (seq, Some(id))
    }

    /// 未读数。
    pub fn unread(&self) -> usize {
        self.unread
    }

    /// 通知总数。
    pub fn notification_count(&self) -> usize {
        self.notifications.len()
    }

    /// 列通知（可按分类/未读过滤，按时间**倒序**——最新的在最上面）。
    pub fn list_notifications(
        &self,
        category: Option<NotifyCategory>,
        unread_only: bool,
    ) -> Vec<&Notification> {
        let mut out: Vec<&Notification> = self
            .notifications
            .iter()
            .filter(|n| category.is_none_or(|c| n.event.category == c))
            .filter(|n| !unread_only || !n.read)
            .collect();
        out.reverse();
        out
    }

    /// 标记已读，返回是否发生了变化。
    pub fn mark_read(&mut self, id: &str) -> bool {
        let Some(n) = self.notifications.iter_mut().find(|n| n.id == id) else {
            return false;
        };
        if n.read {
            return false;
        }
        n.read = true;
        if !n.silent {
            self.unread = self.unread.saturating_sub(1);
        }
        self.persist_notifications();
        true
    }

    /// 全部标记已读，返回标记数。
    pub fn mark_all_read(&mut self) -> usize {
        let mut n = 0;
        for item in &mut self.notifications {
            if !item.read {
                item.read = true;
                n += 1;
            }
        }
        self.unread = 0;
        if n > 0 {
            self.persist_notifications();
        }
        n
    }

    /// 清空通知（保留事件流水）。
    pub fn clear_notifications(&mut self) {
        self.notifications.clear();
        self.unread = 0;
        self.epoch = self.epoch.wrapping_add(1);
        self.persist_notifications();
    }

    /// 清空事件流水（保留通知、seq 单调、backlog 统计）。
    ///
    /// 对齐参考 `girlscam/crates/httpd/src/handlers.rs clear_events`（`POST /events/clear`）：
    /// 清完后 `next_seq` 不回退，已连的 SSE 客户端凭 `Last-Event-ID` 发现缺口走首帧重同步。
    pub fn clear_events(&mut self) {
        self.buffer.clear();
        self.epoch = self.epoch.wrapping_add(1);
        if let Some(store) = self.store.as_mut() {
            if let Err(e) = store.truncate_events() {
                tracing::warn!("清空事件落盘失败（内存已清）：{e}");
            }
        }
    }

    /// 清空/通知变更代数（SSE 广播 snapshot 用）。
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

/// 带版本号的状态帧（`rooms` / `settings` / `platforms` 共用一个包装）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct VersionedFrame<T> {
    /// 版本号（服务端单调递增）。
    pub version: u64,
    /// 载荷。
    pub payload: T,
}

/// 版本守卫：分配版本号 + 只放行更新的版本。
///
/// # 两个计数器，别合成一个
///
/// `next` 是分配器（写操作**开始**时取号），`applied` 是水位线（写操作**结束**
/// 并落盘后推进）。合成一个的后果：`bump()` 直接把水位线推到新号，于是这次
/// 写自己回来时 `accept()` 判「不比自己新」而被丢弃——刚写的值永远落不了地。
///
/// # 为什么服务端也要守
///
/// 前端守一次是为了不重画，服务端守一次是为了**不把旧值写回**。典型场景：
/// 两个并发请求 A（先取号）与 B（后取号），A 因为要读磁盘而晚完成，若无守卫
/// 会把 B 的结果覆盖成 A 的旧值。版本号在取号那一刻绑定到写操作，后完成者
/// 带着更小的号回来时直接被丢。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VersionGuard {
    applied: u64,
    next: u64,
}

impl VersionGuard {
    /// 新建（从 0 开始，首次 `bump` 得 1）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 已落盘的最高版本。
    pub fn current(&self) -> u64 {
        self.applied
    }

    /// 已分配出去的最高版本。
    pub fn allocated(&self) -> u64 {
        self.next
    }

    /// 取下一个版本号（写操作开始时调用），**不推进水位线**。
    pub fn bump(&mut self) -> u64 {
        self.next = self.next.saturating_add(1);
        self.next
    }

    /// 某版本是否可被采纳（严格大于水位线）。
    pub fn accepts(&self, incoming: u64) -> bool {
        incoming > self.applied
    }

    /// 采纳：只有更新才推进水位线，返回是否采纳。
    pub fn accept(&mut self, incoming: u64) -> bool {
        if incoming <= self.applied {
            return false;
        }
        self.applied = incoming;
        true
    }

    /// 客户端侧判断：收到的帧该不该应用。
    pub fn should_apply(&self, incoming: u64) -> bool {
        incoming > self.applied
    }
}

/// 拼一帧 SSE 文本。
///
/// `id:` 行用于断线续传（浏览器会把最后的 id 放进 `Last-Event-ID` 头），
/// 只有带 `seq` 的帧才写它——给 `snapshot` 写一个假 id 会让重连时请求一个
/// 不存在的续传点。
pub fn format_sse(event: SseEvent, id: Option<u64>, data: &str) -> String {
    let mut out = String::with_capacity(data.len() + 64);
    if let Some(id) = id {
        out.push_str("id: ");
        out.push_str(&id.to_string());
        out.push('\n');
    }
    out.push_str("event: ");
    out.push_str(event.as_str());
    out.push('\n');
    // data 里的换行必须逐行加 `data:` 前缀，否则 SSE 解析器把后续行当新字段
    for line in data.split('\n') {
        out.push_str("data: ");
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
    out
}

/// 解析 `Last-Event-ID` 头。
pub fn parse_last_event_id(raw: Option<&str>) -> Option<u64> {
    raw?.trim().parse::<u64>().ok()
}

/// 把 StateHub 的房间实时状态帧转成 SSE `rooms` 增量帧。
///
/// 这是状态通道与流水通道的桥：订阅通过 `StateHub::subscribe_all`，帧文本仍由
/// [`format_sse`] 统一生成，前端按 `version` 丢弃旧帧。
pub fn live_rooms_frame(
    version: u64,
    rooms: &[(String, vigilrec_capture::RoomLiveState)],
) -> String {
    let data = json!({
        "version": version,
        "rooms": rooms.iter().map(|(id, s)| json!({
            "id": id,
            "online": s.online,
            "viewers": s.viewers,
            "at_ms": s.at_ms,
            "generation": s.generation,
        })).collect::<Vec<_>>(),
    });
    format_sse(SseEvent::Rooms, None, &data.to_string())
}

/// 心跳间隔（秒）。
///
/// 15 秒而不是 30 秒：中间的代理（nginx/Cloudflare）默认 60 秒空闲超时，
/// 30 秒留的余量太小，一次 GC 停顿就会断连。
pub const SSE_HEARTBEAT_SECS: u64 = 15;

/// 重连退避（秒，客户端侧规则，后端只在文档里体现）。
pub const SSE_RETRY_BASE_SECS: u64 = 3;

/// 重连退避上限（秒）。
pub const SSE_RETRY_MAX_SECS: u64 = 60;

/// 第 `attempt` 次重连应等待的秒数（指数退避，3s 起，60s 封顶）。
pub fn reconnect_delay_secs(attempt: u32) -> u64 {
    let shift = attempt.min(5);
    (SSE_RETRY_BASE_SECS << shift).min(SSE_RETRY_MAX_SECS)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn ev(level: EventLevel, cat: NotifyCategory) -> BusEvent {
        BusEvent::new(level, cat, "test.key", 1_000)
    }

    #[test]
    fn event_names_match_contract() {
        let names: Vec<&str> = SseEvent::all().iter().map(|e| e.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "snapshot",
                "rooms",
                "platforms",
                "settings",
                "event",
                "update-progress",
                "fs-change",
                "heartbeat",
            ]
        );
        assert!(SseEvent::Snapshot.is_versioned());
        assert!(SseEvent::Rooms.is_versioned());
        assert!(!SseEvent::Event.is_versioned());
        assert!(!SseEvent::Heartbeat.is_versioned());
        assert!(!SseEvent::FsChange.is_versioned());
    }

    #[test]
    fn bus_assigns_monotonic_seq() {
        let mut bus = EventBus::new(16);
        assert_eq!(bus.publish(ev(EventLevel::Info, NotifyCategory::System)), 1);
        assert_eq!(bus.publish(ev(EventLevel::Info, NotifyCategory::System)), 2);
        assert_eq!(bus.last_seq(), 2);
    }

    #[test]
    fn bus_overflow_drops_oldest_and_counts() {
        let mut bus = EventBus::new(2);
        for _ in 0..5 {
            bus.publish(ev(EventLevel::Info, NotifyCategory::System));
        }
        assert_eq!(bus.len(), 2);
        assert_eq!(bus.backlog(), 3);
        let all = bus.since(0);
        assert_eq!(all.len(), 2);
        // 留下的是最新的两条（seq 4、5）
        assert_eq!(all[0].seq, 4);
        assert_eq!(all[1].seq, 5);
    }

    #[test]
    fn bus_since_supports_resume() {
        let mut bus = EventBus::new(16);
        for _ in 0..5 {
            bus.publish(ev(EventLevel::Info, NotifyCategory::System));
        }
        let resumed = bus.since(3);
        assert_eq!(resumed.len(), 2);
        assert_eq!(resumed[0].seq, 4);
        assert!(bus.since(5).is_empty());
    }

    #[test]
    fn bus_recent_keeps_order() {
        let mut bus = EventBus::new(16);
        for i in 0..5 {
            let mut e = ev(EventLevel::Info, NotifyCategory::System);
            e.at_ms = 1_000 + i;
            bus.publish(e);
        }
        let r = bus.recent(3);
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].at_ms, 1_002);
        assert_eq!(r[2].at_ms, 1_004);
    }

    #[test]
    fn debug_events_do_not_create_notifications() {
        let mut bus = EventBus::new(16);
        let (_, id) = bus.publish_notifiable(
            ev(EventLevel::Debug, NotifyCategory::System),
            false,
            None,
            1_000,
        );
        assert!(id.is_none());
        assert_eq!(bus.notification_count(), 0);
        assert_eq!(bus.unread(), 0);
    }

    #[test]
    fn silent_notification_does_not_increment_unread() {
        let mut bus = EventBus::new(16);
        let (_, id) = bus.publish_notifiable(
            ev(EventLevel::Info, NotifyCategory::Recording),
            true,
            None,
            1_000,
        );
        assert!(id.is_some());
        assert_eq!(bus.notification_count(), 1);
        assert_eq!(bus.unread(), 0, "静默通知不该点亮红点");
    }

    #[test]
    fn dedupe_window_merges_repeats() {
        let mut bus = EventBus::new(16);
        let (_, id1) = bus.publish_notifiable(
            ev(EventLevel::Warn, NotifyCategory::Network),
            false,
            Some("proxy-down"),
            1_000,
        );
        let (_, id2) = bus.publish_notifiable(
            ev(EventLevel::Warn, NotifyCategory::Network),
            false,
            Some("proxy-down"),
            2_000,
        );
        assert_eq!(id1, id2);
        assert_eq!(bus.notification_count(), 1);
        let list = bus.list_notifications(None, false);
        assert_eq!(list[0].event.detail["repeat"], "2");
        assert_eq!(list[0].event.at_ms, 2_000, "窗口以最后一次出现为准");
        // 窗口外不再合并（基准是最后一次出现 2000，不是首次 1000）
        let (_, id3) = bus.publish_notifiable(
            ev(EventLevel::Warn, NotifyCategory::Network),
            false,
            Some("proxy-down"),
            2_000 + NOTIFY_DEDUPE_WINDOW_MS + 1,
        );
        assert_ne!(id1, id3);
        assert_eq!(bus.notification_count(), 2);
    }

    #[test]
    fn unread_tracks_mark_read() {
        let mut bus = EventBus::new(16);
        for _ in 0..3 {
            bus.publish_notifiable(
                ev(EventLevel::Info, NotifyCategory::System),
                false,
                None,
                1_000,
            );
        }
        assert_eq!(bus.unread(), 3);
        let id = bus.list_notifications(None, true)[0].id.clone();
        assert!(bus.mark_read(&id));
        assert_eq!(bus.unread(), 2);
        // 重复标记不再减
        assert!(!bus.mark_read(&id));
        assert_eq!(bus.unread(), 2);
        assert_eq!(bus.mark_all_read(), 2);
        assert_eq!(bus.unread(), 0);
    }

    #[test]
    fn notification_filtering_and_order() {
        let mut bus = EventBus::new(16);
        bus.publish_notifiable(
            BusEvent::new(EventLevel::Info, NotifyCategory::Recording, "a", 1_000),
            false,
            None,
            1_000,
        );
        bus.publish_notifiable(
            BusEvent::new(EventLevel::Error, NotifyCategory::Storage, "b", 2_000),
            false,
            None,
            2_000,
        );
        let all = bus.list_notifications(None, false);
        assert_eq!(all.len(), 2);
        // 倒序：最新的在前
        assert_eq!(all[0].event.message_key, "b");
        let storage = bus.list_notifications(Some(NotifyCategory::Storage), false);
        assert_eq!(storage.len(), 1);
        assert_eq!(storage[0].event.message_key, "b");
    }

    #[test]
    fn notification_trim_keeps_newest_and_fixes_unread() {
        let mut bus = EventBus::new(16);
        for _ in 0..(NOTIFY_KEEP + 5) {
            bus.publish_notifiable(
                ev(EventLevel::Info, NotifyCategory::System),
                false,
                None,
                1_000,
            );
        }
        assert_eq!(bus.notification_count(), NOTIFY_KEEP);
        assert_eq!(bus.unread(), NOTIFY_KEEP, "被裁掉的未读要从计数里扣掉");
    }

    #[test]
    fn persistence_restores_events_and_read_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut bus = EventBus::new(16);
        bus.attach_persistence(dir.path());
        bus.publish_notifiable(
            BusEvent::new(
                EventLevel::Warn,
                NotifyCategory::Network,
                "notify.proxy_degraded",
                1_000,
            )
            .with_detail("k", "v"),
            false,
            None,
            1_000,
        );
        bus.publish(BusEvent::new(
            EventLevel::Info,
            NotifyCategory::System,
            "system.started",
            2_000,
        ));
        let id = bus.list_notifications(None, true)[0].id.clone();
        assert!(bus.mark_read(&id));
        assert_eq!(bus.unread(), 0);

        // 新实例载回同一目录：事件、通知、已读态都在，`seq` 继续递增
        let mut restored = EventBus::new(16);
        restored.attach_persistence(dir.path());
        assert_eq!(restored.len(), 2);
        assert_eq!(restored.recent(2)[0].message_key, "notify.proxy_degraded");
        assert_eq!(restored.notification_count(), 1);
        assert!(
            restored.list_notifications(None, true).is_empty(),
            "已读态必须落盘"
        );
        assert_eq!(restored.unread(), 0);
        let next = restored.publish(ev(EventLevel::Info, NotifyCategory::System));
        assert_eq!(next, 3, "重启后 seq 必须从历史最大值继续");
    }

    #[test]
    fn pending_event_is_appended_after_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = EventBus::new(16);
        first.attach_persistence(dir.path());
        first.publish(ev(EventLevel::Info, NotifyCategory::System));
        first.publish(ev(EventLevel::Info, NotifyCategory::System));

        // 模拟：新实例先发了 `system.started`，之后才挂载落盘
        let mut boot = EventBus::new(16);
        boot.publish(BusEvent::new(
            EventLevel::Info,
            NotifyCategory::System,
            "system.started",
            3_000,
        ));
        boot.attach_persistence(dir.path());
        assert_eq!(boot.len(), 3);
        let all = boot.since(0);
        assert_eq!(all.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(
            all[2].message_key, "system.started",
            "启动事件必须接在历史之后"
        );
    }

    #[test]
    fn clear_events_truncates_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut bus = EventBus::new(16);
        bus.attach_persistence(dir.path());
        bus.publish(ev(EventLevel::Info, NotifyCategory::System));
        bus.clear_events();
        let mut restored = EventBus::new(16);
        restored.attach_persistence(dir.path());
        assert!(restored.is_empty(), "清空后重启不该看到旧事件");
    }

    #[test]
    fn version_guard_only_advances() {
        let mut g = VersionGuard::new();
        assert_eq!(g.bump(), 1);
        assert_eq!(g.bump(), 2);
        // 取号不推进水位线
        assert_eq!(g.current(), 0);
        assert_eq!(g.allocated(), 2);
        assert!(g.accept(2), "刚取的号必须能被自己采纳");
        assert!(!g.accept(2), "同一版本不重复采纳");
        assert!(!g.accept(1), "更旧的版本不采纳");
        assert!(g.accept(5));
        assert_eq!(g.current(), 5);
        assert!(!g.should_apply(5));
        assert!(g.should_apply(6));
        // 外部注入的高版本号也要能被继续分配
        assert_eq!(g.bump(), 3);
        assert!(!g.accept(3), "低于水位线的号不能再落地");
    }

    #[test]
    fn version_guard_rejects_stale_write_back() {
        // A 先取号（1）但后完成，B 后取号（2）先完成
        let mut g = VersionGuard::new();
        let a = g.bump();
        let b = g.bump();
        assert!(g.accept(b));
        assert!(!g.accept(a), "晚到的旧写必须被丢弃");
        assert_eq!(g.current(), b);
    }

    #[test]
    fn sse_format_includes_event_and_id() {
        let text = format_sse(SseEvent::Rooms, Some(42), r#"{"items":[]}"#);
        assert!(text.starts_with("id: 42\n"));
        assert!(text.contains("event: rooms\n"));
        assert!(text.contains("data: {\"items\":[]}\n"));
        assert!(text.ends_with("\n\n"), "帧必须以空行结束");
    }

    #[test]
    fn sse_format_prefixes_every_data_line() {
        let text = format_sse(SseEvent::Snapshot, None, "line1\nline2");
        assert!(text.contains("data: line1\n"));
        assert!(text.contains("data: line2\n"));
        assert!(!text.starts_with("id:"), "无 seq 时不写 id 行");
    }

    #[test]
    fn live_rooms_frame_carries_generation_and_viewers() {
        let st = vigilrec_capture::RoomLiveState::new(true, 1_234, 7).with_viewers(19);
        let frame = live_rooms_frame(9, &[("r1".to_string(), st)]);
        assert!(frame.starts_with("event: rooms\n"));
        assert!(frame.contains("\"version\":9"));
        assert!(frame.contains("\"generation\":7"));
        assert!(frame.contains("\"viewers\":19"));
        assert!(frame.ends_with("\n\n"));
    }

    #[test]
    fn last_event_id_parsing() {
        assert_eq!(parse_last_event_id(Some("42")), Some(42));
        assert_eq!(parse_last_event_id(Some(" 42 ")), Some(42));
        assert_eq!(parse_last_event_id(Some("abc")), None);
        assert_eq!(parse_last_event_id(Some("")), None);
        assert_eq!(parse_last_event_id(None), None);
    }

    #[test]
    fn reconnect_backoff_is_exponential_and_capped() {
        assert_eq!(reconnect_delay_secs(0), 3);
        assert_eq!(reconnect_delay_secs(1), 6);
        assert_eq!(reconnect_delay_secs(2), 12);
        assert_eq!(reconnect_delay_secs(3), 24);
        assert_eq!(reconnect_delay_secs(4), 48);
        assert_eq!(reconnect_delay_secs(5), 60);
        assert_eq!(reconnect_delay_secs(99), 60);
    }

    #[test]
    fn event_builder_chains() {
        let e = BusEvent::new(
            EventLevel::Warn,
            NotifyCategory::Platform,
            "platform.offline",
            1,
        )
        .with_room("r1")
        .with_session(9)
        .with_detail("platform", "twitch");
        assert_eq!(e.room.as_deref(), Some("r1"));
        assert_eq!(e.session, Some(9));
        assert_eq!(e.detail["platform"], "twitch");
    }

    #[test]
    fn clear_notifications_keeps_events() {
        let mut bus = EventBus::new(16);
        bus.publish_notifiable(
            ev(EventLevel::Info, NotifyCategory::System),
            false,
            None,
            1_000,
        );
        bus.clear_notifications();
        assert_eq!(bus.notification_count(), 0);
        assert_eq!(bus.unread(), 0);
        assert_eq!(bus.len(), 1, "事件流水不受影响");
    }

    #[test]
    fn clear_events_keeps_notifications_and_seq_monotonic() {
        let mut bus = EventBus::new(16);
        let s0 = bus.publish(ev(EventLevel::Info, NotifyCategory::System));
        bus.publish_notifiable(
            ev(EventLevel::Warn, NotifyCategory::Storage),
            false,
            None,
            1_000,
        );
        assert_eq!(bus.len(), 2);
        let before = bus.notification_count();
        bus.clear_events();
        assert_eq!(bus.len(), 0, "事件流水清空");
        assert_eq!(bus.notification_count(), before, "通知不受影响");
        assert!(bus.last_seq() > s0, "seq 不回退");
        let s2 = bus.publish(ev(EventLevel::Info, NotifyCategory::System));
        assert!(s2 > s0, "清空后 seq 仍单调递增");
    }

    #[test]
    fn zero_capacity_falls_back() {
        let bus = EventBus::new(0);
        assert_eq!(bus.capacity, 1024);
    }

    #[test]
    fn constants_match_contract() {
        const {
            assert!(SSE_HEARTBEAT_SECS == 15);
            assert!(SSE_RETRY_BASE_SECS == 3);
            assert!(SSE_RETRY_MAX_SECS == 60);
            assert!(NOTIFY_KEEP == 500);
            assert!(NOTIFY_DEDUPE_WINDOW_MS == 60_000);
        }
    }
}
