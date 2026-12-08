//! BIGO legacy 加密交换：512-bit RSA + RC4 流密码。
//!
//! 逐字段对齐 `refs/bigo-live-recorder/internal/bigolistener/protocol.go`
//! 的 `generateLegacyRSAKey` / `legacyExchangeRequest` /
//! `readLegacyExchangeResponse` / `decryptLegacyPKCS1v15`。
//!
//! 为什么 RC4 自己实现：Go 的 `crypto/rc4` 接受 1..256 字节的任意长度 key，
//! 而 `rc4` crate 0.1 用 const 泛型把 key 长度固定在类型上，无法同时表达
//! 4 字节交换 seed 与服务端下发的任意长度会话密钥。这里按 RC4 算法逐字节
//! 实现，并在单测里用 `rc4` crate 交叉校验两套实现的密钥流完全一致。

use std::io;

use num_bigint::{BigInt, BigUint, Sign};
use num_integer::Integer as _;
use num_traits::{One, Zero};
use rand::rngs::OsRng;
use rand::RngCore;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::error::BigoError;
use crate::linkd::{
    LEGACY_RSA_EXPONENT, LEGACY_RSA_KEY_BITS, PROTOCOL_STATUS_OK, URI_ENCRYPT_EXCHANGE_KEY,
    URI_ENCRYPT_EXCHANGE_KEY_RES,
};
use crate::wire::{
    marshal_frame, parse_frame, WireReader, WireWriter, LINKD_HEADER_LEN, MAX_FRAME_SIZE,
};

/// RC4 状态（KSA 后的 S 盒 + 两个游标）。
///
/// 对齐 Go `crypto/rc4`：key 长度必须为 1..=256 字节。
pub struct Rc4State {
    state: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4State {
    /// 用给定 key 初始化 RC4。
    pub fn new(key: &[u8]) -> Result<Self, BigoError> {
        if key.is_empty() || key.len() > 256 {
            return Err(BigoError::Crypto("RC4 key 长度非法".to_string()));
        }
        let mut state = [0u8; 256];
        for (index, value) in state.iter_mut().enumerate() {
            *value = index as u8;
        }
        let mut j = 0u8;
        for i in 0..256usize {
            j = j.wrapping_add(state[i]).wrapping_add(key[i % key.len()]);
            state.swap(i, j as usize);
        }
        Ok(Self { state, i: 0, j: 0 })
    }

    /// 原地异或密钥流（加密与解密相同）。
    pub fn apply(&mut self, data: &mut [u8]) {
        for byte in data {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.state[self.i as usize]);
            self.state.swap(self.i as usize, self.j as usize);
            let index = self.state[self.i as usize].wrapping_add(self.state[self.j as usize]);
            *byte ^= self.state[index as usize];
        }
    }
}

/// 512-bit RSA 私钥（临时交换密钥，不落盘、不进日志）。
#[derive(Clone)]
pub struct RsaKey {
    /// 模数。
    pub n: BigUint,
    /// 公钥指数，固定 65537。
    pub e: u32,
    /// 私钥指数。
    pub d: BigUint,
    /// 素数 p。
    pub p: BigUint,
    /// 素数 q。
    pub q: BigUint,
}

impl RsaKey {
    /// 生成一把 512-bit 临时 RSA 密钥（每次连接都重新生成）。
    pub fn generate() -> Result<Self, BigoError> {
        Self::generate_with(&mut OsRng)
    }

    /// 用指定随机源生成密钥（单测可注入确定性 RNG）。
    pub fn generate_with(rng: &mut impl RngCore) -> Result<Self, BigoError> {
        let e = BigInt::from(LEGACY_RSA_EXPONENT);
        for _ in 0..128 {
            let bits = LEGACY_RSA_KEY_BITS / 2;
            let p = random_prime(bits, rng)?;
            let q = random_prime(bits, rng)?;
            if p == q {
                continue;
            }
            let n = &p * &q;
            if n.bits() != LEGACY_RSA_KEY_BITS as u64 {
                continue;
            }
            let phi = (&p - 1u32) * (&q - 1u32);
            let phi_int = BigInt::from_biguint(Sign::Plus, phi.clone());
            let gcd = e.extended_gcd(&phi_int);
            if !gcd.gcd.is_one() {
                continue;
            }
            let mut d_int = gcd.x % &phi_int;
            if d_int.sign() == Sign::Minus {
                d_int += &phi_int;
            }
            let Some(d) = d_int.to_biguint() else {
                continue;
            };
            // 对齐 `key.Validate()`：e*d mod phi == 1。
            if (&BigUint::from(LEGACY_RSA_EXPONENT) * &d) % &phi != BigUint::one() {
                continue;
            }
            return Ok(Self {
                n,
                e: LEGACY_RSA_EXPONENT,
                d,
                p,
                q,
            });
        }
        Err(BigoError::Crypto(
            "无法生成 BIGO legacy RSA 密钥".to_string(),
        ))
    }

