//! kiwi 入口：AES-128-CFB 外层 + KCP 变体 + 单字节 XOR + HTTP/WS。
//!
//! 走多彩 9648 `/go/ws/chat`（节点池 kiwi_go gid==67 候选）房间列表/详情与 Agora 签发。
//!
//! 逐字段对齐 `refs/girlcams/app/internal/kiwi/ws.go` 与参考项目 `go_ws_client.py`。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

use super::crypto::{
    aes_cfb_decrypt, aes_cfb_encrypt, base64_encode, crc32_ieee, encrypt_path, rabbit_key,
    rand_bytes, xor_byte, xor_multi,
};
use super::pb::{parse_proto, pb_bytes, pb_int, pb_string, PbValue};
use super::rabbit::Rabbit;
use super::route::{build_route_now, ROUTE_ID_KIWI_CDN, ROUTE_ID_KIWI_GO};
use super::KiwiError;

/// 一条 kiwi WS 入口的固定参数（节点池 kiwi_go 候选）。
///
/// 2026-12-18 v38 起 9875 旧网关已删、静态 9648 地址（kiwi.host/port）也已删 ——
/// 地址只来自 8003 节点池候选（`resolve_candidates`）。
#[derive(Clone, Debug)]
pub(crate) struct KiwiEndpoint {
    /// 服务路由 id（route `[20:24]`）：kiwi_go=0x1a8。
    pub route_id: u32,
    /// `GET /go/<encrypt_path>?<query>` 的 query 部分。
    pub query: &'static str,
    pub user_agent: &'static str,
    /// `/login/init` 的 field3 客户端版本号。
    pub login_ver: &'static str,
    /// 参考实现在 9648 握手时显式带 `host: 127.0.0.1:<port>`。
    pub host_header: Option<&'static str>,
}

/// 9648 主网关：多彩 `/go/ws/chat` 房间列表/详情 + Agora token 签发首选（对齐
/// `refs` 外参考项目 `go_ws_client.py` 的 `WSCHAT_ROUTE`）。
pub(crate) fn endpoint_9648() -> KiwiEndpoint {
    KiwiEndpoint {
        route_id: ROUTE_ID_KIWI_GO,
        query: "z=1&nobase64=1&e=1",
        user_agent: "Dart/3.13 (dart:io)",
        login_ver: "20261102001",
        host_header: Some("127.0.0.1:41277"),
    }
}

/// 端点 → 节点池里的 dns 名（`kiwi_go` / `kiwi_cdn`）。
fn node_name(endpoint: &KiwiEndpoint) -> Option<&'static str> {
    match endpoint.route_id {
        ROUTE_ID_KIWI_GO => Some("kiwi_go"),
        ROUTE_ID_KIWI_CDN => Some("kiwi_cdn"),
        _ => None,
    }
}

/// 解析**全部候选**地址：只来自 8003 节点池该 dns 名的节点（节点池是服务器下发的，
/// 可能有好几个/随时轮换）。
///
/// 2026-12-18 v38：静态 9648 兜底地址（kiwi.host/port）已删 —— 地址只走节点池
/// （8003 引导 → `kiwi_go` gid==67 候选）。
///
/// **零候选必须能说清原因**：旧实现把 `pool_cached` 的错误吞成空 Vec，
/// 最终只剩一句「kiwi 没有可用候选地址」，无法区分「引导失败 / 服务器改了下发名 /
/// gid 下没节点」——2026-12-19 线上就因此排查困难。这里逐层告警。
pub(crate) fn resolve_candidates(endpoint: &KiwiEndpoint, timeout: Duration) -> Vec<(String, u16)> {
    let Some(name) = node_name(endpoint) else {
        tracing::warn!(
            route_id = endpoint.route_id,
            "kiwi 端点没有对应节点池 dns 名"
        );
        return Vec::new();
    };
    match super::bootstrap::pool_cached(timeout) {
        Ok(pool) => candidates_from_pool(&pool, name),
        Err(e) => {
            tracing::warn!(dns = name, error = %e, "kiwi 节点池获取失败，无候选地址");
            Vec::new()
        }
    }
}

