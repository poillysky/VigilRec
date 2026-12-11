//! 单账号常驻 Linkd Hub。
//!
//! BIGO 同一账号只允许一条活跃 Linkd 会话，并行登录会互相顶掉。因此这里由
//! 一个后台任务维护唯一已认证连接，`query_account` 复用这条连接（对齐参考
//! `hub.go` 的 `QueryAccount`）。P1-2 只提供查询能力；follow / live-notice
//! 订阅留到 P3，但状态机与连接生命周期已按可扩展结构组织。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use crate::error::BigoError;
use crate::linkd::{
    connect_tcp, parse_linkd_address, LinkdClient, MatchFn, Session, LINKD_IO_TIMEOUT,
};
use crate::wire::LinkdFrame;

/// Hub 最小重连间隔。
pub const HUB_MIN_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Hub 最大重连间隔。
pub const HUB_MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
/// 拉取票据 + 建连的启动超时。
pub const HUB_BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(45);

/// 会话来源：每次建连前重新取一张票据（对齐参考 `SessionSource`）。
#[async_trait]
pub trait SessionSource: Send + Sync {
    /// 根据设备号获取一次性消息票据。
    async fn session(&self, device_id: &str) -> Result<Session, BigoError>;
}

/// 已认证连接需要向 Hub 暴露的最小能力。
#[async_trait]
pub trait LinkdConnection: Send + Sync {
    /// 该连接登录的账号 uid。
    fn uid(&self) -> u32;
    /// 发查询并等待匹配响应。
    async fn query_frame(
        &self,
        request_uri: i32,
        response_uri: i32,
        body: Vec<u8>,
        matcher: MatchFn,
    ) -> Result<LinkdFrame, BigoError>;
    /// 等待连接关闭。
    async fn wait_closed(&self);
    /// 主动关闭。
    async fn close(&self);
}

#[async_trait]
impl<T> LinkdConnection for LinkdClient<T>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    fn uid(&self) -> u32 {
        LinkdClient::uid(self)
    }

    async fn query_frame(
        &self,
        request_uri: i32,
        response_uri: i32,
        body: Vec<u8>,
        matcher: MatchFn,
    ) -> Result<LinkdFrame, BigoError> {
        LinkdClient::query(self, request_uri, response_uri, body, matcher).await
    }

    async fn wait_closed(&self) {
        LinkdClient::wait_closed(self).await
    }

    async fn close(&self) {
        LinkdClient::close(self).await
    }
}

/// 建连注入点：P1-2 用直连，后续代理/隧道只需实现同一 trait。
#[async_trait]
pub trait LinkdDialer: Send + Sync {
    /// 连接单个 `host:port` 并完成登录。
    async fn dial(
        &self,
        address: &str,
        session: Session,
    ) -> Result<Box<dyn LinkdConnection>, BigoError>;
}

/// 默认直连 dialer。
pub struct TcpDialer;

#[async_trait]
impl LinkdDialer for TcpDialer {
    async fn dial(
        &self,
        address: &str,
        session: Session,
    ) -> Result<Box<dyn LinkdConnection>, BigoError> {
        Ok(Box::new(connect_tcp(address, session).await?))
    }
}

/// 经 HTTP/SOCKS5 代理隧道的 dialer。
///
/// BIGO Linkd 服务器对源 IP 做地域限制（prepare-login 业务码 10），直连必然被
/// 拒。该 dialer 把每次 Linkd 拨号封装成代理隧道，复用同一套 RSA 交换 + RC4
/// 登录（[`crate::linkd::connect`] 对任意 `AsyncRead + AsyncWrite` 流都成立）。
///
/// `proxy_url` 为空或 `direct` 时退化为直连，行为与 [`TcpDialer`] 一致。
pub struct ProxyDialer {
    proxy_url: Option<String>,
}

impl ProxyDialer {
    pub fn new(proxy_url: impl Into<String>) -> Self {
        let proxy_url = proxy_url.into();
        let proxy_url = if proxy_url.trim().is_empty() || proxy_url.trim() == "direct" {
            None
        } else {
            Some(proxy_url)
        };
        Self { proxy_url }
    }

    /// 是否有可用代理；`false` 时等价直连。
    pub fn is_proxied(&self) -> bool {
        self.proxy_url.is_some()
    }
}

