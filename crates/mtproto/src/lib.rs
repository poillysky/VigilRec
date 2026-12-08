//! Telegram MTProto 2.0 客户端（只做「上传一个文件」这一条路径）。
//!
//! 为什么自己实现而不是用 `grammers`：`grammers` 是一个完整的 Telegram
//! 客户端框架，拖进二十多个传递依赖（含 `tokio-tungstenite`、`quick-xml`、
//! `bitflags`、`chrono` 等），并且它的会话管理要求交互式登录（手机号 →
//! 验证码 → 2FA），而本项目的场景是**无人值守的守护进程**：会话必须能在
//! 部署时一次性生成好、之后只读不写。为了一个「>2GB 时换个上传通道」的
//! 分支引入整套客户端框架，代价与收益不成比例。
//!
//! 本 crate 的边界：
//!
//! - **只实现上传**：`initConnection` / `getConfig` / `upload.saveBigFilePart`
//!   / `messages.sendMedia` 四条。不实现收消息、更新、频道管理等。
//! - **不做登录**：`auth_key` 由外部（`vigilrecd telegram-login`）生成后
//!   存盘，本 crate 只读。会话文件格式见 [`session`]。
//! - **不重连**：一次上传是一次完整的 `connect → handshake → upload → close`。
//!   断线就整体失败并由上层重试——MTProto 的「重连续传」需要保存
//!   `msg_id` 序列与 `salt`，实现成本远高于重传整个分片。
//!
//! 分层：`tl`（序列化）→ `crypto`（AES-IGE / SHA / RSA）→ `transport`
//! （TCP + 长度前缀分帧）→ `session`（`auth_key` 持久化）→ `upload`
//! （分片上传编排）。

pub mod auth;
pub mod client;
pub mod crypto;
pub mod keys;
pub mod login;
pub mod rpc;
pub mod session;
pub mod tl;
pub mod transport;
pub mod upload;

pub use auth::{handshake, AuthError, GenAnswer, Handshake, ResPq, ServerDhInner};
pub use client::{random_session_id, ClientError, MtProtoClient, RpcTransport, LAYER};
pub use crypto::{
    auth_key_id, big_to_fixed, bytes_to_big, compute_msg_key, derive_msg_key, factorize, gcd,
    ige_decrypt, ige_encrypt, mod_pow, rsa_encrypt, rsa_pad, sha1, sha1_pair, sha256,
};
pub use keys::{
    fingerprint_of, KeyError, PublicKeyTable, RsaPublicKey, ALLOWED_EXPONENTS, MODULUS_BYTES,
};
pub use login::{load_session, login, LoginError, LoginOutcome};
pub use session::{AuthKey, SessionFile, SESSION_MAGIC, SESSION_VERSION};
pub use tl::{Reader, BOOL_FALSE, BOOL_TRUE};
pub use transport::{AbridgedTransport, Frame, TransportError, DC_ADDRESSES};
pub use upload::{
    upload_file, ChunkPlan, ChunkSender, UploadError, UploadOutcome, UploadProgress, UploadRequest,
};