    /// 手动 PKCS#1 v1.5 解密。
    ///
    /// Go 的高层 RSA 辅助函数拒绝 512-bit key，参考实现因此直接做
    /// `c^d mod n` 并检查 `0x00 0x02 ... 0x00` 填充。
    pub fn decrypt_pkcs1v15(&self, ciphertext: &[u8]) -> Result<Vec<u8>, BigoError> {
        let key_bytes = self.n.bits().div_ceil(8) as usize;
        if key_bytes < 11 || ciphertext.len() > key_bytes || ciphertext.is_empty() {
            return Err(BigoError::Crypto("BIGO RSA 密文长度非法".to_string()));
        }
        let cipher = BigUint::from_bytes_be(ciphertext);
        if cipher >= self.n {
            return Err(BigoError::Crypto("BIGO RSA 密文越界".to_string()));
        }
        let message = cipher.modpow(&self.d, &self.n);
        let encoded = message.to_bytes_be();
        if encoded.len() > key_bytes {
            return Err(BigoError::Crypto("BIGO RSA 明文越界".to_string()));
        }
        let mut block = vec![0u8; key_bytes - encoded.len()];
        block.extend_from_slice(&encoded);
        if block[0] != 0 || block[1] != 2 {
            return Err(BigoError::Crypto("BIGO RSA PKCS#1 块类型非法".to_string()));
        }
        let separator = block[2..].iter().position(|byte| *byte == 0).map(|i| i + 2);
        let Some(separator) = separator else {
            return Err(BigoError::Crypto("BIGO RSA PKCS#1 缺少分隔符".to_string()));
        };
        // PS 至少 8 字节，因此分隔符下标至少为 10；明文不能为空。
        if separator < 10 || separator + 1 >= block.len() {
            return Err(BigoError::Crypto("BIGO RSA PKCS#1 填充非法".to_string()));
        }
        Ok(block[separator + 1..].to_vec())
    }
}

/// Java `BigInteger.toByteArray()` 的正整数大端编码：最高位为 1 时补 `0x00`。
///
/// 对齐参考 `javaPositiveBigIntegerBytes`。512-bit 模数最高位必为 1，因此
/// `N` 一定是 65 字节（带前导 0）；`E=65537` 是 3 字节 `01 00 01`。
pub fn java_positive_big_integer_bytes(value: &BigUint) -> Vec<u8> {
    // Java `BigInteger.ZERO.toByteArray()` 返回 `[0]`，但 Go `big.Int.Bytes()`
    // 对 0 返回空切片；参考实现走 Go，因此这里与 Go 保持一致。
    if value.is_zero() {
        return Vec::new();
    }
    let mut result = value.to_bytes_be();
    if result.first().is_some_and(|byte| byte & 0x80 != 0) {
        result.insert(0, 0);
    }
    result
}

/// 构造 legacy 交换请求：`seed(4) + RC4(seed)(frame(5636, N/E/padding))`。
///
/// 对齐参考 `legacyExchangeRequest`：
/// - `seed[3] = (seed[3] & 0x0f) | 0x40`；
/// - body 依次是 N、E、长度为 `random[0] & 3` 的随机 padding 三个 blob。
pub fn legacy_exchange_request(key: &RsaKey, rng: &mut impl RngCore) -> Result<Vec<u8>, BigoError> {
    let mut seed = [0u8; 4];
    rng.fill_bytes(&mut seed);
    seed[3] = (seed[3] & 0x0f) | 0x40;

    let mut body = WireWriter::new();
    body.blob(&java_positive_big_integer_bytes(&key.n));
    body.blob(&java_positive_big_integer_bytes(&BigUint::from(key.e)));

    let mut padding_size = [0u8; 1];
    rng.fill_bytes(&mut padding_size);
    let mut padding = vec![0u8; (padding_size[0] & 3) as usize];
    rng.fill_bytes(&mut padding);
    body.blob(&padding);

    let plain = marshal_frame(URI_ENCRYPT_EXCHANGE_KEY, body.as_slice());
    let mut cipher = Rc4State::new(&seed)?;
    let mut encrypted = plain;
    cipher.apply(&mut encrypted);

    let mut output = Vec::with_capacity(4 + encrypted.len());
    output.extend_from_slice(&seed);
    output.extend_from_slice(&encrypted);
    Ok(output)
}

