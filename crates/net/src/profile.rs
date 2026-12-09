//! 客户端指纹档（L2 §5.2）：wreq(BoringSSL) + `wreq-util` 模拟档。
//!
//! **核心不变量：指纹不分叉。** 直连腿与 ECH 腿走同一套栈，ECH 腿只是额外注入
//! `TlsOptions.ech_config_list` 并把目标主机钉到 CF 任播 IP——TLS(JA3/JA4)、
//! H2(Akamai)、头序、UA 全部一致。UA 与 TLS 指纹不匹配本身就是 bot 信号，
//! 因此 UA 从模拟档同版本常量里取，不允许调用方另行覆盖成别的版本。

use std::time::Duration;

use crate::proxy::ProxyLeg;
use crate::NetError;

/// Chrome149 的 UA 全文（与 [`BrowserEmulation::Chrome149`] 同版本）。
///
/// 取自 `wreq-util` 的 `chrome_149` 档 Windows 变体（`emulate/profile/chrome.rs`
/// 的 `v149` 生成器），保证 UA 与 TLS/H2 指纹版本一致。
pub const CHROME149_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36";

/// Safari 26.4 的 UA 全文（macOS）。
pub const SAFARI26_4_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.4 Safari/605.1.15";

/// Firefox 151 的 UA 全文（Windows）。
pub const FIREFOX151_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:151.0) Gecko/20100101 Firefox/151.0";

/// 浏览器模拟档（TLS + H2 + 头序指纹的组合）。
///
/// `wreq-util` 的 `Emulation` 枚举有 60+ 变体，本项目只开放三个稳定档：配置
/// `net.browser_profile` 只接受 `chrome` / `safari` / `firefox`，避免把库的
/// 全量版本号泄漏成配置面。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrowserEmulation {
    /// Chrome 149（默认档；与 `Emulation::Chrome149` 一致）。
    #[default]
    Chrome149,
    /// Safari 26.4。
    Safari26_4,
    /// Firefox 151。
    Firefox151,
}

impl BrowserEmulation {
    /// 从配置串解析（大小写不敏感）。未知值落默认 Chrome 档——配置校验已在
    /// L0 `validate` 拦过一次，这里只做容错兜底，不产生第二种失败路径。
    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "safari" => Self::Safari26_4,
            "firefox" => Self::Firefox151,
            _ => Self::Chrome149,
        }
    }

    /// 该档的 `wreq-util` 档位值（`Profile` 枚举）。
    pub fn to_util(self) -> wreq_util::Profile {
        match self {
            Self::Chrome149 => wreq_util::Emulation::Chrome149,
            Self::Safari26_4 => wreq_util::Emulation::Safari26_4,
            Self::Firefox151 => wreq_util::Emulation::Firefox151,
        }
    }

    /// 该档对应的 UA（必须与指纹同版本）。
    pub fn user_agent(self) -> &'static str {
        match self {
            Self::Chrome149 => CHROME149_UA,
            Self::Safari26_4 => SAFARI26_4_UA,
            Self::Firefox151 => FIREFOX151_UA,
        }
    }

    /// 配置口径名（`chrome` / `safari` / `firefox`）。
    pub fn as_name(self) -> &'static str {
        match self {
            Self::Chrome149 => "chrome",
            Self::Safari26_4 => "safari",
            Self::Firefox151 => "firefox",
        }
    }

    /// 该档的完整 `wreq::Emulation`（TLS + H1 + H2 + 头序）。
    fn into_wreq(self) -> wreq::Emulation {
        wreq::IntoEmulation::into_emulation(self.to_util())
    }
}

/// 单条代理腿的 cookie jar 策略。
///
/// wreq 的 cookie store 是 client 级状态；分腿语义要求每条腿各自持有，不能把
/// Api 腿的登录态串到 Cdn/Browse 腿。默认按腿推导——只有 Api 腿带进程内内存
/// jar（跨轮询复用、进程退出即丢）；`Off` 用于显式关闭，包括关掉 Api 腿。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CookieJarPolicy {
    /// 不启用 cookie store（wreq 默认行为）。
    #[default]
    Off,
    /// 启用每 client 独立的内存 cookie jar（不落盘、不跨腿共享）。
    InMemory,
}

