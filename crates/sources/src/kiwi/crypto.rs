//! kiwi 9875 链路密码学底座。
//!
//! 全部常量与流程逐字节对齐 `refs/girlcams/app/internal/kiwi/{crypto.go,util.go}`：
//! Rabbit 密钥派生、AES-128-CFB 外层、路径混淆、protobuf 最小编解码、CRC32。

use std::time::{SystemTime, UNIX_EPOCH};

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use base64::engine::general_purpose::URL_SAFE;
use base64::Engine;
use md5::{Digest, Md5};
use rand::rngs::OsRng;
use rand::RngCore;

use super::KiwiError;

/// 9875 外层 AES-128-CFB 的固定密钥。
pub(crate) const AES_KEY: &[u8; 16] = b"PJkem8euJ42BT09O";

/// Rabbit 密钥派生用的 35 字节常量（逗号分隔十进制）。
const FIXED_KEY_NUMS: &str = "106,81,66,85,79,38,50,112,102,83,53,115,67,227,128,141,194,\
165,63,65,116,103,108,88,118,42,119,43,80,99,82,75,56,37,105";

/// 解析 35 字节 Rabbit 固定常量。
pub(crate) fn fixed_key_bytes() -> Vec<u8> {
    let mut out = Vec::with_capacity(35);
    let mut num: u32 = 0;
    let mut seen = false;
    for ch in FIXED_KEY_NUMS.chars().chain(std::iter::once(',')) {
        if ch == ',' {
            if seen {
                out.push(num as u8);
            }
            num = 0;
            seen = false;
            continue;
        }
        num = num * 10 + (ch as u32 - '0' as u32);
        seen = true;
    }
    out
}

/// 由 jwt 与当前小时派生 Rabbit 密钥。
///
/// 小时参与派生，客户端与服务端必须在同一小时内，跨小时会解不出。
pub(crate) fn rabbit_key(jwt: &str) -> [u8; 16] {
    let hour = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 3600)
        .unwrap_or(0);
    let mut h = Md5::new();
    h.update(fixed_key_bytes());
    h.update(hour.to_string().as_bytes());
    h.update(jwt.as_bytes());
    let sum = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&sum);
    out
}

/// AES-128-CFB128 加密。
pub(crate) fn aes_cfb_encrypt(data: &[u8], iv: &[u8]) -> Result<Vec<u8>, KiwiError> {
    cfb128(data, iv, true)
}

/// AES-128-CFB128 解密。CFB 不是自逆的，必须走解密分支。
pub(crate) fn aes_cfb_decrypt(data: &[u8], iv: &[u8]) -> Result<Vec<u8>, KiwiError> {
    cfb128(data, iv, false)
}

fn cfb128(data: &[u8], iv: &[u8], encrypt: bool) -> Result<Vec<u8>, KiwiError> {
    if iv.len() != 16 {
        return Err(KiwiError::msg("AES IV 必须 16 字节"));
    }
    let cipher = Aes128::new_from_slice(AES_KEY)
        .map_err(|e| KiwiError::msg(format!("AES 初始化失败: {e}")))?;
    let mut feedback = [0u8; 16];
    feedback.copy_from_slice(iv);

    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(16) {
        let mut ks = feedback;
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut ks));
        let mut c = vec![0u8; chunk.len()];
        for (i, &b) in chunk.iter().enumerate() {
            c[i] = b ^ ks[i];
        }
        let next = if encrypt { &c } else { chunk };
        feedback = [0u8; 16];
        feedback[..next.len()].copy_from_slice(next);
        out.extend_from_slice(&c);
    }
    Ok(out)
}

/// 单字节 XOR。
pub(crate) fn xor_byte(data: &[u8], key: u8) -> Vec<u8> {
    data.iter().map(|v| v ^ key).collect()
}