/// 读取 legacy 交换响应，返回服务端下发的 RC4 会话密钥。
///
/// 对齐参考 `readLegacyExchangeResponse`：先读 4 字节 seed，RC4(seed) 解密
/// 后续字节，按 4 字节长度读完整帧（URI 5892、status 200），body 第一个
/// blob 是 RSA 密文，手动 PKCS#1 v1.5 解出会话密钥。
pub async fn read_exchange_response<R: AsyncRead + Unpin>(
    reader: &mut R,
    key: &RsaKey,
) -> Result<Vec<u8>, BigoError> {
    let mut seed = [0u8; 4];
    reader
        .read_exact(&mut seed)
        .await
        .map_err(|err| map_read_error(err, "BIGO exchange response seed"))?;
    let mut cipher = Rc4State::new(&seed)?;

    // RC4 是连续密钥流：先解出 4 字节长度，再按长度解剩余部分。
    let mut length_bytes = [0u8; 4];
    reader
        .read_exact(&mut length_bytes)
        .await
        .map_err(|err| map_read_error(err, "BIGO exchange response length"))?;
    cipher.apply(&mut length_bytes);
    let want = u32::from_le_bytes(length_bytes) as usize;
    if want < LINKD_HEADER_LEN {
        return Err(BigoError::InvalidFrame);
    }
    if want > MAX_FRAME_SIZE {
        return Err(BigoError::FrameTooLarge);
    }

    let mut rest = vec![0u8; want - 4];
    reader
        .read_exact(&mut rest)
        .await
        .map_err(|err| map_read_error(err, "BIGO exchange response body"))?;
    cipher.apply(&mut rest);

    let mut plain = Vec::with_capacity(want);
    plain.extend_from_slice(&length_bytes);
    plain.extend_from_slice(&rest);
    decode_exchange_frame(&plain, key)
}

/// 解析已经解密的交换响应帧（单测直接调用，避免再包一层流）。
pub fn decode_exchange_frame(plain: &[u8], key: &RsaKey) -> Result<Vec<u8>, BigoError> {
    let frame = parse_frame(plain)?;
    if frame.uri != URI_ENCRYPT_EXCHANGE_KEY_RES || frame.status != PROTOCOL_STATUS_OK {
        return Err(BigoError::UnexpectedFrame(frame.uri));
    }
    let mut reader = WireReader::new(&frame.body);
    let encrypted_key = reader.blob()?;
    if encrypted_key.is_empty() {
        return Err(BigoError::Crypto(
            "BIGO exchange response 缺少会话密钥".to_string(),
        ));
    }
    let session_key = key.decrypt_pkcs1v15(&encrypted_key)?;
    if session_key.is_empty() {
        return Err(BigoError::Crypto(
            "BIGO exchange response 会话密钥为空".to_string(),
        ));
    }
    Ok(session_key)
}

fn map_read_error(err: io::Error, context: &str) -> BigoError {
    if err.kind() == io::ErrorKind::UnexpectedEof {
        BigoError::Eof
    } else {
        BigoError::Io(format!("{context}: {err}"))
    }
}

// ---- 素数生成（Miller-Rabin） ----

/// 小素数试除表；先过滤掉大部分合数，减少 Miller-Rabin 轮数。
const SMALL_PRIMES: [u32; 54] = [
    3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97,
    101, 103, 107, 109, 113, 127, 131, 137, 139, 149, 151, 157, 163, 167, 173, 179, 181, 191, 193,
    197, 199, 211, 223, 227, 229, 233, 239, 241, 251, 257,
];

fn random_prime(bits: usize, rng: &mut impl RngCore) -> Result<BigUint, BigoError> {
    for _ in 0..4096 {
        let candidate = random_odd_biguint(bits, rng);
        if is_probable_prime(&candidate, rng) {
            return Ok(candidate);
        }
    }
    Err(BigoError::Crypto("无法生成 BIGO RSA 素数".to_string()))
}