impl CookieJarPolicy {
    /// 按代理腿推导默认策略：Api 腿需要跨状态轮询复用 cookie，其余腿无状态。
    pub fn for_leg(leg: ProxyLeg) -> Self {
        if leg == ProxyLeg::Api {
            Self::InMemory
        } else {
            Self::Off
        }
    }

    /// 显式关闭（用于允许调用方关掉 Api 腿的 jar）。
    pub fn disabled() -> Self {
        Self::Off
    }

    /// 该策略是否启用 jar。
    pub fn enabled(self) -> bool {
        matches!(self, Self::InMemory)
    }

    /// 施加到构建器。
    ///
    /// `emulation()` 只设置 headers / H1 / H2 / TLS，不碰 cookie store；这里
    /// 在模拟档之后显式设置 `cookie_store`，既补上缺口，也保证将来 emulate
    /// 若改成整组替换时仍由本层控制 cookie 开关。
    fn apply(self, builder: wreq::ClientBuilder) -> wreq::ClientBuilder {
        builder.cookie_store(self.enabled())
    }
}

/// 客户端档位。
///
/// - `Browser`：反爬站点一律走这个（wreq + BoringSSL + 模拟档指纹）。
/// - `Plain`：内部接口 / 非反爬场景（纯 reqwest）。**不得**用于平台 API 与
///   CDN 分片——纯 reqwest 的 JA3 与 Chrome 差异明显，反爬站点直接 403。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientProfile {
    /// 指纹栈（wreq）。
    Browser(BrowserEmulation),
    /// 朴素栈（reqwest）。
    Plain,
}

impl Default for ClientProfile {
    /// 默认走指纹栈 + Chrome149 档：反爬站点是常态，直连默认必须带指纹。
    fn default() -> Self {
        Self::Browser(BrowserEmulation::default())
    }
}

impl ClientProfile {
    /// 由配置串构造（`Plain` 仅供显式内部用途，配置面不开放）。
    pub fn browser(name: &str) -> Self {
        Self::Browser(BrowserEmulation::from_name(name))
    }

    /// 是否是浏览器指纹档。
    pub fn is_browser(self) -> bool {
        matches!(self, Self::Browser(_))
    }

    /// 该档的浏览器模拟档；`Plain` 档没有模拟档，回退默认 Chrome（见
    /// [`Self::user_agent`] 同理）——ECH 腿与直连腿不能分叉。
    pub fn browser_emulation(self) -> BrowserEmulation {
        match self {
            Self::Browser(b) => b,
            Self::Plain => BrowserEmulation::default(),
        }
    }

