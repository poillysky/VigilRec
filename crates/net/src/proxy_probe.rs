//! 代理连通性探测（`POST /api/proxy/test` 的内核）。
//!
//! 规格见 `docs/3-专题/22-代理与网络穿透.md` §4：打一个已知 200 的端点，
//! 量延迟、取出口 IP、并把失败**分类**。分类是重点——
//! 「代理挂了（连接拒绝）」「凭据错了（407）」「超时」「DNS 解析不了」
//! 「TLS 握手失败」五种情况运维处置完全不同，混成一个 "failed" 等于没测。
//!
//! ## 为什么端点选 `cdn-cgi/trace`
//!
//! 纯文本 `k=v` 行，不需要解析 JSON，且直接给出 `ip=`（出口 IP）与 `loc=`
//! （地区码）——这正是"验证代理真的从别的地方出去"需要的两个字段。
//! `refs/girlcams/app/internal/live/http.go:275` 的 `TestProxy` 只返回
//! `{ok, latency, status}`，看不到出口 IP，所以判断不了「代理通但出口没变」
//! 这种最常见的错配；本实现补上这一点。
//!
//! ## 为什么 4xx/5xx 也算"通"
//!
//! 代理的作用是**建立连接**。目标站回 403/503 说明链路是通的（是站点在
//! 拒绝，不是代理在拒绝）。只有 `407` 是代理自身拒绝——必须单独报出来。

use std::time::Duration;

use crate::profile::ClientProfile;
use crate::NetError;

/// 默认探测端点：Cloudflare 的纯文本 trace。
pub const DEFAULT_TRACE_URL: &str = "https://www.cloudflare.com/cdn-cgi/trace";

/// 默认超时（`22 §4.1`：8s）。
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// 失败分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyFailure {
    /// 没有失败。
    None,
    /// 代理 URL 本身非法（scheme/host 缺失）。
    InvalidUrl,
    /// `407`：代理认证失败——**凭据错，不是网络错**。
    AuthRequired,
    /// 连接被拒（代理进程没起 / 端口错）。
    ConnectRefused,
    /// 超时（代理在但链路慢或黑洞）。
    Timeout,
    /// DNS 解析失败。
    Dns,
    /// TLS 握手/证书失败（中间人证书、SNI 被拦）。
    Tls,
    /// 其他传输层错误。
    Transport,
}

impl ProxyFailure {
    /// 是否需要改配置（`true`）还是可以重试（`false`）。
    ///
    /// 凭据错与 URL 非法属于配置问题，重试一万次也一样；连接拒绝/超时/DNS
    /// 可能是瞬时故障，值得重试。
    pub fn is_config_error(self) -> bool {
        matches!(self, Self::InvalidUrl | Self::AuthRequired)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::InvalidUrl => "invalid_url",
            Self::AuthRequired => "auth_required",
            Self::ConnectRefused => "connect_refused",
            Self::Timeout => "timeout",
            Self::Dns => "dns",
            Self::Tls => "tls",
            Self::Transport => "transport",
        }
    }

    /// 中文处置建议（直接进 API 响应给前端展示）。
    pub fn hint(self) -> &'static str {
        match self {
            Self::None => "",
            Self::InvalidUrl => "代理地址格式不对，应为 http/https/socks5://host:port",
            Self::AuthRequired => "代理要求认证（407），检查用户名密码",
            Self::ConnectRefused => "代理端口拒绝连接，确认代理进程在跑、端口正确",
            Self::Timeout => "代理无响应，可能已失效或被限速",
            Self::Dns => "DNS 解析失败，检查代理的 socks5h 远端解析或本机 DNS",
            Self::Tls => "TLS 握手失败，可能是中间人证书或 SNI 被拦",
            Self::Transport => "传输层错误，见 error 字段的完整 source 链",
        }
    }
}

/// 一次探测的结果（直接作为 `POST /api/proxy/test` 的响应体）。
#[derive(Debug, Clone)]
pub struct ProxyProbe {
    /// 链路是否连通（**不含**凭据正确性——407 时此值为 false）。
    pub ok: bool,
    /// 总耗时（毫秒）。
    pub latency_ms: i64,
    /// 目标站状态码（连不上则 `None`）。
    pub status: Option<u16>,
    /// 出口 IP（trace 的 `ip=`）。
    pub exit_ip: Option<String>,
    /// 出口地区码（trace 的 `loc=`，如 `JP`/`SG`）。
    pub exit_loc: Option<String>,
    /// 失败分类。
    pub failure: ProxyFailure,
    /// 处置建议（`failure` 的中文说明）。
    pub hint: String,
    /// 原始错误（已脱敏：不含 `user:pass@`）。
    pub error: Option<String>,
}

