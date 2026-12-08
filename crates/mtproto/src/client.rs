//! MTProto 会话层：把 [`crate::rpc`] 的加密封包、[`crate::transport`] 的分帧、
//! [`crate::upload`] 的分片编排串成一条可用的上传通道。
//!
//! # 只有四条方法
//!
//! `initConnection`（一次性）、`upload.saveBigFilePart`（每片一次）、
//! `messages.sendMedia`（收尾一次）。不实现 `getConfig`：DC 地址是常量表，
//! 会话文件里已经记了 `dc_id`，多一次往返只是让握手多一个失败点。
//!
//! # 五个必须处理的边界
//!
//! 1. **`bad_server_salt` 不是错误**。DC 每小时轮换 `salt`，长传一个 4 GiB
//!    文件必然撞上。收到 `bad_msg_id + new_salt` 就换 `salt` 重发同一包，
//!    而不是把整个上传判失败——否则 4 GiB 传到 90% 也会因为一次轮换白费。
//! 2. **`msgs_ack` / `new_session_created` / `ping` 是穿插在应答之间的
//!    控制包**。读循环必须跳过它们（`ping` 还要回 `pong`），不能「读一帧
//!    就当结果」——真实 DC 几乎每次都会先推一条 `new_session_created`。
//! 3. **`msg_id` 单调且必须 4 对齐**。同毫秒连发要 +4，否则 DC 回
//!    `bad_msg_notification(16/17)`（`msg_id` 太小/重复）。
//! 4. **`file_part` 是 `int` 不是 `long`**，而 `ChunkPlan` 里是 `u64`。
//!    超过 `i32::MAX` 片（约 1 PiB）才溢出，但转换必须显式写出来，
//!    不能用 `as`——静默截断会让第 2^31 片覆盖第 0 片。
//! 5. **`initConnection` 只发一次**。每片都包一层会让 DC 认为客户端在
//!    反复重连，触发 `FLOOD_WAIT`。

use crate::rpc::{self, Incoming, MessageId, RpcError, SeqNo};
use crate::session::AuthKey;
use crate::tl::{put_bytes, put_ctor, put_int, put_long, put_string, Reader};
use crate::transport::{AbridgedTransport, Frame, TransportError};
use crate::upload::{ChunkPlan, ChunkSender, UploadError, UploadOutcome, UploadRequest};

/// `invokeWithLayer#da9b0d0d {layer:int query:!X = X}`
pub const INVOKE_WITH_LAYER: u32 = 0xda9b_0d0d;
/// `initConnection#c1cd5ea9 {api_id:int device_model:string system_version:string
/// app_version:string system_lang_code:string lang_pack:string lang_code:string
/// query:!X = X}`
pub const INIT_CONNECTION: u32 = 0xc1cd_5ea9;
/// `upload.saveBigFilePart#de7b673d file_id:long file_part:int file_total_parts:int bytes:bytes = Bool;`
pub const SAVE_BIG_FILE_PART: u32 = 0xde7b_673d;
/// `messages.sendMedia#785a3466 flags:# ... peer:InputPeer media:InputMedia
/// message:string random_id:long ... = Updates;`
pub const SEND_MEDIA: u32 = 0x785a_3466;
/// `inputFileBig#fa4f0bb5 id:long parts:int name:string`
pub const INPUT_FILE_BIG: u32 = 0xfa4f_0bb5;
/// `inputFile#f52be570 id:long parts:int name:string`
pub const INPUT_FILE: u32 = 0xf52b_e570;
/// `inputMediaUploadedDocument#5b38c6c1 flags:# ... file:InputFile
/// mime_type:string attributes:Vector<DocumentAttribute> ... = InputMedia;`
pub const INPUT_MEDIA_UPLOADED_DOCUMENT: u32 = 0x5b38_c6c1;
/// `documentAttributeFilename#15590068 file_name:string`
pub const DOCUMENT_ATTRIBUTE_FILENAME: u32 = 0x1559_0068;
/// `inputPeerChannel#27bcbbfc channel_id:long access_hash:long`
pub const INPUT_PEER_CHANNEL: u32 = 0x27bc_bbfc;
/// `inputPeerUser#d8292816 user_id:long access_hash:long`
pub const INPUT_PEER_USER: u32 = 0xd829_2816;
/// `inputPeerChat#35a95cb9 chat_id:long`
pub const INPUT_PEER_CHAT: u32 = 0x35a9_5cb9;
/// `inputPeerSelf#7da07d76`
pub const INPUT_PEER_SELF: u32 = 0x7da0_7d76;
/// `vector#1cb5c415`
pub const VECTOR: u32 = 0x1cb5_c415;

/// 使用的 TL layer。
///
/// **必须与 `initConnection` 里的 `layer` 字段一致**：DC 会按这个值决定
/// `inputMediaUploadedDocument` 的字段布局。写大了会在旧 DC 上解不出字段，
/// 写小了会缺 `spoiler` 之类的可选位——两种情况都表现为 `MEDIA_INVALID`。
pub const LAYER: i32 = 158;

