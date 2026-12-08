//! Telegram 服务端 RSA 公钥表。
//!
//! # 为什么不把官方公钥硬编码进来
//!
//! Telegram 的 `resPQ` 只回一串 `fingerprints`（`long`），真正的模数 `n`
//! 与指数 `e` 必须由客户端自己持有。官方文档给的是 DER/PEM 形态的公钥，
//! 抄写时必须**逐字节**正确：`n` 少一个字节、多一个前导零、或者把 DER
//! 头声明的长度当数据，都会让 `rsa_pow` 算出一个看起来正常但服务端解不开
//! 的密文，结果是 `server_DH_params_fail` —— 而这条错误里**不会**提示
//! 「你的公钥不对」，排查会绕很久（真实的失败点在三层之外）。
//!
//! 所以这里把信任锚放在**部署时提供的数据文件**里：解析、校验、匹配
//! 全在本模块，`auth` 只负责算术。好处是：
//!
//! 1. 公钥可以随 Telegram 换钥单独更新，不必重新编译二进制；
//! 2. 解析时的每一条校验（长度、指数取值、指纹一致性）都能单独测；
//! 3. 仓库里不含任何密钥材料 —— 与「凭据只放本地 `config.yml` / `data/`」
//!    这条硬规则一致。
//!
//! # 文件格式
//!
//! ```json
//! {
//!   "keys": [
//!     {
//!       "fingerprint": "-3414540481677951611",
//!       "n": "<512 个 hex 字符，256 字节大端>",
//!       "e": "010001"
//!     }
//!   ]
//! }
//! ```
//!
//! `fingerprint` 用**十进制字符串**而不是数字：`i64` 的边界值（`-9223372036854775808`）
//! 在部分 JSON 实现里会被读成浮点丢精度，而指纹必须逐位精确匹配。
//!
//! # 指纹怎么算
//!
//! `fingerprint = SHA1(n || e)[-8..]`（取摘要**末尾** 8 字节，按小端读成
//! `i64`），`n` 是定长 256 字节、`e` 是定长大端字节。见 [`fingerprint_of`]。

use crate::auth::AuthError;
use crate::crypto::{big_to_fixed, bytes_to_big};
use num_bigint::BigUint;
use std::path::{Path, PathBuf};

/// 模数字节数。Telegram 只用 2048 位密钥，其它长度一律拒绝：
/// 短于 256 字节的模数无法容纳 192 字节的 `rsa_pad` 输出加填充，
/// 长于 256 字节则 `encrypted_data` 超出 `bytes` 字段的长度语义。
pub const MODULUS_BYTES: usize = 256;

/// 允许的公开指数。Telegram 现役公钥用 `65537`，历史上出现过 `3`。
///
/// 不接受任意值：`e = 1` 会让「加密」等于恒等映射（`resPQ` 里传什么
/// 都原样可见），而 `e` 为偶数时 `n` 必然不是两个大素数之积。
pub const ALLOWED_EXPONENTS: [u32; 2] = [3, 65_537];

/// 公钥表加载/校验错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyError {
    /// 文件不存在。
    Missing(PathBuf),
    /// 读文件失败。
    Io(String),
    /// JSON 结构不对。
    BadJson(String),
    /// 一条公钥都没有。
    Empty,
    /// hex 字段非法。
    BadHex {
        /// 出错的字段名（`n` 或 `e`）。
        field: &'static str,
    },
    /// 数值校验不通过。
    BadKey(String),
}

impl KeyError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing(_) => "mtproto.key_missing",
            Self::Io(_) => "mtproto.key_io",
            Self::BadJson(_) => "mtproto.key_bad_json",
            Self::Empty => "mtproto.key_empty",
            Self::BadHex { .. } => "mtproto.key_bad_hex",
            Self::BadKey(_) => "mtproto.key_invalid",
        }
    }
}

impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(p) => write!(f, "公钥文件不存在：{}", p.display()),
            Self::Io(e) => write!(f, "读取公钥文件失败：{e}"),
            Self::BadJson(e) => write!(f, "公钥文件格式错误：{e}"),
            Self::Empty => write!(f, "公钥文件里没有任何密钥"),
            Self::BadHex { field } => write!(f, "公钥字段 {field} 不是合法的十六进制"),
            Self::BadKey(e) => write!(f, "公钥数值非法：{e}"),
        }
    }
}

impl std::error::Error for KeyError {}

impl From<KeyError> for AuthError {
    fn from(e: KeyError) -> Self {
        // 公钥表的问题在握手开始前就暴露，归到 `Malformed` 会把排查引向
        // 「报文结构错了」这个方向，所以走独立的 `Key` 变体。
        Self::Key(e.to_string())
    }
}

/// 一把服务端 RSA 公钥。
#[derive(Clone)]
pub struct RsaPublicKey {
    /// `resPQ` 里出现的那串指纹。
    fingerprint: i64,
    /// 模数（256 字节大端）。
    modulus: BigUint,
    /// 公开指数。
    exponent: BigUint,
}

impl RsaPublicKey {
    /// 指纹。
    pub fn fingerprint(&self) -> i64 {
        self.fingerprint
    }

    /// 模数。
    pub fn modulus(&self) -> &BigUint {
        &self.modulus
    }

    /// 公开指数。
    pub fn exponent(&self) -> &BigUint {
        &self.exponent
    }

    /// 按指纹重算一次并与存下来的值比对。
    ///
    /// 加载时已经校验过一次，保留这个方法是给「手工改过文件」与
    /// 诊断工具用的：文件里写错指纹时，握手会在 `pick` 阶段就找不到密钥，
    /// 现象是「`resPQ` 里给的指纹一个都匹配不上」，比解不开密文好查得多。
    pub fn verify_fingerprint(&self) -> bool {
        self.fingerprint == fingerprint_of(&self.modulus, &self.exponent)
    }
}

impl std::fmt::Debug for RsaPublicKey {
    /// 只打指纹与位长。
    ///
    /// `n` 不是秘密，但一段 512 字符的 hex 打进日志会淹没上下文，
    /// 而且日志里出现「长得像密钥的串」会触发各种扫描告警。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RsaPublicKey")
            .field("fingerprint", &self.fingerprint)
            .field("bits", &self.modulus.bits())
            .field("e", &self.exponent)
            .finish()
    }
}

/// 公钥表。
#[derive(Debug, Clone, Default)]
pub struct PublicKeyTable {
    keys: Vec<RsaPublicKey>,
}

impl PublicKeyTable {
    /// 从内存里的一组 `(指纹, n, e)` 构造。
    ///
    /// 供测试与「调用方已有密钥」的场景使用；正常路径走 [`Self::load`]。
    pub fn from_keys(raw: &[(i64, &[u8], &[u8])]) -> Result<Self, KeyError> {
        if raw.is_empty() {
            return Err(KeyError::Empty);
        }
        let mut keys = Vec::with_capacity(raw.len());
        for (fingerprint, n, e) in raw {
            keys.push(parse_key(*fingerprint, n, e)?);
        }
        Ok(Self { keys })
    }

