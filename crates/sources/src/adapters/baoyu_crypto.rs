//! 鲍鱼平台加解密（对齐 06§6.2 / refs/girlcams baoyu_client.go，私有平台无第三方参考）。
//!
//! 关键事实（逐字节对齐 girlcams baoyu_client.go）：
//! - 业务接口 data 加密：AES-CBC，**key = bYKey 的 32 字节 ASCII**（即 AES-256），IV = key[:16]，
//!   PKCS7，输出 **base64**（StdEncoding）。bYKey = "433204914B1B8C53EAA43267A3AEE87D"。
//! - auth = md5(ts + AppKey)，**大写 hex**；AppKey = "kk_baoyu"。
//! - once = md5("once" + randomUUID())，大写 hex。
//! - 响应体：base64(AES-256-CBC(key,IV=key[:16])) 解密 → JSON。
//! - 私有流（383 getPrivateLimit）：响应 base64(AES-**128**-CBC)，
//!   key = md5hex(token)[..16] 的 **ASCII 字节**，iv = md5hex(token)[16..32] 的 **ASCII 字节**，
//!   PKCS7 由 `decrypt_padded_vec_mut` 自动去掉，token 取 Authorization 用 "Bearer " 前缀。
//! - HLS key 自定义密文（440 番茄）：_ALPHA 位移解码 + md5 魔数，见 desc_data/decrypt_key_payload。

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use md5::{Digest, Md5};

type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;
/// 383 私有流用的是 **AES-128**（key = md5hex(token)[..16] 的 ASCII 字节）。
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

/// 鲍鱼固定 AES Key（32 字节 ASCII → AES-256）。
pub const BY_KEY: &[u8; 32] = b"433204914B1B8C53EAA43267A3AEE87D";
/// 鲍鱼 API 域名。
pub const BY_HOST: &str = "https://103.44.236.131:8001";
/// 应用 Key（auth 用）。
pub const BY_APP_KEY: &str = "kk_baoyu";
/// 客户端版本。
pub const BY_VERSION: &str = "1.2.11";

/// HLS key 自定义密文用的字母表（对齐 bYAlpha）。
pub const BY_ALPHA: &[u8] = b"GHI9+JKLxyz012MNOPYbcRSTUVW8/ABCw3DEZaFXefghijklm7=nopqrsdQtuv456";
/// HLS key 魔数（对齐 bYAlphaMagic）。
pub const BY_ALPHA_MAGIC: &str = "24a1d6ff39d8";

