//! 8003 引导：凭空构造设备身份，拿本次连接的 8 字节 session。
//!
//! 对齐 `refs/girlcams/app/internal/kiwi/bootstrap.go`：
//! umid 格式为 `701#数字#7#hex`，服务端不校验；唯一动态的是节点 IP/端口与随机 session。
//!
//! 入口地址（2026-12-18 v37，App 实测）：直问公共 DNS `223.6.6.6`（不走系统 DNS），
//! 查登记子域 `<32hex>.aliyunl.com` → 106.55.158.133 → UDP 8003。

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::crypto::{base64_decode, decode_hex, hex_encode, rand_bytes, xor_byte};
use super::KiwiError;

const BOOTSTRAP_CONV: u32 = 0x0bea_d30f;
const BOOTSTRAP_XOR: u8 = 0x3f;
/// 引导 UDP 端口（8003）。
const BOOTSTRAP_PORT: u16 = 8003;
/// App 自己写死的公共 DNS（不走系统 DNS）。
const DNS_SERVER: &str = "223.6.6.6";
/// 登记子域（pm clear 抓包里的 qname），只有这一串能解析到活的引导 IP。
const REGISTERED_SUBDOMAIN: &str = "0c03735124fa3812a340469dbe3b29f1";
/// 单轮等待上限。参考实现一次等满 timeout（12s），首包一丢就是 12s 白等；
/// 这里每轮只等 3s，失败立刻换下一轮，最坏总耗时反而更短。
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(3);
/// 同一轮内重发首包的间隔。8003 是 UDP，首包丢失或冷 NAT 映射未就绪时
/// 不重发就只能干等到超时（实测本机经常整轮无响应、下一轮秒回）。
const RESEND_INTERVAL: Duration = Duration::from_millis(600);

/// 8003 引导 route 头（56 字节，`[3]=0x02` 表示引导）。
const A1B2_HEADER_HEX: &str = "a1b2f7020000000078cbb2626affe4ed03003f3fe27eb56ff7\
ec479dffe97b30a311f5105ee8db11ba4bb95756aeb7b7d2f1e75ee8de40df";

/// 节点池缓存时长。池内节点/dns 路由是粗粒度的调度信息，10 分钟足够新鲜。
const POOL_TTL: Duration = Duration::from_secs(600);

/// 8003 引导响应解析出的节点池快照。
///
/// ```text
/// node[] : { IP, Port(字符串), gid }        → gid → [(ip, port)]
/// dns[]  : { name, route(base64 56B), gid } → name → (gid, route_id)
/// session: base64 8B
/// ```
///
/// `route_id` 直接从 route 模板 `[20:24]`（BE32）读出，避免再维护一张常量表。
#[derive(Debug, Clone, Default)]
pub(crate) struct NodePool {
    pub session: Vec<u8>,
    pub(crate) nodes: HashMap<u32, Vec<(String, u16)>>,
    dns: HashMap<String, (u32, u32)>,
}

impl NodePool {
    /// gid 对应的业务节点地址。
    pub(crate) fn node(&self, gid: u32) -> Option<(String, u16)> {
        self.nodes.get(&gid).and_then(|v| v.first().cloned())
    }

    /// dns 名（`kiwi_go` / `kiwi_cdn` …）对应的业务节点地址。
    pub(crate) fn node_by_name(&self, name: &str) -> Option<(String, u16)> {
        let gid = self.dns.get(name)?.0;
        self.node(gid)
    }
    /// dns 名 → (gid, route_id)。
    pub(crate) fn dns_pair(&self, name: &str) -> Option<(u32, u32)> {
        self.dns.get(name).copied()
    }
    /// 某 gid 下**所有**节点（节点池里同名 gid 可能对应多条 node 记录）。
    pub(crate) fn nodes_for_gid(&self, gid: u32) -> Vec<(String, u16)> {
        self.nodes.get(&gid).cloned().unwrap_or_default()
    }

    /// 节点池里全部 dns 名（诊断用：定位「服务器改了下发名」）。
    pub(crate) fn dns_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.dns.keys().cloned().collect();
        v.sort();
        v
    }
}

type PoolCache = Mutex<Option<(Arc<NodePool>, Instant)>>;

fn pool_cache() -> &'static PoolCache {
    static C: OnceLock<PoolCache> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