#[async_trait]
impl LinkdDialer for ProxyDialer {
    async fn dial(
        &self,
        address: &str,
        session: Session,
    ) -> Result<Box<dyn LinkdConnection>, BigoError> {
        let (host, port) = split_host_port(address)?;
        let proxy = self.proxy_url.clone();
        let target = address.to_string();
        let client = crate::linkd::connect(target, session, move |_addr| async move {
            crate::proxy_dial::dial_tunnel(proxy.as_deref(), &host, port).await
        })
        .await?;
        Ok(Box::new(client))
    }
}

/// 把 `host:port` / `[v6]:port` 拆成 (host, port)。
fn split_host_port(address: &str) -> Result<(String, u16), BigoError> {
    let address = address.trim().trim_start_matches('/');
    let (host, port_text) = if let Some(rest) = address.strip_prefix('[') {
        let (h, tail) = rest.split_once(']').ok_or(BigoError::InvalidAddress)?;
        let p = tail.strip_prefix(':').ok_or(BigoError::InvalidAddress)?;
        (h.to_string(), p)
    } else {
        let (h, p) = address.rsplit_once(':').ok_or(BigoError::InvalidAddress)?;
        (h.to_string(), p)
    };
    let port = port_text
        .parse::<u16>()
        .map_err(|_| BigoError::InvalidAddress)?;
    if host.is_empty() {
        return Err(BigoError::InvalidAddress);
    }
    Ok((host, port))
}

/// Hub 状态机快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubState {
    /// 初始化。
    Initializing,
    /// 未启用，后台休眠。
    Idle,
    /// 正在拉票据 / 建连。
    Connecting,
    /// 已认证并常驻。
    Connected,
    /// 断开后等待重连。
    Retrying,
    /// 已停止。
    Stopped,
}

/// `status()` 返回的本地快照（不触发任何 BIGO 请求）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubStatus {
    /// 当前状态。
    pub state: HubState,
    /// 是否已认证连接。
    pub connected: bool,
    /// 当前账号 uid；未连接时为 0。
    pub uid: u32,
    /// 面向用户的中文描述。
    pub message: String,
}

struct HubInner {
    source: Arc<dyn SessionSource>,
    dialer: Arc<dyn LinkdDialer>,
    device_id: Mutex<String>,
    enabled: AtomicBool,
    closed: AtomicBool,
    wake: Notify,
    closed_notify: Notify,
    status: Mutex<HubStatus>,
    active: Mutex<Option<Arc<dyn LinkdConnection>>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl HubInner {
    fn set_status(&self, state: HubState, connected: bool, uid: u32, message: impl Into<String>) {
        let message = message.into();
        tracing::info!(
            target: "vigilrec_bigo::hub",
            ?state,
            connected,
            uid,
            %message,
            "BIGO Linkd Hub 状态变化"
        );
        *lock_sync(&self.status) = HubStatus {
            state,
            connected,
            uid,
            message,
        };
    }
}

fn lock_sync<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 单账号常驻 Linkd Hub。
///
/// 必须在 Tokio runtime 内构造；`new` 会立即 spawn 后台连接任务。
pub struct Hub {
    inner: Arc<HubInner>,
}

impl Hub {
    /// 创建 Hub 并启动后台任务。
    pub fn new(
        source: Arc<dyn SessionSource>,
        dialer: Arc<dyn LinkdDialer>,
        device_id: impl Into<String>,
    ) -> Self {
        let inner = Arc::new(HubInner {
            source,
            dialer,
            device_id: Mutex::new(device_id.into()),
            enabled: AtomicBool::new(true),
            closed: AtomicBool::new(false),
            wake: Notify::new(),
            closed_notify: Notify::new(),
            status: Mutex::new(HubStatus {
                state: HubState::Initializing,
                connected: false,
                uid: 0,
                message: "正在初始化 BIGO Linkd 常驻连接".to_string(),
            }),
            active: Mutex::new(None),
            task: Mutex::new(None),
        });
        let runner = inner.clone();
        let handle = vigilrec_task::TaskSet::process_global()
            .spawn("bigo-hub-run", async move { run(runner).await });
        *lock_sync(&inner.task) = Some(handle);
        Self { inner }
    }