/// 从一份节点池快照里挑某 dns 名的全部候选节点（缺项时给出明确告警）。
fn candidates_from_pool(pool: &super::bootstrap::NodePool, name: &str) -> Vec<(String, u16)> {
    let Some((gid, _)) = pool.dns_pair(name) else {
        tracing::warn!(
            dns = name,
            dns_names = ?pool.dns_names(),
            "kiwi 节点池缺少该 dns 名（服务器可能改了下发名）"
        );
        return Vec::new();
    };
    let nodes = pool.nodes_for_gid(gid);
    if nodes.is_empty() {
        tracing::warn!(dns = name, gid, "kiwi 节点池该 gid 下没有节点");
    }
    nodes
}

/// 一次 kiwi WS 会话。
pub(crate) struct WsClient {
    endpoint: KiwiEndpoint,
    /// 实际连接地址：默认取 `endpoint`，也可由节点池动态指定（`new_at` / `connect_any`）。
    host: String,
    port: u16,
    jwt: String,
    route: Vec<u8>,
    key: u8,
    conv: u32,
    ts: u32,
    iv: Vec<u8>,
    send_enc: Rabbit,
    recv_enc: Rabbit,
    conn: Option<UdpSocket>,

    data: BTreeMap<u32, Vec<u8>>,
    server_sns: BTreeSet<u32>,
    next_sn: u32,
    frame_cursor: usize,
    handshake: bool,
}

impl WsClient {
    /// 指定具体 IP/端口（节点池动态节点、调试指定主机）。
    pub(crate) fn new_at(
        jwt: &str,
        session: &[u8],
        endpoint: KiwiEndpoint,
        host: impl Into<String>,
        port: u16,
    ) -> Result<Self, KiwiError> {
        if session.len() != 8 {
            return Err(KiwiError::msg(format!(
                "session 长度异常 {}",
                session.len()
            )));
        }
        // route 凭空生成（零 App / 零抓包 / 零节点池），[32:40] 填本次 bootstrap session。
        let mut route = build_route_now(endpoint.route_id, 0x12);
        route[32..40].copy_from_slice(session);

        let iv = rand_bytes(8);
        let key = rabbit_key(jwt);
        let conv_bytes: [u8; 4] = rand_bytes(4)
            .try_into()
            .map_err(|_| KiwiError::msg("conv 随机字节长度异常"))?;
        let ts = (now_millis() & 0xffff_ffff) as u32;

        Ok(Self {
            endpoint,
            host: host.into(),
            port,
            jwt: jwt.to_string(),
            key: route[18],
            route,
            conv: u32::from_le_bytes(conv_bytes),
            ts,
            iv: iv.clone(),
            send_enc: Rabbit::new(&key, &iv),
            recv_enc: Rabbit::new(&key, &iv),
            conn: None,
            data: BTreeMap::new(),
            server_sns: BTreeSet::new(),
            next_sn: 5,
            frame_cursor: 0,
            handshake: false,
        })
    }

