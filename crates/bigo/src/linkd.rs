//! BIGO 私有 Linkd 协议：帧层之上的 RSA 交换、RC4 会话、prepare/login 与查询复用。
//!
//! 常量、握手字段顺序、查询路由规则均逐条对齐
//! `refs/bigo-live-recorder/internal/bigolistener/protocol.go` 与 `session.go`。
//!
//! 单连接模型：
//! - 写方向由一把异步锁串行化，RC4 发送密钥流只在该锁内推进；
//! - 读方向只有一个 reader：登录阶段由 `login` 直接读，登录成功后由后台
//!   reader 任务独占，查询响应在 reader 内按 `response_uri + matcher` 分发；
//! - 写失败或读失败都会立即关闭连接（RC4 是流密码，错位后不能继续）。

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rand::rngs::OsRng;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, Mutex as AsyncMutex, Notify};
use tokio::time::timeout;

use crate::crypto::{legacy_exchange_request, read_exchange_response, Rc4State, RsaKey};
use crate::error::BigoError;
use crate::wire::{
    marshal_frame, parse_frame, LinkdFrame, WireReader, WireWriter, LINKD_HEADER_LEN,
    MAX_FRAME_SIZE,
};

/// 交换 RSA 公钥（客户端 → 服务端）。
pub const URI_ENCRYPT_EXCHANGE_KEY: i32 = 5636;
/// 交换 RSA 公钥响应。
pub const URI_ENCRYPT_EXCHANGE_KEY_RES: i32 = 5892;
/// prepare-login 请求。
pub const URI_PREPARE_LOGIN: i32 = 512279;
/// prepare-login 响应。
pub const URI_PREPARE_LOGIN_RES: i32 = 512535;
/// 第二阶段 login 请求。
pub const URI_LOGIN: i32 = 512791;
/// 第二阶段 login 响应。
pub const URI_LOGIN_RES: i32 = 513047;
/// 心跳。
pub const URI_PING: i32 = 791;
/// AddFollow。
pub const URI_ADD_FOLLOW: i32 = 845341;
/// AddFollow 响应。
pub const URI_ADD_FOLLOW_RES: i32 = 845597;
/// SetLiveNotice。
pub const URI_SET_LIVE_NOTICE: i32 = 1007901;
/// SetLiveNotice 响应。
pub const URI_SET_LIVE_NOTICE_RES: i32 = 1008157;
/// GetAuthToken。
pub const URI_GET_AUTH_TOKEN: i32 = 527389;
/// GetAuthToken 响应。
pub const URI_GET_AUTH_TOKEN_RES: i32 = 527645;
/// live-start 推送。
pub const URI_LIVE_START_NOTIFY: i32 = 524823;
/// live-start 推送 ACK。
pub const URI_LIVE_START_NOTIFY_ACK: i32 = 525079;
/// NewLive 推送。
pub const URI_NEW_LIVE_NOTIFY: i32 = 525335;

/// 正常响应状态码。
pub const PROTOCOL_STATUS_OK: i16 = 200;
/// QueryAccount 的 appID。
pub const PROTOCOL_APP_ID: i32 = 60;
/// prepare-login「源 IP 受限」业务码。
pub const PROTOCOL_PREPARE_IP_RESTRICTED: i32 = 10;
/// AddFollow「已关注」业务码。
pub const PROTOCOL_FOLLOW_ALREADY_ACTIVE: i32 = 8;
/// 单帧上限。
pub const MAX_FRAME_LEN: usize = MAX_FRAME_SIZE;
/// Linkd 读写超时。
pub const LINKD_IO_TIMEOUT: Duration = Duration::from_secs(15);
/// 心跳间隔。
pub const LINKD_PING_EVERY: Duration = Duration::from_secs(20);
/// 空闲判定（3 个心跳周期）。
pub const LINKD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// legacy RSA 位数。
pub const LEGACY_RSA_KEY_BITS: usize = 512;
/// legacy RSA 公钥指数。
pub const LEGACY_RSA_EXPONENT: u32 = 65537;
/// 前台客户端状态。
pub const LINKD_FOREGROUND_STATUS: i16 = 0;
/// 单连接上的待处理查询上限。
pub const MAX_PENDING_QUERIES: usize = 64;
/// 默认 Linkd 路由（参考 `session.go` 的已知原生路由）。
pub const DEFAULT_LINKD_ADDRESSES: [&str; 2] = ["164.90.67.6:54953", "164.90.64.60:1299"];

/// 查询响应匹配器：在唯一 reader 上同步执行，必须快速且不能阻塞。
pub type MatchFn = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