    /// 从 JSON 文件加载。
    pub fn load(path: &Path) -> Result<Self, KeyError> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                KeyError::Missing(path.to_path_buf())
            } else {
                KeyError::Io(e.to_string())
            }
        })?;
        Self::from_json(&text)
    }

    /// 从 JSON 文本加载。
    pub fn from_json(text: &str) -> Result<Self, KeyError> {
        let doc: serde_json::Value =
            serde_json::from_str(text).map_err(|e| KeyError::BadJson(e.to_string()))?;
        let list = doc
            .get("keys")
            .and_then(|v| v.as_array())
            .ok_or_else(|| KeyError::BadJson("缺少 keys 数组".to_string()))?;
        if list.is_empty() {
            return Err(KeyError::Empty);
        }
        let mut keys = Vec::with_capacity(list.len());
        for item in list {
            let fingerprint = item
                .get("fingerprint")
                .and_then(|v| v.as_str())
                .ok_or_else(|| KeyError::BadJson("fingerprint 必须是字符串".to_string()))?
                .trim()
                .parse::<i64>()
                .map_err(|_| KeyError::BadJson("fingerprint 不是十进制 i64".to_string()))?;
            let n = item
                .get("n")
                .and_then(|v| v.as_str())
                .ok_or_else(|| KeyError::BadJson("n 必须是字符串".to_string()))?;
            let e = item
                .get("e")
                .and_then(|v| v.as_str())
                .ok_or_else(|| KeyError::BadJson("e 必须是字符串".to_string()))?;
            let n = hex_to_bytes(n).ok_or(KeyError::BadHex { field: "n" })?;
            let e = hex_to_bytes(e).ok_or(KeyError::BadHex { field: "e" })?;
            keys.push(parse_key(fingerprint, &n, &e)?);
        }
        Ok(Self { keys })
    }

    /// 密钥数量。
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// 是否为空（`load` 成功后恒为 `false`）。
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// 按 `resPQ` 给的指纹挑一把。
    ///
    /// 按**服务端给出的顺序**匹配：服务端偶尔会同时回多把指纹（换钥过渡期），
    /// 排在前面的是它当前愿意接受的那把。本地按自己的顺序挑会用到已下线的密钥。
    pub fn pick(&self, fingerprints: &[i64]) -> Option<&RsaPublicKey> {
        for wanted in fingerprints {
            if let Some(key) = self.keys.iter().find(|k| k.fingerprint == *wanted) {
                return Some(key);
            }
        }
        None
    }

    /// 全部指纹（诊断用）。
    pub fn fingerprints(&self) -> Vec<i64> {
        self.keys.iter().map(|k| k.fingerprint).collect()
    }
}

/// 由 `n` 与 `e` 算指纹：`SHA1(n || e)` 的**末尾** 8 字节按小端读成 `i64`。
///
/// `n` 必须左补零到 [`MODULUS_BYTES`]，`e` 必须是无前导零的大端字节。
/// 补零方向错了算出的指纹完全不同 —— 这正是「文件里写错指纹」最容易
/// 犯的错，所以 [`parse_key`] 会重算一次并要求一致。
pub fn fingerprint_of(modulus: &BigUint, exponent: &BigUint) -> i64 {
    let n = big_to_fixed(modulus, MODULUS_BYTES);
    let e = exponent.to_bytes_be();
    let mut buf = Vec::with_capacity(MODULUS_BYTES + e.len());
    buf.extend_from_slice(&n);
    buf.extend_from_slice(&e);
    let digest = crate::crypto::sha1(&buf);
    let mut tail = [0u8; 8];
    tail.copy_from_slice(&digest[12..20]);
    i64::from_le_bytes(tail)
}

fn parse_key(fingerprint: i64, n: &[u8], e: &[u8]) -> Result<RsaPublicKey, KeyError> {
    if n.len() != MODULUS_BYTES {
        return Err(KeyError::BadKey(format!(
            "模数必须是 {MODULUS_BYTES} 字节，实际 {} 字节",
            n.len()
        )));
    }
    // 首字节为 0 说明给了 257 字节的带前导零形式，或者给了更短但没补齐的模数。
    // 两种都会让 `rsa_pad` 的目标长度对不上，宁可在这里拒。
    if n[0] == 0 {
        return Err(KeyError::BadKey(
            "模数首字节为 0（多余的或缺失的前导零）".to_string(),
        ));
    }
    if e.is_empty() || e.len() > 4 {
        return Err(KeyError::BadKey(format!(
            "公开指数必须是 1~4 字节，实际 {} 字节",
            e.len()
        )));
    }
    let modulus = bytes_to_big(n);
    let exponent = bytes_to_big(e);
    let exp_u32 = u32::try_from(exponent.clone())
        .map_err(|_| KeyError::BadKey("公开指数超出 u32".to_string()))?;
    if !ALLOWED_EXPONENTS.contains(&exp_u32) {
        return Err(KeyError::BadKey(format!(
            "公开指数 {exp_u32} 不在允许集合 {ALLOWED_EXPONENTS:?} 内"
        )));
    }
    if modulus.bits() < 2048 {
        return Err(KeyError::BadKey(format!(
            "模数只有 {} 位，少于 2048",
            modulus.bits()
        )));
    }
    let key = RsaPublicKey {
        fingerprint,
        modulus,
        exponent,
    };
    if !key.verify_fingerprint() {
        return Err(KeyError::BadKey(format!(
            "指纹 {fingerprint} 与重算结果 {} 不一致",
            fingerprint_of(key.modulus(), key.exponent())
        )));
    }
    Ok(key)
}

