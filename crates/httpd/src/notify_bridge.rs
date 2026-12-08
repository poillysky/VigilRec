//! 通知桥（`18§7` / N-8）：把 `vigilrec_notify` 的事件接进应用内通知中心。
//!
//! ## 为什么桥在本 crate 而不是 `notify`
//!
//! 依赖方向是 `httpd → notify`（接入层消费通知层）。反过来会让 `notify`
//! 拖进 axum、tower-http、rust-embed 一整套，而命令行前端与 ZMQ 前端
//! 根本不经过 HTTP——它们也得能发告警（`config::command::Frontend`）。
//! 桥放在 `httpd` 一侧，`notify` 只认 `EventSink` trait，两边都不欠债。
//!
//! ## 事件 → 通知的两处转换
//!
//! 1. **`i18n_key` 直接搬过去**。前端按 key 查翻译，后端不猜语言。
//! 2. **`detail` 在入库前再脱敏一次**。`notify::Event::sanitized()` 已经做过，
//!    但这里是从外部 crate 收进来的值——`EventBus` 的缓冲会被
//!    `/api/events/history` 原样吐给浏览器，多一道 `looks_leaky()` 检查
//!    的代价是几微秒，收益是「某个调用方绕过 `Event::new` 手搓事件」
//!    这种事故不会把 token 推到前端。

use std::sync::Arc;

use parking_lot::Mutex;
use tracing::warn;
use vigilrec_notify::{AlertKind, Event, EventSink, Level};

use crate::events::{BusEvent, EventBus, EventLevel, NotifyCategory};

/// 通知桥。
pub struct NotifyBridge {
    bus: Arc<Mutex<EventBus>>,
    /// 分类 → 是否静默（不弹红点）。
    silent_categories: Vec<NotifyCategory>,
    pushed: Mutex<u64>,
    dropped: Mutex<u64>,
}

impl std::fmt::Debug for NotifyBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotifyBridge")
            .field("pushed", &*self.pushed.lock())
            .field("dropped", &*self.dropped.lock())
            .finish_non_exhaustive()
    }
}

impl NotifyBridge {
    /// 新建。
    pub fn new(bus: Arc<Mutex<EventBus>>) -> Self {
        Self {
            bus,
            silent_categories: Vec::new(),
            pushed: Mutex::new(0),
            dropped: Mutex::new(0),
        }
    }

    /// 装成 `Arc`（挂到 `Dispatcher` 上时用）。
    pub fn shared(self) -> Arc<Self> {
        Arc::new(self)
    }

    /// 指定哪些分类静默（只入库、不点红点）。
    ///
    /// 默认全部非静默。录制开始/结束这类高频事件建议静默：
    /// 20 路并发时红点会一直亮着，用户就再也不看红点了。
    ///
    /// 链式配置，配合 [`NotifyBridge::shared`] 使用：
    /// `NotifyBridge::new(bus).with_silent(cats).shared()`。
    pub fn with_silent(mut self, cats: Vec<NotifyCategory>) -> Self {
        self.silent_categories = cats;
        self
    }

    /// 累计入队条数。
    pub fn pushed(&self) -> u64 {
        *self.pushed.lock()
    }

    /// 累计因「总线锁忙」被丢的条数。
    ///
    /// 用 `try_lock` 而不是 `lock`：本方法会被录制线程同步调用，
    /// 阻塞它等于让录制卡在没人看的日志上。丢掉的那条下一轮还会再来
    /// （`disk_low` 每 30 秒一轮），而阻塞是永久伤害。
    pub fn dropped(&self) -> u64 {
        *self.dropped.lock()
    }

    /// 事件 → 总线事件。
    pub fn to_bus_event(ev: &Event) -> BusEvent {
        let mut be = BusEvent::new(
            level_of(ev.level),
            category_of(ev.kind),
            &ev.i18n_key,
            ev.ts,
        );
        // 详情已脱敏才入库；未脱敏就整段替换（宁可丢信息也不泄凭据）。
        let detail = if ev.looks_leaky() {
            warn!(kind = ev.kind.as_str(), "事件详情疑似含凭据，已省略");
            "（详情含疑似凭据，已省略）".to_string()
        } else {
            ev.detail.clone()
        };
        be = be.with_detail("detail", &detail);
        be = be.with_detail("kind", ev.kind.as_str());
        if let Some(room) = &ev.room {
            be = be.with_room(room);
        }
        be
    }
}

