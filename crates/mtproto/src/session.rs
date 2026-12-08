//! `auth_key` 的磁盘格式。
//!
//! 会话文件是**二进制定长**而不是 JSON：`auth_key` 是 256 字节随机数据，
//! 塞进 JSON 要 base64（多 33% 体积且要引 `base64`），而 `mask.rs` 与
//! `config.yml` 的脱敏规则都按「字符串」处理——把密钥写成字符串字段，
//! 早晚会有人把它 `println!` 出来。二进制文件不会有这个问题：它不在
//! `config.yml` 里，也不会被 `/api/config` 序列化。
//!
//! 文件布局（固定 296 字节）：
//!
//! | 偏移 | 长度 | 含义 |
//! |---|---|---|
//! | 0 | 8 | 魔数 `VRMT` + 版本号（`u32` 小端） |
//! | 8 | 1 | DC ID |
//! | 9 | 7 | 保留（全 0，为将来加字段留位置） |
//! | 16 | 256 | `auth_key` |
//! | 272 | 8 | `auth_key_id`（冗余存一份，便于快速校验文件没坏） |
//! | 280 | 8 | 生成时间（Unix 毫秒，`i64` 小端） |
//! | 288 | 8 | CRC32（前面 288 字节的校验和，`u32` 小端 + 4 字节保留） |
//!
//! **为什么要存 `auth_key_id`**：读文件时能立刻判断「这 256 字节是不是真的
//! 密钥」——`SHA-1` 算出来的 ID 与文件里存的比一下，不一致说明文件被截断
//! 或拷坏。只靠长度校验挡不住「拷了一半但长度碰巧对」。

use std::path::{Path, PathBuf};

use crate::crypto::auth_key_id;

/// 文件魔数。
pub const SESSION_MAGIC: [u8; 4] = *b"VRMT";

/// 格式版本。
pub const SESSION_VERSION: u32 = 1;

/// 文件总长。
pub const SESSION_FILE_BYTES: usize = 296;

/// 会话文件错误。
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// 文件不存在。
    #[error("会话文件不存在：{0}")]
    Missing(PathBuf),
    /// 读失败。
    #[error("读会话文件失败：{0}")]
    Io(#[from] std::io::Error),
    /// 长度不对。
    #[error("会话文件长度 {got} 不是 {want}")]
    BadLength {
        /// 实际长度。
        got: usize,
        /// 期望长度。
        want: usize,
    },
    /// 魔数不对。
    #[error("不是 VigilRec 会话文件（魔数 {0:?}）")]
    BadMagic([u8; 4]),
    /// 版本不支持。
    #[error("会话文件版本 {got} 不受支持（当前 {want}）")]
    BadVersion {
        /// 文件里的版本。
        got: u32,
        /// 支持的版本。
        want: u32,
    },
    /// `auth_key_id` 与密钥不匹配。
    #[error("auth_key_id 与 auth_key 不匹配（文件已损坏或被截断）")]
    CorruptKey,
}

/// 一份可用的 `auth_key`。
#[derive(Clone)]
pub struct AuthKey {
    key: [u8; 256],
    dc_id: u8,
    created_at_ms: i64,
}

impl std::fmt::Debug for AuthKey {
    /// **手写 `Debug` 且不打印密钥本体**：默认 derive 会把 256 字节全打出来，
    /// 一旦有人 `tracing::debug!(?key, ...)` 就等于把会话凭据写进日志。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthKey")
            .field("dc_id", &self.dc_id)
            .field("created_at_ms", &self.created_at_ms)
            .field("auth_key_id", &hex_id(&self.id()))
            .finish_non_exhaustive()
    }
}

