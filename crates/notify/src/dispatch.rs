//! 分发器（`18§5.1` / `18§8`）：过滤 → 去重 → 并发扇出 → 重试 → 应用内。
//!
//! ## 五步为什么必须按这个顺序
//!
//! 1. **过滤在前**：`notify_on` 没列的事件连去重表都不该写，否则「用户先关掉某类
//!    告警、5 分钟后打开」会因为在关闭期间写过一次去重记录而被吞掉。
//! 2. **去重次之**：去重键是 `(kind, room)`，`min_interval` 内同一键只发一次。
//!    放在扇出之前——扇出要并发打 N 个外部服务，重复投递的代价是 N 倍。
//! 3. **扇出并发**：各渠道独立超时、独立失败。串行会让「一个配错的 webhook 拖住
//!    Telegram」——18§1 的失败隔离要求就在这里落地。
//! 4. **重试在渠道内层**：只重试网络错误与 408/429/5xx，退避 0.5s / 1.5s
//!    （18§8），其它 4xx 直接放弃。重试次数小是刻意的：告警的价值有时效性，
//!    30 秒后才送达的「磁盘满」不如让用户看应用内通知。
//! 5. **应用内恒写**：即使所有外部渠道都失败、即使 `notify_on` 过滤掉了，
//!    **事件仍然进 `NotificationStore`**（18§5.1 末条）。用户关掉推送不等于
//!    不想在界面上看到记录。
//!
//! ## 为什么 `deliver` 不做后台队列
//!
//! 18§1 要求「不阻塞录制主链路」。本实现的答案是**调用方 spawn**：
//! `Dispatcher::deliver` 是 async 且只做必要的 await，录制侧用
//! `tokio::spawn(dispatcher.notify(ev))` 就完全解耦。内置队列会让
//! 「进程退出时未发完的告警」变成一个必须处理的持久化问题，而告警丢了
//! 不如下一轮重新产生——`disk_low` 每 30 秒会再来一次。

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::sleep;
use tracing::{debug, warn};

use crate::channel::{Channel, ChannelError, ChannelKind};
use crate::event::{AlertKind, Event};

/// 重试等待（`18§8`）：首次 500ms、第二次 1.5s。
pub const RETRY_DELAYS_MS: [u64; 2] = [500, 1_500];
/// 单渠道发送超时（`18§5.2`）。
pub const SEND_TIMEOUT: Duration = Duration::from_secs(8);
/// 应用内通知缓冲上限。
///
/// 事件先进 `LocalSink` 的环形缓冲再由前端拉取；容量取 256 与 L7 的
/// `EventBus` 默认量级一致——再大只是把「前端卡住时的内存增长」推迟一点。
pub const QUEUE_CAP: usize = 256;
/// 去重窗口的兜底下限（秒）。
pub const MIN_INTERVAL_FLOOR_SECS: i64 = 0;
/// 去重表保留的键数上限。
pub const DEDUPE_TABLE_CAP: usize = 512;

/// 一次投递的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryReport {
    /// 事件类型。
    pub kind: AlertKind,
    /// 是否被 `notify_on` 过滤。
    pub filtered: bool,
    /// 是否被去重窗口拦下。
    pub deduped: bool,
    /// 每个渠道的结果（`None` 表示成功）。
    pub channels: Vec<ChannelOutcome>,
}

impl DeliveryReport {
    /// 是否真的发出了至少一条。
    pub fn sent_any(&self) -> bool {
        self.channels.iter().any(|c| c.error.is_none())
    }

    /// 是否全部渠道都成功（无渠道时返 false）。
    pub fn all_ok(&self) -> bool {
        !self.channels.is_empty() && self.channels.iter().all(|c| c.error.is_none())
    }

    /// 失败渠道的标签列表。
    pub fn failures(&self) -> Vec<&str> {
        self.channels
            .iter()
            .filter(|c| c.error.is_some())
            .map(|c| c.label.as_str())
            .collect()
    }
}

/// 过滤 + 去重的判定结果（不涉及实际发送）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchVerdict {
    /// 应发送。
    Send,
    /// 被 `notify_on` 过滤。
    Filtered,
    /// 被去重窗口拦下。
    Deduped,
}

impl DispatchVerdict {
    /// 是否应发送。
    pub fn should_send(self) -> bool {
        matches!(self, Self::Send)
    }

    /// 字面量（日志/诊断用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Filtered => "filtered",
            Self::Deduped => "deduped",
        }
    }
}

/// 单渠道投递结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelOutcome {
    /// 渠道标签（已脱敏）。
    pub label: String,
    /// 渠道类型。
    pub kind: ChannelKind,
    /// 尝试次数（含首次）。
    pub attempts: u32,
    /// 最后一次错误（`None` = 成功）。
    pub error: Option<ChannelError>,
}

impl ChannelOutcome {
    /// 是否成功。
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }
}