/// 一个临时消息会话（不是持久化账号文档）。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Session {
    /// BIGO 数字 uid。
    pub uid: u32,
    /// 用户名。
    pub username: String,
    /// 网页票据（cookie / uniqid）。
    pub cookie: Vec<u8>,
    /// 设备标识。
    pub device_id: String,
    /// Linkd 路由候选。
    pub linkd_addresses: Vec<String>,
}

// 手写 Debug：cookie 是凭据，任何 `{:?}` 都不能把它带进日志。
impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("uid", &self.uid)
            .field("username_len", &self.username.len())
            .field("cookie_len", &self.cookie.len())
            .field("device_id_len", &self.device_id.len())
            .field("linkd_addresses", &self.linkd_addresses.len())
            .finish()
    }
}

impl Session {
    /// 校验会话是否具备可用的真实账号身份。
    ///
    /// 对齐参考 `session.go:40-56`：
    /// - uid 非 0、用户名非空；
    /// - cookie 非空且不超过 65535 字节；
    /// - deviceId 非空且用户名/设备号不超过 65535；
    /// - 至少有一个可解析的 Linkd 地址。
    pub fn validate(&self) -> Result<(), BigoError> {
        if self.uid == 0 || self.username.trim().is_empty() {
            return Err(BigoError::InvalidSession);
        }
        if self.cookie.is_empty() || self.cookie.len() > 65535 {
            return Err(BigoError::InvalidSession);
        }
        if self.device_id.trim().is_empty()
            || self.device_id.len() > 65535
            || self.username.len() > 65535
        {
            return Err(BigoError::InvalidSession);
        }
        if !self
            .linkd_addresses
            .iter()
            .any(|value| parse_linkd_address(value).is_ok())
        {
            return Err(BigoError::InvalidSession);
        }
        Ok(())
    }
}

/// 把服务端 advertised 路由放在前面，再补默认路由；去重并校验 host:port。
///
/// 对齐参考 `LinkdAddresses`：advertised 可能为空，默认两条原生路由必须保留。
pub fn linkd_addresses(advertised: &[String]) -> Vec<String> {
    let mut candidates: Vec<String> = advertised.to_vec();
    candidates.extend(
        DEFAULT_LINKD_ADDRESSES
            .iter()
            .map(|value| value.to_string()),
    );
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    for candidate in candidates {
        if let Ok(address) = parse_linkd_address(&candidate) {
            if seen.insert(address.clone()) {
                result.push(address);
            }
        }
    }
    result
}

/// 解析 `host:port`，去掉前导 `/` 并校验端口范围。
///
/// 对齐 Go `net.SplitHostPort` + `strconv.Atoi`：IPv6 必须写成 `[addr]:port`，
/// 输出时也保持方括号形式。
pub fn parse_linkd_address(value: &str) -> Result<String, BigoError> {
    let trimmed = value.trim();
    let trimmed = trimmed.strip_prefix('/').unwrap_or(trimmed);
    if trimmed.is_empty() {
        return Err(BigoError::InvalidAddress);
    }
    let (host, port_text) = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err(BigoError::InvalidAddress);
        };
        let Some(port) = tail.strip_prefix(':') else {
            return Err(BigoError::InvalidAddress);
        };
        (host, port)
    } else {
        let Some((host, port)) = trimmed.rsplit_once(':') else {
            return Err(BigoError::InvalidAddress);
        };
        // 未加方括号的 IPv6 在 Go 里也会被 SplitHostPort 拒绝。
        if host.contains(':') {
            return Err(BigoError::InvalidAddress);
        }
        (host, port)
    };
    let host = host.trim();
    if host.is_empty() {
        return Err(BigoError::InvalidAddress);
    }
    let port: u16 = port_text.parse().map_err(|_| BigoError::InvalidAddress)?;
    if port == 0 {
        return Err(BigoError::InvalidAddress);
    }
    if host.contains(':') {
        Ok(format!("[{host}]:{port}"))
    } else {
        Ok(format!("{host}:{port}"))
    }
}

fn lock_sync<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn map_io(err: std::io::Error, context: &str) -> BigoError {
    if err.kind() == std::io::ErrorKind::UnexpectedEof {
        BigoError::Eof
    } else {
        BigoError::Io(format!("{context}: {err}"))
    }
}

fn initial_sequence() -> u32 {
    vigilrec_config::clock::wall_nanos() as u32
}

struct ReaderState<T> {
    read: ReadHalf<T>,
    cipher: Rc4State,
    plain: Vec<u8>,
}