fn hex_id(id: &[u8; 8]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

impl AuthKey {
    /// 从裸密钥构造（测试与登录流程用）。
    pub fn new(key: [u8; 256], dc_id: u8, created_at_ms: i64) -> Self {
        Self {
            key,
            dc_id,
            created_at_ms,
        }
    }

    /// 密钥本体。
    pub fn key(&self) -> &[u8; 256] {
        &self.key
    }

    /// DC。
    pub fn dc_id(&self) -> u8 {
        self.dc_id
    }

    /// 生成时间。
    pub fn created_at_ms(&self) -> i64 {
        self.created_at_ms
    }

    /// `auth_key_id`。
    pub fn id(&self) -> [u8; 8] {
        auth_key_id(&self.key)
    }
}

/// 磁盘上的会话文件。
#[derive(Debug, Clone)]
pub struct SessionFile {
    /// 密钥。
    pub auth_key: AuthKey,
}

impl SessionFile {
    /// 构造。
    pub fn new(auth_key: AuthKey) -> Self {
        Self { auth_key }
    }

    /// 序列化成定长字节。
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SESSION_FILE_BYTES);
        out.extend_from_slice(&SESSION_MAGIC);
        out.extend_from_slice(&SESSION_VERSION.to_le_bytes());
        out.push(self.auth_key.dc_id);
        out.extend_from_slice(&[0u8; 7]);
        out.extend_from_slice(&self.auth_key.key);
        out.extend_from_slice(&self.auth_key.id());
        out.extend_from_slice(&self.auth_key.created_at_ms.to_le_bytes());
        // CRC 覆盖前 288 字节。
        let crc = crc32(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        debug_assert_eq!(out.len(), SESSION_FILE_BYTES);
        out
    }

    /// 从字节解析。
    pub fn from_bytes(raw: &[u8]) -> Result<Self, SessionError> {
        if raw.len() != SESSION_FILE_BYTES {
            return Err(SessionError::BadLength {
                got: raw.len(),
                want: SESSION_FILE_BYTES,
            });
        }
        let magic: [u8; 4] = raw[..4].try_into().unwrap_or([0; 4]);
        if magic != SESSION_MAGIC {
            return Err(SessionError::BadMagic(magic));
        }
        let version = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        if version != SESSION_VERSION {
            return Err(SessionError::BadVersion {
                got: version,
                want: SESSION_VERSION,
            });
        }
        let dc_id = raw[8];
        let mut key = [0u8; 256];
        key.copy_from_slice(&raw[16..272]);
        let stored_id: [u8; 8] = raw[272..280].try_into().unwrap_or([0; 8]);
        let created = i64::from_le_bytes([
            raw[280], raw[281], raw[282], raw[283], raw[284], raw[285], raw[286], raw[287],
        ]);
        let stored_crc = u32::from_le_bytes([raw[288], raw[289], raw[290], raw[291]]);
        if crc32(&raw[..288]) != stored_crc {
            return Err(SessionError::CorruptKey);
        }
        if auth_key_id(&key) != stored_id {
            return Err(SessionError::CorruptKey);
        }
        Ok(Self {
            auth_key: AuthKey::new(key, dc_id, created),
        })
    }

    /// 读文件。
    pub fn load(path: &Path) -> Result<Self, SessionError> {
        if !path.exists() {
            return Err(SessionError::Missing(path.to_path_buf()));
        }
        let raw = std::fs::read(path)?;
        Self::from_bytes(&raw)
    }

    /// 写文件（先写临时文件再原子替换）。
    ///
    /// **必须原子替换**：登录流程中断时留下半个文件，下次启动读到的
    /// 就是 `CorruptKey`，而用户看到的是「会话文件损坏」，不知道该重登还是
    /// 该删文件。原子替换保证「要么是完整的旧文件，要么是完整的新文件」。
    pub fn save(&self, path: &Path) -> Result<(), SessionError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, self.to_bytes())?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// CRC32（IEEE 多项式，与 `zip` 一致）。