/// 分发器。
pub struct Dispatcher {
    channels: Vec<Arc<dyn Channel>>,
    /// `alert.notify_on`；空 = 不过滤。
    notify_on: Vec<String>,
    /// 去重窗口（毫秒）。`<= 0` 表示不去重。
    min_interval_ms: i64,
    /// `delivery_key → 上次发送时刻`。
    seen: Mutex<Vec<(String, i64)>>,
    /// 应用内通知的接收端（`None` = 纯外部推送模式）。
    ///
    /// 用 `Mutex` 而不是裸字段：`Dispatcher` 常驻在 `Arc` 里（[`crate::NotifyHub`]），
    /// 挂载接收端的时机（进程启动后、前端第一次连上）晚于装配，
    /// 需要能就地换掉。
    sink: Mutex<Option<Arc<dyn EventSink>>>,
    /// 累计统计。
    stats: Mutex<DispatchStats>,
}

impl std::fmt::Debug for Dispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dispatcher")
            .field("channels", &self.channels.len())
            .field("notify_on", &self.notify_on)
            .field("min_interval_ms", &self.min_interval_ms)
            .finish_non_exhaustive()
    }
}

/// 应用内通知接收端。
///
/// 抽成 trait 而不是直接依赖 `vigilrec_httpd::EventBus`：依赖方向是
/// `httpd → notify`（接入层消费通知层），反过来会在 notify 里拖进 axum。
/// 而且「应用内通知」在 CLI 模式下根本没有接收端，硬绑会让 CLI 起不来。
pub trait EventSink: Send + Sync {
    /// 收一条事件。
    fn push(&self, ev: &Event);
}

/// 累计统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DispatchStats {
    /// 处理过的事件数。
    pub received: u64,
    /// 因 `notify_on` 被过滤的数量。
    pub filtered: u64,
    /// 因去重窗口被拦下的数量。
    pub deduped: u64,
    /// 成功发出的渠道投递数。
    pub sent: u64,
    /// 最终失败的渠道投递数。
    pub failed: u64,
}

impl Dispatcher {
    /// 装配。
    pub fn new(channels: Vec<Arc<dyn Channel>>) -> Self {
        Self {
            channels,
            notify_on: Vec::new(),
            min_interval_ms: 300_000,
            seen: Mutex::new(Vec::new()),
            sink: Mutex::new(None),
            stats: Mutex::new(DispatchStats::default()),
        }
    }

    /// 从配置装配渠道。
    ///
    /// 单个渠道配置错误**只 warn 并跳过**，不整体失败：一个写错的 Discord
    /// webhook 不该让磁盘告警也发不出去。
    pub fn from_config(
        alert: &vigilrec_config::AlertConfig,
        client: &crate::channels::Client,
    ) -> Self {
        let mut channels: Vec<Arc<dyn Channel>> = Vec::new();
        // 旧配置的 `webhook` 单字段等价于一个 generic 渠道（18§5.2）。
        if !alert.webhook.trim().is_empty() {
            match crate::channel::ChannelSpec::build("generic", &alert.webhook, "") {
                Ok(spec) => match crate::channels::build(&spec, client) {
                    Ok(ch) => channels.push(Arc::from(ch)),
                    Err(e) => warn!("webhook 渠道装配失败，已跳过：{e}"),
                },
                Err(e) => warn!("alert.webhook 非法，已跳过：{e}"),
            }
        }
        for raw in &alert.channels {
            let kind = if raw.kind.trim().is_empty() {
                "generic"
            } else {
                raw.kind.as_str()
            };
            match crate::channel::ChannelSpec::build(kind, &raw.url, &raw.extra) {
                Ok(spec) => match crate::channels::build(&spec, client) {
                    Ok(ch) => channels.push(Arc::from(ch)),
                    Err(e) => warn!("渠道 {kind} 装配失败，已跳过：{e}"),
                },
                Err(e) => warn!("渠道 {kind} 配置非法，已跳过：{e}"),
            }
        }
        let mut d = Self::new(channels);
        d.set_filter(alert.notify_on.clone());
        d.set_min_interval_secs(alert.min_interval);
        d
    }

    /// 设置过滤表（空 = 不过滤）。
    pub fn set_filter(&mut self, notify_on: Vec<String>) {
        self.notify_on = notify_on;
    }

    /// 设置去重窗口（秒）。
    ///
    /// 负数按 0 处理（= 不去重）而不是报错：`min_interval: -1` 是用户
    /// 表达「每次都发」的常见写法，拒掉只会让他改配置时更困惑。
    pub fn set_min_interval_secs(&mut self, secs: i64) {
        self.min_interval_ms = secs.max(MIN_INTERVAL_FLOOR_SECS).saturating_mul(1000);
    }

    /// 挂应用内接收端。
    pub fn with_sink(self, sink: Arc<dyn EventSink>) -> Self {
        *self.sink.lock() = Some(sink);
        self
    }

    /// 就地换接收端。
    pub fn set_sink(&self, sink: Option<Arc<dyn EventSink>>) {
        *self.sink.lock() = sink;
    }

    /// 当前是否挂了接收端。
    pub fn has_sink(&self) -> bool {
        self.sink.lock().is_some()
    }

