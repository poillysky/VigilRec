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
/// 一组实测合法的设备指纹：`deviceUUID` 与 `apns` **必须成对使用**（`apns = f(uuid)`，
/// 服务端按设备对绑定用户：同一对 → 固定 uid，修改 uuid 会得到由此对派生的新 uid）。
#[derive(Debug, Clone, Copy)]
pub struct DuocaiDevice {
    pub uuid: &'static str,
    pub apns: &'static str,
}

/// 设备池：3 组真机抓包实测的 `(deviceUUID, apns)` 对。
///
/// - 0 号：游客 uid 1309526769（旧常量 DEVICE_UUID/APNS_CONST）
/// - 1 号：账号 uid 379656301 所用设备
/// - 2 号：游客 uid 1797964100
pub const DEVICE_POOL: [DuocaiDevice; 3] = [
    DuocaiDevice {
        uuid: "dcd5e94b-6584-35b6-8eb9-8c1c31de1e77",
        apns: "Xh1SHmBE8wbSwk+1VbDJk6upMv5C0W1CzL7+AsBYcQJ12/lrl72aEMPiT6R3ZL3/",
    },
    DuocaiDevice {
        uuid: "32a1ceca-a507-3b79-89d0-189efd0cc71d",
        apns: "Uwm9/0Sr53LGVh8CG4QGW1jNm7m1yb9N8owwOzd8O3FDPrHa1h4BEKn0wK6+JVHn",
    },
    DuocaiDevice {
        uuid: "eba6cb8a-03b3-4166-b7d4-0f7e13ad7b18",
        apns: "eq8W2/oyqhpXeunRvDeAsbp+WKPGpYQTIzlGjyqmbfWGjTqN4pktMtF1cYK0tKpR",
    },
];

/// 0 号设备 deviceUUID（兼容旧常量）。
pub const DEVICE_UUID: &str = DEVICE_POOL[0].uuid;
/// 0 号设备 apns（兼容旧常量）。
pub const APNS_CONST: &str = DEVICE_POOL[0].apns;

/// apns 算法固定密钥（32 字节 ASCII，对应 AES-256）。
///
/// 2026-12-30 动态逆出：`apns = base64(AES-256-CBC/PKCS7(key, iv, deviceUUID))`。
const APNS_KEY_ASCII: &[u8; 32] = b"064392d90fde936b13a5a100c471bdf0";
/// apns 算法固定 IV（16 字节原始二进制）。
const APNS_IV: [u8; 16] = [
    0x47, 0x5d, 0xd5, 0xa0, 0xdb, 0x3b, 0xf7, 0x82, 0x02, 0x1b, 0x12, 0xe5, 0xa2, 0xc6, 0x4a, 0xbf,
];

/// 由任意 deviceUUID 计算合法 apns（48B 原始字节的 base64，64 字符）。
///
/// 对齐 App（libapp.so：`0xc171f0` 外层 → `0xc1722c` 生成 → AES/CBC/PKCS7）：
/// - key = ASCII 字节串 `064392d90fde936b13a5a100c471bdf0`（32B，AES-256）
/// - iv  = `475dd5a0db3bf782021b12e5a2c64abf`（16B）
/// - 明文 = 带横线的 deviceUUID 字符串（36B）
/// - PKCS7 填充到 48B → base64 标准编码
///
/// 已用 3 组实测设备对逐字节验证一致；不再依赖硬编码设备对。
pub fn apns_for(uuid: &str) -> Result<String, KiwiError> {
    use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
    type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
    let id = uuid.trim();
    if id.is_empty() {
        return Err(KiwiError::msg("apns 生成：deviceUUID 为空"));
    }
    let mut buf = vec![0u8; id.len() + 16];
    let enc = Aes256CbcEnc::new_from_slices(APNS_KEY_ASCII, &APNS_IV)
        .map_err(|e| KiwiError::msg(format!("apns AES 初始化失败: {e}")))?;
    let n = enc
        .encrypt_padded_b2b_mut::<Pkcs7>(id.as_bytes(), &mut buf)
        .map_err(|e| KiwiError::msg(format!("apns AES 加密失败: {e}")))?
        .len();
    Ok(base64_encode(&buf[..n]))
}

/// 由任意 deviceUUID 构造一对 `(deviceUUID, apns)` 设备对（动态生成，无需硬编码）。
pub fn device_with_uuid(uuid: &str) -> Result<(String, String), KiwiError> {
    let id = uuid.trim().to_string();
    let apns = apns_for(&id)?;
    Ok((id, apns))
}

