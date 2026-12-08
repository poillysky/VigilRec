//! ECH 借用配置的 DNS 侧：公共 DoH 端点表（dns-json 与 RFC 8484 wire-format
//! 两种格式，按端点声明）、HTTPS（type 65）记录查询、`ech=` /
//! `ipv4hint=` / `ipv6hint=` 解析与「源域 × 端点」借用矩阵。

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use base64::Engine;

use crate::NetError;

/// DoH 端点的请求格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DohFlavor {
    /// Google 风格 dns-json：`?name=&type=` + `Accept: application/dns-json`
    Json,
    /// RFC 8484 wire-format：`?dns=<base64url>` + `Accept: application/dns-message`
    Wire,
    /// 两种格式都收：先 JSON，传输失败再试 wire。
    Both,
}

/// 一个 DoH 端点：URL（已含正确路径）+ 支持的请求格式。
#[derive(Debug, Clone, Copy)]
pub struct DohEndpoint {
    pub url: &'static str,
    pub flavor: DohFlavor,
}

/// 查询 HTTPS 记录用的公共 DoH 端点，按序回退。
///
/// **硬教训**（实测）：alidns 的 JSON 在 `/resolve`、wire 在 `/dns-query`；
/// 腾讯 / 360 / ODVR 对 HTTPS 型查询**只认 RFC8484 wire-format**——JSON
/// 参数直接 400。每端点必须声明 flavor，不能一律当 dns-json 打。
///
/// Cloudflare 端点在境内不可达时，由后续境内公共 DNS 与 ODVR 兜底；配置了
/// 代理时这些请求走代理客户端，首项依旧可用。
pub const DOH_ENDPOINTS: &[DohEndpoint] = &[
    DohEndpoint {
        url: "https://cloudflare-dns.com/dns-query",
        flavor: DohFlavor::Both,
    },
    DohEndpoint {
        url: "https://dns.alidns.com/resolve",
        flavor: DohFlavor::Json,
    },
    DohEndpoint {
        url: "https://dns.alidns.com/dns-query",
        flavor: DohFlavor::Wire,
    },
    DohEndpoint {
        url: "https://doh.pub/dns-query",
        flavor: DohFlavor::Wire,
    },
    DohEndpoint {
        url: "https://sm2.doh.pub/dns-query",
        flavor: DohFlavor::Wire,
    },
    DohEndpoint {
        url: "https://doh.360.cn/dns-query",
        flavor: DohFlavor::Wire,
    },
    DohEndpoint {
        url: "https://odvr.nic.cz/doh",
        flavor: DohFlavor::Wire,
    },
];

/// ECH 配置的借用源域池。
///
/// 均为实测发布 `ech=` 的 Cloudflare zone（`public_name = cloudflare-ech.com`；
/// 各 zone 的密钥份额可能不同，但都被 CF 边缘接受）。**不是按序回退**——
/// [`lookup_borrowed`] 并行取回全部可用候选，由 `clients::race_borrowed`
/// 按实测吞吐选最优 hint 地址。
///
/// hint IP 集合高度多样（104.18 / 104.20 / 104.21 / 172.66 / 172.67 多段
/// 任播对 + 2606:4700:: / 3030~3037:: 多段 v6）——竞速探活等于 40+ 条候选
/// 路由。顺序无关。
///
/// **实测排除，勿加回**：`www.shopify.com` 只发 hint 不发 `ech=`；
/// `saas.sin.fan` 的 HTTPS 应答 CNAME 到非 CF 的 singnetworkcdn。
pub const ECH_SOURCE_DOMAINS: &[&str] = &[
    "cloudflare-ech.com",
    "crypto.cloudflare.com",
    "encryptedsni.com",
    "icook.hk",
    "cm.edu.kg",
    "godotengine.org",
    "www.britannica.com",
    "www.prometheus.io",
    "www.kyocera.com",
    "celestia.org",
    "lido.fi",
    "0xcaner.top",
    "ech.digital",
];