struct WriterState<T> {
    write: WriteHalf<T>,
    cipher: Rc4State,
}

struct PendingQuery {
    id: u64,
    matcher: MatchFn,
    result: oneshot::Sender<Result<LinkdFrame, BigoError>>,
}

#[derive(Default)]
struct PendingState {
    queries: HashMap<i32, Vec<PendingQuery>>,
    closed: bool,
}

impl PendingState {
    fn total(&self) -> usize {
        self.queries.values().map(Vec::len).sum()
    }
}

struct Shared<T: AsyncRead + AsyncWrite + Unpin> {
    read: AsyncMutex<ReaderState<T>>,
    write: AsyncMutex<WriterState<T>>,
    pending: Mutex<PendingState>,
    seq: AtomicU32,
    session: Session,
    closed: AtomicBool,
    closed_notify: Notify,
    reader: Mutex<Option<tokio::task::JoinHandle<()>>>,
    next_query_id: AtomicU64,
}

impl<T: AsyncRead + AsyncWrite + Unpin> Shared<T> {
    /// 关闭连接并把所有未完成查询立即置为 `NoConnection`（对齐参考 `Close`）。
    fn mark_closed(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let mut pending = lock_sync(&self.pending);
            pending.closed = true;
            for (_, requests) in pending.queries.drain() {
                for request in requests {
                    let _ = request.result.send(Err(BigoError::NoConnection));
                }
            }
        }
        self.closed_notify.notify_one();
    }

    fn next_sequence(&self) -> u32 {
        loop {
            let sequence = self.seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            if sequence != 0 {
                return sequence;
            }
        }
    }

    async fn read_frame(&self) -> Result<LinkdFrame, BigoError> {
        let mut state = self.read.lock().await;
        loop {
            if state.plain.len() >= 4 {
                let length = u32::from_le_bytes([
                    state.plain[0],
                    state.plain[1],
                    state.plain[2],
                    state.plain[3],
                ]) as usize;
                if length < LINKD_HEADER_LEN {
                    return Err(BigoError::InvalidFrame);
                }
                if length > MAX_FRAME_LEN {
                    return Err(BigoError::FrameTooLarge);
                }
                if state.plain.len() >= length {
                    let raw: Vec<u8> = state.plain.drain(..length).collect();
                    return parse_frame(&raw);
                }
            }
            let mut chunk = [0u8; 32 * 1024];
            let read = state
                .read
                .read(&mut chunk)
                .await
                .map_err(|err| map_io(err, "read BIGO Linkd frame"))?;
            if read == 0 {
                return Err(BigoError::Eof);
            }
            state.cipher.apply(&mut chunk[..read]);
            state.plain.extend_from_slice(&chunk[..read]);
        }
    }

    async fn send_frame(&self, uri: i32, body: &[u8]) -> Result<(), BigoError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(BigoError::NoConnection);
        }
        let mut writer = self.write.lock().await;
        if self.closed.load(Ordering::SeqCst) {
            return Err(BigoError::NoConnection);
        }
        let mut encrypted = marshal_frame(uri, body);
        writer.cipher.apply(&mut encrypted);
        // 流密码推进后若写失败（含 future 被取消），连接必须关闭；
        // 否则后续帧的密钥流位置与服务端不一致。
        let mut guard = WriteCloseGuard {
            shared: self,
            completed: false,
        };
        // 对齐参考 `SetWriteDeadline(linkdIOTimeout)`：写方向也必须有上界。
        match timeout(LINKD_IO_TIMEOUT, writer.write.write_all(&encrypted)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(map_io(err, "write BIGO Linkd frame")),
            Err(_) => return Err(BigoError::Timeout),
        }
        guard.completed = true;
        Ok(())
    }

    fn route_frame(&self, frame: LinkdFrame) {
        let mut pending = lock_sync(&self.pending);
        let Some(requests) = pending.queries.get_mut(&frame.uri) else {
            return;
        };
        // matcher 在唯一 reader 上执行，必须快速；匹配失败则继续等待下一条。
        let Some(position) = requests
            .iter()
            .position(|request| (request.matcher)(&frame.body))
        else {
            return;
        };
        let request = requests.remove(position);
        if requests.is_empty() {
            pending.queries.remove(&frame.uri);
        }
        drop(pending);
        let _ = request.result.send(Ok(frame));
    }
}

struct WriteCloseGuard<'a, T: AsyncRead + AsyncWrite + Unpin> {
    shared: &'a Shared<T>,
    completed: bool,
}

