//! MTProto 2.0 消息层：消息编号、序列号、加密封装与入站报文解析。
//!
//! # 为什么单独一层
//!
//! 握手（`auth.rs`）与上传（`upload.rs`）都要「把一段 TL 序列化后的字节
//! 发出去、把回来的字节解成结构化结果」，两边各写一遍必然出现两种 msg_id
//! 生成规则、两套 salt 维护逻辑。这里把「一帧消息怎么包」和「回来的是什么」
//! 收成唯一实现，上层只关心 TL 载荷。
//!
//! # 四条容易写错的地方
//!
//! 1. **`msg_id` 必须严格单调递增且低两位为 0**。服务端按 `msg_id` 排序去重，
//!    同一毫秒内连发两条相同 `msg_id` 会被当成重传丢弃；低两位不清零会撞上
//!    「必须是 4 的倍数」的校验，直接回 `bad_msg_notification`。
//! 2. **`seq_no` 分内容与非内容两类**：内容相关消息取奇数 `2n+1`，非内容相关
//!    取偶数 `2n`，每发一条内容消息 `n` 加一。写反会让服务端认为消息乱序。
//! 3. **`msg_len` 只算载荷长度，不含填充**。把填充算进去，服务端按长度切出
//!    的载荷尾部会多出十几个随机字节，TL 解析立刻错位。
//! 4. **`msg_key` 的偏移随方向变**：加密（客户端→服务端）取 `auth_key[88..120]`，
//!    解密取 `auth_key[96..128]`。方向写反时解密出来的 `msg_key` 与包里的对不上，
//!    表现为「所有响应都报 msg_key mismatch」。
//!
//! # 与参考实现的关系
//!
//! `refs/StripchatRecorder/modules/notify_telegram` 用 `grammers` 现成库，本模块
//! 是它内部的 `mtp::message` 与 `mtp::rpc` 的等价实现，只保留上传场景需要的部分。

use crate::crypto::{compute_msg_key, derive_msg_key, ige_decrypt, ige_encrypt};
use crate::session::AuthKey;
use crate::tl::{put_bytes, put_int, put_long, Reader};

/// `rpc_result#f35c6d01 req_msg_id:long result:Object = RpcResult;`
pub const RPC_RESULT: u32 = 0xf35c_6d01;
/// `rpc_error#2144ca19 error_code:int error_message:string = RpcError;`
pub const RPC_ERROR: u32 = 0x2144_ca19;
/// `msg_container#73f1f8dc messages:vector<Message> = MessageContainer;`
pub const MSG_CONTAINER: u32 = 0x73f1_f8dc;
/// `gzip_packed#3072cfa1 packed_data:bytes = Object;`
pub const GZIP_PACKED: u32 = 0x3072_cfa1;
/// `new_session_created#9ec20908 first_msg_id:long unique_id:long server_salt:long = NewSession;`
pub const NEW_SESSION_CREATED: u32 = 0x9ec2_0908;
/// `pong#347773c5 msg_id:long ping_id:long = Pong;`
pub const PONG: u32 = 0x3477_73c5;
/// `ping#7abe77ec ping_id:long = Pong;`
pub const PING: u32 = 0x7abe_77ec;
/// `bad_msg_notification#a7eff811 bad_msg_id:long bad_msg_seqno:int error_code:int = BadMsgNotification;`
pub const BAD_MSG_NOTIFICATION: u32 = 0xa7ef_f811;
/// `bad_server_salt#edab447b bad_msg_id:long bad_msg_seqno:int error_code:int new_server_salt:long = BadMsgNotification;`
pub const BAD_SERVER_SALT: u32 = 0xedab_447b;
/// `msgs_ack#62d6b459 msg_ids:Vector<long> = MsgsAck;`
pub const MSGS_ACK: u32 = 0x62d6_b459;

/// 明文段固定前缀：`salt` + `session_id` + `msg_id` + `seq_no` + `msg_len`。
pub const PLAIN_HEADER_BYTES: usize = 8 + 8 + 8 + 4 + 4;
/// 加密包外层前缀：`auth_key_id:long` + `msg_key:int128`。
///
/// **MTProto 2.0 的 `msg_key` 是随包明文传输的**：接收方拿它派生 AES 密钥
/// 与 IV，再解密，最后用 `SHA256(auth_key[96..128] || 明文)[8..24]` 反过来
/// 校验。把它放进加密段（1.0 的 `auth_key_id + msg_id + seq_no + len` 布局）
/// 会导致接收方无法派生密钥——写错时表现为「所有响应都解成随机字节」。
pub const PACKET_HEADER_BYTES: usize = 8 + 16;
/// 填充下限（MTProto 2.0 规定至少 12 字节）。
pub const MIN_PADDING_BYTES: usize = 12;
/// 填充上限。
pub const MAX_PADDING_BYTES: usize = 1024;