/// 单个 DoH 请求的超时。
pub const DOH_TIMEOUT: Duration = Duration::from_secs(5);
/// 借用配置正缓存下限（ECH 公钥轮换快，太短没意义）。
pub const BORROWED_TTL_MIN: Duration = Duration::from_secs(60);
/// 借用配置正缓存上限。
pub const BORROWED_TTL_MAX: Duration = Duration::from_secs(3600);
/// 记录未给 TTL 时的默认缓存时长；竞速胜组无 TTL 时亦用。
pub const BORROWED_TTL_FALLBACK: Duration = Duration::from_secs(300);

/// 从 HTTPS 记录提取出的可借用内容：ECH 配置 + 钉接地址 + TTL。
#[derive(Debug, Clone)]
pub struct RecordExtract {
    /// `ipv4hint=` / `ipv6hint=` 钉接地址（含 `:443` 端口）。
    pub addrs: Vec<SocketAddr>,
    /// 建议缓存时长（经上下限钳制）。
    pub ttl: Duration,
    /// 记录来源的借用源域（竞速探活时作为 ECH 目标主机——本 zone 必然可
    /// 回源，不会 zone-miss）。
    pub source: String,
    /// 原始 ECHConfigList 字节：既是按密钥分组的键，也是直接喂给
    /// `SSL_set1_ech_config_list` 的负载（实测 12/13 个源域发布的是同一份
    /// CF 全网共享配置）。
    pub ech_raw: Vec<u8>,
}

/// 并行解析**全部**借用源域：每个源域各自走端点链（首个成功端点即停），
/// 返回所有可用候选——由调用方竞速探活选出最优 (ech, addrs) 组。
///
/// 候选集为空 = 借用彻底失败。
pub async fn lookup_borrowed(client: &wreq::Client) -> Vec<RecordExtract> {
    let mut set = tokio::task::JoinSet::new();
    for source in ECH_SOURCE_DOMAINS {
        let client = client.clone();
        let source = *source;
        set.spawn(async move { lookup_source(&client, source).await });
    }
    let mut out = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Some(rec)) => out.push(rec),
            // 该源所有端点传输失败或权威应答无 ech/hint → 跳过
            Ok(None) => {}
            // join 失败（panic/abort）按该源不可用处理
            Err(_) => {}
        }
    }
    out
}

/// 解析单个借用源域：按端点顺序尝试，首个拿到完整 `ech=` + hint 的端点即
/// 返回；全失败返回 `None`。
async fn lookup_source(client: &wreq::Client, source: &str) -> Option<RecordExtract> {
    for endpoint in DOH_ENDPOINTS {
        match query_endpoint(client, endpoint, source).await {
            Ok(Some(rec)) => return Some(rec),
            // 权威应答但无可用 ech/hint → 该源不可用，直接返回
            Ok(None) => break,
            Err(e) => {
                tracing::debug!(endpoint = endpoint.url, source, error = %e, "ech.dohQueryFailed");
            }
        }
    }
    None
}

/// 一条 HTTPS（type 65）记录应答：TTL + 文本表示（`1 . alpn=… ech=…`）。
#[derive(Debug, Clone)]
struct RecordAnswer {
    ttl: u64,
    data: String,
}

/// 按端点声明的格式查询并提取借用内容。
///
/// `Both` 先 JSON，传输级失败再试 wire-format；`Ok(Some)` = 完整可借用，
/// `Ok(None)` = 权威应答但不可借用，`Err` = 传输/解析失败（换下个端点）。
async fn query_endpoint(
    client: &wreq::Client,
    endpoint: &DohEndpoint,
    name: &str,
) -> Result<Option<RecordExtract>, NetError> {
    match endpoint.flavor {
        DohFlavor::Json => query_json(client, endpoint.url, name).await,
        DohFlavor::Wire => query_wire(client, endpoint.url, name).await,
        DohFlavor::Both => match query_json(client, endpoint.url, name).await {
            Err(_) => query_wire(client, endpoint.url, name).await,
            ok => ok,
        },
    }
}

