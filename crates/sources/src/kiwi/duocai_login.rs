//! 多彩（duocai）**自建**游客登录 —— 纯 Rust 移植 `pure_guest_login.py`。
//!
//! 多彩是独立平台：登录 / JWT / Agora 签发都走多彩自己的 kiwi 链路
//! （8003 引导 → 节点池 gid==67 节点，与 9648 WS 同节点）；**不碰鲍鱼会员任何一环**。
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
use std::time::Duration;

use super::bootstrap::bootstrap_session;
use super::crypto::{
    aes_cfb_decrypt, aes_cfb_encrypt, base64_decode, base64_encode, crc32_ieee, encrypt_path,
    rabbit_key, rand_bytes, xor_byte, xor_multi,
};
use super::rabbit::Rabbit;
use super::route::{build_route_now, ROUTE_ID_KIWI_GO};
use super::KiwiError;

/// 多彩包名。
const PACKAGE: &str = "com.dwdedmq.glvcbdiwubby";
/// 固定请求校验头。
const CHECKSUM: &str = "618fb21db0b0956bd4335b80fc931cec";
/// 本设备持久 deviceUUID（prefs dev_id / flutter.deviceUUID）。
pub const DEVICE_UUID: &str = "dcd5e94b-6584-35b6-8eb9-8c1c31de1e77";
/// 该 deviceUUID 对应的 apns 确定性密文（跨次抓包实测稳定）。
pub const APNS_CONST: &str = "Xh1SHmBE8wbSwk+1VbDJk6upMv5C0W1CzL7+AsBYcQJ12/lrl72aEMPiT6R3ZL3/";

// 多彩登录的 route 已改为 `route::build_route_now` 动态生成（§34.6），
// 不再依赖抓包模板。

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
    build_body_with(uuid, "", "", "", "")
}

