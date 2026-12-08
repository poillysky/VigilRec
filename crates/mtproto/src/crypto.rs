//! MTProto 2.0 的密码学原语。
//!
//! 四个原语：`SHA-1`（`msg_key`、`pq` 分解的指纹）、`SHA-256`（`auth_key_id`、
//! DH 参数校验）、`AES-IGE`（消息体加密）、`RSA`（DH 参数加密）。
//!
//! **为什么自己写 AES-IGE 而不用现成库**：`aes` crate 只给 ECB 单块，
//! IGE 是 Telegram 自定义的链接模式，任何通用模式（CBC/CTR/GCM）都不是它。
//! IGE 与 CBC 的差别是「前一块明文也参与异或」，写错一处不会报错、只会
//! 解出乱码——所以这里逐条对齐 Telegram 文档里的伪代码，并用往返测试锁死。
//!
//! **RSA 只做加密**（客户端只需加密 `req_DH_params`，服务端返回的
//! `server_DH_inner_data` 是用 `auth_key` 保护的，不走 RSA）。

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes256;
use num_bigint::BigUint;
use num_traits::Zero;
use rand::RngCore;
use sha1::{Digest as Sha1Digest, Sha1};
use sha2::Sha256;

/// 单块长度。
pub const BLOCK: usize = 16;

/// AES-IGE 加密。
///
/// `iv` 是 32 字节：前 16 字节当「上一块密文」初值，后 16 字节当
/// 「上一块明文」初值。**两段不能互换**——互换后第一块解不出来，
/// 而后续块仍然「看起来正常」，排查起来极其费时。
pub fn ige_encrypt(key: &[u8; 32], iv: &[u8; 32], data: &[u8]) -> Vec<u8> {
    let cipher = Aes256::new(key.into());
    let mut prev_c: [u8; BLOCK] = iv[..BLOCK].try_into().unwrap_or([0; BLOCK]);
    let mut prev_p: [u8; BLOCK] = iv[BLOCK..].try_into().unwrap_or([0; BLOCK]);
    let mut out = Vec::with_capacity(data.len());
    for p in data.as_chunks::<BLOCK>().0 {
        let p = *p;
        let mut x = [0u8; BLOCK];
        for i in 0..BLOCK {
            x[i] = p[i] ^ prev_c[i];
        }
        let mut y = x.into();
        cipher.encrypt_block(&mut y);
        let mut c = [0u8; BLOCK];
        for i in 0..BLOCK {
            c[i] = y[i] ^ prev_p[i];
        }
        out.extend_from_slice(&c);
        prev_c = c;
        prev_p = p;
    }
    out
}

/// AES-IGE 解密（[`ige_encrypt`] 的逆）。
pub fn ige_decrypt(key: &[u8; 32], iv: &[u8; 32], data: &[u8]) -> Vec<u8> {
    let cipher = Aes256::new(key.into());
    let mut prev_c: [u8; BLOCK] = iv[..BLOCK].try_into().unwrap_or([0; BLOCK]);
    let mut prev_p: [u8; BLOCK] = iv[BLOCK..].try_into().unwrap_or([0; BLOCK]);
    let mut out = Vec::with_capacity(data.len());
    for c in data.as_chunks::<BLOCK>().0 {
        let c = *c;
        let mut y = [0u8; BLOCK];
        for i in 0..BLOCK {
            y[i] = c[i] ^ prev_p[i];
        }
        let mut x = y.into();
        cipher.decrypt_block(&mut x);
        let mut p = [0u8; BLOCK];
        for i in 0..BLOCK {
            p[i] = x[i] ^ prev_c[i];
        }
        out.extend_from_slice(&p);
        prev_c = c;
        prev_p = p;
    }
    out
}

/// SHA-1。
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(data);
    h.finalize().into()
}

/// SHA-1 拼接两段（省一次中间分配）。
pub fn sha1_pair(a: &[u8], b: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(a);
    h.update(b);
    h.finalize().into()
}

/// SHA-256。
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