async fn query_json(
    client: &wreq::Client,
    endpoint: &str,
    name: &str,
) -> Result<Option<RecordExtract>, NetError> {
    let records = fetch_https_records(client, endpoint, name).await?;
    extract_record(name, &records)
}

async fn query_wire(
    client: &wreq::Client,
    endpoint: &str,
    name: &str,
) -> Result<Option<RecordExtract>, NetError> {
    let records = fetch_wire_records(client, endpoint, name).await?;
    extract_wire_records(name, &records)
}

/// 向单个 dns-json 端点查询域名的 HTTPS 记录，只返回原始应答列表。
async fn fetch_https_records(
    client: &wreq::Client,
    endpoint: &str,
    name: &str,
) -> Result<Vec<RecordAnswer>, NetError> {
    // 查询参数均为 ASCII 安全字符（域名 + 常量），直接拼接
    let url = format!("{endpoint}?name={name}&type=HTTPS");
    let resp = client
        .get(&url)
        .header(wreq::header::ACCEPT, "application/dns-json")
        .timeout(DOH_TIMEOUT)
        .send()
        .await
        .map_err(|e| NetError::Request(format!("{url} ← {}", crate::format_send_error(&e))))?;
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| NetError::Decode(format!("dns-json 解析失败: {e}")))?;
    // dns-json 应答的 Status 即 RCODE：非 0（如 4=Not Implemented）视为传输级
    // 失败，让调用方换格式/端点重试
    if let Some(rcode) = body["Status"].as_i64() {
        if rcode != 0 {
            return Err(NetError::Decode(format!("DoH Status={rcode}")));
        }
    }

    let mut out = Vec::new();
    let empty = Vec::new();
    for ans in body["Answer"].as_array().unwrap_or(&empty) {
        // 65 = HTTPS 记录
        if ans["type"].as_u64() != Some(65) {
            continue;
        }
        let Some(data) = ans["data"].as_str() else {
            continue;
        };
        out.push(RecordAnswer {
            ttl: ans["TTL"].as_u64().unwrap_or(0),
            data: data.to_string(),
        });
    }
    Ok(out)
}

/// 从记录列表提取借用内容：需至少一条 `ech=` 且至少一个 IP hint，否则 `None`。
fn extract_record(name: &str, records: &[RecordAnswer]) -> Result<Option<RecordExtract>, NetError> {
    let mut ttl_min: Option<u64> = None;
    let mut ech_raw: Option<Vec<u8>> = None;
    let mut addrs: Vec<SocketAddr> = Vec::new();
    for rec in records {
        if rec.ttl > 0 {
            ttl_min = Some(ttl_min.map_or(rec.ttl, |m| m.min(rec.ttl)));
        }
        if ech_raw.is_none() {
            if let Some(b64) = extract_svcb_param(&rec.data, "ech=") {
                if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    if !raw.is_empty() {
                        ech_raw = Some(raw);
                    }
                }
            }
        }
        if let Some(hint) = extract_svcb_param(&rec.data, "ipv4hint=") {
            addrs.extend(
                hint.split(',')
                    .filter_map(|s| s.trim().parse::<IpAddr>().ok())
                    .map(|ip| SocketAddr::new(ip, 443)),
            );
        }
        if let Some(hint) = extract_svcb_param(&rec.data, "ipv6hint=") {
            addrs.extend(
                hint.split(',')
                    .filter_map(|s| s.trim().parse::<IpAddr>().ok())
                    .map(|ip| SocketAddr::new(ip, 443)),
            );
        }
    }

    Ok(build_extract(ech_raw, addrs, ttl_min, name))
}