/// 消息层错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    /// 包太短，连外层头都放不下。
    Truncated {
        /// 实际字节数。
        got: usize,
        /// 至少需要多少。
        want: usize,
    },
    /// `auth_key_id` 与会话不匹配（通常是把旧会话的包拿新密钥解）。
    WrongAuthKey {
        /// 包里带的。
        got: [u8; 8],
        /// 会话里的。
        want: [u8; 8],
    },
    /// 加密载荷长度不是 16 的整数倍。
    BadLength {
        /// 实际字节数。
        got: usize,
    },
    /// `msg_key` 校验失败（密钥错、方向错、或包被篡改）。
    MsgKeyMismatch,
    /// 明文段里的 `msg_len` 与实际不符。
    BadInnerLength {
        /// 明文声明的。
        declared: u32,
        /// 实际可用的。
        available: usize,
    },
    /// 入站报文的 TL 结构不完整。
    Malformed(&'static str),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated { got, want } => write!(f, "消息包被截断：{got} < {want}"),
            Self::WrongAuthKey { got, want } => {
                write!(f, "auth_key_id 不匹配：包内 {got:02x?}，会话 {want:02x?}")
            }
            Self::BadLength { got } => write!(f, "加密载荷长度 {got} 不是 16 的整数倍"),
            Self::MsgKeyMismatch => write!(f, "msg_key 校验失败（密钥或方向不对）"),
            Self::BadInnerLength {
                declared,
                available,
            } => write!(f, "明文声明 {declared} 字节，实际只有 {available} 字节"),
            Self::Malformed(what) => write!(f, "报文结构不完整：{what}"),
        }
    }
}

impl std::error::Error for RpcError {}

impl RpcError {
    /// 稳定的错误码，供上层日志与告警聚合。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Truncated { .. } => "mtproto.rpc.truncated",
            Self::WrongAuthKey { .. } => "mtproto.rpc.wrong_auth_key",
            Self::BadLength { .. } => "mtproto.rpc.bad_length",
            Self::MsgKeyMismatch => "mtproto.rpc.msg_key_mismatch",
            Self::BadInnerLength { .. } => "mtproto.rpc.bad_inner_length",
            Self::Malformed(_) => "mtproto.rpc.malformed",
        }
    }
}

/// `msg_id` 生成器。
///
/// 单调递增 + 低两位清零 + 同毫秒内自增 4，这三条同时成立才算合规。
#[derive(Debug, Clone, Copy)]
pub struct MessageId {
    last: i64,
}

impl MessageId {
    /// 从当前时间（毫秒）起步。
    pub fn new(now_ms: i64) -> Self {
        let base = (now_ms.max(0) << 32) & !3;
        Self { last: base }
    }

    /// 取下一个 `msg_id`。
    ///
    /// 同一毫秒内连发时，上一次的值已经占用了这一格的 `..=3` 四种可能，
    /// 所以直接加 4 而不是加 1——加 1 会让低两位不为 0。
    pub fn next(&mut self, now_ms: i64) -> i64 {
        let candidate = ((now_ms.max(0) << 32) & !3).max(self.last.saturating_add(4));
        self.last = candidate;
        candidate
    }

    /// 最近一次发出的 `msg_id`。
    pub fn last(&self) -> i64 {
        self.last
    }
}

/// `seq_no` 生成器。
#[derive(Debug, Clone, Copy, Default)]
pub struct SeqNo {
    content: u32,
}

impl SeqNo {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 下一条内容相关消息的 `seq_no`（奇数）。
    pub fn next_content(&mut self) -> u32 {
        self.content = self.content.saturating_add(1);
        // 第 n 条内容消息的 seq_no 是 `2n-1`（1, 3, 5, …）。
        self.content.saturating_mul(2).saturating_sub(1)
    }

    /// 下一条非内容相关消息的 `seq_no`（偶数，不推进计数）。
    pub fn next_plain(&self) -> u32 {
        self.content.saturating_mul(2)
    }
}

