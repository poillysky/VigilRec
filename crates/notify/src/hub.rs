//! 热加载中枢（`18§5.2` 末条：`PUT /api/config` 后立即生效）。
//!
//! ## 为什么是「换整张表」而不是「增量改渠道」
//!
//! `Dispatcher` 内部的去重表、统计、扇出任务都与渠道集合绑定。增量增删渠道
//! 需要在扇出进行到一半时保证「刚被删掉的渠道不会再被调一次」——那要引入
//! 引用计数与代际号，而收益只是省下重建 `Vec<Arc<dyn Channel>>` 的开销
//! （几微秒）。这里选**整体替换**：`ArcSwap` 式语义，旧 `Dispatcher` 里
//! 正在飞的投递自然跑完，新事件立刻走新配置。
//!
//! ## 去重表要跨重载保留
//!
//! 用户改一次 `min_interval` 就清空去重表，会导致「刚收到 disk_low、改配置、
//! 立刻又收到一条」——正是去重要防的重复轰炸。所以重载时把旧表的
//! `(key, at_ms)` 搬过去，只按新窗口重新判定（旧记录超窗自然失效）。

use std::sync::Arc;

use parking_lot::RwLock;
use tracing::info;

use crate::channels::Client;
use crate::dispatch::{DispatchSnapshot, Dispatcher, EventSink};
use crate::event::Event;

/// 通知中枢。
pub struct NotifyHub {
    inner: RwLock<Arc<Dispatcher>>,
    client: RwLock<Client>,
    /// 应用内通知接收端（重载时自动重挂）。
    sink: RwLock<Option<Arc<dyn EventSink>>>,
    /// 重载次数（诊断用）。
    reloads: RwLock<u64>,
}

impl std::fmt::Debug for NotifyHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotifyHub")
            .field("channels", &self.current().channel_count())
            .field("reloads", &*self.reloads.read())
            .finish_non_exhaustive()
    }
}

impl NotifyHub {
    /// 从配置装配。
    pub fn from_config(alert: &vigilrec_config::AlertConfig, client: Client) -> Arc<Self> {
        let d = Dispatcher::from_config(alert, &client);
        Arc::new(Self {
            inner: RwLock::new(Arc::new(d)),
            client: RwLock::new(client),
            sink: RwLock::new(None),
            reloads: RwLock::new(0),
        })
    }

    /// 空中枢（没配任何渠道）。
    pub fn empty(client: Client) -> Arc<Self> {
        Self::from_config(&vigilrec_config::AlertConfig::default(), client)
    }

    /// 当前分发器快照。
    pub fn current(&self) -> Arc<Dispatcher> {
        self.inner.read().clone()
    }

    /// 挂应用内接收端。
    ///
    /// 重载后仍保留：`EventSink` 的生命周期比配置长（它绑在进程上），
    /// 而 `Dispatcher` 会被整只替换掉。
    pub fn attach_sink(&self, sink: Arc<dyn EventSink>) {
        *self.sink.write() = Some(sink.clone());
        // 直接改现有实例：`Dispatcher` 在 `Arc` 里无法移动，而重建一份
        // 会把去重表与统计一起丢掉。
        self.current().set_sink(Some(sink));
    }

    /// 投递一条事件（走当前配置）。
    pub async fn notify(&self, ev: &Event, now_ms: i64) -> crate::dispatch::DeliveryReport {
        self.current().notify(ev, now_ms).await
    }

    /// 逐渠道直发测试消息（`POST /api/alert/test`）。
    ///
    /// 绕过过滤与去重、不写应用内通知、不动统计——理由见
    /// [`crate::dispatch::Dispatcher::test_channels`]。
    pub async fn test_channels(&self, ev: &Event) -> crate::dispatch::DeliveryReport {
        self.current().test_channels(ev).await
    }

    /// 热重载配置。
    ///
    /// 返回 `(旧渠道数, 新渠道数)`，便于调用方在日志里说明「配置生效了」。
    pub fn reload(&self, alert: &vigilrec_config::AlertConfig) -> (usize, usize) {
        let old = self.current();
        let client = self.client.read().clone();
        let mut fresh = Dispatcher::from_config(alert, &client);
        // 搬去重表（只搬仍在窗口内的，超窗的记录留着也没用）。
        let carry: Vec<(String, i64)> = old.dedupe_snapshot();
        fresh.adopt_dedupe(carry);
        if let Some(sink) = self.sink.read().clone() {
            fresh.set_sink(Some(sink));
        }
        let before = old.channel_count();
        let after = fresh.channel_count();
        *self.inner.write() = Arc::new(fresh);
        *self.reloads.write() += 1;
        info!(before, after, "通知渠道配置已热重载");
        (before, after)
    }

    /// 换掉底层 HTTP 客户端（代理腿 / ECH 热重载后 `LegRegistry` 会重建
    /// Api 腿客户端）。调用方随后应再 [`Self::reload`] 一次，用新客户端重建
    /// 各渠道（老渠道仍握着旧客户端副本）。
    pub fn set_client(&self, client: Client) {
        *self.client.write() = client;
    }

    /// 诊断快照。
    pub fn snapshot(&self) -> DispatchSnapshot {
        let d = self.current();
        DispatchSnapshot {
            channels: d.channel_labels(),
            notify_on: d.filter_list(),
            min_interval_ms: d.min_interval_ms(),
            dedupe_entries: d.dedupe_entries(),
            stats: d.stats(),
        }
    }