/// 两种格式的共用收尾：ech 原文 + hint 地址齐全才构造 `RecordExtract`
/// （TTL 取记录最小值并钳制）。
fn build_extract(
    ech_raw: Option<Vec<u8>>,
    addrs: Vec<SocketAddr>,
    ttl_min: Option<u64>,
    source: &str,
) -> Option<RecordExtract> {
    let raw = ech_raw?;
    if addrs.is_empty() {
        return None;
    }
    // 合法性不在此校验：raw 原样进 `SSL_set1_ech_config_list`，格式非法会在
    // 握手时报错、被探活判 Bad
    let ttl = ttl_min
        .map(Duration::from_secs)
        .unwrap_or(BORROWED_TTL_FALLBACK)
        .clamp(BORROWED_TTL_MIN, BORROWED_TTL_MAX);
    Some(RecordExtract {
        addrs,
        ttl,
        source: source.to_string(),
        ech_raw: raw,
    })
}

// ---- RFC 8484 wire-format 通道 ----

/// 一条 wire-format HTTPS RR 中已解析出的借用素材。
#[derive(Debug, Clone)]
struct WireAnswer {
    ttl: u64,
    ech: Option<Vec<u8>>,
    addrs: Vec<SocketAddr>,
}

/// DNS 查询报文里固定的 16 位 ID（DoH 走 TLS 无欺骗风险，固定值只用于校验
/// 应答确属本查询）。
const WIRE_QUERY_ID: u16 = 0x5CA7;
/// DNS type HTTPS。
const QTYPE_HTTPS: u16 = 65;
/// DNS class IN。
const QCLASS_IN: u16 = 1;
/// SVCB param key：ech。
const SVC_KEY_ECH: u16 = 5;
/// SVCB param key：ipv4hint。
const SVC_KEY_IPV4HINT: u16 = 4;
/// SVCB param key：ipv6hint。
const SVC_KEY_IPV6HINT: u16 = 6;

/// 向单个 wire-format 端点查询域名的 HTTPS 记录：手工编码查询报文 →
/// `GET ?dns=<base64url>` → 解析应答里的全部 type-65 RR。
async fn fetch_wire_records(
    client: &wreq::Client,
    endpoint: &str,
    name: &str,
) -> Result<Vec<WireAnswer>, NetError> {
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(wire_query(name));
    // base64url 输出不含特殊字符，直接拼接
    let url = format!("{endpoint}?dns={encoded}");
    let resp = client
        .get(&url)
        .header(wreq::header::ACCEPT, "application/dns-message")
        .timeout(DOH_TIMEOUT)
        .send()
        .await
        .map_err(|e| NetError::Request(format!("{url} ← {}", crate::format_send_error(&e))))?;
    let body = resp
        .bytes()
        .await
        .map_err(|e| NetError::Request(format!("读 DNS 应答失败 ← {e}")))?;
    parse_dns_message(&body)
}

/// 编码最小 DNS 查询报文：header（RD 位置位、QD=1）+ 一个 type-65 question。
fn wire_query(name: &str) -> Vec<u8> {
    let mut q = Vec::with_capacity(name.len() + 18);
    q.extend_from_slice(&WIRE_QUERY_ID.to_be_bytes());
    q.extend_from_slice(&0x0100u16.to_be_bytes()); // flags: RD
    q.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    q.extend_from_slice(&[0u8; 6]); // AN/NS/AR = 0
    for label in name.split('.') {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0); // root
    q.extend_from_slice(&QTYPE_HTTPS.to_be_bytes());
    q.extend_from_slice(&QCLASS_IN.to_be_bytes());
    q
}

/// 顺序跳过一个 DNS 域名并返回其结束位置。
///
/// 压缩指针（`0xC0`）合法地终止域名——只跳 2 字节不展开（应答里的
/// owner name 常是指向 question 的指针，展开没有意义）。
fn skip_name(msg: &[u8], mut pos: usize) -> Option<usize> {
    loop {
        let b = *msg.get(pos)?;
        if b == 0 {
            return Some(pos + 1);
        }
        if b & 0xC0 == 0xC0 {
            return (pos + 2 <= msg.len()).then_some(pos + 2);
        }
        if b & 0xC0 != 0 {
            return None; // 非法标签位模式
        }
        pos += 1 + b as usize;
        if pos > msg.len() {
            return None;
        }
    }
}

