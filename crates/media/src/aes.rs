//! HLS 分片 AES 解密（对齐 `docs/2-分层设计/09-L2.5收流协议适配层.md` §6.5.3、
//! `docs/3-专题/21-收流协议规范总表.md` §2.2）。
//!
//! **本模块最容易出错的一处是 IV 规则**，务必逐字照抄：
//! 1. 有 `#EXT-X-KEY:...IV=0x...` → 用它，hex 解码后**右对齐**到 16 字节（左侧补 0）；
//! 2. 无 IV → 默认 IV = 媒体序号 `sequence_number` 的 **128 位大端**，
//!    即 `iv[8..16] = seq.to_be_bytes()`、`iv[0..8] = 0`。
//!    错一位则整片解密全错（且不会报错，只是解出乱码）。

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};

/// AES 解密错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecryptError {
    /// key 长度不是 16/24/32。
    #[error("不支持的 AES key 长度：{0}（须为 16/24/32）")]
    BadKeyLen(usize),
    /// 密文长度不是 16 的倍数。
    #[error("密文长度 {0} 不是 16 的倍数")]
    BadCipherLen(usize),
    /// PKCS7 填充非法（key/IV 不对，或数据被截断）。
    #[error("PKCS7 填充非法（key 或 IV 不对）")]
    BadPadding,
}

/// 由 `sequence_number` 推导缺省 IV：128 位大端，高 8 字节为 0。
///
/// 这是 HLS 规范里「AES-128 明文 key 且未给 IV」时的标准兜底。
pub fn iv_from_sequence(seq: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..16].copy_from_slice(&seq.to_be_bytes());
    iv
}

/// 解析 `IV=0x...` 十六进制，**右对齐**到 16 字节。
///
/// 超过 16 字节时只取低 16 字节（与「128 位大端」语义一致：高位被截）。
pub fn iv_from_hex(raw: &str) -> Option<[u8; 16]> {
    let h = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
    if h.is_empty() || !h.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Vec<u8> = (0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&h[i..i + 2], 16))
        .collect::<Result<_, _>>()
        .ok()?;
    let mut iv = [0u8; 16];
    let take = bytes.len().min(16);
    iv[16 - take..].copy_from_slice(&bytes[bytes.len() - take..]);
    Some(iv)
}

/// 计算一片的 IV：显式 IV 优先，否则按 `seq` 推导。
pub fn resolve_iv(explicit: Option<[u8; 16]>, seq: u64) -> [u8; 16] {
    explicit.unwrap_or_else(|| iv_from_sequence(seq))
}

/// 按 key 长度选 AES-128/192/256-CBC 解密（PKCS7 去填充）。
pub fn decrypt_cbc(cipher_text: &[u8], key: &[u8], iv: &[u8; 16]) -> Result<Vec<u8>, DecryptError> {
    if cipher_text.is_empty() {
        return Ok(Vec::new());
    }
    if !cipher_text.len().is_multiple_of(16) {
        return Err(DecryptError::BadCipherLen(cipher_text.len()));
    }
    let mut buf = cipher_text.to_vec();
    let plain = match key.len() {
        16 => {
            let k: [u8; 16] = key
                .try_into()
                .map_err(|_| DecryptError::BadKeyLen(key.len()))?;
            cbc::Decryptor::<aes::Aes128>::new(&k.into(), iv.into())
                .decrypt_padded_mut::<Pkcs7>(&mut buf)
                .map_err(|_| DecryptError::BadPadding)?
                .to_vec()
        }
        24 => {
            let k: [u8; 24] = key
                .try_into()
                .map_err(|_| DecryptError::BadKeyLen(key.len()))?;
            cbc::Decryptor::<aes::Aes192>::new(&k.into(), iv.into())
                .decrypt_padded_mut::<Pkcs7>(&mut buf)
                .map_err(|_| DecryptError::BadPadding)?
                .to_vec()
        }
        32 => {
            let k: [u8; 32] = key
                .try_into()
                .map_err(|_| DecryptError::BadKeyLen(key.len()))?;
            cbc::Decryptor::<aes::Aes256>::new(&k.into(), iv.into())
                .decrypt_padded_mut::<Pkcs7>(&mut buf)
                .map_err(|_| DecryptError::BadPadding)?
                .to_vec()
        }
        other => return Err(DecryptError::BadKeyLen(other)),
    };
    Ok(plain)
}