    /// **按候选逐个试**：`resolve_candidates` 给的全部地址依次握手，第一个握通的返回；
    /// 每个候选的握手超时用 `try_timeout`（默认 1.5s 左右即可，握手快；死节点只能干等）。
    ///
    /// 服务器节点池会轮换（每轮 10 个 ip:port 全换），kiwi_go 那个 gid 的节点也可能
    /// 不在当前池里/不通；只试一个地址就会让整条 kiwi 链路挂掉（2026-12-15 实测）。
    pub(crate) fn connect_any(
        jwt: &str,
        session: &[u8],
        endpoint: KiwiEndpoint,
        try_timeout: Duration,
    ) -> Result<Self, KiwiError> {
        let mut last: Option<KiwiError> = None;
        let mut tried: Vec<(String, u16)> = Vec::new();
        // 总预算：候选可能很多（每轮 10 个），逐个 try_timeout 等下去会被串行放大，
        // 所以给两轮定一个总上限（2× try_timeout，至少 2s）。
        let overall =
            vigilrec_config::clock::mono() + (try_timeout * 2).max(Duration::from_secs(2));
        // 两轮：先用手上（可能是 10 分钟缓存/旧快照）的候选；全部连不上/零候选时
        // 强制刷新一次节点池再试。节点池每轮都会轮换，缓存的旧节点很可能已下线。
        for round in 0..2 {
            if vigilrec_config::clock::mono() >= overall {
                break;
            }
            let candidates = if round == 0 {
                resolve_candidates(&endpoint, try_timeout)
            } else {
                match super::bootstrap::pool_refresh(try_timeout) {
                    Ok(pool) => match node_name(&endpoint) {
                        Some(name) => candidates_from_pool(&pool, name),
                        None => Vec::new(),
                    },
                    Err(e) => {
                        last = Some(e);
                        break;
                    }
                }
            };
            for (host, port) in candidates {
                if tried.contains(&(host.clone(), port)) {
                    continue;
                }
                if vigilrec_config::clock::mono() >= overall {
                    break;
                }
                tried.push((host.clone(), port));
                let mut c = match Self::new_at(jwt, session, endpoint.clone(), host.clone(), port) {
                    Ok(c) => c,
                    Err(e) => {
                        last = Some(e);
                        continue;
                    }
                };
                let remaining = overall.saturating_duration_since(vigilrec_config::clock::mono());
                match c.connect(try_timeout.min(remaining)) {
                    Ok(()) => return Ok(c),
                    Err(e) => last = Some(e),
                }
            }
        }
        Err(last.unwrap_or_else(|| KiwiError::msg("kiwi 没有可用候选地址")))
    }

    fn conn(&self) -> Result<&UdpSocket, KiwiError> {
        self.conn
            .as_ref()
            .ok_or_else(|| KiwiError::msg("kiwi 连接未建立"))
    }

    /// 完成 WS 握手。
    pub(crate) fn connect(&mut self, timeout: Duration) -> Result<(), KiwiError> {
        let addr: SocketAddr = format!("{}:{}", self.host, self.port)
            .parse()
            .map_err(|e| {
                KiwiError::msg(format!(
                    "kiwi 地址解析失败 {}:{}: {e}",
                    self.host, self.port
                ))
            })?;
        let sock = UdpSocket::bind("0.0.0.0:0")?;
        sock.connect(addr)?;
        self.conn = Some(sock);

        let path = encrypt_path("/ws/chat");
        let host_line = self
            .endpoint
            .host_header
            .map(|h| format!("host: {h}\r\n"))
            .unwrap_or_default();
        let header = format!(
            "GET /go/{path}?{} HTTP/1.1\r\n\
             {host_line}\
             user-agent: {}\r\n\
             cache-control: no-cache\r\n\
             authorization: Bearer {}\r\n\
             cipher: {}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n",
            self.endpoint.query,
            self.endpoint.user_agent,
            self.jwt,
            base64_encode(&self.iv),
            base64_encode(&rand_bytes(16))
        );
        let header_x = xor_byte(header.as_bytes(), self.key);

        let mut len_prefix = vec![0x57, 0x03];
        len_prefix.extend_from_slice(&be16(header_x.len()));
        self.send_segments(&[
            (0, vec![0x57, 0x01, 0x00, 0x00]),
            (1, vec![0x57, 0x03, 0x00, 0x38]),
            (2, self.route.clone()),
            (3, len_prefix),
            (4, header_x),
        ])?;

        let deadline = vigilrec_config::clock::mono() + timeout;
        while vigilrec_config::clock::mono() < deadline {
            self.receive(Duration::from_millis(500));
            if contains(&self.joined(), b"HTTP/1.1 101 Switching Protocols") {
                self.handshake = true;
                return Ok(());
            }
        }
        Err(KiwiError::msg(format!(
            "{}:{} WebSocket 握手超时",
            self.host, self.port
        )))
    }