/// 解析 DNS 应答报文：校验 ID 回显与 QR/RCODE，跳过 question 区，收集
/// answer 区全部 type-65 RR（TTL + 解析后的 SVCB 借用素材）。
fn parse_dns_message(msg: &[u8]) -> Result<Vec<WireAnswer>, NetError> {
    let id = WIRE_QUERY_ID.to_be_bytes();
    if msg.len() < 12 || msg[0] != id[0] || msg[1] != id[1] || msg[2] & 0x80 == 0 {
        return Err(NetError::Decode("非 DNS 应答".into()));
    }
    let rcode = msg[3] & 0x0F;
    let qdcount = u16::from_be_bytes([msg[4], msg[5]]) as usize;
    let ancount = u16::from_be_bytes([msg[6], msg[7]]) as usize;
    // 怪癖宽容：doh.360.cn 实测返回 RCODE=5(REFUSED) 却仍带完整应答——
    // 有答案就解析，空答案的非零 RCODE（SERVFAIL/REFUSED）才算失败
    if rcode != 0 && ancount == 0 {
        return Err(NetError::Decode(format!("DNS RCODE={rcode}")));
    }
    let mut pos = 12;
    for _ in 0..qdcount {
        pos = skip_name(msg, pos)
            .and_then(|p| (p + 4 <= msg.len()).then_some(p + 4)) // + QTYPE/QCLASS
            .ok_or_else(|| NetError::Decode("DNS question 截断".into()))?;
    }
    let mut out = Vec::new();
    for _ in 0..ancount {
        let Some(rh) = skip_name(msg, pos) else { break };
        if rh + 10 > msg.len() {
            break;
        }
        let rtype = u16::from_be_bytes([msg[rh], msg[rh + 1]]);
        let ttl_bytes: [u8; 4] = msg[rh + 4..rh + 8]
            .try_into()
            .map_err(|_| NetError::Decode("DNS TTL 截断".into()))?;
        let ttl = u32::from_be_bytes(ttl_bytes) as u64;
        let rdlen = u16::from_be_bytes([msg[rh + 8], msg[rh + 9]]) as usize;
        let rd_start = rh + 10;
        if rd_start + rdlen > msg.len() {
            break;
        }
        if rtype == QTYPE_HTTPS {
            let (ech, addrs) = parse_svcb_rdata(&msg[rd_start..rd_start + rdlen]);
            out.push(WireAnswer { ttl, ech, addrs });
        }
        pos = rd_start + rdlen;
    }
    Ok(out)
}

/// 解析一条 SVCB RDATA：`priority(2)` + `target_name` + svcparams 列表，
/// 只提取 `ech`(key 5) 与 `ipv4hint`/`ipv6hint`(key 4/6)。
fn parse_svcb_rdata(rd: &[u8]) -> (Option<Vec<u8>>, Vec<SocketAddr>) {
    let mut ech = None;
    let mut addrs = Vec::new();
    let Some(mut pos) = skip_name(rd, 2) else {
        return (ech, addrs);
    };
    while pos + 4 <= rd.len() {
        let key = u16::from_be_bytes([rd[pos], rd[pos + 1]]);
        let len = u16::from_be_bytes([rd[pos + 2], rd[pos + 3]]) as usize;
        pos += 4;
        if pos + len > rd.len() {
            break;
        }
        let val = &rd[pos..pos + len];
        match key {
            SVC_KEY_IPV4HINT => {
                for c in val.as_chunks::<4>().0 {
                    addrs.push(SocketAddr::new(
                        IpAddr::V4(std::net::Ipv4Addr::from(*c)),
                        443,
                    ));
                }
            }
            SVC_KEY_IPV6HINT => {
                for c in val.as_chunks::<16>().0 {
                    addrs.push(SocketAddr::new(
                        IpAddr::V6(std::net::Ipv6Addr::from(*c)),
                        443,
                    ));
                }
            }
            SVC_KEY_ECH if ech.is_none() && !val.is_empty() => ech = Some(val.to_vec()),
            _ => {}
        }
        pos += len;
    }
    (ech, addrs)
}

