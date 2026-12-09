//! 多彩（duocai）**自建**游客登录 —— 纯 Rust 移植 `pure_guest_login.py`。
//!
//! 多彩是独立平台：除了「房间列表」借鲍鱼聚合网关（游客号）之外，登录 / JWT /
//! Agora 签发 / 收流全部走多彩自己的 `162.14.199.148:9875`，**不碰鲍鱼会员任何一环**。
//!
//! 复用的只是 `super` 里已移植好的密码学原语（Rabbit / AES-CFB / encrypt_path /
//! KCP），协议常量与字节结构**完全照多彩实测抓包**，与鲍鱼的业务登录是两条路：
//!
//! ```text
//! 1) 8003 引导取本次 8B session（与鲍鱼同款 bootstrap，多彩同源）
//! 2) 本地算 token = md5("token:"+deviceUUID+"_tui1")
//! 3) 构造 280B protobuf body（含设备常量 APNS_CONST）
//! 4) Rabbit(body, key=md5(FIXED_KEY_STR+hour), iv=8B随机) → body_enc
//! 5) route = 多彩登录 route 模板(cf04)，[32:40] 填本次 session，[18]=XOR key
//! 6) 7 段 KCP：5701 + route + 5703(header声明) + header + 5703(body声明) + body
//!    外层 AES-128-CFB(key=PJkem8euJ42BT09O, 随机16B salt 前置)
//! 7) 收 HTTP/1.1 200，响应 body Rabbit 解 skip=288（请求已消费280+8B盐）→ 取 JWT
//! ```

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use super::bootstrap::bootstrap_session;
use super::crypto::{
    aes_cfb_decrypt, aes_cfb_encrypt, base64_decode, base64_encode, crc32_ieee, decode_hex,
    encrypt_path, rabbit_key, rand_bytes, xor_byte, xor_multi,
};
use super::rabbit::Rabbit;
use super::KiwiError;

/// 多彩 9875 登录入口（与 WS 同机同端口，但走 HTTP-over-KCP 而非 WS 升级）。
const HOST: &str = "162.14.199.148";
const PORT: u16 = 9875;

/// 多彩包名。
const PACKAGE: &str = "com.dwdedmq.glvcbdiwubby";
/// 固定请求校验头。
const CHECKSUM: &str = "618fb21db0b0956bd4335b80fc931cec";
/// 本设备持久 deviceUUID（prefs dev_id / flutter.deviceUUID）。
pub const DEVICE_UUID: &str = "dcd5e94b-6584-35b6-8eb9-8c1c31de1e77";
/// 该 deviceUUID 对应的 apns 确定性密文（跨次抓包实测稳定）。
pub const APNS_CONST: &str = "Xh1SHmBE8wbSwk+1VbDJk6upMv5C0W1CzL7+AsBYcQJ12/lrl72aEMPiT6R3ZL3/";

/// 多彩登录 route 模板（56B 明文，实测原样）。运行时替换 [32:40]=session。[18]=XOR key。
const LOGIN_ROUTE_HEX: &str = "a1b2cf040000003579344b546b001dd603001818000001a800000000\
00000000347efd49d9408c9ba680ead161154a4f1a9e3e4578563411";

/// 一次游客登录拿到的身份（可直接喂给 `Signer` 签 Agora token）。
#[derive(Debug, Clone)]
pub struct DuocaiIdentity {
    /// 自签 JWT。
    pub jwt: String,
    /// 设备 apns 指纹（= APNS_CONST）。
    pub apns: String,
    /// 服务端分配的 user_id（从 JWT 里解出来；解不出可留空，签发时用 "161251314" 兜底）。
    pub user_id: String,
}

fn generate_client_token(uuid: &str) -> String {
    use md5::{Digest, Md5};
    let mut h = Md5::new();
    h.update(format!("token:{uuid}_tui1").as_bytes());
    hex_encode(h.finalize().as_slice())
}