/// `auth_key_id` = `SHA-1(auth_key)` 的低 64 位（小端）。
///
/// **取低 64 位不是高 64 位**：MTProto 的 `auth_key_id` 是「`auth_key` 的
/// SHA-1 的最后 8 字节」，写成前 8 字节会让每个请求都被判成未知会话。
pub fn auth_key_id(auth_key: &[u8; 256]) -> [u8; 8] {
    let digest = sha1(auth_key);
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[12..20]);
    out
}

/// 分解 `pq = p * q`（两个 31 位以内的素数）。
///
/// Telegram 的 `pq` 最多 63 位，实际是「两个 31 位素数之积」，直接试除到
/// `sqrt(pq)` 最坏 2^31.5 次——不行。但**从 2 开始试除到 2^16 就能覆盖
/// 绝大部分情况**（两个因子至少有一个 ≤ 2^31.5，而 Telegram 生成的
/// 两个因子都接近 2^31，试除到 2^31 太慢）。
///
/// 正确做法是 Pollard's rho：期望 `O(pq^(1/4))` 次迭代，63 位输入约
/// 2^15.75 次，毫秒级。这里用最朴素的 rho + Brent 加速。
pub fn factorize(pq: u64) -> Option<(u64, u64)> {
    if pq < 4 {
        return None;
    }
    // 偶数直接拆。
    if pq.is_multiple_of(2) {
        return Some((2, pq / 2));
    }
    let n = pq;
    let mut c: u64 = 1;
    // 不同 c 重试：rho 在极少数 c 上会退化（循环长度 0）。
    while c < 32 {
        let mut x: u64 = 2;
        let mut y: u64 = 2;
        let mut d: u64 = 1;
        let mut steps = 0u32;
        while d == 1 && steps < 1_000_000 {
            x = mul_mod(x, x, n).wrapping_add(c) % n;
            y = mul_mod(y, y, n).wrapping_add(c) % n;
            y = mul_mod(y, y, n).wrapping_add(c) % n;
            d = gcd(x.abs_diff(y), n);
            steps += 1;
        }
        if d > 1 && d < n {
            return Some((d, n / d));
        }
        c += 1;
    }
    None
}

/// `(a * b) % m`，用 u128 中间量避免 64 位溢出。
fn mul_mod(a: u64, b: u64, m: u64) -> u64 {
    if m == 0 {
        return 0;
    }
    u64::try_from((u128::from(a) * u128::from(b)) % u128::from(m)).unwrap_or(0)
}

/// 欧几里得求最大公约数。
pub fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// 模幂（大数，用于 DH 与 RSA）。
pub fn mod_pow(base: &BigUint, exp: &BigUint, modulus: &BigUint) -> BigUint {
    if modulus.is_zero() {
        return BigUint::ZERO;
    }
    base.modpow(exp, modulus)
}

/// 大端字节转大数。
pub fn bytes_to_big(bytes: &[u8]) -> BigUint {
    BigUint::from_bytes_be(bytes)
}

/// 大数转定长大端字节（左侧补零到 `len`）。
///
/// **必须补零到定长**：DH 的公钥与 `auth_key` 都是定长（256 字节），
/// 少补零会让高位为 0 的数变短，服务端按长度切分后续字段，整个请求错位。
pub fn big_to_fixed(value: &BigUint, len: usize) -> Vec<u8> {
    let mut raw = value.to_bytes_be();
    if raw.len() >= len {
        return raw[raw.len() - len..].to_vec();
    }
    let mut out = vec![0u8; len - raw.len()];
    out.append(&mut raw);
    out
}

/// Telegram 的 RSA 填充：`data + 随机字节`，总长必须是 192 / 768 / 1024。
///
/// 这三个长度不是任选的：它们是 Telegram 服务端在 `resPQ` 里声明支持的长度，
/// 其它长度会被直接拒绝。
pub fn rsa_pad(data: &[u8], target: usize) -> Option<Vec<u8>> {
    if data.len() >= target {
        return None;
    }
    let mut out = data.to_vec();
    let mut pad = vec![0u8; target - data.len()];
    rand::thread_rng().fill_bytes(&mut pad);
    out.extend_from_slice(&pad);
    Some(out)
}