fn random_odd_biguint(bits: usize, rng: &mut impl RngCore) -> BigUint {
    let bytes = bits.div_ceil(8);
    let mut buffer = vec![0u8; bytes];
    rng.fill_bytes(&mut buffer);
    if !bits.is_multiple_of(8) {
        buffer[0] &= (1u8 << (bits % 8)) - 1;
    }
    buffer[0] |= 1u8 << ((bits - 1) % 8);
    if let Some(last) = buffer.last_mut() {
        *last |= 1;
    }
    BigUint::from_bytes_be(&buffer)
}

fn is_probable_prime(n: &BigUint, rng: &mut impl RngCore) -> bool {
    let two = BigUint::from(2u32);
    if n < &two {
        return false;
    }
    if n == &two {
        return true;
    }
    if n % 2u32 == BigUint::zero() {
        return false;
    }
    for prime in SMALL_PRIMES {
        let value = BigUint::from(prime);
        if n == &value {
            return true;
        }
        if (n % &value).is_zero() {
            return false;
        }
    }

    let n_minus_one = n - 1u32;
    let Some(s) = n_minus_one.trailing_zeros() else {
        return false;
    };
    let d = &n_minus_one >> s as usize;
    // 256-bit 素数用 24 轮随机基数，误判概率远低于 2^-128。
    for _ in 0..24 {
        let base = random_below(&(n - 3u32), rng) + 2u32;
        let mut x = base.modpow(&d, n);
        if x.is_one() || x == n_minus_one {
            continue;
        }
        let mut composite = true;
        for _ in 1..s {
            x = x.modpow(&two, n);
            if x == n_minus_one {
                composite = false;
                break;
            }
        }
        if composite {
            return false;
        }
    }
    true
}