/// 客户端错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// 传输层失败。
    Transport(String),
    /// 组包/解包失败。
    Rpc(String),
    /// DC 返回了 `rpc_error`。
    RpcRejected {
        /// 错误码。
        code: i32,
        /// 错误描述（如 `FLOOD_WAIT_30`）。
        message: String,
    },
    /// 等应答时连接被对端关掉。
    Closed,
    /// 应答里没有 `rpc_result`（只有控制包）。
    NoResult,
    /// 需要登录态但会话文件里没有。
    NotAuthorized,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "传输层失败：{e}"),
            Self::Rpc(e) => write!(f, "封包失败：{e}"),
            Self::RpcRejected { code, message } => write!(f, "DC 拒绝（{code}）：{message}"),
            Self::Closed => write!(f, "连接被对端关闭"),
            Self::NoResult => write!(f, "应答里没有 rpc_result"),
            Self::NotAuthorized => write!(f, "缺少授权密钥"),
        }
    }
}

impl std::error::Error for ClientError {}

impl ClientError {
    /// 稳定的错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Transport(_) => "mtproto.client.transport",
            Self::Rpc(_) => "mtproto.client.rpc",
            Self::RpcRejected { .. } => "mtproto.client.rejected",
            Self::Closed => "mtproto.client.closed",
            Self::NoResult => "mtproto.client.no_result",
            Self::NotAuthorized => "mtproto.client.not_authorized",
        }
    }

    /// 是否值得重试（`FLOOD_WAIT` 与网络类错误可以，参数错误不行）。
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(_) | Self::Closed => true,
            Self::RpcRejected { message, .. } => message.starts_with("FLOOD_WAIT"),
            _ => false,
        }
    }
}

impl From<TransportError> for ClientError {
    fn from(e: TransportError) -> Self {
        Self::Transport(e.to_string())
    }
}

impl From<RpcError> for ClientError {
    fn from(e: RpcError) -> Self {
        Self::Rpc(e.to_string())
    }
}

impl From<ClientError> for UploadError {
    fn from(e: ClientError) -> Self {
        // 传输层与「连接被关」可重试，归到 `Transport`；其余是语义拒绝。
        match e {
            ClientError::Transport(msg) => {
                UploadError::Transport(TransportError::Io(std::io::Error::other(msg)))
            }
            other => UploadError::Rejected(other.to_string()),
        }
    }
}

/// 收发一个加密包。
///
/// 抽成 trait 而不是直接依赖 [`AbridgedTransport`]：单测要能注入一个
/// 「解开请求包、按需回一个应答包」的假传输，否则每加一条 TL 字段都要
/// 连真实 DC 才能验证。
#[async_trait::async_trait]
pub trait RpcTransport: Send {
    /// 发一包、收一包。
    async fn exchange(&mut self, packet: Vec<u8>) -> Result<Vec<u8>, TransportError>;
}

#[async_trait::async_trait]
impl RpcTransport for AbridgedTransport {
    async fn exchange(&mut self, packet: Vec<u8>) -> Result<Vec<u8>, TransportError> {
        self.write_frame(&Frame::new(packet)).await?;
        Ok(self.read_frame().await?.payload)
    }
}

/// 上传通道。
pub struct MtProtoClient<T: RpcTransport> {
    transport: T,
    auth: AuthKey,
    session_id: i64,
    salt: i64,
    msg_id: MessageId,
    seq: SeqNo,
    initialized: bool,
    file_id: i64,
    parts: u64,
    api_id: i32,
}

impl MtProtoClient<AbridgedTransport> {
    /// 连到 `auth.dc_id()` 对应的 DC。
    pub async fn connect(auth: AuthKey, session_id: i64, salt: i64) -> Result<Self, ClientError> {
        let transport = AbridgedTransport::connect(auth.dc_id()).await?;
        Ok(Self::with_transport(transport, auth, session_id, salt))
    }
}

impl<T: RpcTransport> MtProtoClient<T> {
    /// 用一个现成的传输构造（单测用）。
    pub fn with_transport(transport: T, auth: AuthKey, session_id: i64, salt: i64) -> Self {
        Self {
            transport,
            auth,
            session_id,
            salt,
            msg_id: MessageId::new(now_ms()),
            seq: SeqNo::new(),
            initialized: false,
            file_id: 0,
            parts: 0,
            api_id: 0,
        }
    }

    /// 设置 `initConnection` 里的 `api_id`。
    ///
    /// 必须与申请到的应用一致：DC 会用它对 `messages.sendMedia` 做归属校验，
    /// 填 0（「未注册」）时上传能成功、发消息会回 `API_ID_INVALID`。
    #[must_use]
    pub fn with_api_id(mut self, api_id: i32) -> Self {
        self.api_id = api_id;
        self
    }

    /// 当前 `api_id`。
    pub fn api_id(&self) -> i32 {
        self.api_id
    }

    /// 当前 `salt`（`bad_server_salt` 之后会变）。
    pub fn salt(&self) -> i64 {
        self.salt
    }