    /// 发一次 HTTP-over-WS 请求并等待同 random_id 的响应。
    pub(crate) fn request(
        &mut self,
        path: &str,
        body: &[u8],
        random_id: i32,
        method: i32,
        timeout: Duration,
    ) -> Result<HashMap<i32, PbValue>, KiwiError> {
        if !self.handshake {
            return Err(KiwiError::msg("WebSocket 握手未完成"));
        }
        let req = build_request(random_id, method, path, body);
        let encrypted = xor_multi_stream(&req, &mut self.send_enc);
        let body_x = xor_byte(&ws_frame(&encrypted), self.key);

        let mut len_prefix = vec![0x57, 0x03];
        len_prefix.extend_from_slice(&be16(body_x.len()));
        let sn = self.next_sn;
        self.send_segments(&[(sn, len_prefix), (sn + 1, body_x)])?;
        self.next_sn += 2;

        let deadline = vigilrec_config::clock::mono() + timeout;
        while vigilrec_config::clock::mono() < deadline {
            self.receive(Duration::from_millis(500));
            let raw = self.joined();
            let Some(marker) = find_sub(&raw, b"HTTP/1.1 101 Switching Protocols") else {
                continue;
            };
            let Some(tail) = find_sub(&raw[marker..], b"\r\n\r\n") else {
                continue;
            };
            let body_start = marker + tail + 4;
            let frames = iter_ws_frames(&raw[body_start..]);
            while self.frame_cursor < frames.len() {
                let f = &frames[self.frame_cursor];
                self.frame_cursor += 1;
                if f.opcode != 2 || f.payload.is_empty() {
                    continue;
                }
                let plain = xor_multi_stream(&f.payload, &mut self.recv_enc);
                let parsed = parse_proto(&plain);
                if parsed.get(&1).and_then(PbValue::as_u64) == Some(random_id as u64) {
                    return Ok(parsed);
                }
            }
        }
        Err(KiwiError::msg(format!("未收到 {path} 的 WebSocket 响应")))
    }

    /// 把已收到的段按 sn 排序拼起来（WS 是字节流，必须按序重组）。
    fn joined(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for payload in self.data.values() {
            out.extend_from_slice(payload);
        }
        out
    }

    /// 打包成 KCP 包：CRC32 前缀 + 段，外层 AES-CFB（随机 salt 前置）。
    fn send_segments(&self, segs: &[(u32, Vec<u8>)]) -> Result<(), KiwiError> {
        let mut stream = Vec::new();
        for (sn, payload) in segs {
            stream.extend_from_slice(&self.segment(0x51, *sn, payload));
        }
        let mut packet = crc32_ieee(&stream).to_le_bytes().to_vec();
        packet.extend_from_slice(&stream);
        let salt = rand_bytes(16);
        let enc = aes_cfb_encrypt(&packet, &salt)?;
        let mut out = salt;
        out.extend_from_slice(&enc);
        self.conn()?.send(&out)?;
        Ok(())
    }