/// 解密后的明文段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainMessage {
    /// 服务端 salt。
    pub salt: i64,
    /// 会话 id。
    pub session_id: i64,
    /// 消息编号。
    pub msg_id: i64,
    /// 序列号。
    pub seq_no: u32,
    /// TL 载荷（已剥掉填充）。
    pub body: Vec<u8>,
}

/// 按 MTProto 2.0 规则算填充长度。
///
/// `base` 是明文段除填充外的长度。
pub fn padding_len(base: usize) -> usize {
    let min = MIN_PADDING_BYTES;
    let pad = min + ((16 - (base + min) % 16) % 16);
    pad.clamp(MIN_PADDING_BYTES, MAX_PADDING_BYTES)
}

/// 加密一条消息，返回可直接写进 abridged 帧的字节。
///
/// `padding` 由调用方给出而不是内部随机：长度必须恰好等于
/// [`padding_len`]，内容随意。这样测试能断言精确字节，也让「填充字节
/// 全部相同」这种低级错误在单测里立刻暴露。
pub fn encrypt_message(
    auth: &AuthKey,
    salt: i64,
    session_id: i64,
    msg_id: i64,
    seq_no: u32,
    body: &[u8],
    padding: &[u8],
) -> Vec<u8> {
    let base = PLAIN_HEADER_BYTES + body.len();
    debug_assert_eq!(
        padding.len(),
        padding_len(base),
        "填充长度不符合 MTProto 规则"
    );

    let mut plain = Vec::with_capacity(base + padding.len());
    put_long(&mut plain, salt);
    put_long(&mut plain, session_id);
    put_long(&mut plain, msg_id);
    put_int(&mut plain, i32::try_from(seq_no).unwrap_or(i32::MAX));
    put_int(&mut plain, i32::try_from(body.len()).unwrap_or(i32::MAX));
    plain.extend_from_slice(body);
    plain.extend_from_slice(padding);

    // 客户端 → 服务端用 x = 0。
    let msg_key = compute_msg_key(auth.key(), &plain, 0);
    let (key, iv) = derive_msg_key(auth.key(), &msg_key, 0);
    let encrypted = ige_encrypt(&key, &iv, &plain);

    let mut out = Vec::with_capacity(PACKET_HEADER_BYTES + encrypted.len());
    out.extend_from_slice(&auth.id());
    out.extend_from_slice(&msg_key);
    out.extend_from_slice(&encrypted);
    out
}

/// 解密一条服务端返回的消息。
pub fn decrypt_message(auth: &AuthKey, packet: &[u8]) -> Result<PlainMessage, RpcError> {
    if packet.len() < PACKET_HEADER_BYTES {
        return Err(RpcError::Truncated {
            got: packet.len(),
            want: PACKET_HEADER_BYTES,
        });
    }
    let mut id = [0u8; 8];
    id.copy_from_slice(&packet[..8]);
    if id != auth.id() {
        return Err(RpcError::WrongAuthKey {
            got: id,
            want: auth.id(),
        });
    }
    let mut msg_key = [0u8; 16];
    msg_key.copy_from_slice(&packet[8..24]);
    let encrypted = &packet[PACKET_HEADER_BYTES..];
    if encrypted.is_empty() || !encrypted.len().is_multiple_of(16) {
        return Err(RpcError::BadLength {
            got: encrypted.len(),
        });
    }

    // 服务端 → 客户端用 x = 8。
    let (key, iv) = derive_msg_key(auth.key(), &msg_key, 8);
    let plain = ige_decrypt(&key, &iv, encrypted);

    // 密钥派生是「拿 msg_key 算」，所以解出来的东西一定是 16 字节对齐的
    // 随机串——唯一能判断密钥对不对的办法是反算 msg_key 比对。
    let expect = compute_msg_key(auth.key(), &plain, 8);
    if expect != msg_key {
        return Err(RpcError::MsgKeyMismatch);
    }

    if plain.len() < PLAIN_HEADER_BYTES {
        return Err(RpcError::Truncated {
            got: plain.len(),
            want: PLAIN_HEADER_BYTES,
        });
    }
    let mut pr = Reader::new(&plain);
    let salt = pr.long().ok_or(RpcError::Malformed("salt"))?;
    let session_id = pr.long().ok_or(RpcError::Malformed("session_id"))?;
    let msg_id = pr.long().ok_or(RpcError::Malformed("msg_id"))?;
    let seq_raw = pr.int().ok_or(RpcError::Malformed("seq_no"))?;
    let len_raw = pr.int().ok_or(RpcError::Malformed("msg_len"))?;
    let declared = u32::try_from(len_raw).map_err(|_| RpcError::Malformed("msg_len 为负"))?;
    let available = pr.remaining();
    if usize::try_from(declared).unwrap_or(usize::MAX) > available {
        return Err(RpcError::BadInnerLength {
            declared,
            available,
        });
    }
    let body = pr
        .take(usize::try_from(declared).unwrap_or(0))
        .ok_or(RpcError::Malformed("body"))?
        .to_vec();
    let seq_no = u32::try_from(seq_raw).map_err(|_| RpcError::Malformed("seq_no 为负"))?;
    Ok(PlainMessage {
        salt,
        session_id,
        msg_id,
        seq_no,
        body,
    })
}