    /// 该档的 UA；`Plain` 返回通用 Chrome UA 串。
    pub fn user_agent(self) -> &'static str {
        match self {
            Self::Browser(b) => b.user_agent(),
            Self::Plain => CHROME149_UA,
        }
    }

    /// 构建 wreq 客户端。`Plain` 档同样返回 wreq 客户端（只是不套模拟档）——
    /// 保持返回类型统一，避免调用方分叉。
    ///
    /// `ech` 为 `Some` 时注入 ECHConfigList 并把目标主机钉到 CF 任播 IP。
    /// **调用顺序**：先 `emulation()`，再 `apply_ech()`——ECH 的
    /// `tls_options` 是整组替换，提前调会被模拟档覆盖。
    pub fn build(
        self,
        proxy_url: Option<&str>,
        ech: Option<&EchTarget>,
    ) -> Result<wreq::Client, NetError> {
        self.build_with_cookie(proxy_url, ech, CookieJarPolicy::Off)
    }

    /// 同 [`Self::build`]，但按 `cookie` 策略启用单腿 cookie jar。
    pub fn build_with_cookie(
        self,
        proxy_url: Option<&str>,
        ech: Option<&EchTarget>,
        cookie: CookieJarPolicy,
    ) -> Result<wreq::Client, NetError> {
        let cfg = proxy_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(crate::proxy::ProxyConfig::new);
        self.build_with_proxy_and_cookie(cfg.as_ref(), ech, cookie)
    }

    /// 构建 wreq 客户端（支持独立认证字段，见 `22§2.1`）。
    ///
    /// `proxy` 为 `None` 或 URL 为空 → 显式 `no_proxy()`。**不能省掉这一步**：
    /// wreq 默认会读 `HTTPS_PROXY` 等环境变量，分腿语义要求「空 = 直连」，
    /// 环境变量偷偷生效会让三条腿的隔离失效。
    pub fn build_with_proxy(
        self,
        proxy: Option<&crate::proxy::ProxyConfig>,
        ech: Option<&EchTarget>,
    ) -> Result<wreq::Client, NetError> {
        self.build_with_proxy_and_cookie(proxy, ech, CookieJarPolicy::Off)
    }

    /// 同 [`Self::build_with_proxy`]，但按 `cookie` 策略启用单腿 cookie jar。
    pub fn build_with_proxy_and_cookie(
        self,
        proxy: Option<&crate::proxy::ProxyConfig>,
        ech: Option<&EchTarget>,
        cookie: CookieJarPolicy,
    ) -> Result<wreq::Client, NetError> {
        let mut builder = wreq::Client::builder()
            .user_agent(self.user_agent())
            .timeout(Duration::from_secs(30))
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(wreq::redirect::Policy::limited(10))
            .gzip(true)
            .brotli(true)
            .zstd(true)
            .tcp_keepalive(Duration::from_secs(15));
        if let Self::Browser(b) = self {
            builder = builder.emulation(b.into_wreq());
        }
        builder = cookie.apply(builder);
        builder = match proxy.filter(|p| !p.is_direct()) {
            Some(p) => {
                let mut b = builder.proxy(p.build_wreq()?);
                // 有代理时用 DoH 解析目标域名：本地 DNS 可能被污染（返回假 IP），
                // 污染是概率性的，表现为「偶发 Connect EOF、下一轮又正常」。
                if crate::doh_resolver::proxy_can_use_doh(p) {
                    b = b.dns_resolver(crate::doh_resolver::DohResolver::new(p)?);
                }
                b
            }
            // 显式 no_proxy：不读系统/环境变量代理——分腿语义要求「空 = 直连」，
            // 环境变量偷偷生效会让 api/cdn/browse 三条腿的隔离失效。
            None => builder.no_proxy(),
        };
        if let Some(t) = ech {
            builder = apply_ech(builder, t, self.browser_emulation());
        }
        builder = with_trust_store(builder);
        builder
            .build()
            .map_err(|e| NetError::Request(format!("构建客户端失败 ← {e}")))
    }

    /// 构建 API 客户端：在模拟档的**完整 H2 指纹**上原地补 keep-alive。
    ///
    /// 状态轮询跨轮复用同一客户端，H2 连接两轮间空闲；对端或中间网络悄悄断开
    /// 空闲连接会让下一轮所有共用连接的请求一起失败。用 PING 探测死连接
    /// （PING 帧是运行时行为，不进握手指纹）。
    ///
    /// **关键手法**：`.http2_options()` 是整组替换，必须在模拟档的 H2 指纹上
    /// `emulation.http2_options` 原地补字段，**不能拿 builder 默认值叠加**——那
    /// 会抹掉 Chrome 的 H2 指纹参数。
    pub fn build_api(
        self,
        proxy_url: Option<&str>,
        ech: Option<&EchTarget>,
    ) -> Result<wreq::Client, NetError> {
        self.build_api_with_cookie(proxy_url, ech, CookieJarPolicy::Off)
    }

    /// 同 [`Self::build_api`]，但按 `cookie` 策略启用单腿 cookie jar。
    pub fn build_api_with_cookie(
        self,
        proxy_url: Option<&str>,
        ech: Option<&EchTarget>,
        cookie: CookieJarPolicy,
    ) -> Result<wreq::Client, NetError> {
        let cfg = proxy_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(crate::proxy::ProxyConfig::new);
        self.build_api_with_proxy_and_cookie(cfg.as_ref(), ech, cookie)
    }

    /// 同 [`Self::build_api`]，但支持独立认证字段。
    pub fn build_api_with_proxy(
        self,
        proxy: Option<&crate::proxy::ProxyConfig>,
        ech: Option<&EchTarget>,
    ) -> Result<wreq::Client, NetError> {
        self.build_api_with_proxy_and_cookie(proxy, ech, CookieJarPolicy::Off)
    }

    /// 同 [`Self::build_api_with_proxy`]，但按 `cookie` 策略启用单腿 cookie jar。
    pub fn build_api_with_proxy_and_cookie(
        self,
        proxy: Option<&crate::proxy::ProxyConfig>,
        ech: Option<&EchTarget>,
        cookie: CookieJarPolicy,
    ) -> Result<wreq::Client, NetError> {
        let mut builder = wreq::Client::builder().user_agent(self.user_agent());
        if let Self::Browser(b) = self {
            let mut emulation = b.into_wreq();
            if let Some(h2) = emulation.http2_options.as_mut() {
                h2.keep_alive_interval = Some(API_H2_PING_INTERVAL);
                h2.keep_alive_timeout = API_H2_PING_TIMEOUT;
                h2.keep_alive_while_idle = true;
            }
            builder = builder.emulation(emulation);
        }
        builder = cookie.apply(builder);
        let builder = builder
            .timeout(Duration::from_secs(30))
            .connect_timeout(CONNECT_TIMEOUT)
            // API 轮询间隔通常 30s 以上，比代理/中间网络丢弃空闲隧道的阈值还长。
            // 复用一条已被对端静默关闭的连接，首包就会拿到 `unexpected EOF`。
            // 5 秒空闲即回收：下一轮探测必然新建 TLS 连接（等价 curl 每次直连），
            // 序贯请求在 5 秒内仍可复用。
            .pool_idle_timeout(Duration::from_secs(5))
            .pool_max_idle_per_host(4)
            .redirect(wreq::redirect::Policy::limited(10))
            .gzip(true)
            .brotli(true)
            .zstd(true)
            .tcp_keepalive(Duration::from_secs(15));
        let mut builder = match proxy.filter(|p| !p.is_direct()) {
            Some(p) => {
                let mut b = builder.proxy(p.build_wreq()?);
                if crate::doh_resolver::proxy_can_use_doh(p) {
                    b = b.dns_resolver(crate::doh_resolver::DohResolver::new(p)?);
                }
                b
            }
            None => builder.no_proxy(),
        };
        if let Some(t) = ech {
            builder = apply_ech(builder, t, self.browser_emulation());
        }
        builder = with_trust_store(builder);
        builder
            .build()
            .map_err(|e| NetError::Request(format!("构建 API 客户端失败 ← {e}")))
    }
}