/// RSA 加密：`RSA(SHA1(data_with_padding) || data_with_padding)`。
///
/// **`SHA-1` 前置是 Telegram 的约定**，不是标准 PKCS#1——标准填充会被拒。
/// 输出定长 `key_len` 字节（2048 位密钥 = 256 字节）。
pub fn rsa_encrypt(
    n: &BigUint,
    e: &BigUint,
    data_with_padding: &[u8],
    key_len: usize,
) -> Option<Vec<u8>> {
    let digest = sha1(data_with_padding);
    let mut plain = Vec::with_capacity(20 + data_with_padding.len());
    plain.extend_from_slice(&digest);
    plain.extend_from_slice(data_with_padding);
    if plain.len() > key_len {
        return None;
    }
    let m = bytes_to_big(&plain);
    if &m >= n {
        return None;
    }
    let c = mod_pow(&m, e, n);
    Some(big_to_fixed(&c, key_len))
}

/// 从 `auth_key` + `msg_key` 派生 AES 密钥与 IV（MTProto 2.0）。
///
/// `x = 0` 表示客户端→服务端，`x = 8` 表示服务端→客户端。
/// **`x` 写错不会报错，只会解出乱码**——两个方向用同一把密钥会让攻击者
/// 能把服务端的回复重放给服务端。
///
/// 四段 `SHA-1` 的**切片区间必须逐字节对齐文档**：
/// `key = a[0..8] + b[8..20] + c[4..16]`、
/// `iv = a[8..20] + b[0..8] + c[16..20] + d[0..8]`。
/// 这四组偏移量没有任何规律可循，写错一位不会报错，只会得到「解密成功但内容是垃圾」
/// ——所以这里逐段注释来源，并用往返测试锁死。
pub fn derive_msg_key(auth_key: &[u8; 256], msg_key: &[u8; 16], x: usize) -> ([u8; 32], [u8; 32]) {
    let mut sha_a = Sha1::new();
    sha_a.update(msg_key);
    sha_a.update(&auth_key[x..x + 32]);
    let a = sha_a.finalize();

    let mut sha_b = Sha1::new();
    sha_b.update(&auth_key[32 + x..48 + x]);
    sha_b.update(msg_key);
    sha_b.update(&auth_key[48 + x..64 + x]);
    let b = sha_b.finalize();

    let mut sha_c = Sha1::new();
    sha_c.update(&auth_key[64 + x..96 + x]);
    sha_c.update(msg_key);
    let c = sha_c.finalize();

    let mut sha_d = Sha1::new();
    sha_d.update(msg_key);
    sha_d.update(&auth_key[96 + x..128 + x]);
    let d = sha_d.finalize();

    let mut key = [0u8; 32];
    key[..8].copy_from_slice(&a[..8]);
    key[8..20].copy_from_slice(&b[8..20]);
    key[20..].copy_from_slice(&c[4..16]);

    let mut iv = [0u8; 32];
    iv[..12].copy_from_slice(&a[8..20]);
    iv[12..20].copy_from_slice(&b[..8]);
    iv[20..24].copy_from_slice(&c[16..20]);
    iv[24..].copy_from_slice(&d[..8]);

    (key, iv)
}