/// 构造一条未加密消息（`req_pq_multi` 与 DH 握手前两步必须用它）。
pub fn unencrypted_message(msg_id: i64, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(20 + body.len());
    put_long(&mut out, 0); // auth_key_id = 0 表示未加密
    put_long(&mut out, msg_id);
    put_int(&mut out, i32::try_from(body.len()).unwrap_or(i32::MAX));
    out.extend_from_slice(body);
    out
}

/// 解析一条未加密消息。
pub fn parse_unencrypted(packet: &[u8]) -> Result<(i64, Vec<u8>), RpcError> {
    if packet.len() < 20 {
        return Err(RpcError::Truncated {
            got: packet.len(),
            want: 20,
        });
    }
    let mut r = Reader::new(packet);
    let id = r.long().ok_or(RpcError::Malformed("auth_key_id"))?;
    if id != 0 {
        return Err(RpcError::WrongAuthKey {
            got: id.to_le_bytes(),
            want: [0u8; 8],
        });
    }
    let msg_id = r.long().ok_or(RpcError::Malformed("msg_id"))?;
    let len = r.int().ok_or(RpcError::Malformed("msg_len"))?;
    let len = usize::try_from(len).map_err(|_| RpcError::Malformed("msg_len 为负"))?;
    let body = r.take(len).ok_or(RpcError::Truncated {
        got: packet.len(),
        want: 20 + len,
    })?;
    Ok((msg_id, body.to_vec()))
}

/// 一条入站报文的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    /// RPC 成功，携带 TL 结果字节（调用方按需再解析）。
    Result {
        /// 请求的 `msg_id`。
        req_msg_id: i64,
        /// TL 结果。
        body: Vec<u8>,
    },
    /// RPC 失败。
    Error {
        /// 请求的 `msg_id`。
        req_msg_id: i64,
        /// 服务端错误码。
        code: i32,
        /// 服务端错误描述。
        message: String,
    },
    /// 服务端要求换 salt。
    BadSalt {
        /// 被拒的 `msg_id`。
        bad_msg_id: i64,
        /// 新的 salt。
        new_salt: i64,
    },
    /// 服务端指出消息本身有问题（`msg_id` 不递增、`seq_no` 错等）。
    BadMsg {
        /// 被拒的 `msg_id`。
        bad_msg_id: i64,
        /// 错误码，20/32/34 分别对应 msg_id 太低、seq_no 太低、无效容器。
        error_code: i32,
    },
    /// 服务端新建了会话，返回新 salt。
    NewSession {
        /// 新 salt。
        salt: i64,
    },
    /// 服务端主动 `ping`（必须回 `pong`，否则连接会被判死）。
    Ping {
        /// `ping_id`，回 `pong` 时原样带回。
        ping_id: i64,
    },
    /// 我们主动 `ping` 的应答。
    Pong {
        /// `ping_id`。
        ping_id: i64,
    },
    /// 容器，内含多条报文（每条是「`msg_id` + `seq_no` + `len` + `body`」）。
    Container(Vec<Incoming>),
    /// 其它构造函数编号（`msgs_ack` 之类），上层可忽略。
    Other(u32),
}