    /// 渠道数量。
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    /// 渠道标签列表（诊断用）。
    pub fn channel_labels(&self) -> Vec<String> {
        self.channels.iter().map(|c| c.label()).collect()
    }

    /// 统计快照。
    pub fn stats(&self) -> DispatchStats {
        *self.stats.lock()
    }

    /// 当前去重表大小。
    pub fn dedupe_entries(&self) -> usize {
        self.seen.lock().len()
    }

    /// 去重表快照（热重载时搬迁用）。
    pub fn dedupe_snapshot(&self) -> Vec<(String, i64)> {
        self.seen.lock().clone()
    }

    /// 接过去重表（热重载）。
    ///
    /// 只保留在新窗口内仍有效的记录：窗口调小后旧记录自然失效，
    /// 留着只会让 `dedupe_entries()` 的数字虚高。
    pub fn adopt_dedupe(&mut self, entries: Vec<(String, i64)>) {
        if self.min_interval_ms <= 0 {
            return;
        }
        // 以「最近一条记录的时刻」为基准裁窗：没有墙钟可用时，
        // 保守地保留全部（多留几条只会多压一次告警，不会漏发）。
        let newest = entries.iter().map(|(_, at)| *at).max().unwrap_or(0);
        let cutoff = newest.saturating_sub(self.min_interval_ms);
        let mut seen = self.seen.lock();
        seen.clear();
        for (k, at) in entries {
            if at >= cutoff {
                seen.push((k, at));
            }
        }
    }

    /// 过滤表。
    pub fn filter_list(&self) -> Vec<String> {
        self.notify_on.clone()
    }

    /// 去重窗口（毫秒）。
    pub fn min_interval_ms(&self) -> i64 {
        self.min_interval_ms
    }

    /// 事件是否被 `notify_on` 放行。
    pub fn passes_filter(&self, kind: AlertKind) -> bool {
        self.notify_on.is_empty() || self.notify_on.iter().any(|k| k == kind.as_str())
    }

    /// 逐渠道直发一条测试消息（`POST /api/alert/test`，`20§1`）。
    ///
    /// # 为什么不能复用 [`Self::notify`]
    ///
    /// 三条都会被测试语义毁掉：
    ///
    /// 1. **过滤**：`notify_on` 没列 `disk_low` 时测试消息直接不发，用户
    ///    看到「0 个渠道」会以为渠道配错了，实际是过滤把它挡了。
    /// 2. **去重**：刚发过 `disk_low` 告警再点测试，会被窗口吞掉。
    /// 3. **计数**：测试消息不是真实告警，算进 `sent/failed` 会让
    ///    「今日告警成功率」这类指标失真。
    ///
    /// 所以这里绕过前两道、也不碰 [`DispatchStats`]，但仍走
    /// [`deliver_one`]——重试与超时策略要和真实投递完全一致，否则测试
    /// 通过而真实告警超时，等于测了个假的东西。
    ///
    /// 应用内通知也不写：用户点的是「测试渠道」，不是「造一条通知」。
    pub async fn test_channels(&self, ev: &Event) -> DeliveryReport {
        DeliveryReport {
            kind: ev.kind,
            filtered: false,
            deduped: false,
            channels: self.fan_out(ev).await,
        }
    }

    /// 投递一条事件。
    ///
    /// `now_ms` 显式传入而不是内部取时钟：去重窗口的测试必须能控制时间，
    /// 而「同一毫秒内两次调用」在生产里也真会发生（磁盘告警与恢复同时触发）。
    pub async fn notify(&self, ev: &Event, now_ms: i64) -> DeliveryReport {
        {
            let mut st = self.stats.lock();
            st.received += 1;
        }
        // 应用内通知恒写（18§5.1 末条）：过滤与去重都只影响外部推送。
        // 取出来再调用：`EventSink::push` 是同步的，但把 `parking_lot` 守卫
        // 跨到后面的 `await` 会让整个 future 失去 `Send`。
        let sink = self.sink.lock().clone();
        if let Some(sink) = sink {
            sink.push(ev);
        }

        if !self.passes_filter(ev.kind) {
            self.stats.lock().filtered += 1;
            return DeliveryReport {
                kind: ev.kind,
                filtered: true,
                deduped: false,
                channels: Vec::new(),
            };
        }

        let key = delivery_key_of(ev);
        if self.is_deduped(&key, now_ms) {
            self.stats.lock().deduped += 1;
            debug!(key = key.as_str(), "告警在去重窗口内，已跳过外部推送");
            return DeliveryReport {
                kind: ev.kind,
                filtered: false,
                deduped: true,
                channels: Vec::new(),
            };
        }
        self.remember(&key, now_ms);

        let channels = self.fan_out(ev).await;
        {
            let mut st = self.stats.lock();
            for c in &channels {
                if c.ok() {
                    st.sent += 1;
                } else {
                    st.failed += 1;
                }
            }
        }
        DeliveryReport {
            kind: ev.kind,
            filtered: false,
            deduped: false,
            channels,
        }
    }