/// 进程级节点池（10 分钟缓存）：业务主机动态解析用；刷新失败沿用旧快照。
///
/// **刷新失败不能直接返回空**：8003 是 UDP 引导，间歇性丢包/超时很常见
/// （2026-12-19 12:41–12:52 实测连续 10 分钟拿不到池子，多彩 Agora 签发整条挂掉，
/// 两个房间都卡在「连接中」）。只要进程里有过一份成功快照，刷新失败就沿用旧
/// 快照（节点可能已轮换，但 `connect_any` 会逐候选试），比「零候选」好得多。
pub(crate) fn pool_cached(timeout: Duration) -> Result<Arc<NodePool>, KiwiError> {
    let cached = {
        let g = pool_cache().lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map(|(p, at)| (Arc::clone(p), *at))
    };
    if let Some((pool, at)) = &cached {
        if at.elapsed() <= POOL_TTL {
            return Ok(Arc::clone(pool));
        }
    }
    match fetch_pool(timeout) {
        Ok(pool) => {
            let pool = Arc::new(pool);
            store_pool(&pool);
            Ok(pool)
        }
        Err(e) => match cached {
            Some((stale, at)) => {
                tracing::warn!(
                    age_secs = at.elapsed().as_secs(),
                    error = %e,
                    "kiwi 节点池刷新失败，沿用旧快照"
                );
                Ok(stale)
            }
            None => Err(e),
        },
    }
}

/// 强制刷新节点池（绕过 TTL）：`connect_any` 在「零候选/全候选连不上」时再试一次。
pub(crate) fn pool_refresh(timeout: Duration) -> Result<Arc<NodePool>, KiwiError> {
    let pool = Arc::new(fetch_pool(timeout)?);
    store_pool(&pool);
    Ok(pool)
}

fn store_pool(pool: &Arc<NodePool>) {
    let mut g = pool_cache().lock().unwrap_or_else(|e| e.into_inner());
    *g = Some((Arc::clone(pool), vigilrec_config::clock::mono()));
}

/// 取本次会话的 8 字节 session；失败重试 3 轮，每轮有独立短超时。
pub(crate) fn bootstrap_session(timeout: Duration) -> Result<Vec<u8>, KiwiError> {
    Ok(fetch_pool(timeout)?.session)
}
/// 业务必需的节点池 dns 名：缺了它 `kiwi_go` 对应的 WebSocket 链路没有候选地址。
///
/// 8003 引导偶发只下发部分 dns 名（2026-12-28 19:51 实测两次响应都缺 `kiwi_go`，
/// 只返回 `kiwi_selly`/`kiwi_sinstallplus` 等条目，10 分钟后刷新才恢复）。
const REQUIRED_DNS_NAMES: &[&str] = &["kiwi_go"];

fn pool_is_complete(pool: &NodePool) -> bool {
    REQUIRED_DNS_NAMES
        .iter()
        .all(|name| pool.dns_pair(name).is_some())
}

/// 走一次 8003 引导并解析出完整节点池（含 session）。
///
/// 响应缺必需 dns 名时视作不完整：先留作兜底继续重试本轮的其余次数，尽量拿到
/// 完整快照；全部尝试都缺时才退回不完整池（不丢已有数据，由调用方记告警）。
fn fetch_pool(timeout: Duration) -> Result<NodePool, KiwiError> {
    let attempt = timeout.min(ATTEMPT_TIMEOUT);
    let mut last: Option<KiwiError> = None;
    let mut incomplete: Option<NodePool> = None;
    for _ in 0..3 {
        match bootstrap_once(attempt) {
            Ok(pool) => {
                if pool_is_complete(&pool) {
                    return Ok(pool);
                }
                incomplete.get_or_insert(pool);
            }
            Err(e) => last = Some(e),
        }
    }
    incomplete.ok_or_else(|| {
        KiwiError::msg(format!(
            "bootstrap 失败: {}",
            last.map(|e| e.to_string()).unwrap_or_default()
        ))
    })
}

/// 按 App 的方式解析引导 IP：UDP 53 直问 223.6.6.6，A 查询登记子域
/// `<32hex>.aliyunl.com` → 106.55.158.133。
fn resolve_bootstrap_ip() -> Result<std::net::Ipv4Addr, KiwiError> {
    let name = format!("{REGISTERED_SUBDOMAIN}.aliyunl.com");
    let ip = raw_dns_a(&name, DNS_SERVER)
        .ok_or_else(|| KiwiError::msg(format!("DNS 查询失败: {name}")))?;
    Ok(ip)
}