impl<T: AsyncRead + AsyncWrite + Unpin> Drop for WriteCloseGuard<'_, T> {
    fn drop(&mut self) {
        if !self.completed {
            self.shared.mark_closed();
        }
    }
}

struct PendingGuard<'a, T: AsyncRead + AsyncWrite + Unpin> {
    shared: &'a Shared<T>,
    response_uri: i32,
    id: u64,
}

impl<T: AsyncRead + AsyncWrite + Unpin> Drop for PendingGuard<'_, T> {
    fn drop(&mut self) {
        // 查询正常完成时 reader 已经摘除；被外层 timeout 取消时这里兜底摘除，
        // 防止迟到的响应错误地完成下一次同 URI 查询。
        let mut pending = lock_sync(&self.shared.pending);
        if let Some(requests) = pending.queries.get_mut(&self.response_uri) {
            if let Some(position) = requests.iter().position(|request| request.id == self.id) {
                requests.remove(position);
            }
            if requests.is_empty() {
                pending.queries.remove(&self.response_uri);
            }
        }
    }
}

/// 一条已认证的 Linkd 连接。
///
/// `T` 泛型化 I/O 以便单测用 `tokio::io::duplex` 模拟服务端；生产环境为
/// `tokio::net::TcpStream`。
pub struct LinkdClient<T: AsyncRead + AsyncWrite + Unpin> {
    shared: Arc<Shared<T>>,
}

impl<T: AsyncRead + AsyncWrite + Unpin> Clone for LinkdClient<T> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin> LinkdClient<T> {
    /// 用现成 I/O 构造客户端。
    ///
    /// `send_key` 用于加密客户端写出的帧，`recv_key` 用于解密服务端写回的帧；
    /// 生产环境两者都是 RSA 交换得到的同一个会话密钥，但 RC4 状态必须独立。
    pub fn new(
        io: T,
        session: Session,
        send_key: &[u8],
        recv_key: &[u8],
    ) -> Result<Self, BigoError> {
        let (read, write) = tokio::io::split(io);
        let shared = Arc::new(Shared {
            read: AsyncMutex::new(ReaderState {
                read,
                cipher: Rc4State::new(recv_key)?,
                plain: Vec::new(),
            }),
            write: AsyncMutex::new(WriterState {
                write,
                cipher: Rc4State::new(send_key)?,
            }),
            pending: Mutex::new(PendingState::default()),
            seq: AtomicU32::new(initial_sequence()),
            session,
            closed: AtomicBool::new(false),
            closed_notify: Notify::new(),
            reader: Mutex::new(None),
            next_query_id: AtomicU64::new(0),
        });
        Ok(Self { shared })
    }

    /// 当前会话。
    pub fn session(&self) -> &Session {
        &self.shared.session
    }

    /// 当前账号 uid。
    pub fn uid(&self) -> u32 {
        self.shared.session.uid
    }

    /// 连接是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    /// 下一个 Linkd 序号；0 保留。
    pub fn next_sequence(&self) -> u32 {
        self.shared.next_sequence()
    }

    /// 启动唯一 reader 任务（必须在 Tokio runtime 内调用）。
    ///
    /// 登录阶段必须在这之前完成，否则 reader 与 `login` 会争用读方向。
    pub fn start_reader(&self)
    where
        T: Send + 'static,
    {
        if self.shared.closed.load(Ordering::SeqCst) {
            return;
        }
        let mut slot = lock_sync(&self.shared.reader);
        if slot.is_some() {
            return;
        }
        let shared = self.shared.clone();
        *slot = Some(vigilrec_task::TaskSet::process_global().spawn(
            "bigo-linkd-reader",
            async move { reader_loop(shared).await },
        ));
    }

    /// 关闭连接并停止 reader。
    pub async fn close(&self) {
        self.shared.mark_closed();
        let handle = lock_sync(&self.shared.reader).take();
        if let Some(handle) = handle {
            handle.abort();
        }
    }

    /// 等待连接被关闭（读/写失败、空闲超时或显式 `close`）。
    pub async fn wait_closed(&self) {
        if self.shared.closed.load(Ordering::SeqCst) {
            return;
        }
        self.shared.closed_notify.notified().await;
    }