impl ProxyProbe {
    fn fail(failure: ProxyFailure, latency_ms: i64, error: Option<String>) -> Self {
        Self {
            ok: false,
            latency_ms,
            status: None,
            exit_ip: None,
            exit_loc: None,
            failure,
            hint: failure.hint().to_string(),
            error,
        }
    }
}

/// 探测某条代理腿的连通性与出口。
///
/// `proxy_url` 为空表示测直连（也有用：确认"直连本来就不通"）。
/// `target` 为空用 [`DEFAULT_TRACE_URL`]。
pub async fn probe_proxy(
    profile: ClientProfile,
    proxy_url: Option<&str>,
    target: Option<&str>,
    timeout: Option<Duration>,
) -> ProxyProbe {
    let target = target
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .unwrap_or(DEFAULT_TRACE_URL);
    let timeout = timeout.unwrap_or(DEFAULT_PROBE_TIMEOUT);

    // ① 先校验 URL：非法代理不该浪费一次网络往返
    if let Some(url) = proxy_url.map(|u| u.trim()).filter(|u| !u.is_empty()) {
        if let Err(e) = crate::proxy::validate_proxy_url(url) {
            return ProxyProbe::fail(ProxyFailure::InvalidUrl, 0, Some(e));
        }
    }

    // ② 建一次性 client（不复用连接池：测的是"现在能不能连"）
    let client = match profile.build(proxy_url.filter(|u| !u.trim().is_empty()), None) {
        Ok(c) => c,
        Err(e) => {
            let msg = sanitize(&e.to_string(), proxy_url);
            let kind = classify(&msg, None);
            return ProxyProbe::fail(kind, 0, Some(msg));
        }
    };

    let started = vigilrec_config::clock::mono();
    let fut = client
        .get(target)
        .header("User-Agent", profile.user_agent())
        .header("Accept", "*/*")
        .send();
    let resp = match tokio::time::timeout(timeout, fut).await {
        Err(_) => {
            return ProxyProbe::fail(
                ProxyFailure::Timeout,
                started.elapsed().as_millis() as i64,
                Some(format!("超过 {}s 未响应", timeout.as_secs())),
            )
        }
        Ok(Err(e)) => {
            let msg = sanitize(&crate::format_send_error(&e), proxy_url);
            let kind = classify(&msg, None);
            return ProxyProbe::fail(kind, started.elapsed().as_millis() as i64, Some(msg));
        }
        Ok(Ok(r)) => r,
    };

    let latency_ms = started.elapsed().as_millis() as i64;
    let status = resp.status().as_u16();

    // ③ 407 = 代理自己拒绝：连通但凭据错，必须单独报
    if status == 407 {
        return ProxyProbe::fail(
            ProxyFailure::AuthRequired,
            latency_ms,
            Some("代理返回 407 Proxy Authentication Required".to_string()),
        );
    }

    // ④ 读 body 抽出口信息；读失败不影响"连通"结论
    let body = match tokio::time::timeout(Duration::from_secs(3), resp.text()).await {
        Ok(Ok(t)) => t,
        _ => String::new(),
    };
    let trace = parse_trace(&body);

    ProxyProbe {
        ok: true,
        latency_ms,
        status: Some(status),
        exit_ip: trace.ip,
        exit_loc: trace.loc,
        failure: ProxyFailure::None,
        hint: String::new(),
        error: None,
    }
}

/// `cdn-cgi/trace` 的解析结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TraceInfo {
    /// `ip=`：本次请求的出口 IP。
    pub ip: Option<String>,
    /// `loc=`：出口地区码。
    pub loc: Option<String>,
    /// `colo=`：Cloudflare 边缘机房代码。
    pub colo: Option<String>,
    /// `warp=`：是否经 WARP。
    pub warp: Option<String>,
}

/// 解析 `k=v` 行格式的 trace 文本。
///
/// 逐行 `split_once('=')`，忽略空行与无等号行；未知键忽略（CF 会加字段）。
pub fn parse_trace(body: &str) -> TraceInfo {
    let mut out = TraceInfo::default();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        match k.trim() {
            "ip" => out.ip = Some(v.to_string()),
            "loc" => out.loc = Some(v.to_string()),
            "colo" => out.colo = Some(v.to_string()),
            "warp" => out.warp = Some(v.to_string()),
            _ => {}
        }
    }
    out
}