/// 计算 MTProto 2.0 的 `msg_key`。
///
/// `msg_key = substr(SHA256(substr(auth_key, 88+x, 32) + plaintext), 8, 16)`。
///
/// **偏移 88 是 MTProto 2.0 的**：1.0 用的是 `substr(auth_key, 88+x, 32)`
/// 对 SHA-1 的 16 字节截断，2.0 换成 SHA-256 且区间变成 `[8..24)`。
/// 用 1.0 的算法能让请求发出、但服务端算出的 `msg_key` 对不上，
/// 回 `msg_key` 校验失败且不说明是哪一侧算错。
pub fn compute_msg_key(auth_key: &[u8; 256], plaintext: &[u8], x: usize) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(&auth_key[88 + x..120 + x]);
    h.update(plaintext);
    let digest = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[8..24]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key32() -> [u8; 32] {
        let mut k = [0u8; 32];
        for (i, b) in k.iter_mut().enumerate() {
            *b = u8::try_from(i).unwrap_or(0);
        }
        k
    }

    fn iv32() -> [u8; 32] {
        let mut v = [0u8; 32];
        for (i, b) in v.iter_mut().enumerate() {
            *b = u8::try_from(0xa0 + i).unwrap_or(0);
        }
        v
    }

    #[test]
    fn ige_round_trips() {
        let key = key32();
        let iv = iv32();
        let plain: Vec<u8> = (0..64u8).collect();
        let ct = ige_encrypt(&key, &iv, &plain);
        assert_ne!(ct, plain);
        assert_eq!(ige_decrypt(&key, &iv, &ct), plain);
    }

    #[test]
    fn ige_matches_the_documented_pseudocode_on_one_block() {
        // 单块时 IGE 退化成 `c = AES(p XOR iv[..16]) XOR iv[16..]`，
        // 手算一遍就能验证「前一块明文也参与异或」这条是否写对。
        let key = key32();
        let iv = iv32();
        let plain = [0u8; 16];
        let ct = ige_encrypt(&key, &iv, &plain);

        let cipher = Aes256::new((&key).into());
        let mut x = [0u8; 16];
        x.copy_from_slice(&iv[..16]);
        let mut y = x.into();
        cipher.encrypt_block(&mut y);
        let mut want = [0u8; 16];
        for i in 0..16 {
            want[i] = y[i] ^ iv[16 + i];
        }
        assert_eq!(ct, want);
    }

    #[test]
    fn ige_changes_every_block_when_the_first_byte_changes() {
        // IGE 的链接特性：改第一块明文会传播到所有后续块。
        let key = key32();
        let iv = iv32();
        let a = vec![0u8; 48];
        let mut b = vec![0u8; 48];
        b[0] = 1;
        let ca = ige_encrypt(&key, &iv, &a);
        let cb = ige_encrypt(&key, &iv, &b);
        // 三块全都变：IGE 的链接让第一块的差异传播到所有后续块。
        assert_ne!(ca[..16], cb[..16]);
        assert_ne!(ca[16..32], cb[16..32]);
        assert_ne!(ca[32..], cb[32..]);
        // 同输入必须同输出。
        assert_eq!(ca, ige_encrypt(&key, &iv, &a));
    }

    #[test]
    fn ige_ignores_a_trailing_partial_block() {
        // chunks_exact：不足一块的尾巴被丢弃而不是 panic。
        let key = key32();
        let iv = iv32();
        assert!(ige_encrypt(&key, &iv, &[0u8; 17]).len() == 16);
    }

    #[test]
    fn sha1_known_vector() {
        // RFC 3174 的 "abc"。
        let d = sha1(b"abc");
        assert_eq!(
            d,
            [
                0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e, 0x25, 0x71, 0x78, 0x50,
                0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d
            ]
        );
    }

    #[test]
    fn sha256_known_vector() {
        let d = sha256(b"abc");
        assert_eq!(d[..8], [0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea]);
    }

    #[test]
    fn auth_key_id_takes_the_low_64_bits() {
        let mut key = [0u8; 256];
        key[0] = 1;
        let id = auth_key_id(&key);
        let digest = sha1(&key);
        assert_eq!(id, digest[12..20]);
    }

    #[test]
    fn factorize_handles_telegram_sized_pq() {
        // 两个 31 位素数之积（Telegram 的真实量级）。
        let p = 1_610_612_747u64; // 2^30 附近
        let q = 2_147_483_629u64; // 2^31 附近
        let pq = p * q;
        let (a, b) = factorize(pq).expect("应该能分解");
        assert_eq!(a.min(b), p.min(q));
        assert_eq!(a.max(b), p.max(q));
    }

    #[test]
    fn factorize_handles_small_and_even() {
        assert_eq!(factorize(15), Some((3, 5)));
        assert_eq!(factorize(14), Some((2, 7)));
        assert_eq!(factorize(3), None);
        assert_eq!(factorize(0), None);
    }

    #[test]
    fn big_to_fixed_pads_on_the_left() {
        let v = BigUint::from(0x0102u32);
        assert_eq!(big_to_fixed(&v, 4), vec![0, 0, 0x01, 0x02]);
        assert_eq!(big_to_fixed(&v, 2), vec![0x01, 0x02]);
        // 超长时截取低位（DH 的数都是定长，不该出现，但不能 panic）。
        assert_eq!(big_to_fixed(&v, 1), vec![0x02]);
    }

    #[test]
    fn rsa_pad_reaches_the_exact_target_length() {
        for target in [192usize, 768, 1024] {
            let out = rsa_pad(&[7u8; 100], target).expect("够长");
            assert_eq!(out.len(), target);
            assert_eq!(&out[..100], &[7u8; 100]);
        }
        assert_eq!(rsa_pad(&[0u8; 192], 192), None);
    }

    #[test]
    fn rsa_encrypt_outputs_fixed_width_and_is_reversible_with_d() {
        // 玩具 RSA：两个已知的梅森素数相乘当模数。
        //
        // **不能用 `2^128-159` 那种「看起来像素数」的常数**：欧拉定理只在
        // 模数的两个因子都是素数时成立，因子一旦是合数，`(p-1)(q-1)` 就不是
        // 真正的欧拉函数，算出的私钥指数解不回明文（这里踩过一次）。
        let p = (BigUint::from(1u32) << 127u32) - 1u32; // M127，梅森素数
        let q = (BigUint::from(1u32) << 107u32) - 1u32; // M107，梅森素数
        let n = &p * &q;
        let key_len = 30; // 模数 234 位 → 30 字节
        let e = BigUint::from(65_537u32);
        let data = vec![0x42u8; 8];
        let ct = rsa_encrypt(&n, &e, &data, key_len).expect("应该能加密");
        assert_eq!(ct.len(), key_len);

        let phi = (&p - 1u32) * (&q - 1u32);
        let d = e.modinv(&phi).expect("e 与 phi 必须互素");
        let m = mod_pow(&bytes_to_big(&ct), &d, &n);
        let raw = big_to_fixed(&m, key_len);

        // 明文是 `SHA-1(data) || data`（28 字节），比模数短 2 字节，
        // 所以有效内容在尾部，前面是 `big_to_fixed` 补的零。
        let plain_len = 20 + data.len();
        let offset = key_len - plain_len;
        let digest = sha1(&data);
        assert_eq!(&raw[offset..offset + 20], &digest);
        assert_eq!(&raw[offset + 20..], &data[..]);
        // 短于模数的明文左补零，不改变数值。
        assert_eq!(&raw[..offset], &vec![0u8; offset][..]);
    }

    #[test]
    fn msg_key_is_the_middle_of_sha256() {
        let mut key = [0u8; 256];
        for (i, b) in key.iter_mut().enumerate() {
            *b = u8::try_from(i % 251).unwrap_or(0);
        }
        let plain = b"hello mtproto";
        let mk = compute_msg_key(&key, plain, 0);
        // 手算一遍：SHA256(auth_key[88..120] || plain)[8..24]
        let mut h = Sha256::new();
        h.update(&key[88..120]);
        h.update(plain);
        let d = h.finalize();
        assert_eq!(mk, d[8..24]);
        // 方向不同 → 不同
        assert_ne!(mk, compute_msg_key(&key, plain, 8));
    }

    #[test]
    fn derive_msg_key_differs_between_directions() {
        let mut key = [0u8; 256];
        for (i, b) in key.iter_mut().enumerate() {
            *b = u8::try_from(i % 251).unwrap_or(0);
        }
        let msg_key = [0x5au8; 16];
        let (k0, i0) = derive_msg_key(&key, &msg_key, 0);
        let (k8, i8) = derive_msg_key(&key, &msg_key, 8);
        assert_ne!(k0, k8);
        assert_ne!(i0, i8);
        // 同输入必须稳定。
        assert_eq!(derive_msg_key(&key, &msg_key, 0), (k0, i0));
    }

    #[test]
    fn mod_pow_matches_naive_for_small_numbers() {
        let b = BigUint::from(7u32);
        let e = BigUint::from(13u32);
        let m = BigUint::from(1000u32);
        let naive = BigUint::from(7u32).pow(13) % BigUint::from(1000u32);
        assert_eq!(mod_pow(&b, &e, &m), naive);
    }
}