fn hex_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// 构造 280B 登录 protobuf body（字段与 `pure_guest_login.build_body` 逐字节一致）。
fn build_body(uuid: &str) -> Vec<u8> {
    use super::pb::{pb_bytes, pb_int, pb_string};
    let mut b = Vec::new();
    b.extend_from_slice(&pb_bytes(1, b""));
    b.extend_from_slice(&pb_bytes(2, b""));
    b.extend_from_slice(&pb_bytes(3, b""));
    b.extend_from_slice(&pb_string(4, APNS_CONST));
    b.extend_from_slice(&pb_string(5, PACKAGE));
    b.extend_from_slice(&pb_string(6, "8.6.7"));
    b.extend_from_slice(&pb_string(7, "20261102001"));
    b.extend_from_slice(&pb_string(8, "android"));
    b.extend_from_slice(&pb_string(10, "tui1"));
    b.extend_from_slice(&pb_bytes(11, b""));
    b.extend_from_slice(&pb_string(12, "google_sdk_gphone64_arm64"));
    b.extend_from_slice(&pb_string(
        13,
        "sdk_gphone64_arm64-userdebug 14 UE1A.230829.050 12077443 dev-keys_14_34",
    ));
    b.extend_from_slice(&pb_int(14, 0));
    b.extend_from_slice(&pb_string(15, "多彩"));
    b.extend_from_slice(&pb_string(16, &generate_client_token(uuid)));
    debug_assert_eq!(b.len(), 280, "多彩登录 body 必须是 280 字节");
    b
}

/// 从 JWT 的 payload 段里取 user_id（`data`.`user_id` / `uid` / `sub`）。
fn uid_from_jwt(jwt: &str) -> String {
    let parts: Vec<&str> = jwt.split('.').collect();
    if parts.len() < 2 {
        return String::new();
    }
    let payload = match base64_decode(parts[1]) {
        Ok(v) => v,
        Err(_) => return String::new(),
    };
    let v: serde_json::Value = match serde_json::from_slice(&payload) {
        Ok(v) => v,
        Err(_) => return String::new(),
    };
    for key in ["user_id", "uid", "userId", "sub"] {
        if let Some(x) = v.get(key) {
            if x.is_number() {
                return x.to_string();
            }
            if let Some(s) = x.as_str() {
                return s.to_string();
            }
        }
    }
    String::new()
}