    /// 在已认证连接上发一个查询并等待匹配响应。
    ///
    /// 同一连接可并发多条查询；响应由唯一 reader 按 `response_uri + matcher`
    /// 路由。`matcher` 必须能在 reader 上快速返回，不能调用回 Hub。
    pub async fn query(
        &self,
        request_uri: i32,
        response_uri: i32,
        body: Vec<u8>,
        matcher: MatchFn,
    ) -> Result<LinkdFrame, BigoError> {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(BigoError::NoConnection);
        }
        let (sender, receiver) = oneshot::channel();
        let id = self
            .shared
            .next_query_id
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        {
            let mut pending = lock_sync(&self.shared.pending);
            if pending.closed {
                return Err(BigoError::NoConnection);
            }
            if pending.total() >= MAX_PENDING_QUERIES {
                return Err(BigoError::TooManyPendingQueries);
            }
            pending
                .queries
                .entry(response_uri)
                .or_default()
                .push(PendingQuery {
                    id,
                    matcher,
                    result: sender,
                });
        }
        let _guard = PendingGuard {
            shared: &self.shared,
            response_uri,
            id,
        };
        self.shared.send_frame(request_uri, &body).await?;
        match receiver.await {
            Ok(result) => result,
            Err(_) => Err(BigoError::NoConnection),
        }
    }

    /// 发送一次心跳（对齐参考 `sendPing`：`i16 0` + `u32 seq`）。
    pub async fn ping(&self) -> Result<(), BigoError> {
        let mut body = WireWriter::new();
        body.i16(0);
        body.u32(self.next_sequence());
        self.shared.send_frame(URI_PING, body.as_slice()).await
    }

    /// 两阶段登录：prepare-login 校验账号与 IP 限制，再发 country="CN"。
    ///
    /// 字段顺序逐条对齐参考 `protocol.go:760-788` 与 `login_test.go:138-163`。
    pub async fn login(&self) -> Result<(), BigoError> {
        let session = &self.shared.session;
        session.validate()?;

        let body = login_body(session);
        self.shared
            .send_frame(URI_PREPARE_LOGIN, body.as_slice())
            .await?;

        let response = timeout(LINKD_IO_TIMEOUT, self.await_uri(URI_PREPARE_LOGIN_RES))
            .await
            .map_err(|_| BigoError::Timeout)??;
        let mut reader = WireReader::new(&response.body);
        let response_uid = reader.i32()?;
        let result = reader.i32()?;
        if result != i32::from(PROTOCOL_STATUS_OK) {
            if result == PROTOCOL_PREPARE_IP_RESTRICTED {
                return Err(BigoError::IpRestricted);
            }
            return Err(BigoError::ProtocolRejected(result));
        }
        if response_uid as u32 != session.uid {
            return Err(BigoError::UidMismatch);
        }

        let mut second = WireWriter::new();
        second.string("CN");
        self.shared.send_frame(URI_LOGIN, second.as_slice()).await?;

        let response = timeout(LINKD_IO_TIMEOUT, self.await_uri(URI_LOGIN_RES))
            .await
            .map_err(|_| BigoError::Timeout)??;
        let result = WireReader::new(&response.body).i32()?;
        if result != 0 && result != i32::from(PROTOCOL_STATUS_OK) {
            return Err(BigoError::ProtocolRejected(result));
        }
        Ok(())
    }

    async fn await_uri(&self, uri: i32) -> Result<LinkdFrame, BigoError> {
        loop {
            let frame = self.shared.read_frame().await?;
            if frame.uri == uri {
                return Ok(frame);
            }
        }
    }
}

fn login_body(session: &Session) -> WireWriter {
    let mut body = WireWriter::with_capacity(128);
    body.u32(session.uid);
    body.blob(&session.cookie);
    // Web 票据必须使用 web login secret "0"，不能使用 Android secret。
    body.string("0");
    body.string(&session.username);
    body.string(&session.device_id);
    body.i32(0);
    body.i16(LINKD_FOREGROUND_STATUS);
    body.i16(0);
    body.i32(0);
    body.i8(0);
    body.i32(0);
    body.i16(0);
    body.i8(0);
    body.i16(0);
    // 原生客户端类型 1（web 类型 7 只验证认证，不保证直播推送归属）。
    body.i8(1);
    body.i16(0);
    body.i32(0);
    body.i16(0);
    body.i32(0);
    body.string("");
    body.string("");
    body.string("CN");
    body.blob(&[]);
    body.u32(0);
    body.empty_string_map();
    body
}