/// 单腿实际生效的指纹档（L2 §5.2 / 22§2.2「H2 优先 + ECH」）。
///
/// 生产路径用 [`Self::for_leg`] 显式选档，让「Api 腿 H2 优先、其余腿默认」
/// 从隐式的 `build_api_*` / `build_*` 调用分叉变成一等、可断言的档位：
/// - [`Self::H2Priority`]：Api 腿跨状态轮询复用 H2 连接，走完整 H2 指纹 +
///   PING 保活（`build_api_*`）。
/// - [`Self::Default`]：Cdn / Browse 腿短连接，保持默认档（`build_*`），
///   不白增 PING 开销。
///
/// 该枚举只描述「选了哪一档」，不持有代理凭据，可安全出现在 `Debug` 里。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LegProfile {
    /// H2 优先指纹档（Api 腿）。
    H2Priority,
    /// 默认指纹档（Cdn / Browse 腿）。
    #[default]
    Default,
}

impl LegProfile {
    /// 按代理腿推导档位：Api 腿用 H2 优先指纹，其余腿保持默认。
    pub fn for_leg(leg: ProxyLeg) -> Self {
        if leg == ProxyLeg::Api {
            Self::H2Priority
        } else {
            Self::Default
        }
    }

    /// 该档位是否为 H2 优先指纹档。
    pub fn is_h2_priority(self) -> bool {
        matches!(self, Self::H2Priority)
    }
}