/// 构造一个 KCP 段头（24B）。
fn segment(conv: u32, sn: u32, payload: &[u8], ts: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(24 + payload.len());
    out.extend_from_slice(&conv.to_le_bytes());
    out.push(0x51);
    out.push(0);
    out.extend_from_slice(&0x1000u16.to_le_bytes());
    out.extend_from_slice(&ts.to_le_bytes());
    out.extend_from_slice(&sn.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// 解析 KCP 明文里的段（复用 `duocai_pure.parse_kcp` 同款 24B 头）。
fn parse_segs(pt: &[u8]) -> Vec<(u32, u32, Vec<u8>)> {
    let mut out = Vec::new();
    let mut i = if pt.len() > 4 { 4 } else { 0 };
    while i + 24 <= pt.len() {
        let conv = u32::from_le_bytes([pt[i], pt[i + 1], pt[i + 2], pt[i + 3]]);
        let cmd = pt[i + 4];
        if !matches!(cmd, 0x51 | 0x52 | 0x57) {
            break;
        }
        let sn = u32::from_le_bytes([pt[i + 12], pt[i + 13], pt[i + 14], pt[i + 15]]);
        let len = u32::from_le_bytes([pt[i + 20], pt[i + 21], pt[i + 22], pt[i + 23]]) as usize;
        if i + 24 + len > pt.len() {
            break;
        }
        out.push((conv, sn, pt[i + 24..i + 24 + len].to_vec()));
        i += 24 + len;
    }
    out
}

/// 凭空游客登录，返回自签身份（jwt/apns/user_id）。
///
/// 全程只打多彩 `162.14.199.148:9875`，**不借鲍鱼会员任何环节**。
pub fn guest_login(timeout: Duration) -> Result<DuocaiIdentity, KiwiError> {
    let session = bootstrap_session(timeout)?;

    // route 填本次 session
    let mut route = decode_hex(LOGIN_ROUTE_HEX)?;
    if route.len() < 40 {
        return Err(KiwiError::msg("多彩登录 route 长度异常"));
    }
    route[32..40].copy_from_slice(&session);
    let key = route[18];

    // body Rabbit 加密（key=md5(FIXED_KEY_STR+hour)，无 jwt —— 游客尚无 jwt）
    let body = build_body(DEVICE_UUID);
    let iv = rand_bytes(8);
    let mut rb = Rabbit::new(&rabbit_key(""), &iv);
    let ks = rb.key_stream(body.len());
    let body_enc = xor_multi(&body, &ks);

    // HTTP 头（PATH 用 encrypt_path("login/quick")）
    let path = encrypt_path("login/quick");
    let header = format!(
        "POST /go/{path}?z=1&nobase64=1 HTTP/1.1\r\n\
         user-agent: Dart/3.13 (dart:io)\r\n\
         accept: application/proto\r\n\
         accept-encoding: gzip\r\n\
         content-length: 280\r\n\
         host: 127.0.0.1:38347\r\n\
         checksum: {CHECKSUM}\r\n\
         content-type: application/proto\r\n\
         cipher: {}\r\n\r\n",
        base64_encode(&iv)
    );
    let header_x = xor_byte(header.as_bytes(), key);
    let body_x = xor_byte(&body_enc, key);

    let conv = u32::from_le_bytes(rand_bytes(4).try_into().unwrap_or([0, 0, 0, 0]));
    let ts = (crate_now_ms() & 0xffff_ffff) as u32;
    let mut hdr_len = vec![0x57, 0x03];
    hdr_len.extend_from_slice(&(header_x.len() as u16).to_be_bytes());
    let mut body_len = vec![0x57, 0x03];
    body_len.extend_from_slice(&(body_x.len() as u16).to_be_bytes());

    let mut kcp = Vec::new();
    kcp.extend_from_slice(&segment(conv, 0, &[0x57, 0x01, 0x00, 0x00], ts));
    kcp.extend_from_slice(&segment(conv, 1, &[0x57, 0x03, 0x00, 0x38], ts));
    kcp.extend_from_slice(&segment(conv, 2, &route, ts));
    kcp.extend_from_slice(&segment(conv, 3, &hdr_len, ts));
    kcp.extend_from_slice(&segment(conv, 4, &header_x, ts));
    kcp.extend_from_slice(&segment(conv, 5, &body_len, ts));
    kcp.extend_from_slice(&segment(conv, 6, &body_x, ts));
    let mut packet = crc32_ieee(&kcp).to_le_bytes().to_vec();
    packet.extend_from_slice(&kcp);

    // 外层 AES-CFB：随机 16B salt 前置
    let salt = rand_bytes(16);
    let enc = aes_cfb_encrypt(&packet, &salt)?;
    let mut wire = salt.clone();
    wire.extend_from_slice(&enc);

    let sock = UdpSocket::bind("0.0.0.0:0")?;
    sock.connect((HOST, PORT))?;
    sock.set_read_timeout(Some(Duration::from_millis(1000)))?;
    sock.send(&wire)?;

    // 收响应：按 sn 归并 5703 数据段
    let mut resp: std::collections::BTreeMap<u32, Vec<u8>> = std::collections::BTreeMap::new();
    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; 65535];
    while Instant::now() < deadline {
        let n = match sock.recv(&mut buf) {
            Ok(n) => n,
            Err(_) => continue,
        };
        if n < 16 {
            continue;
        }
        let sage = &buf[..16];
        let plain = match aes_cfb_decrypt(&buf[16..n], sage) {
            Ok(p) => p,
            Err(_) => continue,
        };
        for (c, sn, payload) in parse_segs(&plain) {
            if c != conv {
                continue;
            }
            if payload.len() >= 4 && payload[0] == 0x57 && payload[1] == 0x03 {
                let ln = u16::from_be_bytes([payload[2], payload[3]]) as usize;
                if 4 + ln <= payload.len() {
                    let d = xor_byte(&payload[4..4 + ln], key);
                    // 服务端会重传同一 sn，这里按 sn 覆盖（对齐 Python resp[sn]=payload），
                    // 绝不能 append —— 否则重传数据重复拼接成乱码。
                    resp.insert(sn, d);
                }
            }
        }
        // 一旦解出 JWT 就提前返回
        if let Some(j) = extract_jwt(&concat_resp(&resp), &iv) {
            return Ok(finish_identity(j));
        }
    }

    let raw = concat_resp(&resp);
    match extract_jwt(&raw, &iv) {
        Some(j) => Ok(finish_identity(j)),
        None => Err(KiwiError::msg(format!(
            "多彩登录未拿到 JWT（响应头 {}）",
            String::from_utf8_lossy(&raw[..raw.len().min(80)])
        ))),
    }
}

fn concat_resp(resp: &std::collections::BTreeMap<u32, Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    for v in resp.values() {
        out.extend_from_slice(v);
    }
    out
}

/// 从响应明文里找 HTTP 头 + body，body 做 Rabbit skip=288 后取 JWT。
///
/// 响应 Rabbit 与请求同一 key（`rabbit_key("")`）同一 iv；服务端 keystream 在请求
/// 已消费 280B 之后继续，响应段首还带 8B 会话盐，故 skip = 280 + 8 = 288。
fn extract_jwt(raw: &[u8], iv: &[u8]) -> Option<String> {
    let h = find_sub(raw, b"HTTP/1.1 ")?;
    let head_end = find_sub(&raw[h..], b"\r\n\r\n").map(|x| h + x + 4)?;
    let body = &raw[head_end..];
    if body.is_empty() {
        return None;
    }
    let mut rb = Rabbit::new(&rabbit_key(""), iv);
    let total = 288 + body.len();
    let ks = rb.key_stream(total);
    let mut plain: Vec<u8> = body
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ ks[288 + i])
        .collect();
    // gzip 兜底
    if plain.len() >= 2 && plain[0] == 0x1f && plain[1] == 0x8b {
        if let Some(p) = gunzip(&plain) {
            plain = p;
        }
    }
    scan_jwt(&plain)
}