///
/// 用它而不是 `sha256`：这里只需要「文件没被截断或拷坏」，不是防篡改。
/// CRC 的 1KB 表可以现算，且 `auth_key_id` 已经提供了密码学强度的校验。
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> AuthKey {
        let mut k = [0u8; 256];
        for (i, b) in k.iter_mut().enumerate() {
            *b = seed.wrapping_add(u8::try_from(i).unwrap_or(0));
        }
        AuthKey::new(k, 2, 1_700_000_000_000)
    }

    #[test]
    fn file_is_exactly_the_declared_size() {
        assert_eq!(
            SessionFile::new(key(1)).to_bytes().len(),
            SESSION_FILE_BYTES
        );
    }

    #[test]
    fn round_trips_through_bytes() {
        let f = SessionFile::new(key(9));
        let back = SessionFile::from_bytes(&f.to_bytes()).expect("应该能解析");
        assert_eq!(back.auth_key.key(), f.auth_key.key());
        assert_eq!(back.auth_key.dc_id(), 2);
        assert_eq!(back.auth_key.created_at_ms(), 1_700_000_000_000);
    }

    #[test]
    fn debug_does_not_print_the_key() {
        let text = format!("{:?}", key(3));
        assert!(text.contains("AuthKey"));
        assert!(!text.contains("3, 4, 5"), "不能把密钥字节打出来：{text}");
        // 只允许出现 auth_key_id 的十六进制。
        assert!(text.contains("auth_key_id"));
    }

    #[test]
    fn truncated_file_is_rejected() {
        let mut raw = SessionFile::new(key(1)).to_bytes();
        raw.truncate(100);
        assert!(matches!(
            SessionFile::from_bytes(&raw),
            Err(SessionError::BadLength { got: 100, .. })
        ));
    }

    #[test]
    fn bad_magic_is_rejected() {
        let mut raw = SessionFile::new(key(1)).to_bytes();
        raw[..4].copy_from_slice(b"XXXX");
        assert!(matches!(
            SessionFile::from_bytes(&raw),
            Err(SessionError::BadMagic(_))
        ));
    }

    #[test]
    fn future_version_is_rejected_not_guessed() {
        let mut raw = SessionFile::new(key(1)).to_bytes();
        raw[4..8].copy_from_slice(&99u32.to_le_bytes());
        assert!(matches!(
            SessionFile::from_bytes(&raw),
            Err(SessionError::BadVersion { got: 99, .. })
        ));
    }

    #[test]
    fn flipped_key_byte_is_caught_by_auth_key_id() {
        // 改密钥的一个字节：长度没变、CRC 也对得上（因为我们同时重算 CRC），
        // 只有 auth_key_id 能发现「这不是同一把密钥」。
        let mut f = SessionFile::new(key(1)).to_bytes();
        f[16] ^= 0xff;
        let crc = crc32(&f[..288]);
        f[288..292].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            SessionFile::from_bytes(&f),
            Err(SessionError::CorruptKey)
        ));
    }

    #[test]
    fn flipped_byte_outside_the_key_is_caught_by_crc() {
        let mut f = SessionFile::new(key(1)).to_bytes();
        f[9] ^= 0x01; // 保留位
        assert!(matches!(
            SessionFile::from_bytes(&f),
            Err(SessionError::CorruptKey)
        ));
    }

    #[test]
    fn saves_and_loads_atomically() {
        let dir = std::env::temp_dir().join(format!("vigilrec-sess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("telegram.session");
        let f = SessionFile::new(key(5));
        f.save(&path).expect("应该能写");
        let back = SessionFile::load(&path).expect("应该能读");
        assert_eq!(back.auth_key.key(), f.auth_key.key());
        assert!(!path.with_extension("tmp").exists(), "临时文件应已改名");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_a_distinct_error() {
        let path = std::env::temp_dir().join("vigilrec-definitely-missing.session");
        let _ = std::fs::remove_file(&path);
        assert!(matches!(
            SessionFile::load(&path),
            Err(SessionError::Missing(_))
        ));
    }

    #[test]
    fn crc32_matches_the_ieee_vector() {
        // "123456789" 的标准 CRC32 是 0xcbf43926。
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }
}