    /// 是否启用常驻连接。
    pub fn enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::SeqCst)
    }

    /// 启用/停用常驻连接；停用时后台任务断开并休眠（对齐参考「无 watcher 时休眠」）。
    pub fn set_enabled(&self, enabled: bool) {
        if self.inner.enabled.swap(enabled, Ordering::SeqCst) != enabled {
            if !enabled {
                self.inner
                    .set_status(HubState::Idle, false, 0, "BIGO Linkd 常驻连接已休眠");
            }
            self.inner.wake.notify_one();
        }
    }

    /// 更新设备号；这会触发一次重连（配置变化）。
    pub fn set_device_id(&self, device_id: impl Into<String>) {
        *lock_sync(&self.inner.device_id) = device_id.into();
        self.inner.wake.notify_one();
    }

    /// 本地状态快照。
    pub fn status(&self) -> HubStatus {
        lock_sync(&self.inner.status).clone()
    }

    /// 当前连接账号 uid；未连接返回 0。
    pub fn uid(&self) -> u32 {
        lock_sync(&self.inner.active)
            .as_ref()
            .map_or(0, |client| client.uid())
    }

    /// 复用唯一已认证连接发查询。
    ///
    /// `build` 用**这条连接自己的 uid** 构造请求，避免账号切换后把别的 uid
    /// 混进请求（对齐参考 `QueryAccount`）。整体 15s 超时。
    pub async fn query_account<F>(
        &self,
        request_uri: i32,
        response_uri: i32,
        build: F,
    ) -> Result<LinkdFrame, BigoError>
    where
        F: FnOnce(u32) -> (Vec<u8>, MatchFn),
    {
        let client = lock_sync(&self.inner.active).clone();
        let Some(client) = client else {
            return Err(BigoError::NoConnection);
        };
        let (body, matcher) = build(client.uid());
        match timeout(
            LINKD_IO_TIMEOUT,
            client.query_frame(request_uri, response_uri, body, matcher),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(BigoError::Timeout),
        }
    }

    /// 停止后台任务并关闭连接。
    pub async fn close(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner.enabled.store(false, Ordering::SeqCst);
        self.inner.wake.notify_one();
        self.inner.closed_notify.notify_one();
        let active = lock_sync(&self.inner.active).take();
        if let Some(client) = active {
            client.close().await;
        }
        let handle = lock_sync(&self.inner.task).take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        self.inner
            .set_status(HubState::Stopped, false, 0, "BIGO Linkd 常驻连接已停止");
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        if !self.inner.closed.swap(true, Ordering::SeqCst) {
            self.inner.enabled.store(false, Ordering::SeqCst);
            self.inner.wake.notify_one();
            self.inner.closed_notify.notify_one();
            if let Some(handle) = lock_sync(&self.inner.task).take() {
                handle.abort();
            }
        }
    }
}

async fn run(inner: Arc<HubInner>) {
    let mut retry = HUB_MIN_RETRY_DELAY;
    loop {
        if inner.closed.load(Ordering::SeqCst) {
            break;
        }
        if !inner.enabled.load(Ordering::SeqCst) {
            inner.set_status(HubState::Idle, false, 0, "BIGO Linkd 常驻连接已休眠");
            tokio::select! {
                _ = inner.wake.notified() => continue,
                _ = inner.closed_notify.notified() => break,
            }
        }

        inner.set_status(HubState::Connecting, false, 0, "正在连接 BIGO Linkd");
        let device_id = lock_sync(&inner.device_id).clone();

        let session = match timeout(HUB_BOOTSTRAP_TIMEOUT, inner.source.session(&device_id)).await {
            Ok(Ok(session)) => session,
            Ok(Err(err)) => {
                inner.set_status(
                    HubState::Retrying,
                    false,
                    0,
                    format!("刷新 BIGO 票据失败：{err}"),
                );
                if wait_retry(&inner, &mut retry).await {
                    break;
                }
                continue;
            }
            Err(_) => {
                inner.set_status(HubState::Retrying, false, 0, "刷新 BIGO 票据超时");
                if wait_retry(&inner, &mut retry).await {
                    break;
                }
                continue;
            }
        };

        let client = match dial_session(&inner, session).await {
            Ok(client) => client,
            Err(err) => {
                inner.set_status(
                    HubState::Retrying,
                    false,
                    0,
                    format!("连接 BIGO Linkd 失败：{err}"),
                );
                if wait_retry(&inner, &mut retry).await {
                    break;
                }
                continue;
            }
        };

        if inner.closed.load(Ordering::SeqCst) {
            client.close().await;
            break;
        }

        *lock_sync(&inner.active) = Some(client.clone());
        inner.set_status(HubState::Connected, true, client.uid(), "BIGO Linkd 已连接");
        retry = HUB_MIN_RETRY_DELAY;

        tokio::select! {
            _ = client.wait_closed() => {}
            _ = inner.wake.notified() => {}
            _ = inner.closed_notify.notified() => {}
        }

        let stopping = inner.closed.load(Ordering::SeqCst);
        lock_sync(&inner.active).take();
        client.close().await;
        if stopping {
            break;
        }
        if !inner.enabled.load(Ordering::SeqCst) {
            continue;
        }
        inner.set_status(
            HubState::Retrying,
            false,
            0,
            "BIGO Linkd 连接中断，正在自动重连",
        );
        if wait_retry(&inner, &mut retry).await {
            break;
        }
    }

    lock_sync(&inner.active).take();
    inner.set_status(HubState::Stopped, false, 0, "BIGO Linkd 常驻连接已停止");
}

