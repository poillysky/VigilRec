//! Rabbit 流密码（RFC 4503）。
//!
//! 逐位对齐 `refs/girlcams/app/internal/kiwi/rabbit.go`：key/iv 装载、状态更新、
//! 密钥流取字节的节奏都不能改，否则 9875 服务端解不出内容。

/// Rabbit 状态：8 个状态字 + 8 个计数器字。
pub(crate) struct Rabbit {
    x: [u32; 8],
    c: [u32; 8],
}

impl Rabbit {
    /// 装载 16 字节密钥 + 8 字节 IV。
    pub(crate) fn new(key: &[u8], iv: &[u8]) -> Self {
        let mut r = Self {
            x: [0; 8],
            c: [0; 8],
        };
        r.setup_key(key);
        r.setup_iv(iv);
        r
    }

    /// 一轮状态更新。必须用 u64 累加：u32 溢出会丢进位，密钥流立刻错位。
    fn next(&mut self) {
        let mut carry: u64 = 0;
        for i in 0..8 {
            let t = u64::from(self.c[i]) + u64::from(self.x[i]) + carry;
            carry = t >> 32;
            self.c[i] = t as u32;
        }

        let mut g = [0u32; 8];
        for i in 0..8 {
            let u = self.x[i].wrapping_add(self.c[i]);
            let j = u.wrapping_mul(u);
            g[i] = j ^ (j >> 16);
        }

        self.x = [
            g[0].wrapping_add(g[7].rotate_left(16))
                .wrapping_add(g[6].rotate_left(16)),
            g[1].wrapping_add(g[0].rotate_left(8)).wrapping_add(g[7]),
            g[2].wrapping_add(g[1].rotate_left(16))
                .wrapping_add(g[0].rotate_left(16)),
            g[3].wrapping_add(g[2].rotate_left(8)).wrapping_add(g[1]),
            g[4].wrapping_add(g[3].rotate_left(16))
                .wrapping_add(g[2].rotate_left(16)),
            g[5].wrapping_add(g[4].rotate_left(8)).wrapping_add(g[3]),
            g[6].wrapping_add(g[5].rotate_left(16))
                .wrapping_add(g[4].rotate_left(16)),
            g[7].wrapping_add(g[6].rotate_left(8)).wrapping_add(g[5]),
        ];
    }

    fn setup_key(&mut self, key: &[u8]) {
        debug_assert!(key.len() >= 16);
        let mut k = [0u16; 8];
        for i in 0..8 {
            k[i] = (u16::from(key[2 * i]) << 8) | u16::from(key[2 * i + 1]);
        }
        for i in 0..8 {
            self.x[i] = (u32::from(k[i]) << 16) | u32::from(k[(i + 1) & 7]);
            self.c[i] = (u32::from(k[(i + 4) & 7]) << 16) | u32::from(k[(i + 5) & 7]);
        }
    }

    fn setup_iv(&mut self, iv: &[u8]) {
        debug_assert!(iv.len() >= 8);
        let a = u32::from(iv[0]) << 24
            | u32::from(iv[1]) << 16
            | u32::from(iv[2]) << 8
            | u32::from(iv[3]);
        let b = u32::from(iv[4]) << 24
            | u32::from(iv[5]) << 16
            | u32::from(iv[6]) << 8
            | u32::from(iv[7]);
        self.x[0] ^= a;
        self.x[1] ^= b;
        for _ in 0..4 {
            self.next();
        }
    }

    /// 产出 n 字节密钥流。每 16 字节换一次状态、每 4 字节换一次取值字。
    pub(crate) fn key_stream(&mut self, n: usize) -> Vec<u8> {
        let mut out = vec![0u8; n];
        let mut s: u32 = 0;
        for (i, slot) in out.iter_mut().enumerate() {
            if i & 15 == 0 {
                self.next();
                s = self.x[5] ^ self.x[0];
            }
            *slot = s as u8;
            if i & 3 == 3 {
                let j = ((i >> 2) + 1) & 7;
                s = self.x[j] ^ self.x[(j + 5) & 7];
            } else {
                s >>= 8;
            }
        }
        out
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::Rabbit;
    use crate::kiwi::crypto::decode_hex;

    /// RFC 4503 §6.1 测试向量。
    #[test]
    fn rfc4503_vector() {
        let key = decode_hex("912813292E3D36FE3BFC62F1DC51C3AC").unwrap();
        let iv = decode_hex("597E264D00000000").unwrap();
        let mut r = Rabbit::new(&key, &iv);
        assert_eq!(
            decode_hex("4e88d51d5cf92a349aec14041d9e7016").unwrap(),
            r.key_stream(16)
        );
    }
}
