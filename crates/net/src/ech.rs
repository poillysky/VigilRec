//! ECH（Encrypted Client Hello）——**借用式**实现。
//!
//! 与浏览器标准模式（查目标自身的 HTTPS 记录）不同，这里参照 DoH-ECH-Demo
//! 的思路：
//!
//! - 从固定的 Cloudflare ECH 源域（`cloudflare-ech.com` 等）查 HTTPS 记录，
//!   借来 `ECHConfigList`（`public_name = cloudflare-ech.com`，CF 全网共享
//!   同一份密钥对）和 `ipv4hint`（CF 任播 IP）。
//! - 该配置对所有 Cloudflare 接入的目标主机通用：TLS `ServerName` 仍是目标
//!   主机，真实 SNI 随 inner ClientHello 公钥加密，链路上只能看到
//!   `cloudflare-ech.com`；连接经 `resolve_to_addrs` 钉到 CF IP，顺带免疫
//!   目标域名的 DNS 污染（无需再解析目标 A 记录）。
//! - 目标不在支持 ECH 的边缘（非 Cloudflare 等）时握手必败——构建后先发一次
//!   轻量探活，失败按负缓存标记为无 ECH 通道：调用方回退普通客户端
//!   （机会性增强，不会更差）。
//!
//! **为什么必须借配置**：多 TLD CDN 主机（`edge-hls.doppiocdn.net` 之类）
//! 根本没有自己的 `ech=` 记录，查目标自身 HTTPS 记录这条路在反爬 CDN 上
//! 形同虚设。
//!
//! 子模块：
//! - [`doh`]：公共 DoH 端点、HTTPS(type 65) 记录查询、`ech=`/`ipv*`hint` 解析
//!   与「源域 × 端点」借用矩阵
//! - [`clients`]：按主机名缓存的 ECH 客户端集合——借用配置槽位、逐主机探活、
//!   负缓存回退（fail-open）、SWR、边缘重掷
//! - [`probe`]：裸 TLS+ECH 握手探活与竞速测速

pub mod clients;
pub mod doh;
pub mod probe;

pub use clients::{ech_tls_options, EchByLeg, EchClients, EchPool, EchTarget};
pub use doh::{DOH_ENDPOINTS, ECH_SOURCE_DOMAINS};
pub use probe::ProbeOutcome;