/// wire 应答列表 → 借用内容：逻辑同 [`extract_record`]，只是数据已是解析好
/// 的二进制而非文本表示。
fn extract_wire_records(
    name: &str,
    records: &[WireAnswer],
) -> Result<Option<RecordExtract>, NetError> {
    let mut ttl_min: Option<u64> = None;
    let mut ech_raw: Option<Vec<u8>> = None;
    let mut addrs: Vec<SocketAddr> = Vec::new();
    for rec in records {
        if rec.ttl > 0 {
            ttl_min = Some(ttl_min.map_or(rec.ttl, |m| m.min(rec.ttl)));
        }
        if ech_raw.is_none() {
            if let Some(raw) = &rec.ech {
                ech_raw = Some(raw.clone());
            }
        }
        addrs.extend(rec.addrs.iter().copied());
    }
    Ok(build_extract(ech_raw, addrs, ttl_min, name))
}

/// 从 HTTPS 记录的文本表示中提取某个 SvcParam 值（形如 `key="..."`，
/// 兼容不带引号的形式——dns-json 各家实现不一）。
fn extract_svcb_param<'a>(data: &'a str, key: &str) -> Option<&'a str> {
    let pos = data.find(key)? + key.len();
    let rest = &data[pos..];
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        return Some(&quoted[..end]);
    }
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    Some(&rest[..end]).filter(|s| !s.is_empty())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn endpoint_table_has_expected_flavors() {
        assert_eq!(DOH_ENDPOINTS.len(), 7);
        assert_eq!(DOH_ENDPOINTS[0].flavor, DohFlavor::Both);
        // alidns 两条：JSON 在 /resolve、wire 在 /dns-query
        assert_eq!(DOH_ENDPOINTS[1].url, "https://dns.alidns.com/resolve");
        assert_eq!(DOH_ENDPOINTS[1].flavor, DohFlavor::Json);
        assert_eq!(DOH_ENDPOINTS[2].url, "https://dns.alidns.com/dns-query");
        assert_eq!(DOH_ENDPOINTS[2].flavor, DohFlavor::Wire);
        // 腾讯/360/ODVR 对 HTTPS 型查询只认 wire
        for e in &DOH_ENDPOINTS[3..] {
            assert_eq!(e.flavor, DohFlavor::Wire, "{} 必须走 wire", e.url);
        }
    }

    #[test]
    fn source_domain_pool_matches_measured_set() {
        assert_eq!(ECH_SOURCE_DOMAINS.len(), 13);
        assert_eq!(ECH_SOURCE_DOMAINS[0], "cloudflare-ech.com");
        assert!(ECH_SOURCE_DOMAINS.contains(&"ech.digital"));
        // 实测排除项不得回归
        assert!(!ECH_SOURCE_DOMAINS.contains(&"www.shopify.com"));
        assert!(!ECH_SOURCE_DOMAINS.contains(&"saas.sin.fan"));
    }

    #[test]
    fn extract_svcb_param_handles_quoted_and_bare() {
        let data = r#"1 . alpn="h2,h3" ech="AEX+DQBB" ipv4hint=104.18.0.1,104.18.0.2"#;
        assert_eq!(extract_svcb_param(data, "ech="), Some("AEX+DQBB"));
        assert_eq!(
            extract_svcb_param(data, "ipv4hint="),
            Some("104.18.0.1,104.18.0.2")
        );
        assert_eq!(extract_svcb_param(data, "alpn="), Some("h2,h3"));
        assert_eq!(extract_svcb_param(data, "missing="), None);
    }

    #[test]
    fn extract_record_needs_both_ech_and_hint() {
        // 只有 ech 没有 hint → 不可借用
        let only_ech = vec![RecordAnswer {
            ttl: 300,
            data: r#"1 . ech="AEX+DQBB""#.to_string(),
        }];
        assert!(extract_record("a.b", &only_ech).unwrap().is_none());

        // 只有 hint 没有 ech → 不可借用（www.shopify.com 就是这样）
        let only_hint = vec![RecordAnswer {
            ttl: 300,
            data: "1 . ipv4hint=104.18.0.1".to_string(),
        }];
        assert!(extract_record("a.b", &only_hint).unwrap().is_none());

        // 齐全 → 可借用，TTL 取最小并钳制
        let both = vec![
            RecordAnswer {
                ttl: 900,
                data: r#"1 . ech="AEX+DQBB" ipv4hint=104.18.0.1"#.to_string(),
            },
            RecordAnswer {
                ttl: 120,
                data: "1 . ipv4hint=104.20.0.1".to_string(),
            },
        ];
        let rec = extract_record("a.b", &both).unwrap().unwrap();
        assert_eq!(rec.ttl, Duration::from_secs(120));
        assert_eq!(rec.source, "a.b");
        assert_eq!(rec.addrs.len(), 2);
        assert!(rec.addrs.iter().all(|a| a.port() == 443));
    }

    #[test]
    fn ttl_is_clamped() {
        let mk = |ttl: u64| {
            vec![RecordAnswer {
                ttl,
                data: r#"1 . ech="AEX+DQBB" ipv4hint=1.2.3.4"#.to_string(),
            }]
        };
        // 太短 → 抬到下限
        assert_eq!(
            extract_record("a.b", &mk(5)).unwrap().unwrap().ttl,
            BORROWED_TTL_MIN
        );
        // 太长 → 压到上限
        assert_eq!(
            extract_record("a.b", &mk(99999)).unwrap().unwrap().ttl,
            BORROWED_TTL_MAX
        );
        // 无 TTL → 回落默认
        let no_ttl = vec![RecordAnswer {
            ttl: 0,
            data: r#"1 . ech="AEX+DQBB" ipv4hint=1.2.3.4"#.to_string(),
        }];
        assert_eq!(
            extract_record("a.b", &no_ttl).unwrap().unwrap().ttl,
            BORROWED_TTL_FALLBACK
        );
    }

    /// 查询报文必须是合法的最小 DNS 报文：ID + RD 位 + QD=1 + 单个 type-65
    /// question。
    #[test]
    fn wire_query_is_well_formed() {
        let q = wire_query("cloudflare-ech.com");
        assert_eq!(&q[0..2], &WIRE_QUERY_ID.to_be_bytes());
        assert_eq!(&q[2..4], &0x0100u16.to_be_bytes(), "RD 位必须置位");
        assert_eq!(&q[4..6], &1u16.to_be_bytes(), "QDCOUNT=1");
        assert_eq!(&q[6..12], &[0u8; 6], "AN/NS/AR 必须为 0");
        // 末尾是 QTYPE=65 + QCLASS=1
        assert_eq!(&q[q.len() - 4..q.len() - 2], &QTYPE_HTTPS.to_be_bytes());
        assert_eq!(&q[q.len() - 2..], &QCLASS_IN.to_be_bytes());
        // 域名逐标签编码
        assert_eq!(q[12], 14); // "cloudflare-ech" 标签长度
    }

    /// 构造一个含 HTTPS(65) RR 的应答报文，验证解析链路端到端。
    fn build_response(ech: &[u8], v4: &[Ipv4Addr], ttl: u32) -> Vec<u8> {
        let mut m = Vec::new();
        m.extend_from_slice(&WIRE_QUERY_ID.to_be_bytes());
        m.extend_from_slice(&0x8180u16.to_be_bytes()); // QR + RD + RA
        m.extend_from_slice(&1u16.to_be_bytes()); // QD
        m.extend_from_slice(&1u16.to_be_bytes()); // AN
        m.extend_from_slice(&[0u8; 4]); // NS/AR
                                        // question: 指向自身名字的普通标签编码
        for label in ["a", "b"] {
            m.push(label.len() as u8);
            m.extend_from_slice(label.as_bytes());
        }
        m.push(0);
        m.extend_from_slice(&QTYPE_HTTPS.to_be_bytes());
        m.extend_from_slice(&QCLASS_IN.to_be_bytes());
        // answer: owner 用压缩指针指向 question
        m.extend_from_slice(&[0xC0, 0x0C]);
        m.extend_from_slice(&QTYPE_HTTPS.to_be_bytes());
        m.extend_from_slice(&QCLASS_IN.to_be_bytes());
        m.extend_from_slice(&ttl.to_be_bytes());
        // RDATA: priority + target(".") + params
        let mut rd = Vec::new();
        rd.extend_from_slice(&1u16.to_be_bytes());
        rd.push(0); // target = root
        if !ech.is_empty() {
            rd.extend_from_slice(&SVC_KEY_ECH.to_be_bytes());
            rd.extend_from_slice(&(ech.len() as u16).to_be_bytes());
            rd.extend_from_slice(ech);
        }
        if !v4.is_empty() {
            rd.extend_from_slice(&SVC_KEY_IPV4HINT.to_be_bytes());
            rd.extend_from_slice(&((v4.len() * 4) as u16).to_be_bytes());
            for ip in v4 {
                rd.extend_from_slice(&ip.octets());
            }
        }
        m.extend_from_slice(&(rd.len() as u16).to_be_bytes());
        m.extend_from_slice(&rd);
        m
    }

    #[test]
    fn parse_wire_response_end_to_end() {
        let ech = vec![0xFE, 0x0D, 0x00, 0x01];
        let v4 = [Ipv4Addr::new(104, 18, 0, 1), Ipv4Addr::new(104, 20, 0, 1)];
        let msg = build_response(&ech, &v4, 600);
        let answers = parse_dns_message(&msg).unwrap();
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].ttl, 600);
        assert_eq!(answers[0].ech.as_deref(), Some(ech.as_slice()));
        assert_eq!(answers[0].addrs.len(), 2);
        assert_eq!(answers[0].addrs[0].port(), 443);

        // 完整借用链路
        let rec = extract_wire_records("a.b", &answers).unwrap().unwrap();
        assert_eq!(rec.ech_raw, ech);
        assert_eq!(rec.ttl, Duration::from_secs(600));
    }

    #[test]
    fn parse_rejects_non_response() {
        assert!(parse_dns_message(b"short").is_err());
        // QR 位未置位 = 不是应答
        let mut q = wire_query("a.b");
        q[2] &= 0x7F;
        assert!(parse_dns_message(&q).is_err());
    }

    /// doh.360.cn 实测怪癖：RCODE=5(REFUSED) 但带完整应答——必须照常解析。
    #[test]
    fn parse_tolerates_nonzero_rcode_with_answers() {
        let ech = vec![0xFE, 0x0D];
        let mut msg = build_response(&ech, &[Ipv4Addr::new(1, 2, 3, 4)], 60);
        msg[3] = (msg[3] & 0xF0) | 5; // RCODE=REFUSED
        let answers = parse_dns_message(&msg).unwrap();
        assert_eq!(answers.len(), 1);

        // 但空答案 + 非零 RCODE 必须判失败
        let mut empty = build_response(&[], &[], 0);
        empty[7] = 0; // ANCOUNT=0
        empty[3] = (empty[3] & 0xF0) | 2; // SERVFAIL
        assert!(parse_dns_message(&empty).is_err());
    }

    #[test]
    fn skip_name_handles_pointer_and_labels() {
        let buf = b"\x01a\x00rest";
        assert_eq!(skip_name(buf, 0), Some(3));
        // 压缩指针只跳 2 字节
        let ptr = [0xC0u8, 0x0C];
        assert_eq!(skip_name(&ptr, 0), Some(2));
        assert_eq!(skip_name(b"\x01a", 0), None, "截断必须返回 None");
    }
}