/// API 客户端 HTTP/2 PING 发送间隔（连接空闲时也发送）。
pub const API_H2_PING_INTERVAL: Duration = Duration::from_secs(20);
/// 等待 HTTP/2 PING 回应的超时，超时即关闭该连接。
pub const API_H2_PING_TIMEOUT: Duration = Duration::from_secs(10);
/// TCP 连接建立超时。
///
/// 客户端上的 `timeout(30s)` 是**整请求**上限：代理端口不通时，握手会在
/// 连接阶段白占近 30 秒，降级链与熔断（`legs::BreakerSet`）拿不到及时
/// 信号。显式 5 秒让「候选已死」尽快暴露；直连同样受益于快速失败。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 由借用配置构建 TLS 选项：模拟档的 `TlsOptions` + 注入 `ech_config_list`。
///
/// 模拟档本身必须取到——只给 `TlsOptions::default()` 会让内层 ClientHello
/// 退回库默认指纹，与直连腿分叉。因此这里按 Chrome149 档取 `tls_options`；
/// 若模拟档没提供（理论上不会），退回默认并仍注入 ECH（宁可指纹弱一点，
/// 也不要整条 ECH 通道不可用）。
pub fn ech_tls_options(ech_list: &[u8], browser: BrowserEmulation) -> wreq::tls::TlsOptions {
    let mut opts = browser.into_wreq().tls_options.unwrap_or_default();
    opts.ech_config_list = Some(ech_list.to_vec());
    opts
}

/// ECH 客户端目标统一用 `ech::clients::EchTarget`（此前 profile 与 clients
/// 各有一份同字段结构，导致动态借用与静态装配无法互通）。
pub use crate::ech::clients::EchTarget;

/// 应用借用式 ECH 到客户端构建器：注入带 ECHConfigList 的 TLS 选项 + 把目标
/// 主机钉到 CF 任播 IP。
///
/// `tls_options` 是**整组替换**，必须在所有 `emulation()` 之后调用；替换项
/// 本身已是同一模拟档，因此内层 ClientHello 仍是完整浏览器指纹。
///
/// 给客户端换成本项目的信任库（webpki 根 ∪ 系统 CA 包）。
///
/// 只在 [`crate::trust::cert_store`] 有结果时才替换；`None` 表示构建失败，
/// 此时保留 `wreq` 默认（纯 webpki），不因为信任库问题阻断任何请求。
///
/// **为什么每条腿都要挂。** 信任库是客户端级设置，`ClientProfile` 被三条腿与
/// 全部 ECH 变体复用；漏挂一条腿就会出现「api 腿能登录、cdn 腿下载证书失败」
/// 这种只在某个平台某条腿复现的问题。
fn with_trust_store(builder: wreq::ClientBuilder) -> wreq::ClientBuilder {
    match crate::trust::cert_store() {
        Some(store) => builder.tls_cert_store(store),
        None => builder,
    }
}

/// 同时把 www↔apex 对应主机钉到同一组 IP——裸域与 www 互跳 301 很常见，
/// 缺了配对钉接会让重定向跳出 ECH 覆盖范围、回落到（可能被污染的）DNS。
pub fn apply_ech(
    mut builder: wreq::ClientBuilder,
    t: &EchTarget,
    browser: BrowserEmulation,
) -> wreq::ClientBuilder {
    builder = builder
        .tls_options(ech_tls_options(&t.ech_list, browser))
        .resolve_to_addrs(t.host.clone(), t.addrs.iter().copied());
    if let Some(alt) = www_counterpart(&t.host) {
        builder = builder.resolve_to_addrs(alt, t.addrs.iter().copied());
    }
    builder
}