async fn reader_loop<T: AsyncRead + AsyncWrite + Unpin + Send + 'static>(shared: Arc<Shared<T>>) {
    let mut last_received = vigilrec_config::clock::mono();
    let mut next_ping = last_received + LINKD_PING_EVERY;
    loop {
        if shared.closed.load(Ordering::SeqCst) {
            break;
        }
        // 1s 读超时：既响应用户关闭，也驱动心跳与空闲检测。
        match timeout(Duration::from_secs(1), shared.read_frame()).await {
            Ok(Ok(frame)) => {
                last_received = vigilrec_config::clock::mono();
                shared.route_frame(frame);
            }
            Ok(Err(_error)) => {
                shared.mark_closed();
                break;
            }
            Err(_) => {
                if last_received.elapsed() >= LINKD_IDLE_TIMEOUT {
                    shared.mark_closed();
                    break;
                }
                if vigilrec_config::clock::mono() >= next_ping {
                    let mut body = WireWriter::new();
                    body.i16(0);
                    body.u32(shared.next_sequence());
                    if shared.send_frame(URI_PING, body.as_slice()).await.is_err() {
                        shared.mark_closed();
                        break;
                    }
                    next_ping = vigilrec_config::clock::mono() + LINKD_PING_EVERY;
                }
            }
        }
    }
    shared.mark_closed();
}

/// 建立真实 TCP 连接并完成 RSA 交换 + 登录。
///
/// `dial` 是注入点：P1-2 使用直连；后续代理/隧道只需替换 dial 实现。
pub async fn connect<T, F, Fut>(
    address: String,
    session: Session,
    dial: F,
) -> Result<LinkdClient<T>, BigoError>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, BigoError>>,
{
    session.validate()?;
    let mut io = timeout(LINKD_IO_TIMEOUT, dial(address))
        .await
        .map_err(|_| BigoError::Timeout)??;

    let key = RsaKey::generate()?;
    let mut rng = OsRng;
    let request = legacy_exchange_request(&key, &mut rng)?;
    timeout(LINKD_IO_TIMEOUT, io.write_all(&request))
        .await
        .map_err(|_| BigoError::Timeout)?
        .map_err(|err| map_io(err, "write BIGO exchange request"))?;

    let session_key = timeout(LINKD_IO_TIMEOUT, read_exchange_response(&mut io, &key))
        .await
        .map_err(|_| BigoError::Timeout)??;

    let client = LinkdClient::new(io, session, &session_key, &session_key)?;
    timeout(LINKD_IO_TIMEOUT, client.login())
        .await
        .map_err(|_| BigoError::Timeout)??;
    client.start_reader();
    Ok(client)
}