fn gunzip(b: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut d = flate2::read::GzDecoder::new(b);
    let mut out = Vec::new();
    d.read_to_end(&mut out).ok()?;
    Some(out)
}

fn scan_jwt(b: &[u8]) -> Option<String> {
    let mut i = 0;
    while i + 3 <= b.len() {
        if &b[i..i + 3] == b"eyJ" {
            let mut j = i + 3;
            while j < b.len() && is_jwt_char(b[j]) {
                j += 1;
            }
            let s = &b[i..j];
            // 多彩登录返回的是 JWE(A128CBC-HS256, dir) token，形如
            // header..encrypted_key.iv.ciphertext.tag —— 段间有 3~4 个点，
            // 不能用标准 JWT 的「恰好 2 点」判定。凡以 eyJ 开头、含 ≥2 个点、
            // 长度足够的 base64url 段即视为 token。
            let dots = s.iter().filter(|&&c| c == b'.').count();
            if dots >= 2 && s.len() > 40 {
                return Some(String::from_utf8_lossy(s).into_owned());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    None
}

fn is_jwt_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')
}

/// 多彩该设备/游客身份对应的固定 Agora uid（对齐 pure_agora_token.py 的 uid）。
/// 多彩登录返回的是 JWE 密文 payload，无法直接解出 uid，故用实测固定值兜底。
pub const DUOCAI_DEFAULT_UID: &str = "161251314";

fn finish_identity(jwt: String) -> DuocaiIdentity {
    let parsed = uid_from_jwt(&jwt);
    let user_id = if parsed.is_empty() {
        DUOCAI_DEFAULT_UID.to_string()
    } else {
        parsed
    };
    DuocaiIdentity {
        jwt,
        apns: APNS_CONST.to_string(),
        user_id,
    }
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn crate_now_ms() -> u64 {
    vigilrec_config::clock::wall_ms().max(0) as u64
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn body_is_280_bytes() {
        assert_eq!(build_body(DEVICE_UUID).len(), 280);
    }

    #[test]
    fn client_token_deterministic() {
        assert_eq!(
            generate_client_token(DEVICE_UUID),
            generate_client_token(DEVICE_UUID)
        );
        assert_eq!(generate_client_token(DEVICE_UUID).len(), 32);
    }

    #[test]
    fn jwt_scan_finds_token() {
        let raw = b"{\"data\":{\"jwt\":\"eyJhbGciOiJIUzI1NiJ9.eyJ1aWQiOjEyM30.sigabc\"}}";
        assert!(scan_jwt(raw).is_some());
        assert!(scan_jwt(b"no jwt here").is_none());
    }
}