/// 等待退避时间；配置变化会重置退避并立即重连。返回 true 表示应停止。
async fn wait_retry(inner: &HubInner, retry: &mut Duration) -> bool {
    tokio::select! {
        _ = sleep(*retry) => {
            *retry = (*retry * 2).min(HUB_MAX_RETRY_DELAY);
            false
        }
        _ = inner.wake.notified() => {
            *retry = HUB_MIN_RETRY_DELAY;
            false
        }
        _ = inner.closed_notify.notified() => true,
    }
}

/// 按地址顺序尝试；IP 受限时换下一条，其它协议拒绝立即终止（对齐 `dialLinkd`）。
async fn dial_session(
    inner: &HubInner,
    session: Session,
) -> Result<Arc<dyn LinkdConnection>, BigoError> {
    session.validate()?;
    let mut failures = Vec::new();
    for raw in &session.linkd_addresses {
        let address = match parse_linkd_address(raw) {
            Ok(address) => address,
            Err(err) => {
                failures.push(format!("{raw}: {err}"));
                continue;
            }
        };
        match timeout(
            HUB_BOOTSTRAP_TIMEOUT,
            inner.dialer.dial(&address, session.clone()),
        )
        .await
        {
            Ok(Ok(client)) => return Ok(Arc::from(client)),
            Ok(Err(err)) => {
                // IP 受限是「换路由试试」；其它业务拒绝重试也没用。
                if matches!(err, BigoError::ProtocolRejected(_)) {
                    return Err(err);
                }
                failures.push(format!("{address}: {err}"));
            }
            Err(_) => failures.push(format!("{address}: 连接超时")),
        }
    }
    Err(BigoError::Connect(failures.join("; ")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::linkd::linkd_addresses;

    const TEST_UID: u32 = 777;

    type RecordedRequests = Arc<Mutex<Vec<(i32, i32, Vec<u8>)>>>;

    struct FixedSource {
        session: Session,
    }

    #[async_trait]
    impl SessionSource for FixedSource {
        async fn session(&self, _device_id: &str) -> Result<Session, BigoError> {
            Ok(self.session.clone())
        }
    }

    struct FakeConnection {
        uid: u32,
        closed: Notify,
        requests: RecordedRequests,
    }

    impl FakeConnection {
        fn new(uid: u32, requests: RecordedRequests) -> Self {
            Self {
                uid,
                closed: Notify::new(),
                requests,
            }
        }
    }

    #[async_trait]
    impl LinkdConnection for Arc<FakeConnection> {
        fn uid(&self) -> u32 {
            self.as_ref().uid
        }

        async fn query_frame(
            &self,
            request_uri: i32,
            response_uri: i32,
            body: Vec<u8>,
            matcher: MatchFn,
        ) -> Result<LinkdFrame, BigoError> {
            lock_sync(&self.requests).push((request_uri, response_uri, body.clone()));
            if matcher(&body) {
                Ok(LinkdFrame {
                    uri: response_uri,
                    status: 200,
                    body,
                })
            } else {
                Err(BigoError::ProtocolRejected(1))
            }
        }

        async fn wait_closed(&self) {
            self.closed.notified().await;
        }

        async fn close(&self) {
            self.closed.notify_one();
        }
    }

    struct FakeDialer {
        uid: u32,
        requests: RecordedRequests,
    }

    impl FakeDialer {
        fn new(uid: u32) -> (Self, RecordedRequests) {
            let requests = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    uid,
                    requests: requests.clone(),
                },
                requests,
            )
        }
    }

    #[async_trait]
    impl LinkdDialer for FakeDialer {
        async fn dial(
            &self,
            _address: &str,
            _session: Session,
        ) -> Result<Box<dyn LinkdConnection>, BigoError> {
            // 每次重连都返回全新连接（真实 dial 每次也建立新 TCP 会话）。
            Ok(Box::new(Arc::new(FakeConnection::new(
                self.uid,
                self.requests.clone(),
            ))))
        }
    }

    fn test_session() -> Session {
        Session {
            uid: TEST_UID,
            username: "viewer".to_string(),
            cookie: b"cookie".to_vec(),
            device_id: "device".to_string(),
            linkd_addresses: linkd_addresses(&[]),
        }
    }

    async fn wait_connected(hub: &Hub) {
        for _ in 0..500 {
            if hub.status().connected {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("Hub 未在预期时间内连接：{:?}", hub.status());
    }

    #[tokio::test]
    async fn hub_routes_query_account_through_shared_connection() {
        let source = Arc::new(FixedSource {
            session: test_session(),
        });
        let (dialer, requests) = FakeDialer::new(TEST_UID);
        let hub = Hub::new(source, Arc::new(dialer), "device");
        wait_connected(&hub).await;

        let status = hub.status();
        assert_eq!(status.state, HubState::Connected);
        assert_eq!(status.uid, TEST_UID);

        let matcher: MatchFn = Arc::new(|body: &[u8]| {
            body.len() >= 4 && u32::from_le_bytes([body[0], body[1], body[2], body[3]]) == 7
        });
        let response = hub
            .query_account(900_001, 900_002, move |uid| {
                assert_eq!(uid, TEST_UID);
                (7u32.to_le_bytes().to_vec(), matcher)
            })
            .await
            .unwrap();
        assert_eq!(response.uri, 900_002);
        assert_eq!(
            u32::from_le_bytes(response.body[..4].try_into().unwrap()),
            7
        );

        {
            let requests = lock_sync(&requests);
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].0, 900_001);
            assert_eq!(requests[0].1, 900_002);
        }

        hub.close().await;
        assert_eq!(hub.status().state, HubState::Stopped);
        assert!(!hub.status().connected);
    }

    #[tokio::test]
    async fn hub_returns_no_connection_before_connecting() {
        struct FailingSource;

        #[async_trait]
        impl SessionSource for FailingSource {
            async fn session(&self, _device_id: &str) -> Result<Session, BigoError> {
                Err(BigoError::InvalidSession)
            }
        }

        let source = Arc::new(FailingSource);
        let dialer = FakeDialer::new(TEST_UID).0;
        let hub = Hub::new(source, Arc::new(dialer), "device");
        // 让后台任务至少跑一轮失败。
        sleep(Duration::from_millis(50)).await;
        assert_eq!(
            hub.query_account(1, 2, |_| (Vec::new(), Arc::new(|_: &[u8]| true)))
                .await
                .unwrap_err(),
            BigoError::NoConnection
        );
        assert!(!hub.status().connected);
        hub.close().await;
    }

    #[tokio::test]
    async fn hub_can_sleep_and_wake_with_enabled_flag() {
        let source = Arc::new(FixedSource {
            session: test_session(),
        });
        let dialer = FakeDialer::new(TEST_UID).0;
        let hub = Hub::new(source, Arc::new(dialer), "device");
        wait_connected(&hub).await;

        hub.set_enabled(false);
        for _ in 0..500 {
            if hub.status().state == HubState::Idle {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(hub.status().state, HubState::Idle);
        assert!(!hub.status().connected);

        hub.set_enabled(true);
        wait_connected(&hub).await;
        hub.close().await;
    }
}