fn hex_upper(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// md5 大写 hex。
pub fn md5_upper(s: &str) -> String {
    let mut h = Md5::new();
    h.update(s.as_bytes());
    hex_upper(&h.finalize())
}

/// md5 小写 hex。
pub fn md5_lower(s: &str) -> String {
    let mut h = Md5::new();
    h.update(s.as_bytes());
    hex_lower(&h.finalize())
}

/// auth = md5(ts + AppKey)，**小写** hex。
///
/// 大小写不是风格问题：服务端拿这两个值直接比对字符串，大写会被判成签名不符，
/// 表现为 `{"code":1077,"msg":"内部错误"}` —— 一个既不说缺什么也不说错在哪的
/// 兜底错误码。`refs/girlcams` 用 `hex.EncodeToString`（Go 的 md5 默认小写），
/// 这里必须跟着小写。
pub fn by_auth(ts: &str) -> String {
    md5_lower(&format!("{ts}{BY_APP_KEY}"))
}

/// once = md5("once" + uuid)，**小写** hex（理由同 [`by_auth`]）。
pub fn by_once() -> String {
    md5_lower(&format!("once{}", random_uuid()))
}

/// AES-256-CBC 加密（key=BY_KEY，IV=key[:16]，PKCS7），输出 base64。
pub fn by_encrypt(plaintext: &str) -> String {
    let iv = &BY_KEY[..16];
    let ct = Aes256CbcEnc::new(BY_KEY.into(), iv.into())
        .encrypt_padded_vec_mut::<Pkcs7>(plaintext.as_bytes());
    STANDARD.encode(&ct)
}

/// AES-256-CBC 解密（key=BY_KEY，IV=key[:16]，PKCS7），输入 base64。
pub fn by_decrypt_b64(cipher_b64: &str) -> Result<String, String> {
    let ct = STANDARD
        .decode(cipher_b64.trim().as_bytes())
        .map_err(|e| format!("base64 解码失败: {e}"))?;
    if ct.is_empty() || !ct.len().is_multiple_of(16) {
        return Err("密文长度非法".into());
    }
    let iv = &BY_KEY[..16];
    let pt = Aes256CbcDec::new(BY_KEY.into(), iv.into())
        .decrypt_padded_vec_mut::<Pkcs7>(&ct)
        .map_err(|_| "AES 解密失败".to_string())?;
    String::from_utf8(pt).map_err(|_| "解密结果非 UTF-8".to_string())
}

/// 私有流（383）：用 token 派生 key/iv 解密（key=md5hex(token)[..16] 的 ASCII，
/// iv=md5hex(token)[16..32] 的 ASCII），输入 base64，token 不带 bearer 前缀。
///
/// 注意是 **AES-128**（Go: `aes.NewCipher([]byte(md5t[:16]))`）。PKCS7 由
/// `decrypt_padded_vec_mut::<Pkcs7>` 自动去掉，不能再手动截一次。
pub fn by_decrypt_private_b64(cipher_b64: &str, token: &str) -> Result<String, String> {
    let md5t = md5_lower(token.trim());
    if md5t.len() < 32 {
        return Err("token md5 长度不足".into());
    }
    let key = md5t.as_bytes()[..16].to_vec();
    let iv = md5t.as_bytes()[16..32].to_vec();
    let ct = STANDARD
        .decode(cipher_b64.trim().as_bytes())
        .map_err(|e| format!("base64 解码失败: {e}"))?;
    if ct.is_empty() || !ct.len().is_multiple_of(16) {
        return Err("密文长度非法".into());
    }
    let pt = Aes128CbcDec::new_from_slices(&key, &iv)
        .map_err(|e| e.to_string())?
        .decrypt_padded_vec_mut::<Pkcs7>(&ct)
        .map_err(|_| "私有解密失败".to_string())?;
    String::from_utf8(pt).map_err(|_| "私有解密非 UTF-8".to_string())
}

/// `_desc_data`：解 _ALPHA 位移密文，返回内层已 base64 解码的字符串。
/// 对齐 byDescData（末尾字符定偏移 idx，md5 魔数逐字节回退）。
pub fn desc_data(payload: &str) -> Result<String, String> {
    if payload.is_empty() {
        return Err("空 payload".into());
    }
    let bytes = payload.as_bytes();
    let last = *bytes.last().ok_or("空 payload")?;
    let idx = BY_ALPHA
        .iter()
        .position(|&c| c == last)
        .ok_or("非法结尾字符")? as i32;
    // 对齐 girlscam media/keys.rs::baoyu_desc 与 Go baoyu_client.go：md5 用【小写】hex。
    // 32 位位移按 hex ASCII 字节取值，大写'='0x41 vs 小写'='0x61 每字节差 32，mod 65 后结果全错。
    let md5b = md5_lower(&format!("{BY_ALPHA_MAGIC}{}", last as char));
    let md5b = md5b.as_bytes();
    let mut out = String::with_capacity(bytes.len() - 1);
    for &ch in &bytes[..bytes.len() - 1] {
        let ci = BY_ALPHA.iter().position(|&c| c == ch).ok_or("非法字符")? as i32;
        let mut k = (ci - idx - (md5b[(out.len()) % 32] as i32)) % 65;
        if k < 0 {
            k += 65;
        }
        out.push(BY_ALPHA[k as usize] as char);
    }
    // 原实现：base64.b64decode(out).decode("utf-8")
    let decoded = STANDARD
        .decode(out.as_bytes())
        .map_err(|e| format!("内层 base64 解码失败: {e}"))?;
    String::from_utf8(decoded).map_err(|_| "内层非 UTF-8".into())
}

/// 33B 自定义密文 → 16B 明文 AES key；失败返回 None。
/// 对齐 byDecryptKeyPayload：先看是否以 "123456" 结尾且前 16 字节即 key；
/// 否则 desc_data 一次 → base64 解码 → 取前 16 字节。
pub fn decrypt_key_payload(payload: &[u8]) -> Option<Vec<u8>> {
    let s = std::str::from_utf8(payload).ok()?;
    if let Some(stripped) = s.strip_suffix("123456") {
        let key = stripped.as_bytes();
        if key.len() == 16 {
            return Some(key.to_vec());
        }
    }
    let inner = desc_data(s).ok()?;
    let key = STANDARD.decode(inner.as_bytes()).ok()?;
    if key.len() == 16 {
        Some(key)
    } else {
        None
    }
}

// ===== device id / uuid / java hash（对齐 byGenDeviceID 等）=====

/// 复刻 App 的 device 字段（MyDeviceIdUtils.getDeviceId）。
pub fn gen_device_id() -> String {
    let b: &[(&str, &str)] = &[
        ("BOARD", "goldfish"),
        ("BRAND", "google"),
        ("CPU_ABI", "arm64-v8a"),
        ("DEVICE", "redfin"),
        ("DISPLAY", "AP1A"),
        ("HOST", "android"),
        ("ID", "RQ1A"),
        ("MANUFACTURER", "Google"),
        ("MODEL", "Pixel 6"),
        ("PRODUCT", "redfin"),
        ("TAGS", "release-keys"),
        ("TYPE", "user"),
        ("USER", "android"),
    ];
    let mut s = String::from("35");
    for (_, v) in b {
        s.push_str(&format!("{}", v.len() % 10));
    }
    let serial = rand_hex(16);
    let hi = java_hash(&s) as u32 as u64;
    let lo = java_hash(&serial) as u32 as u64;
    let pseudo = uuid_from_u64(hi, lo);
    let android_id = format!("{:016x}", rand::random::<u64>());
    md5_lower(&format!("{pseudo}{android_id}"))
}

/// Java String.hashCode（int32）。
fn java_hash(s: &str) -> i32 {
    let mut h: u32 = 0;
    for ch in s.chars() {
        h = 31u32.wrapping_mul(h).wrapping_add(ch as u32);
    }
    h as i32
}

fn uuid_from_u64(hi: u64, lo: u64) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        (hi >> 32) as u32,
        (hi >> 16) as u16,
        hi as u16,
        (lo >> 48) as u16,
        lo & 0xFFFF_FFFF_FFFF
    )
}