impl EventSink for NotifyBridge {
    fn push(&self, ev: &Event) {
        let be = Self::to_bus_event(ev);
        let silent = self.silent_categories.contains(&category_of(ev.kind));
        // 通知与流水两条通道一起走：`publish_notifiable` 内部先 publish
        // 再按需落通知，语义正好是「一条事件既是流水也是通知」。
        match self.bus.try_lock() {
            Some(mut bus) => {
                let dedupe = format!("{}|{}", ev.kind.as_str(), ev.room.as_deref().unwrap_or(""));
                bus.publish_notifiable(be, silent, Some(&dedupe), ev.ts);
                *self.pushed.lock() += 1;
            }
            None => {
                *self.dropped.lock() += 1;
            }
        }
    }
}

/// `notify::Level` → `EventLevel`。
pub fn level_of(level: Level) -> EventLevel {
    match level {
        Level::Info => EventLevel::Info,
        Level::Warn => EventLevel::Warn,
        Level::Error => EventLevel::Error,
    }
}

/// `AlertKind` → `NotifyCategory`（前端按分类过滤）。
///
/// 映射按「用户在哪一页会关心它」来定，而不是按代码里谁产生的：
/// 磁盘类进 `Storage`（存储页）、代理类进 `Network`（协议页）、
/// 录制类进 `Recording`（房间页）。`FfmpegFallbackSpike` 进 `Post`——
/// 它意味着转码兜底被触发了，用户应该去后处理页看。
pub fn category_of(kind: AlertKind) -> NotifyCategory {
    match kind {
        AlertKind::RecordStart
        | AlertKind::RecordStop
        | AlertKind::RoomBackoff
        | AlertKind::RoomPhase
        | AlertKind::StreamChanged
        | AlertKind::RecordingGapsGrowing => NotifyCategory::Recording,
        AlertKind::DiskLow | AlertKind::DiskOk | AlertKind::DiskError => NotifyCategory::Storage,
        AlertKind::CookieInvalid | AlertKind::DecryptFailed => NotifyCategory::Platform,
        AlertKind::PermanentError => NotifyCategory::System,
        AlertKind::ProxyDegraded | AlertKind::ProxyExitMismatch => NotifyCategory::Network,
        AlertKind::FfmpegFallbackSpike => NotifyCategory::PostProcess,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use vigilrec_notify::Event;

    fn bus() -> Arc<Mutex<EventBus>> {
        Arc::new(Mutex::new(EventBus::new(64)))
    }

    fn ev(kind: AlertKind, detail: &str) -> Event {
        Event::new(kind, detail, 1_700_000_000_000).with_room("alice")
    }

    #[test]
    fn event_becomes_bus_event_with_key_and_detail() {
        let be = NotifyBridge::to_bus_event(&ev(AlertKind::DiskLow, "剩余 3GB"));
        assert_eq!(be.message_key, "notify.disk_low");
        assert_eq!(
            be.detail.get("detail").map(String::as_str),
            Some("剩余 3GB")
        );
        assert_eq!(be.detail.get("kind").map(String::as_str), Some("disk_low"));
        assert_eq!(be.room.as_deref(), Some("alice"));
        assert_eq!(be.level, EventLevel::Warn);
        assert_eq!(be.category, NotifyCategory::Storage);
    }

    #[test]
    fn global_event_has_no_room() {
        let e = Event::new(AlertKind::DiskOk, "恢复", 1);
        let be = NotifyBridge::to_bus_event(&e);
        assert!(be.room.is_none());
    }

    #[test]
    fn leaky_detail_is_replaced_before_entering_the_bus() {
        // 构造一个「绕过 Event::new」的事件：直接带 token 形态的详情。
        let mut e = Event::new(AlertKind::PermanentError, "x", 1);
        e.detail = "Authorization: Bearer sk-abcdefghijklmnopqrstuvwxyz0123456789".to_string();
        assert!(e.looks_leaky());
        let be = NotifyBridge::to_bus_event(&e);
        let detail = be.detail.get("detail").unwrap();
        assert!(
            !detail.contains("sk-abcdefghijklmnopqrstuvwxyz0123456789"),
            "{detail}"
        );
        assert!(detail.contains("已省略"), "{detail}");
    }

    #[test]
    fn bridge_pushes_into_bus_and_counts() {
        let b = bus();
        let bridge = NotifyBridge::new(b.clone()).shared();
        bridge.push(&ev(AlertKind::DiskLow, "剩余 3GB"));
        assert_eq!(bridge.pushed(), 1);
        assert_eq!(bridge.dropped(), 0);
        let bus = b.lock();
        assert_eq!(bus.len(), 1);
        assert_eq!(bus.unread(), 1, "非静默分类应产生未读");
    }

    #[test]
    fn silent_category_does_not_raise_unread() {
        let b = bus();
        let bridge = NotifyBridge::new(b.clone())
            .with_silent(vec![NotifyCategory::Recording])
            .shared();
        bridge.push(&ev(AlertKind::RecordStart, "开始录制"));
        assert_eq!(bridge.pushed(), 1);
        let bus = b.lock();
        assert_eq!(bus.len(), 1, "静默事件仍应进流水");
        assert_eq!(bus.unread(), 0, "静默分类不该点红点");
        assert_eq!(bus.notification_count(), 1, "仍应落一条通知记录");
    }

    #[test]
    fn bridge_never_blocks_when_bus_is_locked() {
        let b = bus();
        let bridge = NotifyBridge::new(b.clone()).shared();
        let guard = b.lock();
        bridge.push(&ev(AlertKind::DiskLow, "x"));
        // 锁被占：应计 dropped 而不是阻塞。
        assert_eq!(bridge.pushed(), 0);
        assert_eq!(bridge.dropped(), 1);
        drop(guard);
        bridge.push(&ev(AlertKind::DiskLow, "y"));
        assert_eq!(bridge.pushed(), 1);
    }

    #[test]
    fn dedupe_key_separates_rooms() {
        let b = bus();
        let bridge = NotifyBridge::new(b.clone()).shared();
        bridge.push(&Event::new(AlertKind::DiskLow, "a", 1_000).with_room("r1"));
        bridge.push(&Event::new(AlertKind::DiskLow, "b", 1_000).with_room("r2"));
        let bus = b.lock();
        assert_eq!(bus.notification_count(), 2, "不同房间不该被去重合并");
    }

    #[test]
    fn same_room_within_window_is_merged() {
        let b = bus();
        let bridge = NotifyBridge::new(b.clone()).shared();
        bridge.push(&Event::new(AlertKind::DiskLow, "a", 1_000).with_room("r1"));
        bridge.push(&Event::new(AlertKind::DiskLow, "b", 2_000).with_room("r1"));
        let bus = b.lock();
        assert_eq!(bus.notification_count(), 1, "同键窗口内应合并");
        assert_eq!(bus.len(), 2, "流水仍应两条");
    }

    #[test]
    fn every_kind_maps_to_a_category() {
        for kind in AlertKind::all() {
            let cat = category_of(kind);
            assert!(
                NotifyCategory::all().contains(&cat),
                "{kind} → {cat:?} 不在分类表里"
            );
        }
    }

    #[test]
    fn level_mapping_is_total() {
        assert_eq!(level_of(Level::Info), EventLevel::Info);
        assert_eq!(level_of(Level::Warn), EventLevel::Warn);
        assert_eq!(level_of(Level::Error), EventLevel::Error);
    }

    #[test]
    fn error_level_events_are_notifiable() {
        let be = NotifyBridge::to_bus_event(&ev(AlertKind::CookieInvalid, "失效"));
        assert_eq!(be.level, EventLevel::Error);
        assert!(be.level.is_notifiable());
    }
}