/// 发 UDP 53 的 A 记录查询（手写 DNS 报文），返回 IPv4；任何失败返回 None。
fn raw_dns_a(name: &str, server: &str) -> Option<std::net::Ipv4Addr> {
    let mut q: Vec<u8> = vec![0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
    for part in name.split('.') {
        q.push(part.len() as u8);
        q.extend_from_slice(part.as_bytes());
    }
    q.extend_from_slice(&[0x00, 0x00, 0x01, 0x00, 0x01]);
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    sock.send_to(&q, (server, 53)).ok()?;
    let mut buf = [0u8; 512];
    let n = sock.recv(&mut buf).ok()?;
    if n < 4 {
        return None;
    }
    let bytes = &buf[..n];
    Some(std::net::Ipv4Addr::new(
        bytes[n - 4],
        bytes[n - 3],
        bytes[n - 2],
        bytes[n - 1],
    ))
}

fn bootstrap_once(timeout: Duration) -> Result<NodePool, KiwiError> {
    let umid = make_umid();
    let android_id = hex_encode(&rand_bytes(8));

    let addr = SocketAddr::from((resolve_bootstrap_ip()?, BOOTSTRAP_PORT));

    let pkt = build_bootstrap_packet(&umid, &android_id);
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    sock.connect(addr)?;
    sock.send(&pkt)?;

    let start = vigilrec_config::clock::mono();
    let deadline = start + timeout;
    let mut next_send = start + RESEND_INTERVAL;
    let mut segs: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut buf = vec![0u8; 65535];
    loop {
        // 拿到完整 JSON 就立刻返回：原实现即使首包已含 session 也要空等到
        // 读超时（12s），这就是半糖 Agora 签名慢的主因。
        if let Ok(pool) = extract_pool(&segs) {
            return Ok(pool);
        }
        let now = vigilrec_config::clock::mono();
        if now >= deadline {
            break;
        }
        if now >= next_send {
            // 首包可能丢在冷 NAT 映射上；重发同一份 KCP 段是幂等的，
            // 服务端收到任一份都会回响应。
            let _ = sock.send(&pkt);
            next_send = now + RESEND_INTERVAL;
        }
        let wait = next_send.min(deadline).saturating_duration_since(now);
        let _ = sock.set_read_timeout(Some(wait.max(Duration::from_millis(1))));
        // 读超时/ICMP 不可达都继续循环：到点重发或到 deadline 退出。
        if let Ok(n) = sock.recv(&mut buf) {
            segs.extend(parse_bootstrap_segs(&buf[..n]));
        }
    }
    if segs.is_empty() {
        return Err(KiwiError::msg("8003 无响应"));
    }
    extract_pool(&segs)
}

/// 生成 `701#<3位数字>#7#<8位hex>` 形式的设备标识。
fn make_umid() -> String {
    let a = rand_bytes(2);
    let b = rand_bytes(2);
    let n = (u32::from(a[0]) << 8) | u32::from(b[1]);
    format!("701#{:03}#7#{}", n % 1000, hex_encode(&rand_bytes(4)))
}

/// 8003 引导首包：5701 声明 + 5703 声明 + a1b2 头 + 设备 JSON。
fn build_bootstrap_packet(umid: &str, android_id: &str) -> Vec<u8> {
    let device_json = build_device_json(umid, android_id);
    let dev_xor = xor_byte(device_json.as_bytes(), BOOTSTRAP_XOR);
    let header = decode_hex(A1B2_HEADER_HEX).unwrap_or_default();

    let mut pkt = Vec::new();
    pkt.extend_from_slice(&bootstrap_seg(0, &[0x57, 0x01, 0x00, 0x00]));
    pkt.extend_from_slice(&bootstrap_seg(1, &[0x57, 0x03, 0x00, 0x38]));
    pkt.extend_from_slice(&bootstrap_seg(2, &header));

    let mut len_prefix = vec![0x57, 0x03];
    len_prefix.extend_from_slice(&(dev_xor.len() as u16).to_be_bytes());
    pkt.extend_from_slice(&bootstrap_seg(3, &len_prefix));
    pkt.extend_from_slice(&bootstrap_seg(4, &dev_xor));
    pkt
}

/// 复刻参考实现的设备描述（紧凑 JSON，键按字典序，与 Go map 序列化一致）。
fn build_device_json(umid: &str, android_id: &str) -> String {
    let now_ms = vigilrec_config::clock::wall_ms();
    let dev = serde_json::json!({
        "appid": 53,
        "umid": umid,
        "sdkver": "A521",
        "appname": "多--彩##com.dwdedmq.glvcbdiwubby",
        "connection_detail": [],
        "connection_count": 0,
        "connection_count_failed": 0,
        "connection_avg": 0,
        "connection_avg_success": 0,
        "network": "wifi",
        "session": "init",
        "device": {
            "model": "google sdk_gphone64_arm64",
            "os": "Android14",
            "screen": "0*0",
            "android_id": android_id,
            "device_id": "Unknown DeviceID NoPermission",
            "device_name": "sdk_gphone64_arm64",
            "operator": "Unknown Operator 310260",
            "install": now_ms,
            "boot": 138,
        },
    });
    serde_json::to_string(&dev).unwrap_or_default()
}

/// 构造一个 KCP 段（conv 固定为引导 conv）。
fn bootstrap_seg(sn: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(24 + payload.len());
    out.extend_from_slice(&BOOTSTRAP_CONV.to_le_bytes());
    out.push(0x51);
    out.push(0);
    out.extend_from_slice(&0x1000u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&sn.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// 解析 8003 响应里的段（无 AES 外层，明文 KCP）。
fn parse_bootstrap_segs(w: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let mut segs = Vec::new();
    let mut i = 0usize;
    while i + 24 <= w.len() {
        let conv = u32::from_le_bytes([w[i], w[i + 1], w[i + 2], w[i + 3]]);
        if conv != BOOTSTRAP_CONV {
            break;
        }
        let len = u32::from_le_bytes([w[i + 20], w[i + 21], w[i + 22], w[i + 23]]) as usize;
        if i + 24 + len > w.len() {
            break;
        }
        let sn = u32::from_le_bytes([w[i + 12], w[i + 13], w[i + 14], w[i + 15]]);
        segs.push((sn, w[i + 24..i + 24 + len].to_vec()));
        i += 24 + len;
    }
    segs
}

/// 从引导响应还原节点池 JSON 并解析出 session / 节点 / dns 路由。
///
/// 数据段以 0x3f XOR 加密，前 16 字节可能是 0x31 0x32 前缀，需要剥掉。
fn extract_pool(segs: &[(u32, Vec<u8>)]) -> Result<NodePool, KiwiError> {
    // UDP 段可能乱序/重传（实测：偶发乱序时 JSON 被拼坏 → `EOF while parsing`）。
    // 按 sn 排序去重后再拼，重传的同一 sn 只保留一份（对齐 duocai_login 的做法）。
    let mut by_sn: std::collections::BTreeMap<u32, &[u8]> = std::collections::BTreeMap::new();
    for (sn, pay) in segs {
        by_sn.insert(*sn, pay.as_slice());
    }
    let mut body = Vec::new();
    for pay in by_sn.values() {
        if pay.len() < 4 || pay[0] != 0x57 || pay[1] != 0x03 {
            continue;
        }
        let dl = u16::from_be_bytes([pay[2], pay[3]]) as usize;
        if 4 + dl > pay.len() {
            continue;
        }
        let mut b = &pay[4..4 + dl];
        if b.len() >= 16 && b[0] == 0x31 && b[1] == 0x32 {
            b = &b[16..];
        }
        body.extend_from_slice(b);
    }
    if body.is_empty() {
        return Err(KiwiError::msg("引导响应无数据段"));
    }
    let dec = xor_byte(&body, BOOTSTRAP_XOR);

    let start = dec
        .iter()
        .position(|&b| b == b'{')
        .ok_or_else(|| KiwiError::msg("引导响应不是 JSON"))?;
    let mut depth = 0i32;
    let mut end = start;
    for (j, &b) in dec.iter().enumerate().skip(start) {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    end = j + 1;
                    break;
                }
            }
            _ => {}
        }
    }
    let pool: serde_json::Value = if end > start {
        serde_json::from_slice(&dec[start..end])
            .map_err(|e| KiwiError::msg(format!("解析节点池失败: {e}")))?
    } else {
        // 只有 `{` 没有配对 `}`：JSON 被截断（段丢失/仍在传输），交给上层重试。
        return Err(KiwiError::msg("引导响应 JSON 不完整"));
    };
    parse_pool(&pool)
}