/// 登录 body 的 protobuf 前三个字符串字段（f1/f2/f3）与 f11 可填。
///
/// 游客登录三者全空（定长 280B）；App 的手机号+验证码登录就是同一份 body
/// 填 f1/f2/f3 之后打 `/login/mobile`（f1/f2/f3 的语义待实测确认）。
fn build_body_with(uuid: &str, f1: &str, f2: &str, f3: &str, f11: &str) -> Vec<u8> {
    use super::pb::{pb_bytes, pb_int, pb_string};
    let mut b = Vec::new();
    b.extend_from_slice(&pb_bytes(1, f1.as_bytes()));
    b.extend_from_slice(&pb_bytes(2, f2.as_bytes()));
    b.extend_from_slice(&pb_bytes(3, f3.as_bytes()));
    b.extend_from_slice(&pb_string(4, &super::env_param("DUOCAI_APNS", APNS_CONST)));
    b.extend_from_slice(&pb_string(5, PACKAGE));
    // 版本/协议版本号是服务端门禁：环境变量优先，常量兜底（App 升级后免改代码）。
    b.extend_from_slice(&pb_string(
        6,
        &super::env_param("DUOCAI_APP_VERSION", "8.6.7"),
    ));
    b.extend_from_slice(&pb_string(
        7,
        &super::env_param("DUOCAI_LOGIN_VER", "20261102001"),
    ));
    b.extend_from_slice(&pb_string(8, "android"));
    b.extend_from_slice(&pb_string(10, "tui1"));
    b.extend_from_slice(&pb_bytes(11, f11.as_bytes()));
    b.extend_from_slice(&pb_string(12, "google_sdk_gphone64_arm64"));
    b.extend_from_slice(&pb_string(
        13,
        "sdk_gphone64_arm64-userdebug 14 UE1A.230829.050 12077443 dev-keys_14_34",
    ));
    b.extend_from_slice(&pb_int(14, 0));
    b.extend_from_slice(&pb_string(15, "多彩"));
    b.extend_from_slice(&pb_string(
        16,
        &generate_client_token(&super::env_param("DUOCAI_DEVICE_UUID", uuid)),
    ));
    // 游客默认常量下 body 定长 280B；换设备身份（DUOCAI_APNS）后长度会变，故不强制。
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
/// 打本次 8003 引导节点池里的 gid==67 节点（与 9648 WS 同节点），
/// **不借鲍鱼会员任何环节**。
pub fn guest_login(timeout: Duration) -> Result<DuocaiIdentity, KiwiError> {
    let body = build_body(DEVICE_UUID);
    let raw = login_exchange("/login/quick", &body, timeout)?;
    let jwt = scan_jwt(&raw).ok_or_else(|| {
        KiwiError::msg(format!(
            "多彩登录未拿到 JWT（响应头 {}）",
            String::from_utf8_lossy(&raw[..raw.len().min(80)])
        ))
    })?;
    Ok(finish_identity(jwt))
}

/// 通用登录类探针：任意 path + 任意 f1/f2/f3 文本字段。
///
/// 返回 `(响应 body 明文, 响应中的 JWT)`；用于手机号+验证码登录这类 App 流程实测。
pub fn login_probe(
    path: &str,
    f1: &str,
    f2: &str,
    f3: &str,
    timeout: Duration,
) -> Result<(Vec<u8>, Option<String>), KiwiError> {
    let body = build_body_with(DEVICE_UUID, f1, f2, f3, "");
    let plain = login_exchange(path, &body, timeout)?;
    let jwt = scan_jwt(&plain);
    Ok((plain, jwt))
}

/// 9176 业务入口：需要账号 JWT + Rabbit body 的接口（发码/登录）。
const BIZ_HOST: &str = "1.14.92.185";
const BIZ_PORT: u16 = 9176;

/// 发短信验证码（App 同款：`POST /login/sms_vcode_create`，账号 JWT + Rabbit body）。
///
/// 实测结构（2026-12-11 抓包解密）：f1 手机号带 `+86`、f2 dialCode `+86`、f3 channelId `tui1`、
/// f4 appVersion `20261102001`、f5 apnsCode、f6 validate 空、f7 captchaId 空（无滑块）。
pub fn sms_vcode_send(
    mobile: &str,
    jwt: &str,
    apns: &str,
    timeout: Duration,
) -> Result<Vec<u8>, KiwiError> {
    use super::pb::pb_bytes;
    let m = if mobile.starts_with('+') {
        mobile.to_string()
    } else {
        format!("+86{mobile}")
    };
    let mut plain = Vec::new();
    plain.extend_from_slice(&pb_bytes(1, m.as_bytes()));
    plain.extend_from_slice(&pb_bytes(2, b"+86"));
    plain.extend_from_slice(&pb_bytes(3, b"tui1"));
    plain.extend_from_slice(&pb_bytes(4, b"20261102001"));
    plain.extend_from_slice(&pb_bytes(5, apns.as_bytes()));
    plain.extend_from_slice(&pb_bytes(6, b""));
    plain.extend_from_slice(&pb_bytes(7, b""));

    biz_post("/login/sms_vcode_create", &plain, jwt, timeout)
}

/// `/login/mobile` 的固定 f16（不是 clientToken，实测抓包常量）。
pub const LOGIN_MOBILE_TOKEN: &str = "0a55d3307a76689def23d3e041da2eff";
/// 当前马甲包名（实测 `dc3` 抓包 f5）。
pub const CLIENT_PACKAGE: &str = "com.zpbyp.ndeeh";

/// 手机验证码登录（字段布局见主文档 §43.11，`dc3_login_mobile_20261211.pcap` 实测）。
///
/// 关键点：验证码在 **f14**（不是 f2），`f16` 是固定 32 位 token，`f5` 用当前马甲包名。
pub fn login_mobile(
    mobile: &str,
    code: &str,
    jwt: &str,
    apns: &str,
    timeout: Duration,
) -> Result<Vec<u8>, KiwiError> {
    use super::pb::{pb_bytes, pb_int, pb_string};
    let m = if mobile.starts_with('+') {
        mobile.to_string()
    } else {
        format!("+86{mobile}")
    };
    let mut plain = Vec::new();
    plain.extend_from_slice(&pb_bytes(1, b""));
    plain.extend_from_slice(&pb_bytes(2, b""));
    plain.extend_from_slice(&pb_bytes(3, b""));
    plain.extend_from_slice(&pb_bytes(4, apns.as_bytes()));
    plain.extend_from_slice(&pb_string(
        5,
        &super::env_param("DUOCAI_PACKAGE", CLIENT_PACKAGE),
    ));
    plain.extend_from_slice(&pb_string(
        6,
        &super::env_param("DUOCAI_APP_VERSION_SHORT", "8.6.7"),
    ));
    plain.extend_from_slice(&pb_string(
        7,
        &super::env_param("DUOCAI_LOGIN_VER", "20261102001"),
    ));
    plain.extend_from_slice(&pb_string(8, "android"));
    plain.extend_from_slice(&pb_string(9, "tui1"));
    plain.extend_from_slice(&pb_bytes(10, b""));
    plain.extend_from_slice(&pb_string(11, "google_sdk_gphone64_arm64"));
    plain.extend_from_slice(&pb_string(12, &m));
    plain.extend_from_slice(&pb_int(13, 0));
    plain.extend_from_slice(&pb_string(14, code));
    plain.extend_from_slice(&pb_string(15, "多彩"));
    plain.extend_from_slice(&pb_string(16, LOGIN_MOBILE_TOKEN));
    plain.extend_from_slice(&pb_string(
        17,
        "sdk_gphone64_arm64-userdebug 14 UE1A.230829.050 12077443 dev-keys_14_34",
    ));
    biz_post("/login/mobile", &plain, jwt, timeout)
}

/// 9176 业务 POST：body 用 `Rabbit(md5(FIXED+hour+jwt), iv8)` 加密，头带 `authorization`
/// + `cipher` + `checksum=md5(明文body)`，响应再用同一 key/iv 在 `len(body)+2` 偏移解。
pub fn biz_post(
    path: &str,
    plain: &[u8],
    jwt: &str,
    timeout: Duration,
) -> Result<Vec<u8>, KiwiError> {
    let session = bootstrap_session(timeout)?;
    let mut route = build_route_now(ROUTE_ID_KIWI_GO, 0x12);
    route[32..40].copy_from_slice(&session);
    let key = route[18];

    let iv = rand_bytes(8);
    let rkey = rabbit_key(jwt);
    let mut rb = Rabbit::new(&rkey, &iv);
    let body_enc = xor_multi(plain, &rb.key_stream(plain.len()));
    let header = build_biz_header(path, jwt, body_enc.len(), &iv, &md5_hex(plain));
    let raw = wire_send(BIZ_HOST, BIZ_PORT, &route, key, &header, &body_enc, timeout)?;
    Ok(decrypt_body_keyed(&raw, &rkey, &iv, body_enc.len() + 2))
}

/// 拼 9176 的 HTTP 头（`checksum` = 明文 body 的 md5，服务端会校验）。
fn build_biz_header(path: &str, jwt: &str, body_len: usize, iv: &[u8], checksum: &str) -> String {
    let enc = encrypt_path(path);
    format!(
        "POST /go/{enc}?z=1&nobase64=1 HTTP/1.1\r\n\
         user-agent: Dart/3.13 (dart:io)\r\n\
         accept: application/proto\r\n\
         accept-encoding: gzip\r\n\
         content-length: {body_len}\r\n\
         authorization: Bearer {jwt}\r\n\
         host: 127.0.0.1:34161\r\n\
         checksum: {checksum}\r\n\
         content-type: application/proto\r\n\
         cipher: {}\r\n\r\n",
        base64_encode(iv)
    )
}

fn md5_hex(b: &[u8]) -> String {
    use md5::{Digest, Md5};
    let mut h = Md5::new();
    h.update(b);
    hex_encode(h.finalize().as_slice())
}

/// 发一包 HTTP-over-KCP，返回响应明文流（未解 body）。
///
/// **帧结构以 2026-12-11 `dc2.pcap` 52824 实测为准**：HTTP 头与 body 装在**同一个**
/// `5703` 数据帧里（抓包 sn=3 声明 `5703 0317`=791B，sn=4 就是 681B 头 + 110B body）。
/// 早前实现把「头」「body」拆成两帧，服务端只回 ACK 不回业务响应。
fn wire_send(
    host: &str,
    port: u16,
    route: &[u8],
    key: u8,
    header: &str,
    body_enc: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, KiwiError> {
    let mut full = header.as_bytes().to_vec();
    full.extend_from_slice(body_enc);
    let full_x = xor_byte(&full, key);

    let conv = u32::from_le_bytes(rand_bytes(4).try_into().unwrap_or([0, 0, 0, 0]));
    let ts = (crate_now_ms() & 0xffff_ffff) as u32;
    let mut data_len = vec![0x57, 0x03];
    data_len.extend_from_slice(&(full_x.len() as u16).to_be_bytes());

    let mut kcp = Vec::new();
    kcp.extend_from_slice(&segment(conv, 0, &[0x57, 0x01, 0x00, 0x00], ts));
    kcp.extend_from_slice(&segment(conv, 1, &[0x57, 0x03, 0x00, 0x38], ts));
    kcp.extend_from_slice(&segment(conv, 2, route, ts));
    kcp.extend_from_slice(&segment(conv, 3, &data_len, ts));
    kcp.extend_from_slice(&segment(conv, 4, &full_x, ts));
    let mut packet = crc32_ieee(&kcp).to_le_bytes().to_vec();
    packet.extend_from_slice(&kcp);

    let salt = rand_bytes(16);
    let enc = aes_cfb_encrypt(&packet, &salt)?;
    let mut wire = salt.clone();
    wire.extend_from_slice(&enc);

    let sock = UdpSocket::bind("0.0.0.0:0")?;
    sock.connect((host, port))?;
    sock.set_read_timeout(Some(Duration::from_millis(1000)))?;
    sock.send(&wire)?;

    let mut resp: std::collections::BTreeMap<u32, Vec<u8>> = std::collections::BTreeMap::new();
    let deadline = vigilrec_config::clock::mono() + timeout;
    let mut buf = vec![0u8; 65535];
    while vigilrec_config::clock::mono() < deadline {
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
            if c != conv || payload.len() < 4 || payload[0] != 0x57 || payload[1] != 0x03 {
                continue;
            }
            let ln = u16::from_be_bytes([payload[2], payload[3]]) as usize;
            if 4 + ln <= payload.len() {
                resp.insert(sn, xor_byte(&payload[4..4 + ln], key));
            }
        }
        if http_complete(&concat_resp(&resp)) {
            break;
        }
    }
    Ok(concat_resp(&resp))
}

/// 用指定 Rabbit key/iv 解响应 body（`iv` 为空表示无 Rabbit，直接截 HTTP 头）。
fn decrypt_body_keyed(raw: &[u8], key: &[u8; 16], iv: &[u8], skip: usize) -> Vec<u8> {
    let Some(h) = find_sub(raw, b"HTTP/1.1 ") else {
        return Vec::new();
    };
    let Some(head_end) = find_sub(&raw[h..], b"\r\n\r\n").map(|x| h + x + 4) else {
        return Vec::new();
    };
    let body = &raw[head_end..];
    if body.is_empty() {
        return Vec::new();
    }
    if iv.is_empty() {
        return body.to_vec();
    }
    let mut rb = Rabbit::new(key, iv);
    let ks = rb.key_stream(skip + body.len());
    let mut plain: Vec<u8> = body
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ ks[skip + i])
        .collect();
    if plain.len() >= 2 && plain[0] == 0x1f && plain[1] == 0x8b {
        if let Some(p) = gunzip(&plain) {
            plain = p;
        }
    }
    plain
}
/// 2026-12-18 v38：旧网关 `162.14.199.148:9875` 已超时不可达（已删）。
/// 新方案：登录网关 = 本次 8003 bootstrap 节点池里 **gid==67** 的节点（与 9648 WS 同节点）。
/// 候选 = 节点池 gid==67 的全部 node（`pool_cached` 失败则空 → 上层报「登录无可用候选」）。
fn login_host_candidates(timeout: Duration) -> Vec<(String, u16)> {
    let mut out: Vec<(String, u16)> = Vec::new();
    if let Ok(pool) = super::bootstrap::pool_cached(timeout) {
        for (ip, port) in pool.nodes_for_gid(67) {
            if !out.contains(&(ip.clone(), port)) {
                out.push((ip, port));
            }
        }
    }
    out
}

