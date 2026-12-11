//! kiwi 56B route **凭空生成**（零 App / 零抓包 / 零节点池）。
//!
//! 2026-12-11 实测逆出的字段算法，已在图片 / ws-chat / 引导三条真实 route 上
//! 全部 MATCH（见多彩主文档 §34.6）：
//!
//! ```text
//! [0:2]  = a1 b2                 魔数
//! [2]    = nonce                 随机字节，只参与 Sign
//! [3]    = 0x04                  业务大类（引导为 0x02）
//! [4:8]  = BE32(0x00000035)      协议常量
//! [8:12] = BE32((nonce ^ ([4:8] & 0xff)) ^ ts ^ 0x12345678)   Sign
//! [12:16]= BE32(ts)             Unix 秒
//! [16:20]= 03 00 key key        单字节 XOR key（自选，通常 0x12）
//! [20:24]= BE32(route_id)       服务路由 id（kiwi_go=0x1a8 / kiwi_cdn=0x1aa）
//! [24:56]= 任意（实测全 0 可用）
//! ```
//!
//! 服务端只校验「Sign 与 ts 自洽」，因此 route 与 App 实例、登录会话、抓包完全无关。

use super::crypto::rand_bytes;

/// 业务 route 的协议常量（`[4:8]`）。
pub(crate) const FLAGS: u32 = 0x0000_0035;
/// Sign 盐（`0x12345678`）。
pub(crate) const SIGN_SALT: u32 = 0x1234_5678;
/// 多彩 `/go/ws/chat` 与登录（`kiwi_go`）。
pub const ROUTE_ID_KIWI_GO: u32 = 0x1a8;
/// 图片 / CDN（`kiwi_cdn`）。
pub const ROUTE_ID_KIWI_CDN: u32 = 0x1aa;
/// 9875 旧网关的服务路由 id。
pub const ROUTE_ID_LEGACY: u32 = 0x00e2;

/// 按给定参数生成 56B route。
pub(crate) fn build_route(route_id: u32, nonce: u8, key: u8, ts: u32) -> Vec<u8> {
    let sign = (u32::from(nonce) ^ (FLAGS & 0xff)) ^ ts ^ SIGN_SALT;
    let mut route = vec![0u8; 56];
    route[0] = 0xa1;
    route[1] = 0xb2;
    route[2] = nonce;
    route[3] = 0x04;
    route[4..8].copy_from_slice(&FLAGS.to_be_bytes());
    route[8..12].copy_from_slice(&sign.to_be_bytes());
    route[12..16].copy_from_slice(&ts.to_be_bytes());
    route[16] = 0x03;
    route[17] = 0x00;
    route[18] = key;
    route[19] = key;
    route[20..24].copy_from_slice(&route_id.to_be_bytes());
    route
}

/// 用当前时间与随机 nonce 生成 route（每次连接都不同）。
pub(crate) fn build_route_now(route_id: u32, key: u8) -> Vec<u8> {
    let nonce = rand_bytes(1).first().copied().unwrap_or(0x8a);
    let ts = (vigilrec_config::clock::wall_secs() & 0xffff_ffff) as u32;
    build_route(route_id, nonce, key, ts)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::kiwi::crypto::decode_hex;

    /// 三条真实抓包 route 的 `[0:24]`（含 Sign/ts/key/route_id）必须能被公式复算出来。
    /// `[24:56]` 抓包里是噪声，生成时全 0，故只比对有效前缀。
    #[test]
    fn sign_matches_real_routes() {
        for (hex, route_id) in [
            (
                "a1b2970400000035792d42616b1914bb03008989000001a8\
                 00000000000000000fb00d98c34cf05eeedc2420ec2b4a40d2acc84b78563411",
                0x1a8u32,
            ),
            (
                "a1b28a0400000035792fea766b1bbcb103001212000001aa\
                 0000000000000000069033d0d698efef62f4fac53ccac9387f49a8ec6a442603",
                0x1aau32,
            ),
            (
                "a1b2cf040000003579344b546b001dd603001818000001a8\
                 0000000000000000347efd49d9408c9ba680ead161154a4f1a9e3e4578563411",
                0x1a8u32,
            ),
        ] {
            let real = decode_hex(hex).unwrap();
            let gen = build_route(route_id, real[2], real[18], be32(&real[12..16]));
            assert_eq!(&gen[..24], &real[..24], "前缀不一致: {hex}");
        }
    }

    #[test]
    fn generated_route_has_expected_shape() {
        let r = build_route_now(ROUTE_ID_KIWI_CDN, 0x12);
        assert_eq!(r.len(), 56);
        assert_eq!(&r[0..4], &[0xa1, 0xb2, r[2], 0x04]);
        assert_eq!(r[16], 0x03);
        assert_eq!(r[18], 0x12);
        assert_eq!(be32(&r[20..24]), ROUTE_ID_KIWI_CDN);
        assert!(r[24..].iter().all(|&b| b == 0));
    }

    fn be32(b: &[u8]) -> u32 {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    }
}