/// 多字节轮转 XOR。
pub(crate) fn xor_multi(data: &[u8], key: &[u8]) -> Vec<u8> {
    if key.is_empty() {
        return data.to_vec();
    }
    data.iter()
        .enumerate()
        .map(|(i, v)| v ^ key[i % key.len()])
        .collect()
}

/// 反转字节序。
pub(crate) fn reverse_bytes(b: &[u8]) -> Vec<u8> {
    b.iter().rev().copied().collect()
}

/// 随机字节（对应 Go crypto/rand）。
pub(crate) fn rand_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    OsRng.fill_bytes(&mut b);
    b
}

/// 小写十六进制编码。
pub(crate) fn hex_encode(b: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for &v in b {
        s.push(HEX[(v >> 4) as usize] as char);
        s.push(HEX[(v & 0x0f) as usize] as char);
    }
    s
}

/// 十六进制解码。
pub(crate) fn decode_hex(s: &str) -> Result<Vec<u8>, KiwiError> {
    fn nibble(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(KiwiError::msg("非法十六进制长度"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = nibble(pair[0]).ok_or_else(|| KiwiError::msg("非法十六进制字符"))?;
        let lo = nibble(pair[1]).ok_or_else(|| KiwiError::msg("非法十六进制字符"))?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

/// 混淆 URL 路径（服务端按同样规则还原）。
///
/// 必须用 base64url：标准 base64 的 `+/` 会被判为非法路径。
pub(crate) fn encrypt_path(path: &str) -> String {
    encrypt_path_with_ivs(path, &rand_bytes(11), &rand_bytes(13))
}

fn encrypt_path_with_ivs(path: &str, iv1: &[u8], iv2: &[u8]) -> String {
    let inner = reverse_bytes(&xor_multi(path.as_bytes(), iv1));
    let mut buf = iv1.to_vec();
    buf.extend_from_slice(&inner);
    let packed = xor_multi(&buf, iv2);
    let mut out = reverse_bytes(&packed);
    out.extend_from_slice(iv2);
    URL_SAFE.encode(out)
}

/// 标准 base64 编码（9875 头/路由用）。
pub(crate) fn base64_encode(b: &[u8]) -> String {
    use base64::engine::general_purpose::STANDARD;
    STANDARD.encode(b)
}

/// 标准 base64 解码，失败回退无 padding 变体（对齐 Go base64Decode）。
pub(crate) fn base64_decode(s: &str) -> Result<Vec<u8>, KiwiError> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
    STANDARD
        .decode(s)
        .or_else(|_| STANDARD_NO_PAD.decode(s))
        .map_err(|e| KiwiError::msg(format!("base64 解码失败: {e}")))
}

/// CRC32 IEEE（Go `crc32.ChecksumIEEE`）。
pub(crate) fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn fixed_key_matches_reference() {
        let k = fixed_key_bytes();
        assert_eq!(35, k.len());
        assert_eq!(106, k[0]);
        assert_eq!(227, k[13]);
        assert_eq!(105, k[34]);
    }

    #[test]
    fn encrypt_path_vector() {
        let iv1 = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
        let iv2 = [20u8, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32];
        assert_eq!(
            "N21nPXN6RmMVFxUTHR8dExUXFRQVFhcYGRobHB0eHyA=",
            encrypt_path_with_ivs("/ws/chat", &iv1, &iv2)
        );
    }

    #[test]
    fn aes_cfb_round_trip() {
        let plain = b"hello kiwi kcp payload";
        let iv = rand_bytes(16);
        let enc = aes_cfb_encrypt(plain, &iv).unwrap();
        let dec = aes_cfb_decrypt(&enc, &iv).unwrap();
        assert_eq!(plain.as_slice(), dec.as_slice());
    }

    #[test]
    fn crc32_known_vector() {
        // "123456789" 的 CRC32 IEEE 标准值。
        assert_eq!(0xCBF4_3926, crc32_ieee(b"123456789"));
    }
}