fn login_exchange(path: &str, body: &[u8], timeout: Duration) -> Result<Vec<u8>, KiwiError> {
    let session = bootstrap_session(timeout)?;

    // route 凭空生成（route_id=0x1a8=kiwi_go），填本次 session。
    let mut route = build_route_now(ROUTE_ID_KIWI_GO, 0x12);
    route[32..40].copy_from_slice(&session);
    let key = route[18];

    // body Rabbit 加密（key=md5(FIXED_KEY_STR+hour)）
    let iv = rand_bytes(8);
    let mut rb = Rabbit::new(&rabbit_key(""), &iv);
    let ks = rb.key_stream(body.len());
    let body_enc = xor_multi(body, &ks);

    // HTTP 头（PATH 用 encrypt_path("login/quick")）
    let path = encrypt_path(path.trim_start_matches('/'));
    let header = format!(
        "POST /go/{path}?z=1&nobase64=1 HTTP/1.1\r\n\
         user-agent: Dart/3.13 (dart:io)\r\n\
         accept: application/proto\r\n\
         accept-encoding: gzip\r\n\
         content-length: {}\r\n\
         host: 127.0.0.1:38347\r\n\
         checksum: {CHECKSUM}\r\n\
         content-type: application/proto\r\n\
         cipher: {}\r\n\r\n",
        body.len(),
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

    // 候选逐个试（2026-12-18 v38）：节点池 gid==67 的全部 node（旧 9875 网关已删）。
    let candidates = login_host_candidates(timeout);
    let mut resp: std::collections::BTreeMap<u32, Vec<u8>> = std::collections::BTreeMap::new();
    let mut last_err: Option<String> = None;
    for (host, port) in candidates {
        let sock = UdpSocket::bind("0.0.0.0:0")?;
        if let Err(e) = sock.connect((host.as_str(), port)) {
            last_err = Some(format!("{host}:{port} connect: {e}"));
            continue;
        }
        sock.set_read_timeout(Some(Duration::from_millis(1000)))?;
        if let Err(e) = sock.send(&wire) {
            last_err = Some(format!("{host}:{port} send: {e}"));
            continue;
        }
        resp.clear();
        // 每个候选只给一小段超时（超时/3，至少 800ms；总预算仍由 deadline 控）
        let try_timeout = (timeout / 3).max(Duration::from_millis(800)).min(timeout);
        let deadline = vigilrec_config::clock::mono() + try_timeout;
        let mut buf = vec![0u8; 65535];
        while vigilrec_config::clock::mono() < deadline {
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
            // HTTP 报文收全就提前结束（验证码接口没有 JWT，不能靠 JWT 判定）
            if http_complete(&concat_resp(&resp)) {
                break;
            }
        }
        if !resp.is_empty() {
            tracing::debug!(host = %host, port, "多彩登录候选命中");
            break;
        }
        last_err = Some(format!("{host}:{port} 无响应"));
    }
    if resp.is_empty() && last_err.is_some() {
        return Err(KiwiError::msg(format!(
            "登录无可用候选: {}",
            last_err.unwrap_or_default()
        )));
    }

    let raw = concat_resp(&resp);
    if std::env::var("DUOCAI_LOGIN_DEBUG").is_ok() {
        eprintln!(
            "[debug] 收包 {} 段 / {} 字节：{}",
            resp.len(),
            raw.len(),
            String::from_utf8_lossy(&raw[..raw.len().min(160)])
        );
    }
    Ok(decrypt_response_body(&raw, &iv, body.len() + 8))
}

fn concat_resp(resp: &std::collections::BTreeMap<u32, Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    for v in resp.values() {
        out.extend_from_slice(v);
    }
    out
}

/// HTTP 报文是否收全（有 Content-Length 且长度够）。
fn http_complete(raw: &[u8]) -> bool {
    let Some(h) = find_sub(raw, b"HTTP/1.1 ") else {
        return false;
    };
    let Some(he) = find_sub(&raw[h..], b"\r\n\r\n").map(|x| h + x + 4) else {
        return false;
    };
    let head = String::from_utf8_lossy(&raw[h..he]);
    let mut cl = 0usize;
    for line in head.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                cl = v.trim().parse().unwrap_or(0);
            }
        }
    }
    raw.len() >= he + cl
}

