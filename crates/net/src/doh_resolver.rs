//! 走代理时的 DoH 域名解析。
//!
//! 本地系统 DNS 对部分站点（典型如 `stripchat.com`）会被污染，返回不可达的
//! 假 IP。此时即使走代理，wreq 也会先做本地解析，把假 IP 塞进 CONNECT，
//! 首包表现为 `client error (Connect) → unexpected EOF`，且**时好时坏**
//! （污染是概率性的），表现为探测偶发失败、下一轮又正常。
//!
//! 这里给「有代理」的客户端挂一个 DoH 解析器：经代理用 Cloudflare/Google
//! 的 DNS-over-HTTPS 拿真实 A 记录，带 TTL 缓存；DoH 失败才退回系统解析。
//! DoH 端点直接用 IP，不依赖任何域名解析，避免递归。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::proxy::ProxyConfig;
use crate::NetError;

/// DoH JSON 端点（直接 IP，无需解析）。
const DOH_ENDPOINTS: [&str; 2] = ["https://1.1.1.1/dns-query", "https://8.8.8.8/resolve"];
/// 解析结果缓存时长。CDN 地址短时内稳定，5 分钟足够且能挡住污染抖动。
const DOH_TTL: Duration = Duration::from_secs(300);
/// 单次 DoH 查询超时。
const DOH_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Deserialize)]
struct DohResponse {
    #[serde(rename = "Answer", default)]
    answer: Vec<DohAnswer>,
}

#[derive(Debug, Deserialize)]
struct DohAnswer {
    #[serde(rename = "type")]
    kind: u16,
    data: String,
}

/// 解析 DoH JSON 里的 IPv4 记录（`type == 1`）。
fn parse_doh_ipv4(body: &str) -> Vec<IpAddr> {
    let Ok(resp) = serde_json::from_str::<DohResponse>(body) else {
        return Vec::new();
    };
    resp.answer
        .into_iter()
        .filter(|a| a.kind == 1)
        .filter_map(|a| a.data.parse::<IpAddr>().ok())
        .filter(IpAddr::is_ipv4)
        .collect()
}

/// 解析结果缓存：host → (写入时刻, IP 列表)。
type DohCache = Arc<Mutex<HashMap<String, (Instant, Vec<IpAddr>)>>>;

/// 经代理的 DoH 解析器（实现 [`wreq::dns::Resolve`]）。
#[derive(Clone)]
pub struct DohResolver {
    client: wreq::Client,
    cache: DohCache,
}

impl DohResolver {
    /// 用与业务一致的代理构建 DoH 传输客户端。
    pub fn new(proxy: &ProxyConfig) -> Result<Self, NetError> {
        let client = wreq::Client::builder()
            .user_agent("vigilrec-doh/1")
            .timeout(DOH_TIMEOUT)
            .proxy(proxy.build_wreq()?)
            .build()
            .map_err(|e| NetError::Request(format!("构建 DoH 客户端失败 ← {e}")))?;
        Ok(Self {
            client,
            cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn cached(&self, host: &str) -> Option<Vec<IpAddr>> {
        let guard = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .get(host)
            .filter(|(at, _)| at.elapsed() < DOH_TTL)
            .map(|(_, ips)| ips.clone())
    }

    fn remember(&self, host: &str, ips: &[IpAddr]) {
        if ips.is_empty() {
            return;
        }
        let mut guard = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        guard.insert(
            host.to_string(),
            (vigilrec_config::clock::mono(), ips.to_vec()),
        );
    }

    /// 依次尝试 DoH 端点；全部失败返回空。
    async fn lookup(&self, host: &str) -> Vec<IpAddr> {
        for endpoint in DOH_ENDPOINTS {
            let url = format!("{endpoint}?name={host}&type=A");
            let Ok(resp) = self
                .client
                .get(&url)
                .header("accept", "application/dns-json")
                .send()
                .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(body) = resp.text().await else {
                continue;
            };
            let ips = parse_doh_ipv4(&body);
            if !ips.is_empty() {
                return ips;
            }
        }
        Vec::new()
    }
}

impl wreq::dns::Resolve for DohResolver {
    fn resolve(&self, name: wreq::dns::Name) -> wreq::dns::Resolving {
        let this = self.clone();
        let host = name.as_str().to_string();
        Box::pin(async move {
            if let Some(ips) = this.cached(&host) {
                let addrs = ips.into_iter().map(|ip| SocketAddr::new(ip, 0));
                return Ok(Box::new(addrs) as wreq::dns::Addrs);
            }
            let ips = this.lookup(&host).await;
            if !ips.is_empty() {
                this.remember(&host, &ips);
                let addrs = ips.into_iter().map(|ip| SocketAddr::new(ip, 0));
                return Ok(Box::new(addrs) as wreq::dns::Addrs);
            }
            // DoH 全部端点失败：**绝不退回系统解析**——本地 DNS 对目标站点
            // 很可能已被污染，退回只会连到一个假 IP，再被判成「代理连接失败」
            // 并降级直连，既暴露真实 IP 又产生假告警。这里明确报 DNS 失败。
            tracing::warn!(host = %host, "DoH 解析失败，拒绝退回可能被污染的本地 DNS");
            Err(
                Box::new(std::io::Error::other(format!("DoH 解析失败：{host}")))
                    as Box<dyn std::error::Error + Send + Sync>,
            )
        })
    }
}

/// 代理主机是域名时不能挂 DoH（解析代理自身会形成递归），只对 IP 代理启用。
pub fn proxy_can_use_doh(proxy: &ProxyConfig) -> bool {
    url::Url::parse(proxy.url.trim())
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .is_some_and(|host| host.parse::<IpAddr>().is_ok())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_ipv4_answers() {
        let body = r#"{"Status":0,"Answer":[
            {"name":"a.com","type":1,"TTL":60,"data":"104.17.118.12"},
            {"name":"a.com","type":28,"TTL":60,"data":"2606:4700::1"},
            {"name":"a.com","type":1,"TTL":60,"data":"not-an-ip"}
        ]}"#;
        let ips = parse_doh_ipv4(body);
        assert_eq!(ips, vec!["104.17.118.12".parse::<IpAddr>().unwrap()]);
    }

    #[test]
    fn rejects_garbage_body() {
        assert!(parse_doh_ipv4("<html>").is_empty());
        assert!(parse_doh_ipv4("{}").is_empty());
    }

    #[test]
    fn doh_only_for_ip_proxies() {
        assert!(proxy_can_use_doh(&ProxyConfig::new(
            "http://192.168.2.88:7893"
        )));
        assert!(!proxy_can_use_doh(&ProxyConfig::new(
            "http://proxy.local:7893"
        )));
        assert!(!proxy_can_use_doh(&ProxyConfig::new("not a url")));
    }
}
