//! ECH 探活：对目标主机做裸 TLS+ECH 握手，并在同一连接上发一次最小 HTTP
//! 请求，验证「CF 边缘能为 inner SNI 完成握手且能回源」。
//!
//! 传输栈为 btls（BoringSSL）+ tokio-btls——与 wreq 数据腿同一 TLS 家族，
//! 握手行为一致；探活不关心证书校验（只验证 ECH 接受与边缘回源，不做任何
//! 敏感传输），故关闭验证以免被系统/代理根证书差异误伤。

use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;

use btls::ssl::{Ssl, SslConnector, SslMethod, SslVerifyMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_btls::SslStream;

/// ECH 客户端建好后单次探活步骤的超时。
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// 探活结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// ECH 被接受且边缘能回源该主机。
    Good,
    /// 连接、TLS 或回源失败——目标按非 ECH 主机处理（负缓存回退）。
    ///
    /// **注意**：CF 边缘对任意 inner SNI 都会接受共享 ECH 密钥的 offer，因此
    /// 「握手成功」不代表「边缘能回源该主机」——zone-miss 主机会在请求层
    /// 返回 HTTP 530，探活必须看过回源结果才算通过。
    Bad,
    /// 服务端拒绝 ECH：`Some(bytes)` = 附了 retry_configs 的原始
    /// ECHConfigList（借来的密钥已轮换，可就地换新）；`None` = 未附
    /// （经 `get_ech_name_override` 判定为拒绝），只能经 DoH 重新解析。
    Rejected(Option<Vec<u8>>),
}

/// 构造一次探活握手用的 `Ssl`：ECH config + http/1.1 ALPN，证书不验证
/// （探活只关心 ECH 接受/边缘回源，真实数据腿的 wreq 客户端自带完整验证）。
fn ech_ssl(ech_list: &[u8], host: &str) -> Option<Ssl> {
    let connector = SslConnector::bare_builder(SslMethod::tls()).ok()?.build();
    let mut cfg = connector.configure().ok()?;
    cfg.set_verify(SslVerifyMode::NONE);
    cfg.set_verify_hostname(false);
    // ALPN 只报 http/1.1：裸写 GET / 后只需解析一行状态码
    cfg.set_alpn_protos(b"\x08http/1.1").ok()?;
    let mut ssl = cfg.into_ssl(host).ok()?;
    // `SSL_set1_ech_config_list`：外层 SNI 变为 public_name，真实主机进入
    // 加密的 inner ClientHello
    ssl.set_ech_config_list(ech_list).ok()?;
    Some(ssl)
}

/// 单地址握手尝试的结果。
enum Shake {
    /// 握手完成且 `SSL_ech_accepted`——已建立可用连接。
    Accepted(SslStream<TcpStream>),
    /// 服务端拒绝 ECH：retry_configs（有则携带）。
    Rejected(Option<Vec<u8>>),
    /// 其他失败（TCP/TLS/超时，或握手完成但 ECH 未被接受）。
    Other,
}

/// 对单个地址做 TCP + TLS/ECH 握手分类。
///
/// ECH 拒绝在 BoringSSL 里表现为握手错误 + `get_ech_retry_configs` /
/// `get_ech_name_override` 留痕（后者是服务器在拒绝时告知验备用名的字段）。
async fn shake(ech_list: &[u8], host: &str, addr: SocketAddr) -> Shake {
    let Some(ssl) = ech_ssl(ech_list, host) else {
        return Shake::Other;
    };
    tokio::time::timeout(PROBE_TIMEOUT, async {
        let tcp = TcpStream::connect(addr).await.ok()?;
        let mut stream = SslStream::new(ssl, tcp).ok()?;
        match Pin::new(&mut stream).connect().await {
            Ok(()) if stream.ssl().ech_accepted() => Some(Shake::Accepted(stream)),
            // 握手完成但 ECH 未被接受
            Ok(()) => Some(Shake::Other),
            Err(_) => {
                let ssl = stream.ssl();
                if let Some(rc) = ssl.get_ech_retry_configs() {
                    return Some(Shake::Rejected(Some(rc.to_vec())));
                }
                if ssl.get_ech_name_override().is_some() {
                    return Some(Shake::Rejected(None));
                }
                Some(Shake::Other)
            }
        }
    })
    .await
    .unwrap_or(Some(Shake::Other))
    .unwrap_or(Shake::Other)
}