/// 解析一条入站 TL 载荷。
///
/// 容器会被递归展开——上传时服务端会把 `saveBigFilePart` 的多个应答
/// 合并进一个容器，不展开就会漏掉应答、进度条永远不动。
pub fn parse_incoming(body: &[u8]) -> Result<Incoming, RpcError> {
    let mut r = Reader::new(body);
    let ctor = r.ctor().ok_or(RpcError::Malformed("构造函数"))?;
    match ctor {
        RPC_RESULT => {
            let req_msg_id = r.long().ok_or(RpcError::Malformed("req_msg_id"))?;
            // **先按剩余长度切一次快照再判断，不能连切两次**：
            // `Reader::take` 会推进游标，`take(remaining)` 之后再取就空了。
            let rest = r.take(r.remaining()).unwrap_or(&[]);
            // `result:Object` 里如果包的是 rpc_error，就按失败处理。
            let mut inner = Reader::new(rest);
            if inner.ctor() == Some(RPC_ERROR) {
                let code = inner.int().ok_or(RpcError::Malformed("error_code"))?;
                let message = inner.string().ok_or(RpcError::Malformed("error_message"))?;
                return Ok(Incoming::Error {
                    req_msg_id,
                    code,
                    message,
                });
            }
            Ok(Incoming::Result {
                req_msg_id,
                body: rest.to_vec(),
            })
        }
        RPC_ERROR => {
            let code = r.int().ok_or(RpcError::Malformed("error_code"))?;
            let message = r.string().ok_or(RpcError::Malformed("error_message"))?;
            Ok(Incoming::Error {
                req_msg_id: 0,
                code,
                message,
            })
        }
        BAD_SERVER_SALT => {
            let bad_msg_id = r.long().ok_or(RpcError::Malformed("bad_msg_id"))?;
            let _seq = r.int().ok_or(RpcError::Malformed("bad_msg_seqno"))?;
            let _code = r.int().ok_or(RpcError::Malformed("error_code"))?;
            let new_salt = r.long().ok_or(RpcError::Malformed("new_server_salt"))?;
            Ok(Incoming::BadSalt {
                bad_msg_id,
                new_salt,
            })
        }
        BAD_MSG_NOTIFICATION => {
            let bad_msg_id = r.long().ok_or(RpcError::Malformed("bad_msg_id"))?;
            let _seq = r.int().ok_or(RpcError::Malformed("bad_msg_seqno"))?;
            let error_code = r.int().ok_or(RpcError::Malformed("error_code"))?;
            Ok(Incoming::BadMsg {
                bad_msg_id,
                error_code,
            })
        }
        NEW_SESSION_CREATED => {
            let _first = r.long().ok_or(RpcError::Malformed("first_msg_id"))?;
            let _unique = r.long().ok_or(RpcError::Malformed("unique_id"))?;
            let salt = r.long().ok_or(RpcError::Malformed("server_salt"))?;
            Ok(Incoming::NewSession { salt })
        }
        PONG => {
            let _msg_id = r.long().ok_or(RpcError::Malformed("pong msg_id"))?;
            let ping_id = r.long().ok_or(RpcError::Malformed("ping_id"))?;
            Ok(Incoming::Pong { ping_id })
        }
        PING => {
            let ping_id = r.long().ok_or(RpcError::Malformed("ping_id"))?;
            Ok(Incoming::Ping { ping_id })
        }
        MSG_CONTAINER => {
            let count = r.int().ok_or(RpcError::Malformed("container count"))?;
            let count = usize::try_from(count).map_err(|_| RpcError::Malformed("count 为负"))?;
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                let _msg_id = r.long().ok_or(RpcError::Malformed("容器内 msg_id"))?;
                let _seq = r.int().ok_or(RpcError::Malformed("容器内 seq_no"))?;
                let len = r.int().ok_or(RpcError::Malformed("容器内 len"))?;
                let len = usize::try_from(len).map_err(|_| RpcError::Malformed("len 为负"))?;
                // 单条解析失败不该让整个容器报废：服务端常把「一个成功 + 一个
                // flood_wait 错误」放在同一个容器里，丢掉错误那条会表现为超时。
                // 同理，末尾被截断时也保留已经解出来的部分。
                let Some(item) = r.take(len) else { break };
                if let Ok(parsed) = parse_incoming(item) {
                    items.push(parsed);
                }
            }
            Ok(Incoming::Container(items))
        }
        other => Ok(Incoming::Other(other)),
    }
}

/// 构造 `ping#7abe77ec ping_id:long = Pong;`。
pub fn ping_body(ping_id: i64) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    put_int(&mut out, i32::try_from(PING).unwrap_or(0));
    put_long(&mut out, ping_id);
    out
}