/// 出口一致性：配置了期望地区时，`loc` 不匹配就是漂移。
///
/// 返回 `None` 表示无法判断（没取到 loc），`Some(true)` 一致，`Some(false)` 漂移。
pub fn exit_matches(probe: &ProxyProbe, expected_loc: &str) -> Option<bool> {
    let expected = expected_loc.trim();
    if expected.is_empty() {
        return None;
    }
    let got = probe.exit_loc.as_deref()?;
    Some(got.eq_ignore_ascii_case(expected))
}

/// 从错误串判断失败类别。
///
/// 判据全部来自实际踩过的错误文本（wreq/BoringSSL/系统 resolver 的原始措辞），
/// 顺序有讲究：**先判 407**，否则 `407` 会先被 "connection" 之类的宽泛词吃掉。
fn classify(msg: &str, status: Option<u16>) -> ProxyFailure {
    if status == Some(407) {
        return ProxyFailure::AuthRequired;
    }
    let m = msg.to_ascii_lowercase();
    if m.contains("407") || m.contains("proxy authentication") {
        return ProxyFailure::AuthRequired;
    }
    if m.contains("connection refused")
        || m.contains("econnrefused")
        || m.contains("connection reset")
        || m.contains("broken pipe")
    {
        return ProxyFailure::ConnectRefused;
    }
    if m.contains("timed out") || m.contains("timeout") || m.contains("deadline") {
        return ProxyFailure::Timeout;
    }
    if m.contains("dns")
        || m.contains("failed to lookup")
        || m.contains("name or service not known")
        || m.contains("nodename nor servname")
        || m.contains("no such host")
    {
        return ProxyFailure::Dns;
    }
    if m.contains("tls")
        || m.contains("certificate")
        || m.contains("handshake")
        || m.contains("ssl")
    {
        return ProxyFailure::Tls;
    }
    ProxyFailure::Transport
}

/// 脱敏：把代理 URL 里的 `user:pass@` 抹掉再进错误串/日志。
///
/// `22 §6.2` 硬要求：错误串里若含 `user:pass@` 必须先脱敏。
pub fn sanitize(msg: &str, proxy_url: Option<&str>) -> String {
    let mut out = msg.to_string();
    if let Some(url) = proxy_url {
        // 精确替换完整代理串
        if !url.trim().is_empty() {
            out = out.replace(url.trim(), &mask_proxy(url.trim()));
        }
        // 再兜一层：任何 `//user:pass@` 形态
        if let Some((_, rest)) = url.split_once("://") {
            if let Some((userinfo, _)) = rest.split_once('@') {
                out = out.replace(userinfo, "***");
            }
        }
    }
    out
}

/// 把 `scheme://user:pass@host:port` 变成 `scheme://***@host:port`。
///
/// 实现**委托**给 [`crate::proxy::mask_proxy`]：同一份配置在探测响应与
/// 配置展示两处必须显示成同一形态，各写一遍迟早漂移（一处保留 path、
/// 一处丢掉，排查时会对不上号）。
pub fn mask_proxy(url: &str) -> String {
    crate::proxy::mask_proxy(url)
}