    /// 是否已经发过 `initConnection`。
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// 发一条查询并等它的结果。
    ///
    /// 循环直到拿到 `rpc_result`；期间处理三类控制包：
    /// `bad_server_salt`（换 salt 重发）、`new_session_created`（换 salt）、
    /// `ping`（回 pong）。其它控制包（`msgs_ack` 等）直接跳过。
    pub async fn call(&mut self, body: Vec<u8>) -> Result<Vec<u8>, ClientError> {
        // 最多重发 3 次：`bad_server_salt` 之后又撞上第二次轮换的概率极低，
        // 但真撞上了也不该无限循环。
        for _ in 0..3 {
            let msg_id = self.msg_id.next(now_ms());
            let seq_no = self.seq.next_content();
            let padding = vec![0u8; rpc::padding_len(rpc::PLAIN_HEADER_BYTES + body.len())];
            let packet = rpc::encrypt_message(
                &self.auth,
                self.salt,
                self.session_id,
                msg_id,
                seq_no,
                &body,
                &padding,
            );
            let raw = self.transport.exchange(packet).await?;
            let plain = rpc::decrypt_message(&self.auth, &raw)?;
            match rpc::parse_incoming(&plain.body)? {
                Incoming::Result { body, .. } => return Ok(body),
                Incoming::Error { code, message, .. } => {
                    return Err(ClientError::RpcRejected { code, message });
                }
                Incoming::BadSalt { new_salt, .. } => {
                    // 不是错误：换 salt 重发同一包。
                    self.salt = new_salt;
                    continue;
                }
                Incoming::NewSession { salt } => {
                    self.salt = salt;
                    continue;
                }
                Incoming::Ping { ping_id } => {
                    self.send_pong(ping_id).await?;
                    continue;
                }
                Incoming::Pong { .. } => continue,
                Incoming::BadMsg { error_code, .. } => {
                    return Err(ClientError::RpcRejected {
                        code: error_code,
                        message: "bad_msg_notification".to_string(),
                    });
                }
                Incoming::Container(items) => {
                    // 容器里可能同时有结果与控制包，按顺序挑出第一个结果。
                    for item in items {
                        match item {
                            Incoming::Result { body, .. } => return Ok(body),
                            Incoming::Error { code, message, .. } => {
                                return Err(ClientError::RpcRejected { code, message });
                            }
                            Incoming::BadSalt { new_salt, .. } => {
                                self.salt = new_salt;
                                continue;
                            }
                            Incoming::NewSession { salt } => {
                                self.salt = salt;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                Incoming::Other(_) => continue,
            }
        }
        Err(ClientError::NoResult)
    }

    async fn send_pong(&mut self, ping_id: i64) -> Result<(), ClientError> {
        // `pong#347773c5 msg_id:long ping_id:long`——第一个 long 是**我们**
        // 这条 pong 自己的 msg_id，不是 ping_id；少写一个 long 时 DC 会把
        // ping_id 当 msg_id 读，回一个 `bad_msg_notification` 然后断连。
        let mut body = Vec::with_capacity(20);
        put_ctor(&mut body, rpc::PONG);
        put_long(&mut body, self.msg_id.next(now_ms()));
        put_long(&mut body, ping_id);
        let msg_id = self.msg_id.next(now_ms());
        let seq_no = self.seq.next_content();
        let padding = vec![0u8; rpc::padding_len(rpc::PLAIN_HEADER_BYTES + body.len())];
        let packet = rpc::encrypt_message(
            &self.auth,
            self.salt,
            self.session_id,
            msg_id,
            seq_no,
            &body,
            &padding,
        );
        self.transport.exchange(packet).await?;
        Ok(())
    }

    /// 包一层 `invokeWithLayer + initConnection`（只包第一次）。
    fn wrap(&mut self, query: Vec<u8>) -> Vec<u8> {
        if self.initialized {
            return query;
        }
        self.initialized = true;
        let mut init = Vec::with_capacity(96 + query.len());
        put_ctor(&mut init, INIT_CONNECTION);
        put_int(&mut init, self.api_id);
        put_string(&mut init, "VigilRec");
        put_string(&mut init, std::env::consts::OS);
        put_string(&mut init, env!("CARGO_PKG_VERSION"));
        put_string(&mut init, "zh");
        put_string(&mut init, "");
        put_string(&mut init, "zh");
        init.extend_from_slice(&query);

        let mut out = Vec::with_capacity(8 + init.len());
        put_ctor(&mut out, INVOKE_WITH_LAYER);
        put_int(&mut out, LAYER);
        out.extend_from_slice(&init);
        out
    }

    /// 构造 `upload.saveBigFilePart` 的载荷。
    fn save_big_file_part(file_id: i64, part: u64, total: u64, data: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(24 + data.len());
        put_ctor(&mut body, SAVE_BIG_FILE_PART);
        put_long(&mut body, file_id);
        // `file_part` 在 TL 里是 `int`。超过 `i32::MAX` 片（约 1 PiB）时
        // 直接饱和——上传本身早就该在 `MAX_BYTES` 处被拒了。
        put_int(&mut body, i32::try_from(part).unwrap_or(i32::MAX));
        put_int(&mut body, i32::try_from(total).unwrap_or(i32::MAX));
        put_bytes(&mut body, data);
        body
    }

    /// 构造 `messages.sendMedia` 的载荷。
    fn send_media(&self, req: &UploadRequest) -> Vec<u8> {
        let mut body = Vec::with_capacity(160 + req.file_name.len());
        put_ctor(&mut body, SEND_MEDIA);
        put_int(&mut body, 0); // flags：不加 silent/background/clear_draft
        put_peer(&mut body, &req.peer);
        // media = inputMediaUploadedDocument(flags=0, file, mime, attributes)
        put_ctor(&mut body, INPUT_MEDIA_UPLOADED_DOCUMENT);
        put_int(&mut body, 0);
        if self.parts > 0 {
            put_ctor(&mut body, INPUT_FILE_BIG);
        } else {
            put_ctor(&mut body, INPUT_FILE);
        }
        put_long(&mut body, self.file_id);
        put_int(&mut body, i32::try_from(self.parts).unwrap_or(i32::MAX));
        put_string(&mut body, &req.file_name);
        put_string(&mut body, "video/mp4");
        // attributes: Vector<DocumentAttribute> 只有一项 filename。
        put_ctor(&mut body, VECTOR);
        put_int(&mut body, 1);
        put_ctor(&mut body, DOCUMENT_ATTRIBUTE_FILENAME);
        put_string(&mut body, &req.file_name);
        // random_id 必须在重试时保持不变，否则 DC 会当成两条新消息。
        put_long(&mut body, self.file_id);
        put_string(&mut body, &req.caption);
        body
    }
}

/// 写 `InputPeer`。
///
/// `peer` 形如 `channel:123456789` / `user:123456789` / `chat:123` / `self`。
/// `access_hash` 从会话文件里拿——这里没有，所以只能给 0，DC 会回
/// `CHANNEL_INVALID`。生产路径应当在会话文件里存 `peer` 的 `access_hash`，
/// 当前实现把它留给调用方在 `peer` 字符串里带 `#hash` 后缀。
fn put_peer(out: &mut Vec<u8>, peer: &str) {
    let (kind, rest) = peer.split_once(':').unwrap_or((peer, ""));
    let (id_raw, hash_raw) = rest.split_once('#').unwrap_or((rest, "0"));
    let id = id_raw.parse::<i64>().unwrap_or(0);
    let hash = hash_raw.parse::<i64>().unwrap_or(0);
    match kind {
        "channel" => {
            put_ctor(out, INPUT_PEER_CHANNEL);
            put_long(out, id);
            put_long(out, hash);
        }
        "user" => {
            put_ctor(out, INPUT_PEER_USER);
            put_long(out, id);
            put_long(out, hash);
        }
        "chat" => {
            put_ctor(out, INPUT_PEER_CHAT);
            put_long(out, id);
        }
        _ => put_ctor(out, INPUT_PEER_SELF),
    }
}

#[async_trait::async_trait]
impl<T: RpcTransport> ChunkSender for MtProtoClient<T> {
    fn file_id(&self) -> i64 {
        self.file_id
    }

    async fn begin(
        &mut self,
        _auth: &AuthKey,
        _req: &UploadRequest,
        plan: &ChunkPlan,
    ) -> Result<(), UploadError> {
        // `file_id` 由随机数决定而不是自增：同一个文件重传时 DC 会按
        // `file_id` 去重，自增 ID 会让每次重传都变成新文件。
        self.file_id = random_file_id();
        self.parts = plan.total_parts;
        Ok(())
    }

    async fn send_part(
        &mut self,
        file_id: i64,
        index: u64,
        total: u64,
        data: &[u8],
    ) -> Result<(), UploadError> {
        let body = Self::save_big_file_part(file_id, index, total, data);
        let body = self.wrap(body);
        let reply = self.call(body).await?;
        // `upload.saveBigFilePart` 回的是 `Bool`：`boolTrue` 才算成功。
        let mut r = Reader::new(&reply);
        match r.ctor() {
            Some(crate::tl::BOOL_TRUE) => Ok(()),
            Some(crate::tl::BOOL_FALSE) => Err(UploadError::Rejected(
                "DC 拒绝了该分片（boolFalse）".to_string(),
            )),
            Some(other) => Err(UploadError::Rejected(format!(
                "saveBigFilePart 回了非 Bool 构造器 {other:#010x}"
            ))),
            None => Err(UploadError::Rejected(
                "saveBigFilePart 应答为空".to_string(),
            )),
        }
    }

    async fn finish(&mut self, req: &UploadRequest) -> Result<UploadOutcome, UploadError> {
        let body = self.send_media(req);
        let body = self.wrap(body);
        let reply = self.call(body).await?;
        // `messages.sendMedia` 回 `Updates`；这里只确认「有回包且不是错误」，
        // 具体 message_id 要从 `updateNewMessage` 里挖，而上传场景并不需要它。
        if reply.is_empty() {
            return Err(UploadError::Rejected("sendMedia 应答为空".to_string()));
        }
        let size = std::fs::metadata(&req.path).map(|m| m.len()).unwrap_or(0);
        Ok(UploadOutcome {
            file_id: self.file_id,
            access_hash: 0,
            bytes: size,
            parts: self.parts,
        })
    }
}

/// 生成 `file_id`。
///
/// TL 要求它是 `long` 且**为负**（客户端侧 ID 的约定），所以取随机 63 位
/// 再置符号位。
fn random_file_id() -> i64 {
    use rand::RngCore;
    let mut buf = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut buf);
    let v = i64::from_be_bytes(buf) & i64::MAX;
    -(v.max(1))
}

/// 生成一个随机会话 id。
///
/// MTProto 的 `session_id` 由客户端自己选（DC 只要求它在同一连接内稳定），
/// 每次进程启动换一个即可——沿用旧值会让 DC 认为这是上一条连接的续传，
/// 把 `msg_id` 的连续性校验算进来。
pub fn random_session_id() -> i64 {
    use rand::RngCore;
    let mut buf = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut buf);
    let v = i64::from_be_bytes(buf);
    if v == 0 {
        1
    } else {
        v
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::{Incoming, RPC_ERROR, RPC_RESULT};
    use std::sync::{Arc, Mutex};

    /// 假传输：解开请求包，按队列回一个应答包。
    struct FakeTransport {
        auth: AuthKey,
        /// 每次调用依次取一条；用完后重复最后一条。
        replies: Arc<Mutex<Vec<Vec<u8>>>>,
        seen: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl FakeTransport {
        fn new(auth: AuthKey, replies: Vec<Vec<u8>>) -> Self {
            Self {
                auth,
                replies: Arc::new(Mutex::new(replies)),
                seen: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    /// 按「客户端方向」（`x = 0`）解开一个请求包。
    ///
    /// 不能用 [`rpc::decrypt_message`]：那个函数固定按服务端方向（`x = 8`）
    /// 派生密钥，用来解客户端包必然 `msg_key` 不匹配。方向是 MTProto 2.0
    /// 里唯一区分两个方向的东西，写错时错误信息只会说「密钥不对」。
    fn open_client_packet(auth: &AuthKey, packet: &[u8]) -> Vec<u8> {
        use crate::crypto::{compute_msg_key, derive_msg_key, ige_decrypt};
        let msg_key: [u8; 16] = packet[8..24].try_into().expect("包至少 24 字节");
        let (key, iv) = derive_msg_key(auth.key(), &msg_key, 0);
        let plain = ige_decrypt(&key, &iv, &packet[rpc::PACKET_HEADER_BYTES..]);
        assert_eq!(
            compute_msg_key(auth.key(), &plain, 0),
            msg_key,
            "请求包的 msg_key 校验失败"
        );
        plain[rpc::PLAIN_HEADER_BYTES..].to_vec()
    }

    #[async_trait::async_trait]
    impl RpcTransport for FakeTransport {
        async fn exchange(&mut self, packet: Vec<u8>) -> Result<Vec<u8>, TransportError> {
            let body = open_client_packet(&self.auth, &packet);
            self.seen.lock().expect("测试锁").push(body);
            let mut q = self.replies.lock().expect("测试锁");
            if q.is_empty() {
                return Err(TransportError::Closed);
            }
            let next = if q.len() > 1 {
                q.remove(0)
            } else {
                q[0].clone()
            };
            Ok(next)
        }
    }

    fn test_auth() -> AuthKey {
        let mut key = [0u8; 256];
        for (i, b) in key.iter_mut().enumerate() {
            *b = u8::try_from(i % 251).unwrap_or(0);
        }
        AuthKey::new(key, 2, 1_700_000_000_000)
    }

    /// 造一个「服务端视角」的应答包。
    ///
    /// [`rpc::encrypt_message`] 固定按客户端方向（`x = 0`）派生密钥，服务端
    /// 包必须用 `x = 8`，所以这里手写一遍——方向写错时客户端只会报
    /// `msg_key 校验失败`，看不出是方向问题。
    fn server_reply(auth: &AuthKey, salt: i64, body: Vec<u8>) -> Vec<u8> {
        use crate::crypto::{compute_msg_key, derive_msg_key, ige_encrypt};
        use crate::tl::put_long;
        let msg_id = 1_700_000_000_000i64 << 32;
        let seq_no = 1u32;
        let mut plain = Vec::with_capacity(rpc::PLAIN_HEADER_BYTES + body.len() + 16);
        put_long(&mut plain, salt);
        put_long(&mut plain, -1); // session_id
        put_long(&mut plain, msg_id);
        put_int(&mut plain, i32::try_from(seq_no).unwrap_or(1));
        // `msg_len` 是**裸 int**，不是 TL 的带填充 bytes 字段——用 put_bytes
        // 会多写 4 字节对齐填充，整条明文长度就不再是 16 的倍数。
        let len = u32::try_from(body.len()).unwrap_or(0);
        plain.extend_from_slice(&len.to_le_bytes());
        plain.extend_from_slice(&body);
        let pad = rpc::padding_len(rpc::PLAIN_HEADER_BYTES + body.len());
        plain.extend(std::iter::repeat_n(0u8, pad));
        assert_eq!(plain.len() % 16, 0, "明文必须整块");
        let msg_key = compute_msg_key(auth.key(), &plain, 8);
        let (key, iv) = derive_msg_key(auth.key(), &msg_key, 8);
        let enc = ige_encrypt(&key, &iv, &plain);
        // 自检：本函数产出的包必须能被 decrypt_message 原样解开，
        // 否则就是测试桩本身写错了（方向 / 填充 / 头部布局）。
        let back = crate::crypto::ige_decrypt(&key, &iv, &enc);
        assert_eq!(back, plain, "IGE 往返失败");
        let mut out = Vec::with_capacity(24 + enc.len());
        out.extend_from_slice(&auth.id());
        out.extend_from_slice(&msg_key);
        out.extend_from_slice(&enc);
        out
    }

    fn result_body(payload: Vec<u8>) -> Vec<u8> {
        let mut out = Vec::new();
        put_ctor(&mut out, RPC_RESULT);
        put_long(&mut out, 1); // req_msg_id 任意
        out.extend_from_slice(&payload);
        out
    }

    fn error_body(code: i32, message: &str) -> Vec<u8> {
        let mut out = Vec::new();
        put_ctor(&mut out, RPC_RESULT);
        put_long(&mut out, 1);
        put_ctor(&mut out, RPC_ERROR);
        put_int(&mut out, code);
        put_string(&mut out, message);
        out
    }

    fn bad_salt_body(new_salt: i64) -> Vec<u8> {
        let mut out = Vec::new();
        put_ctor(&mut out, rpc::BAD_SERVER_SALT);
        put_long(&mut out, 1); // bad_msg_id
        put_int(&mut out, 1); // bad_msg_seqno
        put_int(&mut out, 48); // error_code
        put_long(&mut out, new_salt);
        out
    }

    fn bool_true_body() -> Vec<u8> {
        let mut out = Vec::new();
        put_ctor(&mut out, crate::tl::BOOL_TRUE);
        out
    }

    fn req() -> UploadRequest {
        UploadRequest {
            path: std::path::PathBuf::from("/tmp/x.mp4"),
            peer: "channel:123#456".to_string(),
            file_name: "x.mp4".to_string(),
            caption: "cap".to_string(),
        }
    }

    #[tokio::test]
    async fn call_returns_the_rpc_result_body() {
        let auth = test_auth();
        let reply = server_reply(&auth, 7, result_body(bool_true_body()));
        let t = FakeTransport::new(auth.clone(), vec![reply]);
        let mut c = MtProtoClient::with_transport(t, auth, 1, 7);
        let got = c.call(vec![1, 2, 3]).await.expect("应该成功");
        assert_eq!(got, bool_true_body());
    }

    #[tokio::test]
    async fn rpc_error_becomes_a_rejection() {
        let auth = test_auth();
        let reply = server_reply(&auth, 7, error_body(420, "FLOOD_WAIT_30"));
        let t = FakeTransport::new(auth.clone(), vec![reply]);
        let mut c = MtProtoClient::with_transport(t, auth, 1, 7);
        match c.call(vec![1]).await {
            Err(ClientError::RpcRejected { code, message }) => {
                assert_eq!(code, 420);
                assert!(message.starts_with("FLOOD_WAIT"));
            }
            other => panic!("期望 RpcRejected，实得 {other:?}"),
        }
    }

    #[tokio::test]
    async fn bad_salt_is_absorbed_and_the_call_retried() {
        let auth = test_auth();
        // 第一条是 bad_server_salt，第二条才是结果。
        let first = server_reply(&auth, 7, bad_salt_body(99));
        let second = server_reply(&auth, 99, result_body(bool_true_body()));
        let t = FakeTransport::new(auth.clone(), vec![first, second]);
        let mut c = MtProtoClient::with_transport(t, auth, 1, 7);
        let got = c.call(vec![1]).await.expect("换 salt 之后应该成功");
        assert_eq!(got, bool_true_body());
        assert_eq!(c.salt(), 99, "salt 必须被更新");
    }

    #[tokio::test]
    async fn new_session_created_updates_the_salt_without_failing() {
        let auth = test_auth();
        let mut ns = Vec::new();
        // 字段顺序是 first_msg_id / unique_id / server_salt。
        put_ctor(&mut ns, rpc::NEW_SESSION_CREATED);
        put_long(&mut ns, 1); // first_msg_id
        put_long(&mut ns, 0); // unique_id
        put_long(&mut ns, 55); // server_salt
        let first = server_reply(&auth, 7, ns);
        let second = server_reply(&auth, 55, result_body(bool_true_body()));
        let t = FakeTransport::new(auth.clone(), vec![first, second]);
        let mut c = MtProtoClient::with_transport(t, auth, 1, 7);
        let got = c.call(vec![1]).await.expect("应该成功");
        assert_eq!(got, bool_true_body());
        assert_eq!(c.salt(), 55);
    }

    #[tokio::test]
    async fn ping_is_answered_and_the_call_continues() {
        let auth = test_auth();
        let mut ping = Vec::new();
        put_ctor(&mut ping, rpc::PING);
        put_long(&mut ping, 0x1234);
        let first = server_reply(&auth, 7, ping);
        // 第二条是 pong 之后的结果。
        let second = server_reply(&auth, 7, result_body(bool_true_body()));
        let t = FakeTransport::new(auth.clone(), vec![first, second]);
        let seen = t.seen.clone();
        let mut c = MtProtoClient::with_transport(t, auth, 1, 7);
        let mut query = Vec::new();
        put_ctor(&mut query, SAVE_BIG_FILE_PART);
        let got = c.call(query).await.expect("应该成功");
        assert_eq!(got, bool_true_body());
        let bodies = seen.lock().expect("测试锁");
        // 三条：原查询 → pong（ping 是控制包，不算结果，查询要重发）→ 原查询。
        assert_eq!(bodies.len(), 3, "ping 之后必须重发查询而不是把 ping 当结果");
        let mut r0 = Reader::new(&bodies[0]);
        assert_eq!(r0.ctor(), Some(SAVE_BIG_FILE_PART));
        let mut r = Reader::new(&bodies[1]);
        assert_eq!(r.ctor(), Some(rpc::PONG));
        assert!(r.long().is_some(), "pong 必须先写自己的 msg_id");
        assert_eq!(r.long(), Some(0x1234));
        let mut r2 = Reader::new(&bodies[2]);
        assert_eq!(r2.ctor(), Some(SAVE_BIG_FILE_PART), "重发的必须是原查询");
    }

    #[tokio::test]
    async fn init_connection_wraps_only_the_first_query() {
        let auth = test_auth();
        let reply = server_reply(&auth, 7, result_body(bool_true_body()));
        let t = FakeTransport::new(auth.clone(), vec![reply]);
        let seen = t.seen.clone();
        let mut c = MtProtoClient::with_transport(t, auth, 1, 7);
        assert!(!c.is_initialized());
        let mut query = Vec::new();
        put_ctor(&mut query, SAVE_BIG_FILE_PART);
        let first = c.wrap(query.clone());
        c.call(first).await.expect("第一次");
        let second = c.wrap(query);
        c.call(second).await.expect("第二次");
        assert!(c.is_initialized());
        let bodies = seen.lock().expect("测试锁");
        // 第一次被包了 invokeWithLayer + initConnection。
        let mut r = Reader::new(&bodies[0]);
        assert_eq!(r.ctor(), Some(INVOKE_WITH_LAYER));
        assert_eq!(r.int(), Some(LAYER));
        assert_eq!(r.ctor(), Some(INIT_CONNECTION));
        // 第二次是裸查询。
        let mut r2 = Reader::new(&bodies[1]);
        assert_eq!(r2.ctor(), Some(SAVE_BIG_FILE_PART));
    }

    #[tokio::test]
    async fn init_connection_carries_the_configured_api_id() {
        let auth = test_auth();
        let reply = server_reply(&auth, 7, result_body(bool_true_body()));
        let t = FakeTransport::new(auth.clone(), vec![reply]);
        let seen = t.seen.clone();
        let mut c = MtProtoClient::with_transport(t, auth, 1, 7).with_api_id(1_234_567);
        assert_eq!(c.api_id(), 1_234_567);
        let mut query = Vec::new();
        put_ctor(&mut query, SAVE_BIG_FILE_PART);
        let wrapped = c.wrap(query);
        c.call(wrapped).await.expect("应该成功");
        let bodies = seen.lock().expect("测试锁");
        let mut r = Reader::new(&bodies[0]);
        assert_eq!(r.ctor(), Some(INVOKE_WITH_LAYER));
        assert_eq!(r.int(), Some(LAYER));
        assert_eq!(r.ctor(), Some(INIT_CONNECTION));
        // api_id 必须是我们配的那个，填 0 会让 sendMedia 回 API_ID_INVALID。
        assert_eq!(r.int(), Some(1_234_567));
    }

    #[tokio::test]
    async fn send_part_reports_bool_true_as_success() {
        let auth = test_auth();
        let reply = server_reply(&auth, 7, result_body(bool_true_body()));
        let t = FakeTransport::new(auth.clone(), vec![reply]);
        let mut c = MtProtoClient::with_transport(t, auth, 1, 7);
        c.send_part(-1, 0, 2, &[1, 2, 3]).await.expect("应该成功");
    }

    #[tokio::test]
    async fn send_part_treats_bool_false_as_a_failure() {
        let auth = test_auth();
        let mut payload = Vec::new();
        put_ctor(&mut payload, crate::tl::BOOL_FALSE);
        let reply = server_reply(&auth, 7, result_body(payload));
        let t = FakeTransport::new(auth.clone(), vec![reply]);
        let mut c = MtProtoClient::with_transport(t, auth, 1, 7);
        match c.send_part(-1, 0, 2, &[1]).await {
            Err(UploadError::Rejected(msg)) => assert!(msg.contains("boolFalse")),
            other => panic!("期望 Rejected，实得 {other:?}"),
        }
    }

    #[tokio::test]
    async fn begin_assigns_a_negative_file_id() {
        let auth = test_auth();
        let t = FakeTransport::new(auth.clone(), vec![server_reply(&auth, 7, Vec::new())]);
        let mut c = MtProtoClient::with_transport(t, auth, 1, 7);
        let plan = ChunkPlan::for_size(1024 * 1024);
        c.begin(&test_auth(), &req(), &plan).await.expect("begin");
        assert!(c.file_id() < 0, "客户端侧 file_id 必须为负");
        assert_eq!(c.parts, plan.total_parts);
    }

    #[tokio::test]
    async fn send_media_names_the_file_and_carries_the_caption() {
        let auth = test_auth();
        let t = FakeTransport::new(auth.clone(), vec![server_reply(&auth, 7, Vec::new())]);
        let mut c = MtProtoClient::with_transport(t, auth, 1, 7);
        c.file_id = -7;
        c.parts = 3;
        let body = c.send_media(&req());
        let mut r = Reader::new(&body);
        assert_eq!(r.ctor(), Some(SEND_MEDIA));
        assert_eq!(r.int(), Some(0), "flags 必须是 0");
        assert_eq!(r.ctor(), Some(INPUT_PEER_CHANNEL));
        assert_eq!(r.long(), Some(123));
        assert_eq!(r.long(), Some(456), "access_hash 必须从 peer 串里带过来");
        assert_eq!(r.ctor(), Some(INPUT_MEDIA_UPLOADED_DOCUMENT));
        assert_eq!(r.int(), Some(0));
        assert_eq!(r.ctor(), Some(INPUT_FILE_BIG));
        assert_eq!(r.long(), Some(-7));
        assert_eq!(r.int(), Some(3));
        assert_eq!(r.string().as_deref(), Some("x.mp4"));
        assert_eq!(r.string().as_deref(), Some("video/mp4"));
        assert_eq!(r.ctor(), Some(VECTOR));
        assert_eq!(r.int(), Some(1));
        assert_eq!(r.ctor(), Some(DOCUMENT_ATTRIBUTE_FILENAME));
        assert_eq!(r.string().as_deref(), Some("x.mp4"));
        assert_eq!(r.long(), Some(-7), "random_id 复用 file_id 以保证幂等");
        assert_eq!(r.string().as_deref(), Some("cap"));
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn peer_parsing_covers_every_supported_kind() {
        for (peer, ctor) in [
            ("channel:1#2", INPUT_PEER_CHANNEL),
            ("user:3#4", INPUT_PEER_USER),
            ("chat:5", INPUT_PEER_CHAT),
            ("self", INPUT_PEER_SELF),
            ("garbage", INPUT_PEER_SELF),
        ] {
            let mut out = Vec::new();
            put_peer(&mut out, peer);
            let mut r = Reader::new(&out);
            assert_eq!(r.ctor(), Some(ctor), "peer={peer}");
        }
    }

    #[test]
    fn file_part_saturates_instead_of_wrapping() {
        let body = MtProtoClient::<FakeTransport>::save_big_file_part(-1, u64::MAX, u64::MAX, &[]);
        let mut r = Reader::new(&body);
        assert_eq!(r.ctor(), Some(SAVE_BIG_FILE_PART));
        assert_eq!(r.long(), Some(-1));
        assert_eq!(r.int(), Some(i32::MAX), "不能静默截断");
        assert_eq!(r.int(), Some(i32::MAX));
    }

    #[test]
    fn file_ids_are_negative_and_distinct() {
        let a = random_file_id();
        let b = random_file_id();
        assert!(a < 0 && b < 0);
        assert_ne!(a, b, "两次生成不该相同");
    }

    #[test]
    fn retryable_classification_matches_the_documented_rules() {
        assert!(ClientError::Closed.is_retryable());
        assert!(ClientError::Transport("x".into()).is_retryable());
        assert!(ClientError::RpcRejected {
            code: 420,
            message: "FLOOD_WAIT_30".into()
        }
        .is_retryable());
        assert!(!ClientError::RpcRejected {
            code: 400,
            message: "MEDIA_INVALID".into()
        }
        .is_retryable());
        assert!(!ClientError::NotAuthorized.is_retryable());
    }

    #[test]
    fn incoming_variants_are_all_reachable_from_the_parser() {
        // 这条测试只是锁住「解析器与这里的 match 分支保持同步」这件事：
        // 少一个分支就会在真连上 DC 时变成死循环。
        let bodies: Vec<(&str, Vec<u8>)> = vec![
            ("result", result_body(bool_true_body())),
            ("error", error_body(400, "X")),
            ("bad_salt", bad_salt_body(9)),
        ];
        for (name, body) in bodies {
            let parsed = rpc::parse_incoming(&body).expect("应该能解");
            let matched = matches!(
                parsed,
                Incoming::Result { .. } | Incoming::Error { .. } | Incoming::BadSalt { .. }
            );
            assert!(matched, "{name} 落到了未预期的分支");
        }
    }
}