/// 直连 `address` 并完成登录（代理留给后续阶段）。
pub async fn connect_tcp(
    address: &str,
    session: Session,
) -> Result<LinkdClient<TcpStream>, BigoError> {
    let target = address.to_string();
    connect(target, session, |address| async move {
        TcpStream::connect(&address)
            .await
            .map_err(|err| BigoError::Io(format!("connect {address}: {err}")))
    })
    .await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    fn test_session() -> Session {
        Session {
            uid: 900_000_002,
            username: "viewer-account".to_string(),
            cookie: b"uniqid-cookie".to_vec(),
            device_id: "device-123".to_string(),
            linkd_addresses: linkd_addresses(&[]),
        }
    }

    fn peer_key() -> &'static [u8] {
        b"bigo-test-key"
    }

    struct Peer {
        io: DuplexStream,
        send: Rc4State,
        recv: Rc4State,
    }

    impl Peer {
        fn new(io: DuplexStream, key: &[u8]) -> Self {
            Self {
                io,
                send: Rc4State::new(key).unwrap(),
                recv: Rc4State::new(key).unwrap(),
            }
        }

        async fn read_frame(&mut self) -> LinkdFrame {
            let mut length_bytes = [0u8; 4];
            self.io.read_exact(&mut length_bytes).await.unwrap();
            self.recv.apply(&mut length_bytes);
            let length = u32::from_le_bytes(length_bytes) as usize;
            assert!(length >= LINKD_HEADER_LEN);
            let mut rest = vec![0u8; length - 4];
            self.io.read_exact(&mut rest).await.unwrap();
            self.recv.apply(&mut rest);
            let mut raw = length_bytes.to_vec();
            raw.extend_from_slice(&rest);
            parse_frame(&raw).unwrap()
        }

        async fn send_frame(&mut self, uri: i32, body: &[u8]) {
            let mut frame = marshal_frame(uri, body);
            self.send.apply(&mut frame);
            self.io.write_all(&frame).await.unwrap();
        }
    }

    #[tokio::test]
    async fn login_uses_web_ticket_and_verified_native_identity() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let session = test_session();
        let key = peer_key();
        let client = LinkdClient::new(client_io, session.clone(), key, key).unwrap();

        let server = tokio::spawn(async move {
            let mut peer = Peer::new(server_io, key);
            let frame = peer.read_frame().await;
            assert_eq!(frame.uri, URI_PREPARE_LOGIN);

            let mut reader = WireReader::new(&frame.body);
            let uid = reader.i32().unwrap();
            let cookie = reader.blob().unwrap();
            let secret = reader.string().unwrap();
            let username = reader.string().unwrap();
            let device_id = reader.string().unwrap();
            assert_eq!(uid as u32, session.uid);
            assert_eq!(cookie, session.cookie);
            assert_eq!(secret, "0");
            assert_eq!(username, session.username);
            assert_eq!(device_id, session.device_id);

            let identity = reader.take(25).unwrap();
            let mut want_identity = [0u8; 25];
            want_identity[22] = 1; // 原生客户端类型；其余 identity 字段为 0
            assert_eq!(identity, want_identity);

            let ip = reader.i32().unwrap();
            let proxy = reader.u16().unwrap();
            let stamp = reader.i32().unwrap();
            let mcc = reader.string().unwrap();
            let mnc = reader.string().unwrap();
            let country = reader.string().unwrap();
            let security = reader.blob().unwrap();
            let uuid = reader.i32().unwrap();
            let extra = reader.i32().unwrap();
            assert_eq!(ip, 0);
            assert_eq!(proxy, 0);
            assert_eq!(stamp, 0);
            assert_eq!(mcc, "");
            assert_eq!(mnc, "");
            assert_eq!(country, "CN");
            assert!(security.is_empty());
            assert_eq!(uuid, 0);
            assert_eq!(extra, 0);
            assert_eq!(reader.remaining(), 0);

            let mut response = WireWriter::new();
            response.u32(session.uid);
            response.i32(i32::from(PROTOCOL_STATUS_OK));
            peer.send_frame(URI_PREPARE_LOGIN_RES, response.as_slice())
                .await;

            let frame = peer.read_frame().await;
            assert_eq!(frame.uri, URI_LOGIN);
            let mut reader = WireReader::new(&frame.body);
            assert_eq!(reader.string().unwrap(), "CN");
            assert_eq!(reader.remaining(), 0);

            let mut response = WireWriter::new();
            response.i32(0);
            peer.send_frame(URI_LOGIN_RES, response.as_slice()).await;
        });

        client.login().await.unwrap();
        server.await.unwrap();
    }

    async fn login_rejection(prepare: i32, login: i32, response_uid_delta: i32) -> BigoError {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let session = test_session();
        let key = peer_key();
        let client = LinkdClient::new(client_io, session.clone(), key, key).unwrap();
        let server = tokio::spawn(async move {
            let mut peer = Peer::new(server_io, key);
            let _ = peer.read_frame().await;
            let mut response = WireWriter::new();
            response.u32((session.uid as i32 + response_uid_delta) as u32);
            response.i32(prepare);
            peer.send_frame(URI_PREPARE_LOGIN_RES, response.as_slice())
                .await;
            // prepare 拒绝或 uid 不一致时客户端不会发第二阶段，服务端不能等待。
            if prepare != i32::from(PROTOCOL_STATUS_OK) || response_uid_delta != 0 {
                return;
            }
            let _ = peer.read_frame().await;
            let mut response = WireWriter::new();
            response.i32(login);
            peer.send_frame(URI_LOGIN_RES, response.as_slice()).await;
        });
        let error = client.login().await.unwrap_err();
        server.await.unwrap();
        error
    }

    #[tokio::test]
    async fn login_maps_ip_restriction_and_rejection() {
        assert_eq!(
            login_rejection(PROTOCOL_PREPARE_IP_RESTRICTED, 0, 0).await,
            BigoError::IpRestricted
        );
        assert_eq!(
            login_rejection(9, 0, 0).await,
            BigoError::ProtocolRejected(9)
        );
        assert_eq!(
            login_rejection(i32::from(PROTOCOL_STATUS_OK), 9, 0).await,
            BigoError::ProtocolRejected(9)
        );
        assert_eq!(
            login_rejection(i32::from(PROTOCOL_STATUS_OK), 0, 1).await,
            BigoError::UidMismatch
        );
    }

    fn sequence_body(sequence: u32) -> Vec<u8> {
        sequence.to_le_bytes().to_vec()
    }

    fn sequence_matcher(sequence: u32) -> MatchFn {
        Arc::new(move |body: &[u8]| {
            body.len() >= 4 && u32::from_le_bytes([body[0], body[1], body[2], body[3]]) == sequence
        })
    }

    #[tokio::test]
    async fn concurrent_queries_are_routed_by_response_uri_and_sequence() {
        const REQUEST_URI: i32 = 900_001;
        const RESPONSE_URI: i32 = 900_002;

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let session = test_session();
        let key = peer_key();
        let client = Arc::new(LinkdClient::new(client_io, session, key, key).unwrap());
        client.start_reader();

        let server = tokio::spawn(async move {
            let mut peer = Peer::new(server_io, key);
            let first = peer.read_frame().await;
            let second = peer.read_frame().await;
            assert_eq!(first.uri, REQUEST_URI);
            assert_eq!(second.uri, REQUEST_URI);
            // 故意反序回复，验证 reader 不是按 FIFO 把响应塞给第一个查询。
            for frame in [&second, &first] {
                peer.send_frame(RESPONSE_URI, &frame.body).await;
            }
        });

        let first = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .query(
                        REQUEST_URI,
                        RESPONSE_URI,
                        sequence_body(11),
                        sequence_matcher(11),
                    )
                    .await
            })
        };
        let second = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .query(
                        REQUEST_URI,
                        RESPONSE_URI,
                        sequence_body(22),
                        sequence_matcher(22),
                    )
                    .await
            })
        };

        let first = timeout(Duration::from_secs(2), first)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let second = timeout(Duration::from_secs(2), second)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        server.await.unwrap();

        assert_eq!(u32::from_le_bytes(first.body[..4].try_into().unwrap()), 11);
        assert_eq!(u32::from_le_bytes(second.body[..4].try_into().unwrap()), 22);
        client.close().await;
    }

    #[tokio::test]
    async fn query_rejects_when_connection_is_closed() {
        let (client_io, server_io) = tokio::io::duplex(1024);
        let client = LinkdClient::new(client_io, test_session(), peer_key(), peer_key()).unwrap();
        drop(server_io);
        client.close().await;
        let error = client
            .query(1, 2, sequence_body(7), sequence_matcher(7))
            .await
            .unwrap_err();
        assert_eq!(error, BigoError::NoConnection);
    }

    #[test]
    fn linkd_addresses_prefers_advertised_and_appends_defaults() {
        let advertised = vec![
            " /relay.example:443 ".to_string(),
            "relay.example:443".to_string(),
            "not-an-address".to_string(),
            "164.90.67.6:54953".to_string(),
        ];
        let addresses = linkd_addresses(&advertised);
        assert_eq!(addresses[0], "relay.example:443");
        assert_eq!(addresses[1], "164.90.67.6:54953");
        assert_eq!(addresses[2], "164.90.64.60:1299");
        assert_eq!(addresses.len(), 3);
    }

    #[test]
    fn parse_linkd_address_validates_host_and_port() {
        assert_eq!(
            parse_linkd_address("/host.example:1234").unwrap(),
            "host.example:1234"
        );
        assert_eq!(
            parse_linkd_address("[2001:db8::1]:443").unwrap(),
            "[2001:db8::1]:443"
        );
        for invalid in [
            "",
            "host",
            "host:",
            ":80",
            "host:0",
            "host:65536",
            "2001:db8::1:443",
        ] {
            assert!(parse_linkd_address(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn session_validation_matches_reference_rules() {
        let mut session = test_session();
        assert!(session.validate().is_ok());

        session.uid = 0;
        assert_eq!(session.validate(), Err(BigoError::InvalidSession));
        session.uid = 1;

        session.username.clear();
        assert_eq!(session.validate(), Err(BigoError::InvalidSession));
        session.username = "user".to_string();

        session.cookie.clear();
        assert_eq!(session.validate(), Err(BigoError::InvalidSession));
        session.cookie = b"cookie".to_vec();

        session.device_id.clear();
        assert_eq!(session.validate(), Err(BigoError::InvalidSession));
        session.device_id = "device".to_string();

        session.linkd_addresses = vec!["bad".to_string()];
        assert_eq!(session.validate(), Err(BigoError::InvalidSession));
    }

    #[test]
    fn login_body_identity_is_25_bytes_with_native_flag_at_22() {
        let body = login_body(&test_session());
        let bytes = body.as_slice();
        // 跳过 uid(4) + 两个 blobs/一个 string + username + deviceId。
        let mut reader = WireReader::new(bytes);
        reader.i32().unwrap();
        reader.blob().unwrap();
        reader.string().unwrap();
        reader.string().unwrap();
        reader.string().unwrap();
        let identity = reader.take(25).unwrap();
        assert_eq!(identity[22], 1);
        assert!(identity
            .iter()
            .enumerate()
            .all(|(index, value)| index == 22 || *value == 0));
    }
}