/// 设备池中按序号取设备（越界返回 None）。
pub fn device_at(index: usize) -> Option<DuocaiDevice> {
    DEVICE_POOL.get(index).copied()
}

/// 按 apns 反查设备池中的设备对（用于重登时保持与原身份同一设备）。
pub fn device_by_apns(apns: &str) -> Option<DuocaiDevice> {
    DEVICE_POOL.iter().copied().find(|d| d.apns == apns)
}

/// 按 deviceUUID 反查设备池中的设备对。
pub fn device_by_uuid(uuid: &str) -> Option<DuocaiDevice> {
    DEVICE_POOL.iter().copied().find(|d| d.uuid == uuid)
}

/// 当前选中的设备：环境变量 `DUOCAI_DEVICE_INDEX`（0..3）优先，未设/非法回落 0 号。
pub fn selected_device() -> DuocaiDevice {
    std::env::var("DUOCAI_DEVICE_INDEX")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .and_then(device_at)
        .unwrap_or(DEVICE_POOL[0])
}

/// `DUOCAI_DEVICE_UUID` 显式指定的设备 UUID（未设/空白返回 `None`）。
pub fn env_device_uuid() -> Option<String> {
    let v = std::env::var("DUOCAI_DEVICE_UUID").ok()?;
    let t = v.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// 当前首选 deviceUUID：`DUOCAI_DEVICE_UUID` 环境变量优先（任意合法 UUID，apns 现算），
/// 否则退回设备池当前选中设备（`DUOCAI_DEVICE_INDEX`，默认 0 号）。
pub fn preferred_uuid() -> String {
    if let Some(uuid) = env_device_uuid() {
        return uuid;
    }
    selected_device().uuid.to_string()
}

// 多彩登录的 route 已改为 `route::build_route_now` 动态生成（§34.6），
// 不再依赖抓包模板。

/// 一次登录拿到的身份（可直接喂给 `Signer` 签 Agora token）。
#[derive(Debug, Clone)]
pub struct DuocaiIdentity {
    /// 自签 JWT。
    pub jwt: String,
    /// 设备 apns 指纹（由 `apns_for(device_uuid)` 计算）。
    pub apns: String,
    /// 服务端分配的 uid（优先从响应 data.f4.f2 解；解析不到才兜底常量）。
    pub user_id: String,
    /// 上一轮登录响应 data.f2 的业务 token（账号登录 `/login/mobile` 的 f16 回传用）。
    pub biz_token: String,
    /// 身份类型：`guest`（游客） / `member`（账号验证码登录）。
    pub kind: String,
    /// 登录所用 deviceUUID（重登/账号登录保持同一设备；旧持久文件可能为空）。
    pub device_uuid: String,
    /// 账号手机号（11 位国内号码；游客身份为空，旧持久文件可能为空）。
    pub mobile: String,
}

/// 规范化手机号：只留数字并去掉 `+86`/`86`/`0086` 国家码前缀。
pub fn normalize_mobile(mobile: &str) -> String {
    let d: String = mobile.chars().filter(|c| c.is_ascii_digit()).collect();
    if d.len() == 13 && d.starts_with("86") {
        d[2..].to_string()
    } else if d.len() == 15 && d.starts_with("0086") {
        d[4..].to_string()
    } else {
        d
    }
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
#[cfg(test)]
fn build_body(dev: DuocaiDevice) -> Vec<u8> {
    build_body_with(dev.uuid, dev.apns, "", "", "", "")
}

/// 登录 body 的 protobuf 前三个字符串字段（f1/f2/f3）与 f11 可填。
///
/// 游客登录三者全空（定长 280B）；设备指纹 f4(apns)/f16(客户端 token) 必须取自
/// 同一组 `(deviceUUID, apns)`，**不允许混搭**。
fn build_body_with(
    dev_uuid: &str,
    dev_apns: &str,
    f1: &str,
    f2: &str,
    f3: &str,
    f11: &str,
) -> Vec<u8> {
    use super::pb::{pb_bytes, pb_int, pb_string};
    let mut b = Vec::new();
    b.extend_from_slice(&pb_bytes(1, f1.as_bytes()));
    b.extend_from_slice(&pb_bytes(2, f2.as_bytes()));
    b.extend_from_slice(&pb_bytes(3, f3.as_bytes()));
    b.extend_from_slice(&pb_string(4, dev_apns));
    b.extend_from_slice(&pb_string(5, &super::env_param("DUOCAI_PACKAGE", PACKAGE)));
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
    // f13 必须与 App 当前系统版本一致（2026-12-30 真机抓包 Android 15 串）。
    b.extend_from_slice(&pb_string(13, OS_VER));
    b.extend_from_slice(&pb_int(14, 0));
    b.extend_from_slice(&pb_string(15, "多彩"));
    b.extend_from_slice(&pb_string(16, &generate_client_token(dev_uuid)));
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

/// 登录类接口（`/login/quick`、`/login/mobile`）响应明文 Reply 的解析结果。
///
/// 结构（2026-12-30 实测）：`Reply{2: data}`，`data{f2: 32B 业务 token,
/// f3: 330B JWT, f4: 用户资料}`；用户资料 `f1`=2×uid、`f2`=uid 十进制串、
/// `f3`=手机号、`f5`=deviceUUID、`f7`=昵称。账号与游客同构。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DuocaiLoginReply {
    /// `Reply.f1` 业务错误码（成功为空）。
    pub error: Option<u64>,
    /// `data.f2` 业务 token（下一次 `/login/mobile` 的 f16 回传）。
    pub biz_token: String,
    /// `data.f3` 登录态 JWT。
    pub jwt: String,
    /// `data.f4.f2` 用户 uid（十进制串）。
    pub user_id: String,
    /// `data.f4.f1` = 2×uid。
    pub user_id_num: Option<u64>,
    /// `data.f4.f3` 手机号（账号登录才有）。
    pub mobile: String,
    /// `data.f4.f5` deviceUUID。
    pub device_uuid: String,
    /// `data.f4.f7` 昵称。
    pub nickname: String,
}

fn pb_str(map: &std::collections::HashMap<i32, super::pb::PbValue>, field: i32) -> String {
    match map.get(&field) {
        Some(super::pb::PbValue::Bytes(b)) => String::from_utf8_lossy(b).trim().to_string(),
        _ => String::new(),
    }
}

/// 解析登录响应明文 Reply；非合法结构返回 None。
pub fn parse_login_reply(raw: &[u8]) -> Option<DuocaiLoginReply> {
    use super::pb::{parse_proto, PbValue};
    let outer = parse_proto(raw);
    let mut out = DuocaiLoginReply {
        error: outer.get(&1).and_then(PbValue::as_u64),
        ..Default::default()
    };
    if let Some(PbValue::Bytes(data)) = outer.get(&2) {
        let d = parse_proto(data);
        out.biz_token = pb_str(&d, 2);
        out.jwt = pb_str(&d, 3);
        if let Some(PbValue::Bytes(user)) = d.get(&4) {
            let u = parse_proto(user);
            out.user_id = pb_str(&u, 2);
            out.user_id_num = u.get(&1).and_then(PbValue::as_u64);
            out.mobile = pb_str(&u, 3);
            out.device_uuid = pb_str(&u, 5);
            out.nickname = pb_str(&u, 7);
        }
    }
    // 既没有 error(1) 也没有 data(2)：不是 Reply。
    if out.error.is_none() && !outer.contains_key(&2) {
        return None;
    }
    Some(out)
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

/// 凭空游客登录，返回自签身份（jwt/apns/user_id/biz_token，kind=guest）。
///
/// 打本次 8003 引导节点池里的 gid==67 节点（与 9648 WS 同节点），
/// **不借鲍鱼会员任何环节**。设备取 [`preferred_uuid`]：
/// `DUOCAI_DEVICE_UUID` 有值则按该 UUID 现算 apns；否则取设备池（`DUOCAI_DEVICE_INDEX`，默认 0 号）。
pub fn guest_login(timeout: Duration) -> Result<DuocaiIdentity, KiwiError> {
    if let Some(uuid) = env_device_uuid() {
        return guest_login_with_uuid(&uuid, timeout);
    }
    guest_login_for(selected_device(), timeout)
}

/// 用设备池中指定设备对做游客登录。
pub fn guest_login_for(dev: DuocaiDevice, timeout: Duration) -> Result<DuocaiIdentity, KiwiError> {
    guest_login_pair(dev.uuid, dev.apns, timeout)
}

/// 用任意 deviceUUID 做游客登录：本地按 `apns_for(uuid)` 现算合法 apns，无需硬编码设备对。
///
/// 同一 uuid 服务端绑定固定 uid；随机 uuid 会生成新设备对并得到新 uid（可用于多实例互不冲突）。
pub fn guest_login_with_uuid(uuid: &str, timeout: Duration) -> Result<DuocaiIdentity, KiwiError> {
    let id = uuid.trim();
    let apns = apns_for(id)?;
    guest_login_pair(id, &apns, timeout)
}

fn guest_login_pair(
    uuid: &str,
    apns: &str,
    timeout: Duration,
) -> Result<DuocaiIdentity, KiwiError> {
    let body = build_body_with(uuid, apns, "", "", "", "");
    let raw = login_exchange("/login/quick", &body, timeout)?;
    let reply = parse_login_reply(&raw);
    let jwt = reply
        .as_ref()
        .map(|r| r.jwt.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| scan_jwt(&raw))
        .ok_or_else(|| {
            KiwiError::msg(format!(
                "多彩登录未拿到 JWT（响应头 {}）",
                String::from_utf8_lossy(&raw[..raw.len().min(80)])
            ))
        })?;
    let uid_hint = reply
        .as_ref()
        .map(|r| r.user_id.clone())
        .unwrap_or_default();
    let mobile = reply
        .as_ref()
        .map(|r| normalize_mobile(&r.mobile))
        .unwrap_or_default();
    let biz_token = reply.map(|r| r.biz_token).unwrap_or_default();
    Ok(finish_identity(
        jwt, uid_hint, uuid, apns, biz_token, "guest", mobile,
    ))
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
    let dev = selected_device();
    let body = build_body_with(dev.uuid, dev.apns, f1, f2, f3, "");
    let plain = login_exchange(path, &body, timeout)?;
    let jwt = scan_jwt(&plain);
    Ok((plain, jwt))
}

/// 9176 业务入口：需要账号 JWT + Rabbit body 的接口（发码/登录）。
const BIZ_HOST: &str = "1.14.92.185";
const BIZ_PORT: u16 = 9176;

/// `/login/mobile` 的系统版本串（f17，实测 2026-12-30 抓包）。
const OS_VER: &str = "sdk_gphone64_arm64-userdebug 15 AE3A.240806.043 12960925 dev-keys_15_35";

/// 发短信验证码（App 同款：`POST /login/sms_vcode_create`，账号 JWT + Rabbit body）。
///
/// 实测结构（2026-12-30 抓包解密）：f1 手机号带 `+86`、f2 dialCode `+86`、f3 channelId `tui1`、
/// f4 loginVer `20261102001`、f5 apnsCode、f6 validate 空、f7 captchaId 空（无滑块）。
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
    plain.extend_from_slice(&pb_bytes(
        4,
        super::env_param("DUOCAI_LOGIN_VER", "20261102001").as_bytes(),
    ));
    plain.extend_from_slice(&pb_bytes(5, apns.as_bytes()));
    plain.extend_from_slice(&pb_bytes(6, b""));
    plain.extend_from_slice(&pb_bytes(7, b""));

    biz_post("/login/sms_vcode_create", &plain, jwt, timeout)
}

/// 手机验证码登录（字段布局与 2026-12-30 `py_account_login.py login` 逐字段对齐）。
///
/// 关键点：验证码在 **f14**（不是 f2），`f16` 是**上一轮登录响应的业务 token**
/// （`DuocaiIdentity.biz_token`），`f5` 与游客同包名、`f17` 为系统版本串。
pub fn login_mobile(
    mobile: &str,
    code: &str,
    jwt: &str,
    apns: &str,
    biz_token: &str,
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
    plain.extend_from_slice(&pb_string(5, &super::env_param("DUOCAI_PACKAGE", PACKAGE)));
    plain.extend_from_slice(&pb_string(
        6,
        &super::env_param("DUOCAI_APP_VERSION", "8.6.7"),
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
    plain.extend_from_slice(&pb_string(16, biz_token));
    plain.extend_from_slice(&pb_string(17, OS_VER));
    biz_post("/login/mobile", &plain, jwt, timeout)
}

/// 账号验证码登录全链路：`/login/mobile` → 解析 `Reply.data` → 账号身份（kind=member）。
///
/// `jwt`/`apns`/`biz_token` 取同一设备对当前的游客或账号身份（设备对必须与发码时一致，
/// 账号 JWT 与登录设备的 apns 绑定）。成功后返回的 `jwt` 为账号登录态（330B JWE）。
pub fn account_login(
    mobile: &str,
    code: &str,
    jwt: &str,
    apns: &str,
    biz_token: &str,
    timeout: Duration,
) -> Result<(DuocaiIdentity, DuocaiLoginReply), KiwiError> {
    let raw = login_mobile(mobile, code, jwt, apns, biz_token, timeout)?;
    let reply = parse_login_reply(&raw)
        .ok_or_else(|| KiwiError::msg(format!("多彩账号登录响应无法解析（{}B）", raw.len())))?;
    if reply.jwt.is_empty() {
        return Err(KiwiError::msg(format!(
            "多彩账号登录失败 error={:?} biz_token_len={}",
            reply.error,
            reply.biz_token.len()
        )));
    }
    let device_uuid = device_by_apns(apns)
        .map(|d| d.uuid.to_string())
        .unwrap_or_default();
    let id = DuocaiIdentity {
        jwt: reply.jwt.clone(),
        apns: apns.to_string(),
        user_id: reply.user_id.clone(),
        biz_token: reply.biz_token.clone(),
        kind: "member".into(),
        device_uuid,
        mobile: normalize_mobile(&reply.mobile),
    };
    Ok((id, reply))
}

/// 9176 业务 POST：body 用 `Rabbit(md5(FIXED+hour+jwt), iv8)` 加密，头带 `authorization`
/// + `cipher` + `checksum=md5(明文body)`；响应再用同一 key/iv 解密。
///
/// 响应 Rabbit 消费偏移实测为 **`ceil(请求明文长度/16)×16`**（110→112、296→304、
/// 305→320），不是固定 `len+2`；这里按该基准扫描（+64 兜底，再扫 0..64）并逐个校验
/// Reply protobuf，命中即返回。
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
    Ok(decode_biz_reply(&raw, &rkey, &iv, plain.len()))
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

/// 解密 9176 响应 body：按 `ceil(请求明文长度/16)×16` 起扫（+64 兜底，再扫 0..64），
/// 逐个校验 Reply protobuf；命中即返回明文（gzip 自动解压）。全部不命中返回空。
fn decode_biz_reply(raw: &[u8], key: &[u8; 16], iv: &[u8], plain_len: usize) -> Vec<u8> {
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
    let base_skip = plain_len.div_ceil(16) * 16;
    let candidates = (base_skip..base_skip + 64).chain(0..64);
    for skip in candidates {
        let mut rb = Rabbit::new(key, iv);
        let ks = rb.key_stream(skip + body.len());
        let mut plain: Vec<u8> = body
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ ks[skip + i])
            .collect();
        if plain.len() >= 2 && plain[0] == 0x1f && plain[1] == 0x8b {
            match gunzip(&plain) {
                Some(p) => plain = p,
                None => continue,
            }
        }
        if valid_reply(&plain) {
            return plain;
        }
    }
    Vec::new()
}

/// 严格校验一段字节是否是合法 Reply protobuf（`f1` error 或 `f2` data 开头）。
fn valid_reply(buf: &[u8]) -> bool {
    if buf.is_empty() {
        return false;
    }
    let mut i = 0usize;
    let mut first_field = 0i32;
    let mut count = 0usize;
    while i < buf.len() {
        let Some((key, n)) = read_varint(&buf[i..]) else {
            return false;
        };
        i += n;
        let field = (key >> 3) as i32;
        let wire = key & 7;
        if !(1..=64).contains(&field) {
            return false;
        }
        match wire {
            0 => {
                let Some((_, n)) = read_varint(&buf[i..]) else {
                    return false;
                };
                i += n;
            }
            2 => {
                let Some((len, n)) = read_varint(&buf[i..]) else {
                    return false;
                };
                i += n;
                let len = len as usize;
                if len > buf.len() - i {
                    return false;
                }
                i += len;
            }
            5 => {
                if i + 4 > buf.len() {
                    return false;
                }
                i += 4;
            }
            1 => {
                if i + 8 > buf.len() {
                    return false;
                }
                i += 8;
            }
            _ => return false,
        }
        if count == 0 {
            first_field = field;
        }
        count += 1;
    }
    count > 0 && (first_field == 1 || first_field == 2)
}

/// 读 varint；失败返回 None。
fn read_varint(buf: &[u8]) -> Option<(u64, usize)> {
    let mut v = 0u64;
    let mut shift = 0u32;
    for (i, &b) in buf.iter().enumerate() {
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Some((v, i + 1));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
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

    // HTTP 头（PATH 用 encrypt_path("login/quick")）。
    // 2026-12-30 实证：`checksum` = **明文 body 的 md5**（不是固定常量；旧常量
    // 618fb… 只是旧设备请求 body 的 md5，换 uuid 后必须随 body 重新计算，否则 404）。
    let path = encrypt_path(path.trim_start_matches('/'));
    let header = format!(
        "POST /go/{path}?z=1&nobase64=1 HTTP/1.1\r\n\
         user-agent: Dart/3.13 (dart:io)\r\n\
         accept: application/proto\r\n\
         accept-encoding: gzip\r\n\
         content-length: {}\r\n\
         host: 127.0.0.1:38347\r\n\
         checksum: {}\r\n\
         content-type: application/proto\r\n\
         cipher: {}\r\n\r\n",
        body.len(),
        md5_hex(body),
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

/// 多彩游客身份对应的 Agora uid 兜底值（固定游客设备 DEVICE_UUID/APNS_CONST 登录得到的账号 uid）。
/// 正常路径已优先从 `/login/quick` 响应的 protobuf（data.field2=install_id）解析出真实 uid；
/// 只有解析不到时才用此常量。9648 `/stream/generate_agora_token` 会校验 uid 与身份匹配，
/// 随意写其他 uid 会返回 `code=305002 msg=非法操作`。
pub const DUOCAI_DEFAULT_UID: &str = "161251314";

/// 取登录类请求 body（供调试工具直接打 9648 WS 用）。
pub fn login_body(f1: &str, f2: &str, f3: &str) -> Vec<u8> {
    let dev = selected_device();
    build_body_with(dev.uuid, dev.apns, f1, f2, f3, "")
}

/// 用一条已拿到的 JWT 构造身份（供命令行登录工具落盘）。
pub fn identity_from_jwt(jwt: &str) -> DuocaiIdentity {
    finish_identity(
        jwt.to_string(),
        String::new(),
        DEVICE_UUID,
        APNS_CONST,
        String::new(),
        "guest",
        String::new(),
    )
}

/// 用登录响应解析结果构造身份（账号/游客通用）。
pub fn identity_from_reply(reply: &DuocaiLoginReply, apns: &str, kind: &str) -> DuocaiIdentity {
    let device_uuid = device_by_apns(apns)
        .map(|d| d.uuid.to_string())
        .unwrap_or_default();
    finish_identity(
        reply.jwt.clone(),
        reply.user_id.clone(),
        &device_uuid,
        apns,
        reply.biz_token.clone(),
        kind,
        normalize_mobile(&reply.mobile),
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_identity(
    jwt: String,
    uid_hint: String,
    device_uuid: &str,
    apns: &str,
    biz_token: String,
    kind: &str,
    mobile: String,
) -> DuocaiIdentity {
    let parsed = uid_from_jwt(&jwt);
    let user_id = if !uid_hint.is_empty() {
        uid_hint
    } else if !parsed.is_empty() {
        parsed
    } else {
        DUOCAI_DEFAULT_UID.to_string()
    };
    DuocaiIdentity {
        jwt,
        apns: apns.to_string(),
        user_id,
        biz_token,
        kind: kind.to_string(),
        device_uuid: device_uuid.to_string(),
        mobile,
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
    fn body_is_280_bytes_for_all_pool_devices() {
        for dev in DEVICE_POOL {
            assert_eq!(build_body(dev).len(), 280, "device {}", dev.uuid);
        }
    }

    #[test]
    fn device_pool_is_well_formed() {
        assert_eq!(DEVICE_POOL.len(), 3);
        for (i, dev) in DEVICE_POOL.iter().enumerate() {
            assert_eq!(dev.uuid.len(), 36);
            assert_eq!(dev.apns.len(), 64);
            assert_eq!(device_by_apns(dev.apns).map(|d| d.uuid), Some(dev.uuid));
            assert_eq!(device_by_uuid(dev.uuid).map(|d| d.apns), Some(dev.apns));
            assert_eq!(device_at(i).map(|d| d.apns), Some(dev.apns));
            // 动态算法必须逐字节复现实测设备对的 apns
            assert_eq!(apns_for(dev.uuid).unwrap(), dev.apns, "uuid {}", dev.uuid);
        }
        assert!(device_at(3).is_none());
        assert!(device_by_apns("nope").is_none());
    }

    #[test]
    fn apns_for_random_uuid_is_64_chars() {
        let uuid = "12345678-1234-1234-1234-1234567890ab";
        let apns = apns_for(uuid).unwrap();
        assert_eq!(apns.len(), 64);
        assert_ne!(
            apns,
            apns_for("87654321-4321-4321-4321-ba0987654321").unwrap()
        );
        assert!(apns_for("   ").is_err());
        let (u, a) = device_with_uuid(uuid).unwrap();
        assert_eq!(u, uuid);
        assert_eq!(a, apns);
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
    fn uid_from_login_response_extracts_install_id() {
        use crate::kiwi::pb::{pb_bytes, pb_string};
        let data = pb_string(2, "161251314");
        let body = pb_bytes(4, &data);
        let raw = pb_bytes(2, &body);
        assert_eq!(
            parse_login_reply(&raw)
                .map(|r| r.user_id)
                .unwrap_or_default(),
            "161251314"
        );
    }

    #[test]
    fn parse_login_reply_extracts_account_fields() {
        use crate::kiwi::pb::{pb_bytes, pb_int, pb_string};
        let mut user = Vec::new();
        user.extend_from_slice(&pb_int(1, 759_312_602));
        user.extend_from_slice(&pb_string(2, "379656301"));
        user.extend_from_slice(&pb_string(3, "8619205268671"));
        user.extend_from_slice(&pb_string(5, DEVICE_POOL[1].uuid));
        user.extend_from_slice(&pb_string(7, "爆炒果汁_nwseob"));
        let mut data = Vec::new();
        data.extend_from_slice(&pb_string(2, "d74964254e9bca3b6bd344709781d534"));
        data.extend_from_slice(&pb_string(3, "eyJhbGciOiJkaXIi.abc.def.ghi.extra"));
        data.extend_from_slice(&pb_bytes(4, &user));
        let raw = pb_bytes(2, &data);
        assert!(valid_reply(&raw));
        let r = parse_login_reply(&raw).unwrap();
        assert_eq!(r.error, None);
        assert_eq!(r.biz_token, "d74964254e9bca3b6bd344709781d534");
        assert_eq!(r.jwt, "eyJhbGciOiJkaXIi.abc.def.ghi.extra");
        assert_eq!(r.user_id, "379656301");
        assert_eq!(r.user_id_num, Some(759_312_602));
        assert_eq!(r.mobile, "8619205268671");
        assert_eq!(r.device_uuid, DEVICE_POOL[1].uuid);
        assert_eq!(r.nickname, "爆炒果汁_nwseob");
    }

    #[test]
    fn valid_reply_rejects_garbage() {
        assert!(!valid_reply(b""));
        assert!(!valid_reply(b"\xff\xff\xff"));
        assert!(!valid_reply(b"\x08\x01garbage"));
        // 合法但首字段不是 1/2（Reply 只认 error/data）
        assert!(!valid_reply(b"\x18\x01"));
    }

    #[test]
    fn finish_identity_prefers_hint_over_default() {
        let id = finish_identity(
            "eyJ.eyJ.sig".to_string(),
            "161251314".to_string(),
            DEVICE_UUID,
            APNS_CONST,
            "biz".to_string(),
            "guest",
            String::new(),
        );
        assert_eq!(id.user_id, "161251314");
        assert_eq!(id.apns, APNS_CONST);
        assert_eq!(id.device_uuid, DEVICE_UUID);
        assert_eq!(id.biz_token, "biz");
        assert_eq!(id.kind, "guest");
        let id2 = finish_identity(
            "eyJ.eyJ.sig".to_string(),
            "987654".to_string(),
            DEVICE_POOL[1].uuid,
            DEVICE_POOL[1].apns,
            String::new(),
            "member",
            "19205268671".to_string(),
        );
        assert_eq!(id2.user_id, "987654");
        assert_eq!(id2.apns, DEVICE_POOL[1].apns);
        assert_eq!(id2.device_uuid, DEVICE_POOL[1].uuid);
        assert_eq!(id2.kind, "member");
    }

    #[test]
    fn jwt_scan_finds_token() {
        let raw = b"{\"data\":{\"jwt\":\"eyJhbGciOiJIUzI1NiJ9.eyJ1aWQiOjEyM30.sigabc\"}}";
        assert!(scan_jwt(raw).is_some());
        assert!(scan_jwt(b"no jwt here").is_none());
    }
}