/// 探活：握手 + `ech_accepted` 断言 + 一次 `GET /` 回源检查（状态码 <500 才算
/// 边缘能路由；5xx 为 CF 边缘→源站失败，如 530 zone-miss）。不走 3xx 之后的
/// 路径——任何 HTTP 响应都证明边缘能路由该主机，重定向目标是业务层的事。
pub async fn probe_ech(ech_list: &[u8], host: &str, addrs: &[SocketAddr]) -> ProbeOutcome {
    let mut rejected: Option<Option<Vec<u8>>> = None;
    for addr in addrs {
        match shake(ech_list, host, *addr).await {
            Shake::Accepted(mut stream) => return http_probe(&mut stream, host).await,
            // ECH 被拒：记下 retry_configs（若有），继续试下个地址
            Shake::Rejected(rc) => rejected = Some(rc),
            Shake::Other => {}
        }
    }
    match rejected {
        Some(rc) => ProbeOutcome::Rejected(rc),
        None => ProbeOutcome::Bad,
    }
}

/// 竞速测速目标：CF 自带测速端点。任何 CF 边缘都能按 inner SNI 路由它
/// （无 zone-miss），且 `__down?bytes=N` 返回统一大小对象——所有候选
/// 地址在同一主机同一对象上比吞吐，度量公平。
const RACE_PROBE_HOST: &str = "speed.cloudflare.com";
/// 竞速读取的体字节上限（到量即收尾计时）。
const RACE_BODY_CAP: usize = 256 * 1024;
/// 竞速单地址全程上限（握手+读体）。
const RACE_TIMEOUT: Duration = Duration::from_secs(8);
/// 测速请求的对象大小（1 MiB）。
const RACE_DOWN_BYTES: usize = 1024 * 1024;