    /// 累计重载次数。
    pub fn reloads(&self) -> u64 {
        *self.reloads.read()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::channel::ChannelKind;
    use crate::dispatch::LocalSink;
    use crate::event::AlertKind;
    use std::sync::Arc;
    use vigilrec_net::{ChunkSink, Headers, HttpResponse, NetError, StreamHead};

    struct StubClient;

    #[async_trait::async_trait]
    impl vigilrec_net::HttpClient for StubClient {
        async fn get(&self, _: &str, _: &Headers) -> Result<HttpResponse, NetError> {
            unreachable!()
        }
        async fn post(&self, _: &str, _: &Headers, _: Vec<u8>) -> Result<HttpResponse, NetError> {
            unreachable!()
        }
        async fn head(&self, _: &str, _: &Headers) -> Result<u16, NetError> {
            unreachable!()
        }
        async fn get_stream(
            &self,
            _: &str,
            _: &Headers,
            _: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            unreachable!()
        }
    }

    fn client() -> Client {
        Client::new(Arc::new(StubClient))
    }

    fn alert(webhook: &str, min_interval: i64, notify_on: &[&str]) -> vigilrec_config::AlertConfig {
        vigilrec_config::AlertConfig {
            webhook: webhook.to_string(),
            channels: Vec::new(),
            min_interval,
            notify_on: notify_on.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn empty_hub_has_no_channels() {
        let hub = NotifyHub::empty(client());
        assert_eq!(hub.current().channel_count(), 0);
        assert_eq!(hub.reloads(), 0);
    }

    #[test]
    fn reload_swaps_channel_set() {
        let hub = NotifyHub::empty(client());
        let (before, after) = hub.reload(&alert("https://example.com/hook", 300, &[]));
        assert_eq!(before, 0);
        assert_eq!(after, 1);
        assert_eq!(hub.current().channel_count(), 1);
        assert_eq!(hub.reloads(), 1);
    }

    #[test]
    fn reload_updates_filter_and_interval() {
        let hub = NotifyHub::empty(client());
        hub.reload(&alert("", 300, &["disk_low"]));
        assert_eq!(hub.current().min_interval_ms(), 300_000);
        assert!(hub.current().passes_filter(AlertKind::DiskLow));
        assert!(!hub.current().passes_filter(AlertKind::DiskOk));
        hub.reload(&alert("", 30, &[]));
        assert_eq!(hub.current().min_interval_ms(), 30_000);
        assert!(hub.current().passes_filter(AlertKind::DiskOk));
    }

    #[test]
    fn reload_keeps_dedupe_history() {
        let hub = NotifyHub::empty(client());
        hub.reload(&alert("", 300, &[]));
        let ev = Event::new(AlertKind::DiskLow, "x", 0).with_room("a");
        // 直接写去重表（不真发：无渠道时也写表）。
        let d = hub.current();
        futures_lite_block_on(d.notify(&ev, 1_000));
        assert_eq!(hub.current().dedupe_entries(), 1);
        // 重载后去重表仍在 → 同一事件仍被拦。
        hub.reload(&alert("", 300, &[]));
        assert_eq!(hub.current().dedupe_entries(), 1);
        let r = futures_lite_block_on(hub.current().notify(&ev, 2_000));
        assert!(r.deduped, "重载不该清空去重表");
    }

    #[test]
    fn sink_survives_reload() {
        let hub = NotifyHub::empty(client());
        let sink = LocalSink::new(16);
        hub.attach_sink(sink.clone());
        let ev = Event::new(AlertKind::DiskLow, "x", 0);
        futures_lite_block_on(hub.notify(&ev, 0));
        assert_eq!(sink.len(), 1);
        hub.reload(&alert("", 300, &[]));
        futures_lite_block_on(hub.notify(&Event::new(AlertKind::DiskOk, "y", 1), 0));
        assert_eq!(sink.len(), 2, "重载后 sink 仍应收到事件");
    }

    #[test]
    fn snapshot_reports_configuration() {
        let hub = NotifyHub::empty(client());
        hub.reload(&alert("https://example.com/hook", 60, &["disk_low"]));
        let s = hub.snapshot();
        assert_eq!(s.channels, vec!["generic#example.com"]);
        assert_eq!(s.notify_on, vec!["disk_low"]);
        assert_eq!(s.min_interval_ms, 60_000);
        assert_eq!(s.stats.received, 0);
    }

    #[test]
    fn snapshot_hides_webhook_path() {
        let hub = NotifyHub::empty(client());
        hub.reload(&alert(
            "https://discord.com/api/webhooks/1/SECRET",
            300,
            &[],
        ));
        let s = hub.snapshot();
        assert!(
            !s.channels.iter().any(|c| c.contains("SECRET")),
            "渠道标签泄露 webhook token：{:?}",
            s.channels
        );
    }

    /// 极简阻塞执行器：`NotifyHub::notify` 是 async，但这些用例都是同步断言。
    fn futures_lite_block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn local_sink_is_bounded() {
        let sink = LocalSink::new(3);
        for i in 0..10 {
            sink.push(&Event::new(AlertKind::DiskLow, format!("{i}"), i));
        }
        assert_eq!(sink.len(), 3);
        assert_eq!(sink.pushed(), 10);
        assert_eq!(sink.dropped(), 7);
        let drained = sink.drain();
        assert_eq!(drained.len(), 3);
        // 保留的是最新的三条。
        assert_eq!(drained[2].detail, "9");
        assert!(sink.is_empty());
    }

    #[test]
    fn channel_kind_is_stable_across_reload() {
        let hub = NotifyHub::empty(client());
        hub.reload(&alert("https://example.com/hook", 300, &[]));
        let kinds: Vec<ChannelKind> = hub
            .current()
            .channel_labels()
            .iter()
            .map(|l| {
                if l.starts_with("generic") {
                    ChannelKind::Generic
                } else {
                    ChannelKind::Bark
                }
            })
            .collect();
        assert_eq!(kinds, vec![ChannelKind::Generic]);
    }
}