fn random_below(limit: &BigUint, rng: &mut impl RngCore) -> BigUint {
    if limit.is_zero() {
        return BigUint::zero();
    }
    let bytes = limit.to_bytes_be().len();
    let mut buffer = vec![0u8; bytes];
    rng.fill_bytes(&mut buffer);
    BigUint::from_bytes_be(&buffer) % limit
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;
    use rc4::{consts::U16, consts::U4, KeyInit, Rc4, StreamCipher};

    fn test_key() -> RsaKey {
        let mut rng = StdRng::seed_from_u64(0x05ee_d512);
        RsaKey::generate_with(&mut rng).unwrap()
    }

    #[test]
    fn generates_512_bit_key_with_exponent_65537() {
        let key = test_key();
        assert_eq!(key.n.bits(), 512);
        assert_eq!(key.e, 65537);
        assert_eq!(key.p.bits(), 256);
        assert_eq!(key.q.bits(), 256);
        assert_ne!(key.p, key.q);
        let phi = (&key.p - 1u32) * (&key.q - 1u32);
        assert_eq!((&BigUint::from(key.e) * &key.d) % phi, BigUint::one());
    }

    #[test]
    fn java_positive_big_integer_encoding_matches_java() {
        assert_eq!(
            java_positive_big_integer_bytes(&BigUint::from(65537u32)),
            vec![1, 0, 1]
        );
        assert_eq!(
            java_positive_big_integer_bytes(&BigUint::from(0u32)),
            Vec::<u8>::new()
        );
        let key = test_key();
        let encoded = java_positive_big_integer_bytes(&key.n);
        assert_eq!(encoded.len(), 65);
        assert_eq!(encoded[0], 0);
        assert_ne!(encoded[1] & 0x80, 0);
    }

    /// 手动构造 PKCS#1 v1.5 密文，再走与参考一致的私钥解密路径。
    fn pkcs1_encrypt(key: &RsaKey, message: &[u8]) -> Vec<u8> {
        let key_bytes = key.n.bits().div_ceil(8) as usize;
        let mut block = vec![0u8; key_bytes];
        block[1] = 2;
        let ps_len = key_bytes - 3 - message.len();
        for (index, byte) in block[2..2 + ps_len].iter_mut().enumerate() {
            *byte = (index as u8 % 255) + 1;
        }
        block[2 + ps_len] = 0;
        block[2 + ps_len + 1..].copy_from_slice(message);
        let value = BigUint::from_bytes_be(&block);
        let encrypted = value.modpow(&BigUint::from(key.e), &key.n);
        let raw = encrypted.to_bytes_be();
        let mut result = vec![0u8; key_bytes - raw.len()];
        result.extend_from_slice(&raw);
        result
    }

    #[test]
    fn pkcs1_v15_decrypt_roundtrip() {
        let key = test_key();
        let message = b"0123456789abcdef";
        let ciphertext = pkcs1_encrypt(&key, message);
        assert_eq!(key.decrypt_pkcs1v15(&ciphertext).unwrap(), message);
    }

    #[test]
    fn pkcs1_v15_rejects_bad_padding() {
        let key = test_key();
        // 全零密文解出来没有 0x00 0x02 块类型。
        assert!(key.decrypt_pkcs1v15(&[0u8; 64]).is_err());
        // 超过模数长度的密文直接拒绝。
        assert!(key.decrypt_pkcs1v15(&[0xffu8; 65]).is_err());
    }

    #[test]
    fn rc4_matches_rustcrypto_for_seed_and_session_keys() {
        // 4 字节 seed（交换请求）。
        let key4 = [0x11u8, 0x22, 0x33, 0x44];
        let mut ours = Rc4State::new(&key4).unwrap();
        let mut data = b"bigo-seed-keystream".to_vec();
        let mut want = data.clone();
        let mut reference = Rc4::<U4>::new_from_slice(&key4).unwrap();
        reference.apply_keystream(&mut want);
        ours.apply(&mut data);
        assert_eq!(data, want);

        // 16 字节会话密钥。
        let key16 = *b"0123456789abcdef";
        let mut ours = Rc4State::new(&key16).unwrap();
        let mut data = b"linkd-frame-payload".to_vec();
        let mut want = data.clone();
        let mut reference = Rc4::<U16>::new_from_slice(&key16).unwrap();
        reference.apply_keystream(&mut want);
        ours.apply(&mut data);
        assert_eq!(data, want);
    }

    #[test]
    fn exchange_request_layout_matches_reference() {
        let key = test_key();
        let mut rng = StdRng::seed_from_u64(7);
        let request = legacy_exchange_request(&key, &mut rng).unwrap();
        assert!(request.len() > 4);
        let seed = &request[..4];
        assert_eq!(seed[3] & 0xf0, 0x40);

        let mut cipher = Rc4State::new(seed).unwrap();
        let mut plain = request[4..].to_vec();
        cipher.apply(&mut plain);
        let frame = parse_frame(&plain).unwrap();
        assert_eq!(frame.uri, URI_ENCRYPT_EXCHANGE_KEY);
        assert_eq!(frame.status, 200);

        let mut reader = WireReader::new(&frame.body);
        let n = reader.blob().unwrap();
        let e = reader.blob().unwrap();
        let padding = reader.blob().unwrap();
        assert_eq!(n, java_positive_big_integer_bytes(&key.n));
        assert_eq!(e, vec![1, 0, 1]);
        assert!(padding.len() <= 3);
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn exchange_response_decodes_session_key() {
        let key = test_key();
        let session_key = b"session-key-16by";
        let encrypted_key = pkcs1_encrypt(&key, session_key);

        let mut body = WireWriter::new();
        body.blob(&encrypted_key);
        let frame = marshal_frame(URI_ENCRYPT_EXCHANGE_KEY_RES, body.as_slice());

        let seed = [0xaa, 0xbb, 0xcc, 0x4d];
        let mut cipher = Rc4State::new(&seed).unwrap();
        let mut encrypted = frame;
        cipher.apply(&mut encrypted);
        let mut wire = seed.to_vec();
        wire.extend_from_slice(&encrypted);

        // 先验证同步解析路径。
        let decrypted = decode_exchange_frame(&read_plain_for_test(&seed, &wire), &key).unwrap();
        assert_eq!(decrypted, session_key);

        // 再验证异步流式读取路径。
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut reader: &[u8] = &wire;
            let got = read_exchange_response(&mut reader, &key).await.unwrap();
            assert_eq!(got, session_key);
        });
    }

    fn read_plain_for_test(seed: &[u8], wire: &[u8]) -> Vec<u8> {
        let mut cipher = Rc4State::new(seed).unwrap();
        let mut plain = wire[4..].to_vec();
        cipher.apply(&mut plain);
        plain
    }

    #[test]
    fn exchange_response_rejects_wrong_uri() {
        let key = test_key();
        let mut body = WireWriter::new();
        body.blob(&pkcs1_encrypt(&key, b"0123456789abcdef"));
        let plain = marshal_frame(1234, body.as_slice());
        assert!(decode_exchange_frame(&plain, &key).is_err());
    }

    #[test]
    fn read_exchange_response_maps_truncation_to_eof() {
        let key = test_key();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut reader: &[u8] = &[1, 2, 3];
            assert_eq!(
                read_exchange_response(&mut reader, &key).await,
                Err(BigoError::Eof)
            );
        });
    }
}