    /// 并发扇出到所有渠道。
    async fn fan_out(&self, ev: &Event) -> Vec<ChannelOutcome> {
        let mut tasks = Vec::with_capacity(self.channels.len());
        for ch in &self.channels {
            let ch = ch.clone();
            let ev = ev.clone();
            tasks.push(
                vigilrec_task::TaskSet::process_global()
                    .spawn("notify-deliver", async move { deliver_one(ch, &ev).await }),
            );
        }
        let mut out = Vec::with_capacity(tasks.len());
        for t in tasks {
            match t.await {
                Ok(o) => out.push(o),
                // 任务 panic：不能让一个渠道的 bug 拖垮整轮扇出。
                Err(e) => out.push(ChannelOutcome {
                    label: "?".to_string(),
                    kind: ChannelKind::Generic,
                    attempts: 1,
                    error: Some(ChannelError::Network {
                        kind: "?",
                        detail: format!("投递任务异常：{e}"),
                    }),
                }),
            }
        }
        out
    }

    /// 是否在去重窗口内。
    fn is_deduped(&self, key: &str, now_ms: i64) -> bool {
        if self.min_interval_ms <= 0 {
            return false;
        }
        let seen = self.seen.lock();
        match seen.iter().find(|(k, _)| k == key) {
            Some((_, at)) => now_ms.saturating_sub(*at) < self.min_interval_ms,
            None => false,
        }
    }

    /// 记录投递时刻（顺带裁表）。
    fn remember(&self, key: &str, now_ms: i64) {
        if self.min_interval_ms <= 0 {
            return;
        }
        let mut seen = self.seen.lock();
        if let Some(slot) = seen.iter_mut().find(|(k, _)| k == key) {
            slot.1 = now_ms;
            return;
        }
        seen.push((key.to_string(), now_ms));
        // 裁表：保留最近的一半。按插入序裁而不是按时间裁——去重键种类
        // 有上界（15 种 kind × 房间数），真到 512 说明房间特别多，
        // 这时丢掉最老的一半只会让某些房间多收一条，不会漏发。
        if seen.len() > DEDUPE_TABLE_CAP {
            let drop = seen.len() / 2;
            seen.drain(0..drop);
        }
    }
}

/// 去重键的字符串形态。
///
/// [`Event::delivery_key`] 返回 `(kind, room)` 元组，便于调用方按字段比对；
/// 去重表需要字符串键，这里做一次规范化，避免两处各拼一遍格式。
pub fn delivery_key_of(ev: &Event) -> String {
    match ev.delivery_key() {
        (kind, Some(room)) => format!("{}|{room}", kind.as_str()),
        (kind, None) => format!("{}|", kind.as_str()),
    }
}

/// 应用内通知缓冲（`18§7` 的入站侧）。
///
/// 用环形缓冲而不是 `Vec`：录制 20 路时告警可能短时成批到达，而前端
/// SSE 连接断开期间没人消费。无界 `Vec` 会让「用户把浏览器关了三天」
/// 变成内存泄漏；环形缓冲只保留最近 [`QUEUE_CAP`] 条，多出来的自然
/// 被淘汰——丢的是旧告警，前端重连后拿到的是最新状态，这正是想要的。
#[derive(Debug)]
pub struct LocalSink {
    inner: Mutex<std::collections::VecDeque<Event>>,
    cap: usize,
    pushed: Mutex<u64>,
    dropped: Mutex<u64>,
}

impl LocalSink {
    /// 新建。
    pub fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(std::collections::VecDeque::new()),
            cap: cap.max(1),
            pushed: Mutex::new(0),
            dropped: Mutex::new(0),
        })
    }

    /// 取走全部待处理事件（前端拉取用）。
    pub fn drain(&self) -> Vec<Event> {
        let mut g = self.inner.lock();
        g.drain(..).collect()
    }

    /// 当前缓冲条数。
    pub fn len(&self) -> usize {
        self.inner.lock().len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 累计入队条数。
    pub fn pushed(&self) -> u64 {
        *self.pushed.lock()
    }

    /// 累计因容量上限被淘汰的条数。
    pub fn dropped(&self) -> u64 {
        *self.dropped.lock()
    }
}

impl EventSink for LocalSink {
    fn push(&self, ev: &Event) {
        let mut g = self.inner.lock();
        if g.len() >= self.cap {
            g.pop_front();
            *self.dropped.lock() += 1;
        }
        g.push_back(ev.clone());
        *self.pushed.lock() += 1;
    }
}

/// 诊断快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchSnapshot {
    /// 渠道标签。
    pub channels: Vec<String>,
    /// 过滤表。
    pub notify_on: Vec<String>,
    /// 去重窗口（毫秒）。
    pub min_interval_ms: i64,
    /// 去重表条目数。
    pub dedupe_entries: usize,
    /// 统计。
    pub stats: DispatchStats,
}