fn rand_hex(n: usize) -> String {
    const HEXD: &[u8] = b"0123456789ABCDEF";
    let bytes: Vec<u8> = (0..n).map(|_| rand::random::<u8>()).collect();
    bytes
        .iter()
        .map(|&b| HEXD[(b as usize) & 15] as char)
        .collect()
}

/// 随机 UUID（v4 格式），对齐 randomUUID。
pub fn random_uuid() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn aes_roundtrip_b64() {
        let pt = "{\"id\":123,\"plat_id\":474}";
        let ct = by_encrypt(pt);
        // base64 只含 base64 字符
        assert!(ct
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c)));
        let back = by_decrypt_b64(&ct).unwrap();
        assert_eq!(back, pt);
    }

    #[test]
    fn key_is_256() {
        assert_eq!(BY_KEY.len(), 32);
    }

    #[test]
    fn private_decrypt_is_aes128_with_token_derived_key() {
        // Go: aes.NewCipher([]byte(md5t[:16]))，IV=md5t[16:]，PKCS7。
        // 若误用 AES-256，16 字节 key 会让 new_from_slices 直接失败（D1 的根因）。
        type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
        let token = "abc123-token";
        let md5t = md5_lower(token);
        let pt = "{\"code\":0,\"data\":{\"stream\":{\"flv_pull_url\":\"https://x/y.flv\"}}}";
        let ct = Aes128CbcEnc::new_from_slices(&md5t.as_bytes()[..16], &md5t.as_bytes()[16..32])
            .unwrap()
            .encrypt_padded_vec_mut::<Pkcs7>(pt.as_bytes());
        let b64 = STANDARD.encode(&ct);
        assert_eq!(by_decrypt_private_b64(&b64, token).unwrap(), pt);
    }

    #[test]
    fn auth_and_once_are_lower_hex32() {
        // 服务端按字符串比对，大小写错了就是 1077「内部错误」。
        let a = by_auth("1700000000");
        assert_eq!(a.len(), 32);
        assert!(
            a.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase()),
            "auth 必须小写：{a}"
        );
        assert_eq!(a, md5_lower("1700000000kk_baoyu"));

        let o = by_once();
        assert!(
            o.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase()),
            "once 必须小写：{o}"
        );
    }

    #[test]
    fn md5_known() {
        assert_eq!(md5_upper("abc"), "900150983CD24FB0D6963F7D28E17F72");
        assert_eq!(md5_lower("abc"), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn java_hash_matches() {
        // "abc" 的 Java hashCode = 96354
        assert_eq!(java_hash("abc"), 96354);
    }

    #[test]
    fn uuid_format() {
        let u = random_uuid();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4"); // version 4
    }

    #[test]
    fn device_id_is_md5_hex_32() {
        let d = gen_device_id();
        assert_eq!(d.len(), 32);
        assert!(d.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// 测试用逆变换：16B key → 两层 base64 → 33B 自定义密文（末位偏移）。
    /// 与 girlscam media/keys.rs::encode 口径一致（md5 用小写 hex）。
    /// desc_data 只做一层 base64 解码，decrypt_key_payload 再做一层取前 16B。
    fn encode_desc(payload: &[u8]) -> String {
        let inner = STANDARD.encode(STANDARD.encode(payload));
        let last = BY_ALPHA[0];
        // 逆变换必须与解码同样用小写 hex，否则大小写 bug 会被测试掩盖。
        let digest = md5_lower(&format!("{BY_ALPHA_MAGIC}{}", last as char));
        let digest = digest.as_bytes();
        let mut out = Vec::with_capacity(inner.len() + 1);
        for (i, ch) in inner.bytes().enumerate() {
            let index = BY_ALPHA
                .iter()
                .position(|&a| a == ch)
                .expect("base64 字符必须都在 ALPHA 内");
            let k = (index as i32 + digest[i % 32] as i32).rem_euclid(65);
            out.push(BY_ALPHA[k as usize]);
        }
        out.push(last);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn desc_data_roundtrip_lowercase_md5() {
        // 锁定 desc_data 必须用小写 md5：大写会把 33B 密文解成乱码。
        let key = b"0123456789abcdef";
        let sealed = encode_desc(key);
        assert_eq!(
            sealed.len(),
            33,
            "16B key 两层 base64 为 32 字符 + 末位偏移"
        );
        let inner = desc_data(&sealed).unwrap();
        assert_eq!(inner, STANDARD.encode(key));
        assert_eq!(
            decrypt_key_payload(sealed.as_bytes()).as_deref(),
            Some(&key[..])
        );
    }

    #[test]
    fn decrypt_plain_suffix_form() {
        assert_eq!(
            decrypt_key_payload(b"0123456789abcdef123456").as_deref(),
            Some(&b"0123456789abcdef"[..])
        );
    }
}