/// 构造 `msgs_ack#62d6b459 msg_ids:Vector<long> = MsgsAck;`。
///
/// 服务端发来内容相关消息后必须回 ack，否则它会重发同一条直到超时。
pub fn msgs_ack_body(msg_ids: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + msg_ids.len() * 8);
    put_int(&mut out, i32::try_from(MSGS_ACK).unwrap_or(0));
    put_int(&mut out, i32::try_from(msg_ids.len()).unwrap_or(0));
    for id in msg_ids {
        put_long(&mut out, *id);
    }
    out
}

/// 构造 `gzip_packed#3072cfa1 packed_data:bytes = Object;`。
pub fn gzip_packed_body(packed: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + packed.len());
    put_int(&mut out, i32::try_from(GZIP_PACKED).unwrap_or(0));
    put_bytes(&mut out, packed);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tl::put_ctor;
    use crate::tl::put_string;

    fn auth() -> AuthKey {
        let mut key = [0u8; 256];
        for (i, b) in key.iter_mut().enumerate() {
            *b = u8::try_from(i % 251).unwrap_or(0);
        }
        AuthKey::new(key, 2, 1_700_000_000_000)
    }

    fn pad_for(body_len: usize) -> Vec<u8> {
        vec![0xAB; padding_len(PLAIN_HEADER_BYTES + body_len)]
    }

    /// 按「服务端 → 客户端」方向（x = 8）造一个包。
    fn server_packet(
        auth: &AuthKey,
        salt: i64,
        session_id: i64,
        msg_id: i64,
        seq_no: u32,
        body: &[u8],
        padding: &[u8],
    ) -> Vec<u8> {
        let mut plain = Vec::new();
        put_long(&mut plain, salt);
        put_long(&mut plain, session_id);
        put_long(&mut plain, msg_id);
        put_int(&mut plain, i32::try_from(seq_no).unwrap_or(0));
        put_int(&mut plain, i32::try_from(body.len()).unwrap_or(0));
        plain.extend_from_slice(body);
        plain.extend_from_slice(padding);
        let msg_key = compute_msg_key(auth.key(), &plain, 8);
        let (key, iv) = derive_msg_key(auth.key(), &msg_key, 8);
        let enc = ige_encrypt(&key, &iv, &plain);
        let mut out = Vec::new();
        out.extend_from_slice(&auth.id());
        out.extend_from_slice(&msg_key);
        out.extend_from_slice(&enc);
        out
    }

    #[test]
    fn message_id_is_monotonic_and_four_aligned() {
        let mut gen = MessageId::new(1_700_000_000_000);
        let a = gen.next(1_700_000_000_000);
        let b = gen.next(1_700_000_000_000);
        let c = gen.next(1_700_000_000_000);
        assert!(a < b && b < c, "同一毫秒内也必须递增");
        for id in [a, b, c] {
            assert_eq!(id & 3, 0, "低两位必须为 0");
        }
    }

    #[test]
    fn message_id_survives_a_clock_going_backwards() {
        let mut gen = MessageId::new(1_700_000_000_000);
        let a = gen.next(1_700_000_000_000);
        // 时钟回拨一秒：新值不能比已经发出去的小。
        let b = gen.next(1_699_999_999_000);
        assert!(b > a, "回拨后仍须递增，否则服务端当重传丢弃");
        assert_eq!(b & 3, 0);
    }

    #[test]
    fn seq_no_alternates_between_content_and_plain() {
        let mut seq = SeqNo::new();
        assert_eq!(seq.next_plain(), 0);
        assert_eq!(seq.next_content(), 1);
        assert_eq!(seq.next_content(), 3);
        assert_eq!(seq.next_plain(), 4);
        assert_eq!(seq.next_content(), 5);
    }

    #[test]
    fn padding_keeps_the_plaintext_block_aligned() {
        for body_len in [0usize, 1, 7, 15, 16, 17, 100, 4096] {
            let base = PLAIN_HEADER_BYTES + body_len;
            let pad = padding_len(base);
            assert_eq!((base + pad) % 16, 0, "body_len={body_len} 未对齐");
            assert!(
                (MIN_PADDING_BYTES..=MAX_PADDING_BYTES).contains(&pad),
                "body_len={body_len} 填充 {pad} 越界"
            );
        }
    }

    #[test]
    fn encrypt_puts_the_msg_key_in_the_clear() {
        let a = auth();
        let body = b"hello mtproto".to_vec();
        let packet = encrypt_message(&a, 1, 2, 3, 1, &body, &pad_for(body.len()));
        assert_eq!(&packet[..8], &a.id(), "前 8 字节是 auth_key_id");
        // 第 8..24 字节是明文 msg_key，可以用它反推密钥并解开。
        let mut key = [0u8; 16];
        key.copy_from_slice(&packet[8..24]);
        let (k, iv) = derive_msg_key(a.key(), &key, 0);
        let plain = ige_decrypt(&k, &iv, &packet[PACKET_HEADER_BYTES..]);
        assert_eq!(compute_msg_key(a.key(), &plain, 0), key);
    }

    #[test]
    fn encrypt_then_decrypt_round_trips() {
        let a = auth();
        let body = b"hello mtproto".to_vec();
        let padding = pad_for(body.len());
        let packet = server_packet(
            &a,
            0x1122_3344,
            0x5566_7788,
            0x1234_5678,
            1,
            &body,
            &padding,
        );
        let got = decrypt_message(&a, &packet).expect("应该能解开");
        assert_eq!(got.salt, 0x1122_3344);
        assert_eq!(got.session_id, 0x5566_7788);
        assert_eq!(got.msg_id, 0x1234_5678);
        assert_eq!(got.seq_no, 1);
        assert_eq!(got.body, body);
    }

    #[test]
    fn client_packet_cannot_be_read_as_a_server_packet() {
        let a = auth();
        let body = b"x".to_vec();
        let packet = encrypt_message(&a, 1, 2, 3, 1, &body, &pad_for(body.len()));
        // 方向反了：密钥派生用的是 x = 8，反算出来的 msg_key 对不上。
        match decrypt_message(&a, &packet) {
            Err(RpcError::MsgKeyMismatch) => {}
            other => panic!("期望 MsgKeyMismatch，实得 {other:?}"),
        }
    }

    #[test]
    fn wrong_auth_key_is_rejected_before_decrypting() {
        let a = auth();
        let mut other = [0u8; 256];
        other[0] = 0x7f;
        let b = AuthKey::new(other, 2, 1);
        let body = b"x".to_vec();
        let packet = server_packet(&a, 1, 2, 3, 1, &body, &pad_for(body.len()));
        match decrypt_message(&b, &packet) {
            Err(RpcError::WrongAuthKey { .. }) => {}
            other => panic!("期望 WrongAuthKey，实得 {other:?}"),
        }
    }

    #[test]
    fn truncated_packet_is_rejected() {
        let a = auth();
        match decrypt_message(&a, &[0u8; 8]) {
            Err(RpcError::Truncated { got, want }) => {
                assert_eq!(got, 8);
                assert_eq!(want, PACKET_HEADER_BYTES);
            }
            other => panic!("期望 Truncated，实得 {other:?}"),
        }
    }

    #[test]
    fn unaligned_payload_is_rejected() {
        let a = auth();
        let mut packet = Vec::new();
        packet.extend_from_slice(&a.id());
        packet.extend_from_slice(&[0u8; 16]);
        packet.extend_from_slice(&[0u8; 17]); // 不是 16 的倍数
        match decrypt_message(&a, &packet) {
            Err(RpcError::BadLength { got }) => assert_eq!(got, 17),
            other => panic!("期望 BadLength，实得 {other:?}"),
        }
    }

    #[test]
    fn unencrypted_message_round_trips() {
        let body = b"\xbe\x7e\x8e\xf1".to_vec();
        let packet = unencrypted_message(0x1234_5678, &body);
        let (id, got) = parse_unencrypted(&packet).expect("应该能解");
        assert_eq!(id, 0x1234_5678);
        assert_eq!(got, body);
    }

    #[test]
    fn unencrypted_parser_rejects_an_encrypted_packet() {
        let a = auth();
        let body = b"x".to_vec();
        let packet = encrypt_message(&a, 1, 2, 3, 1, &body, &pad_for(body.len()));
        assert!(parse_unencrypted(&packet).is_err());
    }

    #[test]
    fn rpc_result_is_parsed_with_its_body() {
        let mut body = Vec::new();
        put_ctor(&mut body, RPC_RESULT);
        put_long(&mut body, 42);
        put_ctor(&mut body, crate::tl::BOOL_TRUE);
        match parse_incoming(&body).expect("应该能解") {
            Incoming::Result { req_msg_id, body } => {
                assert_eq!(req_msg_id, 42);
                assert_eq!(body.len(), 4);
            }
            other => panic!("期望 Result，实得 {other:?}"),
        }
    }

    #[test]
    fn nested_rpc_error_inside_rpc_result_is_a_failure() {
        let mut body = Vec::new();
        put_ctor(&mut body, RPC_RESULT);
        put_long(&mut body, 7);
        put_ctor(&mut body, RPC_ERROR);
        put_int(&mut body, 420);
        put_string(&mut body, "FLOOD_WAIT_5");
        match parse_incoming(&body).expect("应该能解") {
            Incoming::Error {
                req_msg_id,
                code,
                message,
            } => {
                assert_eq!(req_msg_id, 7);
                assert_eq!(code, 420);
                assert_eq!(message, "FLOOD_WAIT_5");
            }
            other => panic!("期望 Error，实得 {other:?}"),
        }
    }

    #[test]
    fn bad_salt_carries_the_new_salt() {
        let mut body = Vec::new();
        put_ctor(&mut body, BAD_SERVER_SALT);
        put_long(&mut body, 99);
        put_int(&mut body, 1);
        put_int(&mut body, 48);
        put_long(&mut body, 0x0a0b_0c0d);
        match parse_incoming(&body).expect("应该能解") {
            Incoming::BadSalt {
                bad_msg_id,
                new_salt,
            } => {
                assert_eq!(bad_msg_id, 99);
                assert_eq!(new_salt, 0x0a0b_0c0d);
            }
            other => panic!("期望 BadSalt，实得 {other:?}"),
        }
    }

    #[test]
    fn container_expands_every_item_and_skips_broken_ones() {
        let mut inner_ok = Vec::new();
        put_ctor(&mut inner_ok, RPC_RESULT);
        put_long(&mut inner_ok, 1);
        put_ctor(&mut inner_ok, crate::tl::BOOL_TRUE);

        let mut body = Vec::new();
        put_ctor(&mut body, MSG_CONTAINER);
        put_int(&mut body, 2);
        put_long(&mut body, 10);
        put_int(&mut body, 1);
        put_int(&mut body, i32::try_from(inner_ok.len()).unwrap_or(0));
        body.extend_from_slice(&inner_ok);
        // 第二条故意只声明长度但不给内容：解析应跳过它而不是整包失败。
        put_long(&mut body, 11);
        put_int(&mut body, 1);
        put_int(&mut body, 8);
        match parse_incoming(&body).expect("应该能解") {
            Incoming::Container(items) => {
                assert_eq!(items.len(), 1, "坏掉的那条应被跳过");
                assert!(matches!(items[0], Incoming::Result { req_msg_id: 1, .. }));
            }
            other => panic!("期望 Container，实得 {other:?}"),
        }
    }

    #[test]
    fn unknown_constructor_is_passed_through() {
        let mut body = Vec::new();
        put_ctor(&mut body, 0x1234_5678);
        match parse_incoming(&body).expect("应该能解") {
            Incoming::Other(c) => assert_eq!(c, 0x1234_5678),
            other => panic!("期望 Other，实得 {other:?}"),
        }
    }

    #[test]
    fn msgs_ack_lists_every_id() {
        let body = msgs_ack_body(&[1, 2, 3]);
        let mut r = Reader::new(&body);
        assert_eq!(u32::try_from(r.int().unwrap_or(0)).unwrap_or(0), MSGS_ACK);
        assert_eq!(r.int(), Some(3));
        assert_eq!(r.long(), Some(1));
        assert_eq!(r.long(), Some(2));
        assert_eq!(r.long(), Some(3));
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn ping_body_has_the_expected_shape() {
        let body = ping_body(0x77);
        let mut r = Reader::new(&body);
        assert_eq!(u32::try_from(r.int().unwrap_or(0)).unwrap_or(0), PING);
        assert_eq!(r.long(), Some(0x77));
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn gzip_wrapper_uses_a_length_prefixed_bytes_field() {
        let body = gzip_packed_body(&[1, 2, 3]);
        let mut r = Reader::new(&body);
        assert_eq!(
            u32::try_from(r.int().unwrap_or(0)).unwrap_or(0),
            GZIP_PACKED
        );
        assert_eq!(r.bytes(), Some(&[1u8, 2, 3][..]));
        assert_eq!(r.remaining(), 0);
    }
}