/// 是否默认推送（`18§3.1` 里标「默认推」的分类）。
///
/// `room_phase` 明确不默认推：阶段切换在 20 路并发下每分钟几十条，
/// 推出去等于把告警渠道变成日志流，真正重要的磁盘告警会被淹掉。
pub fn default_pushable(kind: AlertKind) -> bool {
    kind != AlertKind::RoomPhase
}

/// 造一个不连外网的 `Dispatcher`（仅挂应用内缓冲）。
///
/// 给「没配任何渠道」的默认配置与单测用：此时告警仍应进应用内通知中心，
/// 而不是因为 `channels` 为空就整条链路失效。
pub fn memory_dispatcher() -> Dispatcher {
    let mut d = Dispatcher::new(Vec::new());
    d.set_filter(Vec::new());
    d
}

/// 单渠道投递（含重试）。
async fn deliver_one(ch: Arc<dyn Channel>, ev: &Event) -> ChannelOutcome {
    let label = ch.label();
    let kind = ch.kind();
    let delays: Vec<Duration> = RETRY_DELAYS_MS
        .iter()
        .map(|ms| Duration::from_millis(*ms))
        .collect();
    let mut attempts = 0u32;
    let mut last_err: Option<ChannelError> = None;

    for (i, delay) in std::iter::once(&Duration::ZERO)
        .chain(delays.iter())
        .enumerate()
    {
        if i > 0 {
            if let Some(e) = &last_err {
                if !e.is_retryable() {
                    break;
                }
            }
            sleep(*delay).await;
        }
        attempts += 1;
        match tokio::time::timeout(SEND_TIMEOUT, ch.send(ev)).await {
            Ok(Ok(())) => {
                return ChannelOutcome {
                    label,
                    kind,
                    attempts,
                    error: None,
                }
            }
            Ok(Err(e)) => {
                let retryable = e.is_retryable();
                warn!(channel = %label, attempt = attempts, "渠道投递失败：{e}");
                last_err = Some(e);
                if !retryable {
                    break;
                }
            }
            Err(_) => {
                // 超时按可重试处理：8 秒没响应多半是网络抖动，
                // 下一轮大概率能过（而 4xx 会立刻返回，不会走到这里）。
                warn!(channel = %label, attempt = attempts, "渠道投递超时");
                last_err = Some(ChannelError::Network {
                    kind: "timeout",
                    detail: format!("超过 {} 秒未响应", SEND_TIMEOUT.as_secs()),
                });
            }
        }
    }

    ChannelOutcome {
        label,
        kind,
        attempts,
        error: last_err,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::channel::ChannelSpec;
    use crate::event::Level;
    use vigilrec_net::{ChunkSink, Headers, HttpResponse, NetError, StreamHead};

    // ---- 可编排的假渠道 ----

    /// 一次投递的行为。
    #[derive(Debug, Clone)]
    enum Behaviour {
        Ok,
        Fail(&'static str),
        RetryThenOk(u32),
    }

    struct FakeChannel {
        kind: ChannelKind,
        label: String,
        behaviour: Behaviour,
        calls: Mutex<u32>,
    }

    impl FakeChannel {
        fn new(kind: ChannelKind, label: &str, behaviour: Behaviour) -> Arc<Self> {
            Arc::new(Self {
                kind,
                label: label.to_string(),
                behaviour,
                calls: Mutex::new(0),
            })
        }

        fn calls(&self) -> u32 {
            *self.calls.lock()
        }
    }

    #[async_trait::async_trait]
    impl Channel for FakeChannel {
        fn kind(&self) -> ChannelKind {
            self.kind
        }

        async fn send(&self, _ev: &Event) -> Result<(), ChannelError> {
            // 计数与判定放进独立块：`parking_lot` 的守卫不是 `Send`，
            // 跨 `await` 会让整个 future 失去 `Send`（`Channel: Send` 要求）。
            let nth = {
                let mut n = self.calls.lock();
                *n += 1;
                *n
            };
            match &self.behaviour {
                Behaviour::Ok => Ok(()),
                Behaviour::Fail(detail) => Err(ChannelError::Rejected {
                    kind: "fake",
                    detail: (*detail).to_string(),
                }),
                Behaviour::RetryThenOk(after) => {
                    if nth < *after {
                        Err(ChannelError::Network {
                            kind: "fake",
                            detail: "暂时失败".into(),
                        })
                    } else {
                        Ok(())
                    }
                }
            }
        }

        fn label(&self) -> String {
            self.label.clone()
        }

        fn id_suffix(&self) -> String {
            self.label.clone()
        }
    }

    struct RecordingSink {
        seen: Mutex<Vec<AlertKind>>,
    }

    impl RecordingSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                seen: Mutex::new(Vec::new()),
            })
        }
        fn len(&self) -> usize {
            self.seen.lock().len()
        }
    }

    impl EventSink for RecordingSink {
        fn push(&self, ev: &Event) {
            self.seen.lock().push(ev.kind);
        }
    }

    fn ev(kind: AlertKind, room: &str) -> Event {
        Event::new(kind, "详情", 1000).with_room(room)
    }

    fn dispatcher(chans: Vec<Arc<dyn Channel>>) -> Dispatcher {
        Dispatcher::new(chans)
    }

    // ---- 过滤 ----

    #[tokio::test]
    async fn empty_filter_passes_everything() {
        let ch = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::Ok);
        let d = dispatcher(vec![ch]);
        let r = d.notify(&ev(AlertKind::DiskLow, "a"), 0).await;
        assert!(!r.filtered);
        assert!(r.all_ok());
    }

    #[tokio::test]
    async fn filter_is_exact_and_case_sensitive() {
        let ch = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::Ok);
        let mut d = dispatcher(vec![ch]);
        d.set_filter(vec!["disk_low".into()]);
        assert!(d.passes_filter(AlertKind::DiskLow));
        assert!(!d.passes_filter(AlertKind::DiskOk));
        let r = d.notify(&ev(AlertKind::DiskOk, "a"), 0).await;
        assert!(r.filtered);
        assert!(r.channels.is_empty());
    }

    #[tokio::test]
    async fn filtered_event_still_reaches_the_app_sink() {
        let sink = RecordingSink::new();
        let mut d = dispatcher(Vec::new()).with_sink(sink.clone());
        d.set_filter(vec!["disk_low".into()]);
        let r = d.notify(&ev(AlertKind::DiskOk, "a"), 0).await;
        assert!(r.filtered);
        assert_eq!(sink.len(), 1, "被过滤的事件仍应进应用内通知");
    }

    #[tokio::test]
    async fn filtered_event_does_not_poison_dedupe_table() {
        let ch = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::Ok);
        let mut d = dispatcher(vec![ch]);
        d.set_min_interval_secs(300);
        d.set_filter(vec!["disk_ok".into()]);
        // 先被过滤。
        d.notify(&ev(AlertKind::DiskLow, "a"), 0).await;
        assert_eq!(d.dedupe_entries(), 0, "被过滤的事件不该写去重表");
        // 放开过滤后立刻应能发。
        d.set_filter(Vec::new());
        let r = d.notify(&ev(AlertKind::DiskLow, "a"), 1_000).await;
        assert!(!r.deduped);
        assert!(r.all_ok());
    }

    // ---- 去重 ----

    #[tokio::test]
    async fn same_key_within_window_is_deduped() {
        let ch = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::Ok);
        let mut d = dispatcher(vec![ch.clone()]);
        d.set_min_interval_secs(300);
        let e = ev(AlertKind::DiskLow, "a");
        assert!(!d.notify(&e, 0).await.deduped);
        let second = d.notify(&e, 100_000).await;
        assert!(second.deduped, "100 秒内应被去重");
        assert_eq!(ch.calls(), 1);
        // 超过窗口后可再发。
        assert!(!d.notify(&e, 300_001).await.deduped);
        assert_eq!(ch.calls(), 2);
    }

    #[tokio::test]
    async fn different_rooms_are_not_deduped_together() {
        let ch = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::Ok);
        let mut d = dispatcher(vec![ch.clone()]);
        d.set_min_interval_secs(300);
        d.notify(&ev(AlertKind::DiskLow, "a"), 0).await;
        d.notify(&ev(AlertKind::DiskLow, "b"), 0).await;
        assert_eq!(ch.calls(), 2, "不同房间应各自发送");
    }

    #[tokio::test]
    async fn zero_interval_disables_dedupe() {
        let ch = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::Ok);
        let mut d = dispatcher(vec![ch.clone()]);
        d.set_min_interval_secs(0);
        let e = ev(AlertKind::DiskLow, "a");
        d.notify(&e, 0).await;
        d.notify(&e, 1).await;
        assert_eq!(ch.calls(), 2);
        assert_eq!(d.dedupe_entries(), 0);
    }

    #[tokio::test]
    async fn negative_interval_means_no_dedupe() {
        let mut d = dispatcher(Vec::new());
        d.set_min_interval_secs(-1);
        assert_eq!(d.min_interval_ms, 0);
    }

    #[test]
    fn dedupe_table_is_capped() {
        let mut d = dispatcher(Vec::new());
        d.set_min_interval_secs(300);
        for i in 0..(DEDUPE_TABLE_CAP + 100) {
            d.remember(&format!("k{i}"), i as i64);
        }
        assert!(d.dedupe_entries() <= DEDUPE_TABLE_CAP);
    }

    // ---- 扇出与失败隔离 ----

    #[tokio::test]
    async fn one_broken_channel_does_not_block_others() {
        let bad = FakeChannel::new(ChannelKind::Generic, "bad", Behaviour::Fail("boom"));
        let good = FakeChannel::new(ChannelKind::Telegram, "good", Behaviour::Ok);
        let d = dispatcher(vec![bad.clone(), good.clone()]);
        let r = d.notify(&ev(AlertKind::DiskLow, "a"), 0).await;
        assert_eq!(r.channels.len(), 2);
        assert!(r.sent_any());
        assert!(!r.all_ok());
        assert_eq!(r.failures(), vec!["bad"]);
        assert_eq!(bad.calls(), 1, "不可重试的错误只尝试一次");
        assert_eq!(good.calls(), 1);
    }

    #[tokio::test]
    async fn retryable_error_is_retried_then_succeeds() {
        // 第 2 次成功：首次失败 + 一次重试。
        let ch = FakeChannel::new(ChannelKind::Bark, "b", Behaviour::RetryThenOk(2));
        let d = dispatcher(vec![ch.clone()]);
        let r = d.notify(&ev(AlertKind::DiskLow, "a"), 0).await;
        assert!(r.all_ok());
        assert_eq!(ch.calls(), 2);
        assert_eq!(r.channels[0].attempts, 2);
    }

    #[tokio::test]
    async fn retries_are_capped_at_three_attempts() {
        let ch = FakeChannel::new(ChannelKind::Bark, "b", Behaviour::RetryThenOk(99));
        let d = dispatcher(vec![ch.clone()]);
        let r = d.notify(&ev(AlertKind::DiskLow, "a"), 0).await;
        assert!(!r.all_ok());
        assert_eq!(ch.calls(), 3, "首次 + 2 次重试");
        assert_eq!(r.channels[0].attempts, 3);
    }

    #[tokio::test]
    async fn channel_timeout_is_treated_as_retryable() {
        // 三个 8s 超时 = 24s，测试里跑不起；这里只验证常量与分类。
        assert_eq!(SEND_TIMEOUT.as_secs(), 8);
        let e = ChannelError::Network {
            kind: "timeout",
            detail: "x".into(),
        };
        assert!(e.is_retryable());
    }

    #[tokio::test]
    async fn stats_accumulate() {
        let good = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::Ok);
        let bad = FakeChannel::new(ChannelKind::Generic, "b", Behaviour::Fail("x"));
        let mut d = dispatcher(vec![good, bad]);
        d.set_min_interval_secs(0);
        d.notify(&ev(AlertKind::DiskLow, "a"), 0).await;
        let st = d.stats();
        assert_eq!(st.received, 1);
        assert_eq!(st.sent, 1);
        assert_eq!(st.failed, 1);
        assert_eq!(st.filtered, 0);
        assert_eq!(st.deduped, 0);
    }

    #[tokio::test]
    async fn deduped_count_is_tracked() {
        let ch = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::Ok);
        let mut d = dispatcher(vec![ch]);
        d.set_min_interval_secs(300);
        let e = ev(AlertKind::DiskLow, "a");
        d.notify(&e, 0).await;
        d.notify(&e, 1).await;
        assert_eq!(d.stats().deduped, 1);
    }

    #[tokio::test]
    async fn no_channels_still_reports_unfiltered() {
        let d = dispatcher(Vec::new());
        let r = d.notify(&ev(AlertKind::DiskLow, "a"), 0).await;
        assert!(!r.filtered);
        assert!(!r.deduped);
        assert!(r.channels.is_empty());
        assert!(!r.sent_any(), "无渠道时 sent_any 应为 false");
        assert!(!r.all_ok());
    }

    // ---- 从配置装配 ----

    #[tokio::test]
    async fn from_config_builds_webhook_and_channels() {
        let alert = vigilrec_config::AlertConfig {
            webhook: "https://example.com/hook".into(),
            channels: vec![
                vigilrec_config::AlertChannel {
                    kind: "telegram".into(),
                    url: "https://api.telegram.org/bot123:ABC/sendMessage".into(),
                    extra: "-100".into(),
                },
                // 故意写错：缺 device_key，应被跳过而不是让整体失败。
                vigilrec_config::AlertChannel {
                    kind: "bark".into(),
                    url: "https://api.day.app".into(),
                    extra: String::new(),
                },
            ],
            min_interval: 60,
            notify_on: vec!["disk_low".into()],
        };
        let client = crate::channels::Client::new(Arc::new(StubClient));
        let d = Dispatcher::from_config(&alert, &client);
        // webhook + telegram 各一，bark 被跳过。
        assert_eq!(d.channel_count(), 2, "{:?}", d.channel_labels());
        assert_eq!(d.min_interval_ms, 60_000);
        assert!(d.passes_filter(AlertKind::DiskLow));
        assert!(!d.passes_filter(AlertKind::DiskOk));
    }

    #[tokio::test]
    async fn from_config_skips_empty_webhook() {
        let alert = vigilrec_config::AlertConfig {
            webhook: "   ".into(),
            channels: Vec::new(),
            min_interval: 300,
            notify_on: Vec::new(),
        };
        let client = crate::channels::Client::new(Arc::new(StubClient));
        let d = Dispatcher::from_config(&alert, &client);
        assert_eq!(d.channel_count(), 0);
    }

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

    #[test]
    fn report_helpers() {
        let r = DeliveryReport {
            kind: AlertKind::DiskLow,
            filtered: false,
            deduped: false,
            channels: vec![
                ChannelOutcome {
                    label: "a".into(),
                    kind: ChannelKind::Generic,
                    attempts: 1,
                    error: None,
                },
                ChannelOutcome {
                    label: "b".into(),
                    kind: ChannelKind::Bark,
                    attempts: 2,
                    error: Some(ChannelError::Rejected {
                        kind: "bark",
                        detail: "x".into(),
                    }),
                },
            ],
        };
        assert!(r.sent_any());
        assert!(!r.all_ok());
        assert_eq!(r.failures(), vec!["b"]);
    }

    #[test]
    fn channel_spec_is_used_by_build() {
        // 确保 `channels::build` 与 `ChannelSpec` 的契约没被改坏。
        let spec = ChannelSpec::build("generic", "https://example.com", "").unwrap();
        let client = crate::channels::Client::new(Arc::new(StubClient));
        let ch = crate::channels::build(&spec, &client).unwrap();
        assert_eq!(ch.kind(), ChannelKind::Generic);
        assert_eq!(ch.label(), "generic#example.com");
    }

    #[test]
    fn level_does_not_affect_delivery_key() {
        // 同一事件升/降级不应绕过去重（否则磁盘告警 warn→error 会发两遍）。
        let a = Event::new(AlertKind::DiskLow, "x", 1).with_room("r");
        let b = a.clone().with_level(Level::Error);
        assert_eq!(a.delivery_key(), b.delivery_key());
    }

    // ---- 测试渠道（`POST /api/alert/test`） ----

    #[tokio::test]
    async fn test_channels_bypasses_filter() {
        // `notify_on` 只列 disk_ok，测试消息仍必须发出去——否则用户点「测试」
        // 得到 0 个渠道，会去查 webhook 而实际是过滤挡的。
        let ch = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::Ok);
        let mut d = dispatcher(vec![ch.clone()]);
        d.set_filter(vec!["disk_ok".into()]);
        let r = d.test_channels(&ev(AlertKind::DiskLow, "a")).await;
        assert!(!r.filtered);
        assert_eq!(r.channels.len(), 1);
        assert!(r.all_ok());
        assert_eq!(ch.calls(), 1);
    }

    #[tokio::test]
    async fn test_channels_bypasses_dedupe() {
        // 先发一条真实 disk_low，紧接着点测试：去重窗口不能吞掉测试。
        let ch = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::Ok);
        let mut d = dispatcher(vec![ch.clone()]);
        d.set_min_interval_secs(600);
        let e = ev(AlertKind::DiskLow, "a");
        assert!(d.notify(&e, 1000).await.all_ok());
        assert_eq!(ch.calls(), 1);
        let r = d.test_channels(&e).await;
        assert!(!r.deduped);
        assert!(r.all_ok());
        assert_eq!(ch.calls(), 2, "测试必须真的又发了一次");
    }

    #[tokio::test]
    async fn test_channels_does_not_touch_stats() {
        // 测试消息不是真实告警，算进 sent/failed 会让成功率指标失真。
        let ok = FakeChannel::new(ChannelKind::Generic, "ok", Behaviour::Ok);
        let bad = FakeChannel::new(ChannelKind::Bark, "bad", Behaviour::Fail("boom"));
        let d = dispatcher(vec![ok, bad]);
        let before = d.stats();
        let r = d.test_channels(&ev(AlertKind::DiskLow, "a")).await;
        assert_eq!(r.channels.len(), 2);
        assert_eq!(r.failures(), vec!["bad"]);
        let after = d.stats();
        assert_eq!(before.received, after.received);
        assert_eq!(before.sent, after.sent);
        assert_eq!(before.failed, after.failed);
    }

    #[tokio::test]
    async fn test_channels_does_not_write_in_app_notification() {
        // 用户点的是「测试渠道」，不是「造一条通知」。
        let sink = RecordingSink::new();
        let ch = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::Ok);
        let d = dispatcher(vec![ch]).with_sink(sink.clone());
        let _ = d.test_channels(&ev(AlertKind::DiskLow, "a")).await;
        assert_eq!(sink.len(), 0);
    }

    #[tokio::test]
    async fn test_channels_with_no_channels_reports_empty() {
        // 零渠道时 `all_ok()` 必须为 false：没有任何渠道成功过。
        let d = dispatcher(vec![]);
        let r = d.test_channels(&ev(AlertKind::DiskLow, "a")).await;
        assert!(r.channels.is_empty());
        assert!(!r.all_ok());
        assert!(!r.sent_any());
    }

    #[tokio::test]
    async fn test_channels_keeps_retry_policy() {
        // 重试策略必须与真实投递一致，否则「测试通过、真实告警超时」。
        let ch = FakeChannel::new(ChannelKind::Generic, "g", Behaviour::RetryThenOk(2));
        let d = dispatcher(vec![ch.clone()]);
        let r = d.test_channels(&ev(AlertKind::DiskLow, "a")).await;
        assert!(r.all_ok());
        assert_eq!(r.channels[0].attempts, 2);
        assert_eq!(ch.calls(), 2);
    }
}
