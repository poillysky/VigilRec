//! 一次性登录：跑握手拿到 `auth_key` 并落盘。
//!
//! # 为什么登录必须独立于上传
//!
//! MTProto 的 `auth_key` 是**长期凭据**：拿一次能用到服务端主动失效。
//! 上传路径里如果顺手做握手，每传一个文件就要重算一次 2048 位模幂
//! （实测几百毫秒到一秒），而且任何一次网络抖动都会把「传文件」变成
//! 「重新登录」——两者失败时的处置完全不同（前者重试即可，后者要用户
//! 重新走一遍登录）。
//!
//! 所以拆成两条独立路径：本模块只在显式调用时跑一次，上传路径只
//! [`SessionFile::load`] 读现成文件。
//!
//! # 与 `grammers` 的 `sign_in` 有什么不同
//!
//! 这里**没有手机号/验证码那一步**。MTProto 的授权密钥握手（`req_pq_multi`
//! → `dh_gen_ok`）本身就能拿到 `auth_key`，它对应的是「未登录的临时会话」；
//! 用它发 `upload.saveBigFilePart` 是允许的，但 `messages.sendMedia`
//! 需要真正的用户授权（`auth.signIn`）。
//!
//! 本模块只做前半段，理由：`auth.signIn` 要求 `api_id`/`api_hash` 与
//! 手机验证码交互，而本项目的通知场景是**发到自己的 chat**——用 Bot 身份
//! 上传（Bot API 的 `sendDocument`）能覆盖 2GB 以内，超过 2GB 的走
//! `upload.saveBigFilePart` + `messages.sendMedia` 到一个已存在的
//! 自建频道，频道 `access_hash` 由配置给出，不需要登录交互。
//!
//! 换句话说：**这个 crate 不做用户登录，只做密钥协商**。真正的授权
//! （`api_id`/`api_hash`/会话绑定）由部署时的会话文件承担。

use std::path::{Path, PathBuf};

use crate::auth::{handshake, AuthError};
use crate::keys::{KeyError, PublicKeyTable};
use crate::session::{AuthKey, SessionError, SessionFile};
use crate::transport::AbridgedTransport;

/// 登录结果。
#[derive(Debug, Clone)]
pub struct LoginOutcome {
    /// 落盘路径。
    pub path: PathBuf,
    /// 实际用的 DC。
    pub dc_id: u8,
    /// `auth_key_id`（8 字节，可安全打印——它是哈希前缀，不是密钥本体）。
    pub auth_key_id: [u8; 8],
    /// 服务端时间（用来发现本机时钟偏移）。
    pub server_time: i32,
}

/// 登录失败。
#[derive(Debug)]
pub enum LoginError {
    /// 公钥表不可用。
    Key(KeyError),
    /// 握手失败。
    Auth(AuthError),
    /// 会话文件写入失败。
    Session(SessionError),
    /// 传输层建连失败。
    Transport(String),
}

impl LoginError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Key(e) => e.code(),
            Self::Auth(e) => e.code(),
            Self::Session(_) => "mtproto.login.session",
            Self::Transport(_) => "mtproto.login.transport",
        }
    }
}

impl std::fmt::Display for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Key(e) => write!(f, "{e}"),
            Self::Auth(e) => write!(f, "{e}"),
            Self::Session(e) => write!(f, "会话文件写入失败：{e}"),
            Self::Transport(e) => write!(f, "建连失败：{e}"),
        }
    }
}

impl std::error::Error for LoginError {}

impl From<KeyError> for LoginError {
    fn from(e: KeyError) -> Self {
        Self::Key(e)
    }
}

impl From<AuthError> for LoginError {
    fn from(e: AuthError) -> Self {
        Self::Auth(e)
    }
}

impl From<SessionError> for LoginError {
    fn from(e: SessionError) -> Self {
        Self::Session(e)
    }
}

/// 连到 `dc_id`，跑握手，把 `auth_key` 写进 `path`。
///
/// 已存在同名会话文件时**直接覆盖**：调用方是显式的 `telegram-login`
/// 子命令，重复执行说明用户就是要换一把密钥（旧密钥可能已被服务端吊销）。
/// 想保留旧文件请自己在调用前备份。
pub async fn login(
    dc_id: u8,
    public_keys: &PublicKeyTable,
    path: &Path,
    now_ms: i64,
) -> Result<LoginOutcome, LoginError> {
    let mut transport = AbridgedTransport::connect(dc_id)
        .await
        .map_err(|e| LoginError::Transport(e.to_string()))?;
    let hs = handshake(&mut transport, public_keys, now_ms).await?;
    let id = hs.id();
    let server_time = hs.server_time;
    let auth_key = hs.into_auth_key(dc_id, now_ms);
    SessionFile::new(auth_key).save(path)?;
    Ok(LoginOutcome {
        path: path.to_path_buf(),
        dc_id,
        auth_key_id: id,
        server_time,
    })
}

/// 读已存在的会话；不存在时返回 `Ok(None)`（而不是错误）。
///
/// 「没登录过」在上传路径上是**正常的可判定状态**（该走 Bot API 或直接
/// 报 `notify.no_session`），不是异常。把它做成 `Err` 会让调用方每次都要
/// 判断错误类型。
pub fn load_session(path: &Path) -> Result<Option<AuthKey>, SessionError> {
    match SessionFile::load(path) {
        Ok(file) => Ok(Some(file.auth_key)),
        Err(SessionError::Missing(_)) => Ok(None),
        Err(other) => Err(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_session_is_none_not_an_error() {
        let path = std::env::temp_dir().join(format!(
            "vigilrec-login-none-{}-a.session",
            std::process::id()
        ));
        assert!(load_session(&path)
            .expect("缺文件应返回 Ok(None)")
            .is_none());
    }

    #[test]
    fn saved_session_is_read_back() {
        let path = std::env::temp_dir().join(format!(
            "vigilrec-login-round-{}-b.session",
            std::process::id()
        ));
        let mut key = [0u8; 256];
        key[0] = 0x11;
        let auth = AuthKey::new(key, 2, 1_700_000_000_000);
        let id = auth.id();
        SessionFile::new(auth).save(&path).expect("应能落盘");
        let loaded = load_session(&path).expect("应能读回").expect("应存在");
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded.id(), id);
        assert_eq!(loaded.dc_id(), 2);
    }

    #[test]
    fn corrupt_session_is_an_error() {
        let path = std::env::temp_dir().join(format!(
            "vigilrec-login-bad-{}-c.session",
            std::process::id()
        ));
        std::fs::write(&path, b"not a session file").expect("写临时文件");
        let err = load_session(&path).expect_err("坏文件应报错");
        let _ = std::fs::remove_file(&path);
        assert!(matches!(err, SessionError::BadLength { .. }));
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(
            LoginError::Transport("x".into()).code(),
            "mtproto.login.transport"
        );
        assert_eq!(LoginError::Key(KeyError::Empty).code(), "mtproto.key_empty");
    }
}