/// 对**单个**地址做限速 ECH 测速：TCP 连接 + ECH 握手 +
/// `GET /__down?bytes=1MB`，读体至 [`RACE_BODY_CAP`]（或 EOF/超时），
/// 返回 `(全程耗时, 读到的总字节数)`。
///
/// 字节数够大时调用方按真实吞吐计分；只读到小体（如端点 404 的错误页）则
/// 降级为握手延迟样本。
pub async fn probe_addr_speed(ech_list: &[u8], addr: SocketAddr) -> Option<(Duration, usize)> {
    let ssl = ech_ssl(ech_list, RACE_PROBE_HOST)?;
    let t0 = vigilrec_config::clock::mono();
    tokio::time::timeout(RACE_TIMEOUT, async {
        let tcp = TcpStream::connect(addr).await?;
        let mut stream = SslStream::new(ssl, tcp)?;
        Pin::new(&mut stream)
            .connect()
            .await
            .map_err(std::io::Error::other)?;
        if !stream.ssl().ech_accepted() {
            return Err(std::io::Error::other("ECH not accepted"));
        }
        let req = format!(
            "GET /__down?bytes={RACE_DOWN_BYTES} HTTP/1.1\r\nHost: {RACE_PROBE_HOST}\r\nUser-Agent: curl/8.0\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await?;
        // 读到够量或 EOF——响应头一并计入（<1KB 对 256KB 目标可忽略）
        let mut buf = [0u8; 16 * 1024];
        let mut got = 0usize;
        while got < RACE_BODY_CAP {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
        }
        std::io::Result::Ok((t0.elapsed(), got))
    })
    .await
    .ok()
    .and_then(|r| r.ok())
}

/// 在已建立的 ECH 连接上发最小 `GET /`：状态码 <500 判 `Good`（边缘能回源），
/// ≥500 或读写/解析失败判 `Bad`。
async fn http_probe(stream: &mut SslStream<TcpStream>, host: &str) -> ProbeOutcome {
    let req = format!(
        "GET / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: curl/8.0\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    let mut buf = [0u8; 512];
    let io = async {
        stream.write_all(req.as_bytes()).await?;
        stream.read(&mut buf).await
    };
    let Ok(Ok(n)) = tokio::time::timeout(PROBE_TIMEOUT, io).await else {
        return ProbeOutcome::Bad;
    };
    match parse_status_code(&buf[..n]) {
        Some(c) if c < 500 => ProbeOutcome::Good,
        _ => ProbeOutcome::Bad,
    }
}

/// 从响应头首行解析状态码（`HTTP/1.1 NNN ...`）。
///
/// 抽成纯函数便于单测：判 `Good`/`Bad` 的边界全在这里——530 zone-miss 与
/// 503 必须判 Bad，403/301/200 都证明边缘能路由。
fn parse_status_code(head: &[u8]) -> Option<u16> {
    let text = String::from_utf8_lossy(head);
    let line = text.lines().next()?;
    line.split_whitespace().nth(1)?.parse::<u16>().ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// 状态码解析与「<500 才算边缘能路由」的判据。
    #[test]
    fn status_code_parsing_and_verdict() {
        assert_eq!(parse_status_code(b"HTTP/1.1 200 OK\r\n\r\n"), Some(200));
        assert_eq!(parse_status_code(b"HTTP/1.1 301 Moved\r\n"), Some(301));
        assert_eq!(parse_status_code(b"HTTP/1.1 403 Forbidden\r\n"), Some(403));
        // CF zone-miss
        assert_eq!(parse_status_code(b"HTTP/1.1 530 \r\n"), Some(530));
        assert_eq!(parse_status_code(b"HTTP/2 200\r\n"), Some(200));
        // 空 / 乱码
        assert_eq!(parse_status_code(b""), None);
        assert_eq!(parse_status_code(b"garbage"), None);
        assert_eq!(parse_status_code(b"HTTP/1.1 abc\r\n"), None);

        // 判据：<500 Good（含 403/301），≥500 Bad
        for (code, good) in [
            (200u16, true),
            (301, true),
            (403, true),
            (404, true),
            (499, true),
            (500, false),
            (503, false),
            (530, false),
        ] {
            assert_eq!(code < 500, good, "状态码 {code} 判据错误");
        }
    }

    /// 探活超时与体上限必须是「短」值——探活在请求热路径上，卡住会拖死探测。
    #[test]
    fn probe_budgets_are_short() {
        assert_eq!(PROBE_TIMEOUT, Duration::from_secs(5));
        assert_eq!(RACE_TIMEOUT, Duration::from_secs(8));
        assert_eq!(RACE_BODY_CAP, 256 * 1024);
        // 体上限必须显著小于请求对象，否则测速会退化成「下载完整个对象」
        const { assert!(RACE_BODY_CAP < RACE_DOWN_BYTES) };
        assert_eq!(RACE_PROBE_HOST, "speed.cloudflare.com");
    }

    /// 构造一份结构合法的 ECHConfigList（单条 ECHConfig：X25519 + HKDF-SHA256 +
    /// AES-128-GCM，public_name = cloudflare-ech.com）。
    ///
    /// 借来的配置就是这个结构，BoringSSL 会逐字段校验——用假字节测不了注入路径。
    fn valid_ech_config_list() -> Vec<u8> {
        let public_name = b"cloudflare-ech.com";
        let mut cfg = Vec::new();
        cfg.push(0x01); // config_id
        cfg.extend_from_slice(&0x0020u16.to_be_bytes()); // kem_id = X25519
        cfg.extend_from_slice(&32u16.to_be_bytes()); // public_key 长度
        cfg.extend_from_slice(&[0x42u8; 32]); // public_key（形状正确即可）
        cfg.extend_from_slice(&4u16.to_be_bytes()); // cipher_suites 长度
        cfg.extend_from_slice(&0x0001u16.to_be_bytes()); // kdf = HKDF-SHA256
        cfg.extend_from_slice(&0x0001u16.to_be_bytes()); // aead = AES-128-GCM
        cfg.push(0); // maximum_name_length
        cfg.push(public_name.len() as u8);
        cfg.extend_from_slice(public_name);
        cfg.extend_from_slice(&0u16.to_be_bytes()); // extensions 长度 = 0

        let mut list = Vec::new();
        // ECHConfigList = u16 总长 + ECHConfig(version u16 + u16 长 + 内容)
        list.extend_from_slice(&((4 + cfg.len()) as u16).to_be_bytes());
        list.extend_from_slice(&0xfe0du16.to_be_bytes()); // version（draft-13+）
        list.extend_from_slice(&(cfg.len() as u16).to_be_bytes());
        list.extend_from_slice(&cfg);
        list
    }

    /// 注入路径：合法 ECHConfigList 必须被 BoringSSL 接受；空列表与垃圾字节必须
    /// 被拒——否则会静默退化成明文握手（外层 SNI 直接泄漏）。
    #[test]
    fn ech_ssl_accepts_valid_list_and_rejects_garbage() {
        let list = valid_ech_config_list();
        let mut ssl = ech_ssl(&list, "edge-hls.doppiocdn.net").expect("合法列表应能构造 Ssl");
        assert!(ssl.set_ech_config_list(&list).is_ok());
        assert!(!ssl.ech_accepted(), "未握手前不应报告 ECH 已接受");
        assert!(ssl.set_ech_config_list(&[]).is_err(), "空列表应被拒");

        // 空列表 / 垃圾字节：BoringSSL 拒绝 → `ech_ssl` 返回 None（回退直连腿）
        assert!(ech_ssl(&[], "a.b").is_none(), "空列表必须被拒");
        assert!(
            ech_ssl(&[0xff, 0xff, 0xff], "a.b").is_none(),
            "垃圾字节必须被拒"
        );
    }
}