/// 取出 HTTP body 段并做 Rabbit 解密（skip = 请求 body 长度 + 8B 会话盐），gzip 兜底。
///
/// 响应 Rabbit 与请求同一 key（`rabbit_key("")`）同一 iv；服务端 keystream 在请求
/// body 消费完之后继续，响应段首还带 8B 会话盐。
fn decrypt_response_body(raw: &[u8], iv: &[u8], skip: usize) -> Vec<u8> {
    let Some(h) = find_sub(raw, b"HTTP/1.1 ") else {
        return Vec::new();
    };
    let Some(head_end) = find_sub(&raw[h..], b"\r\n\r\n").map(|x| h + x + 4) else {
        return Vec::new();
    };
    let body = &raw[head_end..];
    if body.is_empty() {
        return Vec::new();
    }
    let mut rb = Rabbit::new(&rabbit_key(""), iv);
    let ks = rb.key_stream(skip + body.len());
    let mut plain: Vec<u8> = body
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ ks[skip + i])
        .collect();
    // gzip 兜底
    if plain.len() >= 2 && plain[0] == 0x1f && plain[1] == 0x8b {
        if let Some(p) = gunzip(&plain) {
            plain = p;
        }
    }
    plain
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

/// 取登录类请求 body（供调试工具直接打 9648 WS 用）。
pub fn login_body(f1: &str, f2: &str, f3: &str) -> Vec<u8> {
    build_body_with(DEVICE_UUID, f1, f2, f3, "")
}

/// 用一条已拿到的 JWT 构造身份（供命令行登录工具落盘）。
pub fn identity_from_jwt(jwt: &str) -> DuocaiIdentity {
    finish_identity(jwt.to_string())
}

fn finish_identity(jwt: String) -> DuocaiIdentity {
    let parsed = uid_from_jwt(&jwt);
    let user_id = if parsed.is_empty() {
        DUOCAI_DEFAULT_UID.to_string()
    } else {
        parsed
    };
    DuocaiIdentity {
        jwt,
        apns: super::env_param("DUOCAI_APNS", APNS_CONST),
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