    /// 构造 KCP 段头（24 字节）。
    fn segment(&self, cmd: u8, sn: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + payload.len());
        out.extend_from_slice(&self.conv.to_le_bytes());
        out.push(cmd);
        out.push(0);
        out.extend_from_slice(&0x1000u16.to_le_bytes());
        out.extend_from_slice(&self.ts.to_le_bytes());
        out.extend_from_slice(&sn.to_le_bytes());
        out.extend_from_slice(&self.una().to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// 「已收到的最大 sn + 1」，服务端据此确认收包。
    fn una(&self) -> u32 {
        self.server_sns
            .iter()
            .next_back()
            .map(|sn| sn.wrapping_add(1))
            .unwrap_or(0)
    }

    /// 在给定时间内收包、解密、解析段并回 ACK。
    fn receive(&mut self, d: Duration) {
        let Some(sock) = self.conn.as_ref() else {
            return;
        };
        let deadline = vigilrec_config::clock::mono() + d;
        let mut buf = vec![0u8; 65535];
        while vigilrec_config::clock::mono() < deadline {
            let remaining = deadline.saturating_duration_since(vigilrec_config::clock::mono());
            if remaining.is_zero() {
                return;
            }
            let _ = sock.set_read_timeout(Some(remaining));
            let n = match sock.recv(&mut buf) {
                Ok(n) => n,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return;
                }
                Err(_) => {
                    // UDP 已 connect 后收到 ICMP port unreachable 会让 recv 立刻连续
                    // 返回错误（`ConnectionRefused` 等）：小睡一下避免空转烧 CPU。
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
            };
            if n < 16 {
                continue;
            }
            let Ok(plain) = aes_cfb_decrypt(&buf[16..n], &buf[..16]) else {
                continue;
            };
            let mut new_sns = Vec::new();
            for seg in parse_kcp(&plain) {
                if seg.conv != self.conv || seg.cmd != 0x51 || seg.payload.is_empty() {
                    continue;
                }
                if self.server_sns.insert(seg.sn) {
                    new_sns.push(seg.sn);
                }
                if !self.data.contains_key(&seg.sn) {
                    let decoded = self.decode_payload(&seg.payload);
                    self.data.insert(seg.sn, decoded);
                }
            }
            self.ack(&new_sns);
            // 收到一个完整包就返回：调用方本来就在外层循环里反复 `receive`
            // 直到条件满足，这里硬等满整个窗口只会让握手/登录/签发各白等
            // 500ms（实测冷签 1.5s 里有一半是这三段空转）。
            return;
        }
    }

    /// 按段头前缀决定是否剥长度再 XOR。
    fn decode_payload(&self, payload: &[u8]) -> Vec<u8> {
        if payload.len() >= 4 && payload[0] == 0x57 && payload[1] == 0x03 {
            let mut length = be16_get(&payload[2..4]) as usize;
            if 4 + length > payload.len() {
                length = payload.len() - 4;
            }
            xor_byte(&payload[4..4 + length], self.key)
        } else if payload.len() >= 2 && (payload[0] == 0x57 || payload[0] == 0xa1) {
            Vec::new()
        } else {
            xor_byte(payload, self.key)
        }
    }

    /// 回 ACK 段；不回的话服务端发完 login 就等着，不处理下一个请求。
    fn ack(&self, sns: &[u32]) {
        if sns.is_empty() {
            return;
        }
        let Ok(sock) = self.conn() else {
            return;
        };
        let ts = (now_millis() & 0xffff_ffff) as u32;
        let una = self.una();
        let mut stream = Vec::with_capacity(sns.len() * 24);
        for sn in sns {
            stream.extend_from_slice(&self.conv.to_le_bytes());
            stream.push(0x52);
            stream.push(0);
            stream.extend_from_slice(&0x1000u16.to_le_bytes());
            stream.extend_from_slice(&ts.to_le_bytes());
            stream.extend_from_slice(&sn.to_le_bytes());
            stream.extend_from_slice(&una.to_le_bytes());
            stream.extend_from_slice(&0u32.to_le_bytes());
        }
        let mut packet = crc32_ieee(&stream).to_le_bytes().to_vec();
        packet.extend_from_slice(&stream);
        let salt = rand_bytes(16);
        if let Ok(enc) = aes_cfb_encrypt(&packet, &salt) {
            let mut out = salt;
            out.extend_from_slice(&enc);
            let _ = sock.send(&out);
        }
    }
}

/// 用 Rabbit 的连续密钥流 XOR（每次调用都推进密码状态）。
fn xor_multi_stream(data: &[u8], r: &mut Rabbit) -> Vec<u8> {
    let ks = r.key_stream(data.len());
    xor_multi(data, &ks)
}

fn build_request(random_id: i32, method: i32, path: &str, data: &[u8]) -> Vec<u8> {
    let mut out = pb_int(1, i64::from(random_id));
    out.extend_from_slice(&pb_int(2, i64::from(method)));
    out.extend_from_slice(&pb_string(3, path));
    out.extend_from_slice(&pb_bytes(4, data));
    out
}

/// 编码客户端 → 服务端的帧（FIN+binary，必须带 mask）。
fn ws_frame(payload: &[u8]) -> Vec<u8> {
    let mask = rand_bytes(4);
    let masked: Vec<u8> = payload
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ mask[i % 4])
        .collect();
    let length = payload.len();
    let mut header = Vec::with_capacity(10);
    match length {
        0..=125 => {
            header.push(0x82);
            header.push(0x80 | length as u8);
        }
        126..=0xffff => {
            header.push(0x82);
            header.push(0xfe);
            header.extend_from_slice(&(length as u16).to_be_bytes());
        }
        _ => {
            header.push(0x82);
            header.push(0xff);
            header.extend_from_slice(&(length as u64).to_be_bytes());
        }
    }
    header.extend_from_slice(&mask);
    header.extend_from_slice(&masked);
    header
}