fn hex_to_bytes(raw: &str) -> Option<Vec<u8>> {
    let s = raw.trim();
    if s.is_empty() || !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_val(bytes[i])?;
        let lo = hex_val(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一对玩具密钥：`n` 用真实形状的 256 字节随机数（只校验长度与指纹，
    /// 不做模幂），`e = 65537`。
    fn toy(n: &[u8], e: u32) -> (i64, Vec<u8>, Vec<u8>) {
        let modulus = bytes_to_big(n);
        let exponent = BigUint::from(e);
        let fp = fingerprint_of(&modulus, &exponent);
        (fp, n.to_vec(), e.to_be_bytes().to_vec())
    }

    fn modulus(seed: u8) -> Vec<u8> {
        let mut n = vec![0u8; MODULUS_BYTES];
        // 首字节高位必须置 1，否则 `bits() < 2048`。
        n[0] = 0xc0 | (seed & 0x3f);
        for (i, b) in n.iter_mut().enumerate().skip(1) {
            *b = (i as u8).wrapping_mul(seed).wrapping_add(7);
        }
        n
    }

    #[test]
    fn loads_a_well_formed_table() {
        let n = modulus(1);
        let (fp, _, _) = toy(&n, 65_537);
        let json = format!(
            r#"{{"keys":[{{"fingerprint":"{fp}","n":"{}","e":"010001"}}]}}"#,
            n.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        let table = PublicKeyTable::from_json(&json).expect("应能加载");
        assert_eq!(table.len(), 1);
        assert!(!table.is_empty());
        assert_eq!(table.fingerprints(), vec![fp]);
    }

    #[test]
    fn picks_by_the_server_supplied_order() {
        let a = modulus(1);
        let b = modulus(2);
        let (fp_a, na, ea) = toy(&a, 65_537);
        let (fp_b, nb, eb) = toy(&b, 3);
        let table =
            PublicKeyTable::from_keys(&[(fp_a, &na, &ea), (fp_b, &nb, &eb)]).expect("应能构造");
        // 服务端把 b 排在前面 → 必须选 b。
        let picked = table.pick(&[fp_b, fp_a]).expect("应命中");
        assert_eq!(picked.fingerprint(), fp_b);
        let picked = table.pick(&[fp_a]).expect("应命中");
        assert_eq!(picked.fingerprint(), fp_a);
    }

    #[test]
    fn unknown_fingerprints_are_not_matched() {
        let n = modulus(3);
        let (fp, na, ea) = toy(&n, 65_537);
        let table = PublicKeyTable::from_keys(&[(fp, &na, &ea)]).expect("应能构造");
        assert!(table.pick(&[fp.wrapping_add(1)]).is_none());
        assert!(table.pick(&[]).is_none());
    }

    #[test]
    fn missing_file_is_reported_distinctly() {
        let path = std::env::temp_dir().join(format!(
            "vigilrec-keys-missing-{}-{}.json",
            std::process::id(),
            "a"
        ));
        let err = PublicKeyTable::load(&path).expect_err("不存在应报错");
        assert_eq!(err.code(), "mtproto.key_missing");
    }

    #[test]
    fn saves_and_loads_through_disk() {
        let n = modulus(4);
        let (fp, _, _) = toy(&n, 65_537);
        let hex: String = n.iter().map(|b| format!("{b:02x}")).collect();
        let json = format!(r#"{{"keys":[{{"fingerprint":"{fp}","n":"{hex}","e":"010001"}}]}}"#);
        let path = std::env::temp_dir().join(format!(
            "vigilrec-keys-roundtrip-{}-{}.json",
            std::process::id(),
            "b"
        ));
        std::fs::write(&path, &json).expect("写临时文件");
        let table = PublicKeyTable::load(&path).expect("应能加载");
        let _ = std::fs::remove_file(&path);
        assert_eq!(table.fingerprints(), vec![fp]);
    }

    #[test]
    fn wrong_length_modulus_is_rejected() {
        let short = vec![0xc1u8; MODULUS_BYTES - 1];
        let err = PublicKeyTable::from_keys(&[(0, &short, &[1, 0, 1])]).expect_err("应拒绝");
        assert_eq!(err.code(), "mtproto.key_invalid");
        assert!(err.to_string().contains("256"));
    }

    #[test]
    fn leading_zero_modulus_is_rejected() {
        let mut n = modulus(5);
        n[0] = 0;
        let err = PublicKeyTable::from_keys(&[(0, &n, &[1, 0, 1])]).expect_err("应拒绝");
        assert!(err.to_string().contains("前导零"));
    }

    #[test]
    fn disallowed_exponent_is_rejected() {
        let n = modulus(6);
        let err = PublicKeyTable::from_keys(&[(0, &n, &[0x01])]).expect_err("应拒绝");
        assert!(err.to_string().contains("公开指数"));
    }

    #[test]
    fn mismatched_fingerprint_is_rejected() {
        let n = modulus(7);
        let (fp, _, _) = toy(&n, 65_537);
        let err =
            PublicKeyTable::from_keys(&[(fp.wrapping_add(1), &n, &[1, 0, 1])]).expect_err("应拒绝");
        assert!(err.to_string().contains("指纹"));
    }

    #[test]
    fn empty_table_is_rejected() {
        assert_eq!(
            PublicKeyTable::from_keys(&[])
                .expect_err("空表应拒绝")
                .code(),
            "mtproto.key_empty"
        );
        assert_eq!(
            PublicKeyTable::from_json(r#"{"keys":[]}"#)
                .expect_err("空数组应拒绝")
                .code(),
            "mtproto.key_empty"
        );
    }

    #[test]
    fn bad_json_shapes_are_rejected() {
        for text in [
            "not json",
            "{}",
            r#"{"keys":{}}"#,
            r#"{"keys":[{"fingerprint":1,"n":"00","e":"01"}]}"#,
            r#"{"keys":[{"fingerprint":"abc","n":"00","e":"01"}]}"#,
            r#"{"keys":[{"fingerprint":"1"}]}"#,
        ] {
            let err = PublicKeyTable::from_json(text).expect_err("应拒绝");
            assert_eq!(err.code(), "mtproto.key_bad_json", "{text}");
        }
    }

    #[test]
    fn odd_length_hex_is_rejected() {
        let json = format!(
            r#"{{"keys":[{{"fingerprint":"0","n":"{}","e":"010001"}}]}}"#,
            "ab".repeat(MODULUS_BYTES - 1) + "a"
        );
        assert_eq!(
            PublicKeyTable::from_json(&json).expect_err("应拒绝").code(),
            "mtproto.key_bad_hex"
        );
    }

    #[test]
    fn fingerprint_is_the_tail_of_sha1() {
        let n = modulus(8);
        let fp = fingerprint_of(&bytes_to_big(&n), &BigUint::from(65_537u32));
        let mut buf = n.clone();
        buf.extend_from_slice(&[0x01, 0x00, 0x01]);
        let digest = crate::crypto::sha1(&buf);
        let mut tail = [0u8; 8];
        tail.copy_from_slice(&digest[12..20]);
        assert_eq!(fp, i64::from_le_bytes(tail));
    }

    #[test]
    fn debug_does_not_dump_the_modulus() {
        let n = modulus(9);
        let (fp, na, ea) = toy(&n, 65_537);
        let table = PublicKeyTable::from_keys(&[(fp, &na, &ea)]).expect("应能构造");
        let text = format!("{:?}", table);
        // 256 字节的 hex 是 512 字符，Debug 里不该出现。
        assert!(text.len() < 200, "Debug 输出过长：{text}");
        assert!(text.contains("fingerprint"));
    }
}