/// 解析节点池 JSON。字段容错：`IP/Port/gid` 键名大小写与 Port 的字符串/数字
/// 两种形态都接受（不同 App 版本序列化不一致）。
fn parse_pool(v: &serde_json::Value) -> Result<NodePool, KiwiError> {
    let session = v
        .get("session")
        .and_then(|x| x.as_str())
        .ok_or_else(|| KiwiError::msg("节点池缺少 session"))?;
    let session = base64_decode(session)?;
    if session.len() != 8 {
        return Err(KiwiError::msg(format!(
            "session 长度异常 {}",
            session.len()
        )));
    }
    let mut pool = NodePool {
        session,
        ..Default::default()
    };

    if let Some(arr) = v.get("node").and_then(|x| x.as_array()) {
        for n in arr {
            let gid = n.get("gid").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
            let ip = n
                .get("IP")
                .or_else(|| n.get("ip"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let port = match n.get("Port").or_else(|| n.get("port")) {
                Some(serde_json::Value::String(s)) => s.trim().parse::<u16>().ok(),
                Some(serde_json::Value::Number(x)) => x.as_u64().map(|v| v as u16),
                _ => None,
            }
            .unwrap_or(0);
            if gid > 0 && !ip.is_empty() && port > 0 {
                let list = pool.nodes.entry(gid).or_default();
                if !list.contains(&(ip.clone(), port)) {
                    list.push((ip, port));
                }
            }
        }
    }

    if let Some(arr) = v.get("dns").and_then(|x| x.as_array()) {
        for d in arr {
            let name = d
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let gid = d.get("gid").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
            // route 模板 56B：`[20:24]` = BE32 服务路由 id（kiwi_go=0x1a8…）。
            let route_id = d
                .get("route")
                .and_then(|x| x.as_str())
                .and_then(|s| base64_decode(s).ok())
                .filter(|b| b.len() >= 24)
                .map(|b| u32::from_be_bytes([b[20], b[21], b[22], b[23]]))
                .unwrap_or(0);
            if !name.is_empty() && gid > 0 {
                pool.dns.insert(name, (gid, route_id));
            }
        }
    }

    Ok(pool)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn device_json_is_compact_and_sorted() {
        let s = build_device_json("701#123#7#deadbeef", "0011223344556677");
        assert!(s.starts_with("{\"appid\":53,\"appname\":"));
        assert!(!s.contains("\": "));
        assert!(!s.contains(", \""));
        assert!(s.contains("\"umid\":\"701#123#7#deadbeef\""));
    }

    #[test]
    fn pool_completeness_requires_kiwi_go() {
        let mut pool = NodePool::default();
        pool.dns.insert("kiwi_selly".into(), (1, 2));
        assert!(!pool_is_complete(&pool), "缺 kiwi_go 判不完整");
        pool.dns.insert("kiwi_go".into(), (67, 3));
        assert!(pool_is_complete(&pool), "含 kiwi_go 判完整");
    }

    #[test]
    fn bootstrap_segment_round_trip() {
        let payload = vec![0x57, 0x03, 0x00, 0x02, 0xaa, 0xbb];
        let seg = bootstrap_seg(4, &payload);
        let parsed = parse_bootstrap_segs(&seg);
        assert_eq!(1, parsed.len());
        assert_eq!(4, parsed[0].0);
        assert_eq!(payload, parsed[0].1);
    }

    /// 节点池 JSON 解析：gid→节点、dns 名→(gid, route_id)（route `[20:24]`）。
    #[test]
    fn parses_node_pool_json() {
        use base64::Engine;
        let route = super::super::route::build_route(0x1a8, 0x97, 0x89, 0x6b19_14bb);
        let route_b64 = base64::engine::general_purpose::STANDARD.encode(&route);
        let cdn = super::super::route::build_route(0x1aa, 0x8a, 0x12, 0x6b1b_bcb1);
        let cdn_b64 = base64::engine::general_purpose::STANDARD.encode(&cdn);
        let v = serde_json::json!({
            "node": [
                {"IP": "162.14.205.62", "Port": "9111", "gid": 67},
                {"IP": "162.14.205.63", "Port": 9112, "gid": 67},
                {"IP": "1.13.188.176", "Port": 7757, "gid": 66},
            ],
            "dns": [
                {"name": "kiwi_go", "route": route_b64, "gid": 67},
                {"name": "kiwi_cdn", "route": cdn_b64, "gid": 48},
            ],
            "session": "xx+dOKBqL+Q=",
        });
        let pool = parse_pool(&v).expect("pool");
        assert_eq!(
            pool.session,
            vec![0xc7, 0x1f, 0x9d, 0x38, 0xa0, 0x6a, 0x2f, 0xe4]
        );
        assert_eq!(
            pool.node_by_name("kiwi_go"),
            Some(("162.14.205.62".to_string(), 9111))
        );
        // dns 里的 route 模板 `[20:24]` 必须能解出服务路由 id。
        assert_eq!(pool.dns.get("kiwi_go").map(|v| v.1), Some(0x1a8));
        assert_eq!(pool.dns.get("kiwi_cdn").map(|v| v.1), Some(0x1aa));
        // gid 48 未出现在 node 列表 → 取不到地址（封面回退静态 7955）。
        assert_eq!(pool.node_by_name("kiwi_cdn"), None);
        assert_eq!(pool.nodes.len(), 2);
        assert_eq!(
            pool.nodes_for_gid(67).len(),
            2,
            "同 gid 的多条 node 记录都要保留为候选"
        );
    }
}