/// `NetError` → 失败分类的便捷入口。
pub fn classify_error(e: &NetError, proxy_url: Option<&str>) -> (ProxyFailure, String) {
    let raw = crate::format_send_error(e);
    let msg = sanitize(&raw, proxy_url);
    let kind = match e {
        NetError::Proxy(_) => ProxyFailure::InvalidUrl,
        NetError::Timeout(_) => ProxyFailure::Timeout,
        _ => classify(&msg, None),
    };
    (kind, msg)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn trace_parsing() {
        let body = "fl=123abc\nh=www.cloudflare.com\nip=203.0.113.9\nts=1700000000.1\n\
                    visit_scheme=https\nuag=curl\ncolo=NRT\nsliver=none\nhttp=http/2\n\
                    loc=JP\ntls=TLSv1.3\nsni=plaintext\nwarp=off\ngateway=off\n";
        let t = parse_trace(body);
        assert_eq!(t.ip.as_deref(), Some("203.0.113.9"));
        assert_eq!(t.loc.as_deref(), Some("JP"));
        assert_eq!(t.colo.as_deref(), Some("NRT"));
        assert_eq!(t.warp.as_deref(), Some("off"));
    }

    #[test]
    fn trace_tolerates_garbage() {
        assert_eq!(parse_trace("").ip, None);
        assert_eq!(parse_trace("no equals sign here").ip, None);
        assert_eq!(parse_trace("ip=\nloc=SG").loc.as_deref(), Some("SG"));
        // 未知键忽略、多等号只切第一个
        let t = parse_trace("ip=1.2.3.4\nfoo=a=b");
        assert_eq!(t.ip.as_deref(), Some("1.2.3.4"));
    }

    /// 407 必须优先于其它关键词（错误串里常同时出现 "connection"）。
    #[test]
    fn auth_is_classified_before_transport() {
        assert_eq!(
            classify(
                "proxy connection failed: 407 Proxy Authentication Required",
                None
            ),
            ProxyFailure::AuthRequired
        );
        assert_eq!(classify("anything", Some(407)), ProxyFailure::AuthRequired);
    }

    #[test]
    fn failure_classification_covers_real_messages() {
        let cases = [
            (
                "error sending request → Connection refused (os error 61)",
                ProxyFailure::ConnectRefused,
            ),
            (
                "error sending request → operation timed out",
                ProxyFailure::Timeout,
            ),
            (
                "dns error: failed to lookup address information",
                ProxyFailure::Dns,
            ),
            (
                "tls handshake failed: certificate verify failed",
                ProxyFailure::Tls,
            ),
            ("something else entirely", ProxyFailure::Transport),
        ];
        for (msg, want) in cases {
            assert_eq!(classify(msg, None), want, "{msg}");
        }
    }

    /// 配置错必须与网络错分开：前者重试无用。
    #[test]
    fn config_errors_are_distinguished_from_transient() {
        assert!(ProxyFailure::AuthRequired.is_config_error());
        assert!(ProxyFailure::InvalidUrl.is_config_error());
        assert!(!ProxyFailure::Timeout.is_config_error());
        assert!(!ProxyFailure::ConnectRefused.is_config_error());
        assert!(!ProxyFailure::Dns.is_config_error());
        assert!(!ProxyFailure::Transport.is_config_error());
    }

    /// 每种失败都要有非空处置建议（前端直接展示）。
    #[test]
    fn every_failure_has_hint() {
        for f in [
            ProxyFailure::InvalidUrl,
            ProxyFailure::AuthRequired,
            ProxyFailure::ConnectRefused,
            ProxyFailure::Timeout,
            ProxyFailure::Dns,
            ProxyFailure::Tls,
            ProxyFailure::Transport,
        ] {
            assert!(!f.hint().is_empty(), "{f:?} 缺 hint");
            assert!(!f.as_str().is_empty());
        }
        assert!(ProxyFailure::None.hint().is_empty());
    }

    /// 凭据绝不能出现在错误串里。
    #[test]
    fn credentials_are_masked() {
        let url = "http://alice:s3cret@proxy.local:8080";
        let msg = "error sending request to http://alice:s3cret@proxy.local:8080 failed";
        let out = sanitize(msg, Some(url));
        assert!(!out.contains("s3cret"), "密码泄漏: {out}");
        assert!(!out.contains("alice"), "用户名泄漏: {out}");
        assert!(out.contains("proxy.local:8080"));
        assert_eq!(mask_proxy(url), "http://***@proxy.local:8080");
    }

    /// 无 userinfo 的 URL 原样保留。
    #[test]
    fn mask_keeps_plain_urls() {
        assert_eq!(
            mask_proxy("socks5://127.0.0.1:1080"),
            "socks5://127.0.0.1:1080"
        );
        assert_eq!(mask_proxy("not-a-url"), "not-a-url");
    }

    /// 出口一致性判断。
    #[test]
    fn exit_consistency() {
        let mut p = ProxyProbe::fail(ProxyFailure::None, 10, None);
        p.exit_loc = Some("JP".into());
        assert_eq!(exit_matches(&p, "jp"), Some(true));
        assert_eq!(exit_matches(&p, "SG"), Some(false));
        assert_eq!(exit_matches(&p, ""), None);
        p.exit_loc = None;
        assert_eq!(exit_matches(&p, "JP"), None);
    }

    /// 非法代理 URL 直接返回 InvalidUrl，不发起网络请求（延迟为 0）。
    #[tokio::test]
    async fn invalid_proxy_url_short_circuits() {
        let p = probe_proxy(ClientProfile::Plain, Some("127.0.0.1:1080"), None, None).await;
        assert!(!p.ok);
        assert_eq!(p.failure, ProxyFailure::InvalidUrl);
        assert_eq!(p.latency_ms, 0);
        assert!(p.hint.contains("http"));
    }

    /// 空白代理 = 直连，不应被判为非法。
    #[tokio::test]
    async fn blank_proxy_is_direct_not_invalid() {
        // 直连到不可解析的主机：应分类为 DNS/传输错误，而不是 InvalidUrl
        let p = probe_proxy(
            ClientProfile::Plain,
            Some("   "),
            Some("https://this-host-does-not-exist.invalid/"),
            Some(Duration::from_secs(5)),
        )
        .await;
        assert!(!p.ok);
        assert_ne!(p.failure, ProxyFailure::InvalidUrl);
    }
}