struct WsFrameData {
    opcode: u8,
    payload: Vec<u8>,
}

/// 解析服务端帧（服务端不加 mask）。
fn iter_ws_frames(data: &[u8]) -> Vec<WsFrameData> {
    let mut frames = Vec::new();
    let mut idx = 0usize;
    while idx + 2 <= data.len() {
        let first = data[idx];
        let second = data[idx + 1];
        let opcode = first & 0x0f;
        let masked = second & 0x80 != 0;
        let mut length = usize::from(second & 0x7f);
        let mut cursor = idx + 2;
        match length {
            126 => {
                if cursor + 2 > data.len() {
                    return frames;
                }
                length = u16::from_be_bytes([data[cursor], data[cursor + 1]]) as usize;
                cursor += 2;
            }
            127 => {
                if cursor + 8 > data.len() {
                    return frames;
                }
                let mut v = 0u64;
                for &b in &data[cursor..cursor + 8] {
                    v = (v << 8) | u64::from(b);
                }
                length = v as usize;
                cursor += 8;
            }
            _ => {}
        }
        let mut mask = Vec::new();
        if masked {
            if cursor + 4 > data.len() {
                return frames;
            }
            mask = data[cursor..cursor + 4].to_vec();
            cursor += 4;
        }
        let Some(end) = cursor.checked_add(length) else {
            return frames;
        };
        if end > data.len() {
            return frames;
        }
        let mut payload = data[cursor..end].to_vec();
        if masked {
            payload = xor_multi(&payload, &mask);
        }
        frames.push(WsFrameData { opcode, payload });
        idx = end;
    }
    frames
}

struct KcpSeg {
    conv: u32,
    cmd: u8,
    sn: u32,
    payload: Vec<u8>,
}

/// 解析响应段。前 4 字节是 CRC32，需要跳过。
fn parse_kcp(pt: &[u8]) -> Vec<KcpSeg> {
    let mut segs = Vec::new();
    let mut i = if pt.len() > 4 { 4 } else { 0 };
    while i + 24 <= pt.len() {
        let conv = u32::from_le_bytes([pt[i], pt[i + 1], pt[i + 2], pt[i + 3]]);
        let cmd = pt[i + 4];
        if cmd != 0x51 && cmd != 0x52 && cmd != 0x57 {
            break;
        }
        let len = u32::from_le_bytes([pt[i + 20], pt[i + 21], pt[i + 22], pt[i + 23]]) as usize;
        if i + 24 + len > pt.len() {
            break;
        }
        segs.push(KcpSeg {
            conv,
            cmd,
            sn: u32::from_le_bytes([pt[i + 12], pt[i + 13], pt[i + 14], pt[i + 15]]),
            payload: pt[i + 24..i + 24 + len].to_vec(),
        });
        i += 24 + len;
    }
    segs
}

fn be16(v: usize) -> [u8; 2] {
    (v as u16).to_be_bytes()
}

fn be16_get(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

fn now_millis() -> u64 {
    u64::try_from(vigilrec_config::clock::wall_ms()).unwrap_or(0)
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    find_sub(hay, needle).is_some()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn ws_frame_round_trip() {
        let payload = b"frame payload data";
        let frame = ws_frame(payload);
        let frames = iter_ws_frames(&frame);
        assert_eq!(1, frames.len());
        assert_eq!(2, frames[0].opcode);
        assert_eq!(payload.as_slice(), frames[0].payload.as_slice());
    }

    #[test]
    fn ws_long_frames() {
        for n in [125usize, 126, 300, 70000] {
            let payload: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
            let frame = ws_frame(&payload);
            let frames = iter_ws_frames(&frame);
            assert_eq!(1, frames.len(), "长度 {n} 帧数异常");
            assert_eq!(n, frames[0].payload.len(), "长度 {n} 载荷异常");
        }
    }

    #[test]
    fn ws_frame_huge_length_does_not_panic() {
        let mut frame = vec![0x82u8, 127];
        frame.extend_from_slice(&u64::MAX.to_be_bytes());
        assert!(iter_ws_frames(&frame).is_empty());
    }
}