/// 便捷入口：显式 IV 优先，缺省按 `seq` 推导后解密。
pub fn decrypt_segment(
    cipher_text: &[u8],
    key: &[u8],
    explicit_iv: Option<[u8; 16]>,
    seq: u64,
) -> Result<Vec<u8>, DecryptError> {
    let iv = resolve_iv(explicit_iv, seq);
    decrypt_cbc(cipher_text, key, &iv)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};

    fn encrypt_cbc(plain: &[u8], key: &[u8], iv: &[u8; 16]) -> Vec<u8> {
        match key.len() {
            16 => {
                let k: [u8; 16] = key.try_into().unwrap();
                cbc::Encryptor::<aes::Aes128>::new(&k.into(), iv.into())
                    .encrypt_padded_vec_mut::<Pkcs7>(plain)
            }
            32 => {
                let k: [u8; 32] = key.try_into().unwrap();
                cbc::Encryptor::<aes::Aes256>::new(&k.into(), iv.into())
                    .encrypt_padded_vec_mut::<Pkcs7>(plain)
            }
            n => panic!("不支持 {n}"),
        }
    }

    #[test]
    fn iv_from_sequence_is_big_endian_128() {
        let iv = iv_from_sequence(0x0102_0304_0506_0708);
        assert_eq!(&iv[..8], &[0u8; 8]);
        assert_eq!(&iv[8..], &[1, 2, 3, 4, 5, 6, 7, 8]);
        // seq = 0 → 全 0
        assert_eq!(iv_from_sequence(0), [0u8; 16]);
        // 最大 u64
        let max = iv_from_sequence(u64::MAX);
        assert_eq!(&max[8..], &[0xff; 8]);
    }

    #[test]
    fn iv_from_hex_right_aligns() {
        let iv = iv_from_hex("0x0102").unwrap();
        assert_eq!(&iv[..14], &[0u8; 14]);
        assert_eq!(&iv[14..], &[0x01, 0x02]);
        // 恰好 16 字节
        let full = iv_from_hex("0x000102030405060708090a0b0c0d0e0f").unwrap();
        assert_eq!(full[0], 0x00);
        assert_eq!(full[15], 0x0f);
        // 非法
        assert!(iv_from_hex("0x").is_none());
        assert!(iv_from_hex("0xabc").is_none());
        assert!(iv_from_hex("0xzz").is_none());
    }

    #[test]
    fn resolve_iv_prefers_explicit() {
        let explicit = [9u8; 16];
        assert_eq!(resolve_iv(Some(explicit), 42), explicit);
        assert_eq!(resolve_iv(None, 42), iv_from_sequence(42));
    }

    #[test]
    fn aes128_roundtrip_with_seq_iv() {
        let key = [7u8; 16];
        let plain = b"hello hls segment payload";
        let seq = 12345u64;
        let ct = encrypt_cbc(plain, &key, &iv_from_sequence(seq));
        let got = decrypt_segment(&ct, &key, None, seq).unwrap();
        assert_eq!(got, plain);
        // 用错 seq 必须解不出原文（证明 IV 参与运算）
        let wrong = decrypt_segment(&ct, &key, None, seq + 1);
        assert!(wrong.map(|v| v != plain).unwrap_or(true));
    }

    #[test]
    fn aes256_roundtrip_with_explicit_iv() {
        let key = [3u8; 32];
        let iv = [0xABu8; 16];
        let plain = b"256-bit key path";
        let ct = encrypt_cbc(plain, &key, &iv);
        let got = decrypt_segment(&ct, &key, Some(iv), 999).unwrap();
        assert_eq!(got, plain);
    }

    #[test]
    fn bad_key_length_is_rejected() {
        assert_eq!(
            decrypt_cbc(&[0u8; 16], &[0u8; 20], &[0u8; 16]),
            Err(DecryptError::BadKeyLen(20))
        );
    }

    #[test]
    fn bad_cipher_len_is_rejected() {
        assert_eq!(
            decrypt_cbc(&[0u8; 15], &[0u8; 16], &[0u8; 16]),
            Err(DecryptError::BadCipherLen(15))
        );
    }

    #[test]
    fn empty_cipher_is_empty_plain() {
        assert_eq!(
            decrypt_cbc(&[], &[0u8; 16], &[0u8; 16]).unwrap(),
            Vec::<u8>::new()
        );
    }

    #[test]
    fn wrong_key_gives_padding_error_or_garbage() {
        let key = [1u8; 16];
        let ct = encrypt_cbc(b"data", &key, &[0u8; 16]);
        let wrong = decrypt_segment(&ct, &[2u8; 16], Some([0u8; 16]), 0);
        // 大多数情况 PKCS7 直接失败；极小概率填充恰好合法但内容不同
        match wrong {
            Err(DecryptError::BadPadding) => {}
            Ok(v) => assert_ne!(v, b"data".to_vec()),
            Err(e) => panic!("意外错误 {e}"),
        }
    }
}