/// 返回 host 的 www↔apex 对应名：`foo.bar` ↔ `www.foo.bar`；更深的子域
/// （如 `sub.foo.bar`）返回 `None`——`www.sub.foo.bar` 通常不存在。
pub fn www_counterpart(host: &str) -> Option<String> {
    const WWW: &str = "www.";
    if let Some(rest) = host.strip_prefix(WWW) {
        (!rest.is_empty()).then(|| rest.to_string())
    } else if host.split('.').count() == 2 {
        Some(format!("{WWW}{host}"))
    } else {
        None
    }
}

/// 从 URL 提取 ECH 适用的 https 域名。
///
/// ECH 只对 TLS 生效，且 `Url::domain()` 自动排除 IP 字面量——ECH 对 IP 主机
/// 没有意义（没有 SNI 可加密）。
pub fn https_host(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    if u.scheme() != "https" {
        return None;
    }
    u.domain().map(|s| s.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn profile_from_name_is_tolerant() {
        assert_eq!(
            BrowserEmulation::from_name("safari"),
            BrowserEmulation::Safari26_4
        );
        assert_eq!(
            BrowserEmulation::from_name("FireFox"),
            BrowserEmulation::Firefox151
        );
        assert_eq!(
            BrowserEmulation::from_name("chrome"),
            BrowserEmulation::Chrome149
        );
        assert_eq!(
            BrowserEmulation::from_name("nonsense"),
            BrowserEmulation::Chrome149
        );
        assert_eq!(BrowserEmulation::default(), BrowserEmulation::Chrome149);
    }

    /// UA 必须与指纹同版本——UA/TLS 版本不匹配本身就是 bot 信号。
    #[test]
    fn ua_matches_emulation_version() {
        assert!(BrowserEmulation::Chrome149
            .user_agent()
            .contains("Chrome/149"));
        assert!(BrowserEmulation::Safari26_4
            .user_agent()
            .contains("Version/26.4"));
        assert!(BrowserEmulation::Firefox151
            .user_agent()
            .contains("Firefox/151"));
        for b in [
            BrowserEmulation::Chrome149,
            BrowserEmulation::Safari26_4,
            BrowserEmulation::Firefox151,
        ] {
            assert_eq!(ClientProfile::Browser(b).user_agent(), b.user_agent());
        }
    }

    /// 每个档都必须真的能提供 TLS 指纹组——否则 `apply_ech` 注入后会退化成
    /// 库默认指纹，与直连腿分叉。
    #[test]
    fn every_browser_tier_has_tls_options() {
        for b in [
            BrowserEmulation::Chrome149,
            BrowserEmulation::Safari26_4,
            BrowserEmulation::Firefox151,
        ] {
            assert!(b.into_wreq().tls_options.is_some(), "{b:?} 缺 TLS 指纹组");
        }
    }

    /// API 档必须在模拟档 H2 指纹上补 PING，而不是替换成 builder 默认值。
    #[test]
    fn api_client_keeps_h2_fingerprint_and_adds_ping() {
        let mut emulation = wreq::IntoEmulation::into_emulation(wreq_util::Emulation::Chrome149);
        let before = emulation
            .http2_options
            .clone()
            .expect("Chrome149 应有 H2 指纹组");
        if let Some(h2) = emulation.http2_options.as_mut() {
            h2.keep_alive_interval = Some(API_H2_PING_INTERVAL);
            h2.keep_alive_while_idle = true;
        }
        let after = emulation.http2_options.expect("H2 组仍在");
        assert_eq!(after.keep_alive_interval, Some(API_H2_PING_INTERVAL));
        assert!(after.keep_alive_while_idle);
        // 指纹字段没被抹掉：初始窗口/优先级等仍与原档一致。
        assert_eq!(after.initial_window_size, before.initial_window_size);
        assert_eq!(
            after.initial_conn_window_size,
            before.initial_conn_window_size
        );
        assert_eq!(after.header_table_size, before.header_table_size);
        assert_eq!(after.headers_pseudo_order, before.headers_pseudo_order);
    }

    #[test]
    fn www_counterpart_pairs_apex_and_www() {
        assert_eq!(www_counterpart("foo.bar"), Some("www.foo.bar".to_string()));
        assert_eq!(www_counterpart("www.foo.bar"), Some("foo.bar".to_string()));
        assert_eq!(www_counterpart("sub.foo.bar"), None);
        assert_eq!(www_counterpart("www."), None);
    }

    #[test]
    fn https_host_only_for_https_domains() {
        assert_eq!(
            https_host("https://edge-hls.doppiocdn.net/x.m3u8"),
            Some("edge-hls.doppiocdn.net".to_string())
        );
        assert_eq!(https_host("http://a.b.com/x"), None);
        // IP 字面量没有 SNI，ECH 无意义
        assert_eq!(https_host("https://1.2.3.4/x"), None);
        assert_eq!(https_host("not a url"), None);
    }

    /// ECH 注入后必须带 ech_config_list，且仍保留模拟档 TLS 组。
    #[test]
    fn ech_tls_options_follows_configured_browser() {
        let list = vec![0xfe, 0x0d, 0x00, 0x01];
        let chrome = ech_tls_options(&list, BrowserEmulation::Chrome149);
        let safari = ech_tls_options(&list, BrowserEmulation::Safari26_4);
        assert_eq!(chrome.alpn_protocols, safari.alpn_protocols, "ALPN 应一致");
        assert_ne!(
            chrome.session_ticket, safari.session_ticket,
            "不同模拟档的 ECH TLS 选项必须不同，否则指纹写死 Chrome"
        );
        assert_eq!(
            ClientProfile::browser("safari").browser_emulation(),
            BrowserEmulation::Safari26_4
        );
    }

    #[test]
    fn ech_tls_options_keep_browser_tier() {
        let list = vec![0xfe, 0x0d, 0x00, 0x01];
        let opts = ech_tls_options(&list, BrowserEmulation::Chrome149);
        assert_eq!(opts.ech_config_list.as_deref(), Some(list.as_slice()));
        // 指纹组非默认：Chrome 档的 TLS 组必须声明 ALPN（不是空壳）
        let alpn = opts.alpn_protocols.as_ref().expect("Chrome 档应声明 ALPN");
        assert!(!alpn.is_empty(), "Chrome 档 ALPN 不应为空");
    }

    #[test]
    fn client_builds_without_proxy_and_with_proxy() {
        let p = ClientProfile::browser("chrome");
        assert!(p.build(None, None).is_ok());
        assert!(p.build(Some(""), None).is_ok());
        assert!(p.build(Some("socks5://127.0.0.1:1080"), None).is_ok());
        assert!(p.build_api(None, None).is_ok());
        // 非法代理 URL 必须在构建期就报错，而不是等到第一次请求
        assert!(p.build(Some("not-a-proxy"), None).is_err());
    }

    /// cookie jar 按腿推导：只有 Api 腿默认带内存 jar，其它腿保持无状态；
    /// 显式 `disabled()` 能关掉 Api 腿，避免登录态被强制保留。
    #[test]
    fn cookie_policy_is_per_leg_and_can_be_disabled() {
        assert_eq!(
            CookieJarPolicy::for_leg(ProxyLeg::Api),
            CookieJarPolicy::InMemory
        );
        assert_eq!(
            CookieJarPolicy::for_leg(ProxyLeg::Cdn),
            CookieJarPolicy::Off
        );
        assert_eq!(
            CookieJarPolicy::for_leg(ProxyLeg::Browse),
            CookieJarPolicy::Off
        );
        assert!(!CookieJarPolicy::disabled().enabled());
        assert!(CookieJarPolicy::InMemory.enabled());

        // 两条路径（普通/api）都要能按策略构建，不能只改其中一条。
        let p = ClientProfile::browser("chrome");
        assert!(p
            .build_with_cookie(None, None, CookieJarPolicy::InMemory)
            .is_ok());
        assert!(p
            .build_api_with_cookie(None, None, CookieJarPolicy::InMemory)
            .is_ok());
    }
}
