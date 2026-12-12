//! 代理分腿（L2 §5.2）：`api` / `cdn` / `browse` 三条出站通道彼此独立。
//!
//! 分腿的物理意义：wreq 的 `Proxy` 是 **client 级**配置，换腿必须换 client，
//! 因此每条腿有自己的 TCP 连接池、自己的 DNS 解析、自己的出口 IP。混用会
//! 让「API 走直连、分片走代理」这种需求无法表达，也会把两条腿的失败耦合
//! 在一起（一条腿被墙，另一条跟着超时）。
//!
//! **空 = 直连，不是「回落到系统代理」。** 环境变量代理（`HTTPS_PROXY` 等）
//! 若偷偷生效，三条腿的隔离立刻失效，而且行为随 shell 环境漂移、无法复现。
//! 环境变量只在 [`env_proxy_for`] 里**显式**读取，且优先级低于 config.yml
//! （见 `docs/3-专题/22-代理与网络穿透.md` §2.2）。

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

use crate::NetError;

/// 代理腿用途：唯一类型定义在 [`vigilrec_config::profile::ProfileLeg`]（C12）。
///
/// 早先本 crate 与 `config` / `sources` 各有一份同名枚举，靠 `app` 里两段
/// 手工 match 对齐；现在腿定义只保留一份，`net::ProxyLeg` 只是它的别名，
/// 三腿的 `ALL` / `as_str` / `parse` 也由 `config` 提供。
pub use vigilrec_config::ProfileLeg as ProxyLeg;

/// 独立认证信息（URL 未内嵌 `user:pass@` 时使用，见 22§2.1）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyAuth {
    /// 用户名。
    pub username: String,
    /// 密码。
    pub password: String,
}

impl ProxyAuth {
    /// 新建。
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }

    /// 是否完整（两项都非空才算可用）。
    ///
    /// 只填用户名不填密码是配置笔误：wreq 会带着空密码去认证，代理回 407，
    /// 而 407 按 [`AttemptFailure::is_config_error`] 不降级——表现为「代理
    /// 一直连不上但换 URL 也没用」。所以在校验期就要拦住。
    pub fn is_complete(&self) -> bool {
        !self.username.trim().is_empty() && !self.password.is_empty()
    }
}

/// 一条腿的代理配置（22§2.1）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyConfig {
    /// 代理 URL（仅 http/https/socks5）。
    pub url: String,
    /// 独立用户名（URL 未内嵌时生效）。
    pub username: Option<String>,
    /// 独立密码。
    pub password: Option<String>,
}

impl ProxyConfig {
    /// 只有 URL。
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            username: None,
            password: None,
        }
    }

    /// URL + 独立认证。
    pub fn with_auth(
        url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            username: Some(username.into()),
            password: Some(password.into()),
        }
    }

    /// 该腿是否直连（空串与纯空白都算未配置）。
    pub fn is_direct(&self) -> bool {
        self.url.trim().is_empty()
    }

    /// 去掉首尾空白的 URL。
    pub fn url_only(&self) -> &str {
        self.url.trim()
    }

    /// 独立认证（不完整或未配置时 `None`）。
    pub fn auth(&self) -> Option<ProxyAuth> {
        match (&self.username, &self.password) {
            (Some(u), Some(p)) => {
                let a = ProxyAuth::new(u.clone(), p.clone());
                a.is_complete().then_some(a)
            }
            _ => None,
        }
    }

    /// URL 是否已内嵌 `user:pass@`。
    pub fn has_inline_userinfo(&self) -> bool {
        let rest = self.url_only();
        let authority = rest.split_once("://").map_or(rest, |(_, r)| r);
        let authority = authority.split('/').next().unwrap_or("");
        authority.contains('@')
    }

    /// 校验：scheme 白名单 + host 存在 + 认证字段成对。
    ///
    /// 直连腿（空 URL）恒通过——「没配代理」是合法状态，不是错误。
    pub fn validate(&self) -> Result<(), String> {
        if self.is_direct() {
            // 直连时还留着 username/password 说明配置改了一半，提示但不拦。
            return Ok(());
        }
        validate_proxy_url(self.url_only())?;
        // 认证字段必须成对：只填一半会被 wreq 当成空密码去认证，代理回 407，
        // 而 407 不降级，用户看到的是「代理连不上」而不是「密码没填」。
        let has_user = self
            .username
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty());
        let has_pass = self.password.as_deref().is_some_and(|p| !p.is_empty());
        if has_user != has_pass {
            return Err("代理认证需同时提供 username 与 password".to_string());
        }
        Ok(())
    }

    /// 脱敏后的展示串（`scheme://***@host:port`）。
    pub fn masked(&self) -> String {
        if self.is_direct() {
            return String::new();
        }
        let mut s = mask_proxy(self.url_only());
        if self.auth().is_some() && !self.has_inline_userinfo() {
            // 独立认证也要能看出「这条腿带凭据」，但绝不打印凭据本身。
            s = format!("{s} (auth)");
        }
        s
    }

    /// 构造 wreq 的 `Proxy`（URL 内嵌凭据由 wreq 自行解析，独立字段走
    /// `basic_auth`）。
    pub fn build_wreq(&self) -> Result<wreq::Proxy, NetError> {
        if self.is_direct() {
            return Err(NetError::Proxy("该腿未配置代理".to_string()));
        }
        let url = self.url_only();
        let mut proxy = wreq::Proxy::all(url)
            .map_err(|e| NetError::Proxy(format!("{} ← {e}", mask_proxy(url))))?;
        if let Some(auth) = self.auth() {
            // 同时给了内嵌凭据与独立字段时以独立字段为准：显式字段是后来改的。
            proxy = proxy.basic_auth(&auth.username, &auth.password);
        }
        Ok(proxy)
    }
}

/// 三条腿的代理 URL（空串 = 该腿直连）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyLegs {
    /// API 腿代理。
    pub api: String,
    /// CDN 腿代理。
    pub cdn: String,
    /// 浏览腿代理。
    pub browse: String,
    /// 封面/上传腿代理。
    pub upload: String,
}

impl ProxyLegs {
    /// 取某腿的代理；`None` 表示直连。
    ///
    /// 空串与纯空白都算「未配置」——配置文件里手敲出来的空格不该变成一条
    /// 非法代理。
    pub fn get(&self, leg: ProxyLeg) -> Option<&str> {
        let raw = match leg {
            ProxyLeg::Api => &self.api,
            ProxyLeg::Cdn => &self.cdn,
            ProxyLeg::Browse => &self.browse,
            ProxyLeg::Upload => &self.upload,
        };
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    /// 是否全部直连。
    pub fn all_direct(&self) -> bool {
        ProxyLeg::ALL.iter().all(|l| self.get(*l).is_none())
    }

    /// 构造并逐腿校验：非法 URL 在**构建期**就报错，而不是等到第一次请求。
    pub fn validated(self) -> Result<Self, NetError> {
        for leg in ProxyLeg::ALL {
            if let Some(url) = self.get(leg) {
                validate_proxy_url(url)
                    .map_err(|e| NetError::Proxy(format!("{} 腿: {e}", leg.as_str())))?;
            }
        }
        Ok(self)
    }

    /// 转成带独立认证的分腿配置（`auth` 里没有的腿用纯 URL）。
    pub fn to_configs(
        &self,
        auth: &BTreeMap<ProxyLeg, ProxyAuth>,
    ) -> BTreeMap<ProxyLeg, ProxyConfig> {
        let mut out = BTreeMap::new();
        for leg in ProxyLeg::ALL {
            let Some(url) = self.get(leg) else { continue };
            let mut cfg = ProxyConfig::new(url);
            if let Some(a) = auth.get(&leg) {
                cfg.username = Some(a.username.clone());
                cfg.password = Some(a.password.clone());
            }
            out.insert(leg, cfg);
        }
        out
    }
}

impl From<&vigilrec_config::model::ProxiesConfig> for ProxyLegs {
    fn from(c: &vigilrec_config::model::ProxiesConfig) -> Self {
        Self {
            api: c.api.clone(),
            cdn: c.cdn.clone(),
            browse: c.browse.clone(),
            upload: c.upload.clone(),
        }
    }
}

impl From<&vigilrec_config::profile::ProfileProxyGroup> for ProxyLegs {
    fn from(g: &vigilrec_config::profile::ProfileProxyGroup) -> Self {
        Self {
            api: g.api.clone(),
            cdn: g.cdn.clone(),
            browse: g.browse.clone(),
            upload: g.upload.clone(),
        }
    }
}

/// 代理 URL 校验。
///
/// 对齐 `refs/screc/crates/screc-core/src/utils.rs:41` `validate_proxy_url`：
/// scheme 只允许 `http` / `https` / `socks5`。**刻意加强**：额外拒绝「只有
/// scheme 没有 host」的串（如 `http://`），否则会在建连时才发现，晚于配置
/// 校验点（L0 `validate` 用的是同一套判据，两边必须一致）。
pub fn validate_proxy_url(url: &str) -> Result<(), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "缺少 scheme，应为 http/https/socks5://host:port".to_string())?;
    if !matches!(scheme, "http" | "https" | "socks5") {
        return Err(format!(
            "不支持的代理协议: {scheme}。支持: http, https, socks5"
        ));
    }
    let authority = rest.split('/').next().unwrap_or("");
    // 去掉 userinfo 后必须有 host:port
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if host.is_empty() || host == ":" {
        return Err("代理缺少 host:port".to_string());
    }
    Ok(())
}

/// 脱敏代理 URL：`scheme://***@host:port`。
///
/// 与 [`crate::proxy_probe::mask_proxy`] 同语义（那边给探测响应用），这里给
/// 配置展示与错误消息用；两处必须一致，否则同一份配置在两处显示不同形态。
pub fn mask_proxy(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        // 没有 scheme 的串不一定是 URL（可能是用户把 host:port 或整行粘进来）。
        // 原样返回**能让人看到自己填错了什么**，但仍要挡掉 `user:pass@` 形态：
        // 一个手滑粘进来的 `alice:hunter2@proxy:8080` 同样是凭据。
        return match rest_or_userinfo(url) {
            Some(_) => "***".to_string(),
            None => url.to_string(),
        };
    };
    let (authority, tail) = match rest.split_once('/') {
        Some((a, t)) => (a, format!("/{t}")),
        None => (rest, String::new()),
    };
    let host = match authority.rsplit_once('@') {
        Some((_, h)) => format!("***@{h}"),
        None => authority.to_string(),
    };
    format!("{scheme}://{host}{tail}")
}

/// 无 scheme 串里若存在 `user:pass@` 形态则返回 userinfo 片段。
fn rest_or_userinfo(raw: &str) -> Option<&str> {
    let authority = raw.split('/').next().unwrap_or("");
    match authority.rsplit_once('@') {
        Some((userinfo, _)) if userinfo.contains(':') => Some(userinfo),
        _ => None,
    }
}

// ───────────────────────── PX-5 环境变量兜底 ─────────────────────────

/// 环境变量代理的读取顺序（**HTTPS 在前**：我们绝大多数出站是 https，
/// `HTTP_PROXY` 只在明文 http 上生效，混用会让「明明配了代理却没走」）。
pub const ENV_PROXY_KEYS: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "HTTP_PROXY",
    "http_proxy",
];

/// 从环境变量取代理（大小写两种写法都认，先到先得）。
///
/// 只在 **config.yml 该腿为空** 时由调用方使用；本函数不判断优先级，
/// 判断放在 [`resolve_leg_proxy`] 里，避免两处各写一遍优先级逻辑。
pub fn env_proxy() -> Option<String> {
    for key in ENV_PROXY_KEYS {
        if let Ok(v) = std::env::var(key) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

/// 是否被 `NO_PROXY` 排除（逗号分隔，支持 `*`、精确 host、`.suffix` 后缀）。
///
/// 支持 `*` 全排除是必须的：CI 与部分桌面环境会设 `NO_PROXY=*` 用来关掉
/// 一切代理，忽略它会让「本机调试时突然所有请求都走代理」变成玄学问题。
pub fn no_proxy_matches(host: &str) -> bool {
    let Ok(raw) = std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")) else {
        return false;
    };
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    for item in raw.split(',') {
        let pat = item.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if pat == "*" {
            return true;
        }
        if let Some(suffix) = pat.strip_prefix('.') {
            if host == suffix || host.ends_with(&format!(".{suffix}")) {
                return true;
            }
            continue;
        }
        if host == pat {
            return true;
        }
    }
    false
}

/// 一条腿最终生效的代理：**config.yml 优先，空则回退环境变量**（22§2.2）。
///
/// `host` 只用于 `NO_PROXY` 判定；传 `None` 表示不判（构建 client 时尚不知道
/// 目标 host）。
pub fn resolve_leg_proxy(configured: Option<&str>, host: Option<&str>) -> Option<String> {
    if let Some(url) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(url.to_string());
    }
    if let Some(h) = host {
        if no_proxy_matches(h) {
            return None;
        }
    }
    env_proxy()
}

// ───────────────────────── PX-3 降级链 ─────────────────────────

/// 代理全灭后的兜底策略（`net.proxy_fallback`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProxyFallback {
    /// 直连兜底（默认：录制连续性优先，宁可暴露真实 IP 也别断播）。
    #[default]
    Direct,
    /// 直接失败（隐私优先的场景）。
    Fail,
}

impl ProxyFallback {
    /// 配置口径名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Fail => "fail",
        }
    }

    /// 从配置解析（未知值回落 `Direct`，与 `Default` 一致）。
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fail" | "error" | "strict" => Self::Fail,
            _ => Self::Direct,
        }
    }
}

/// 一次尝试失败的原因（22§5.1 把失败分成两类）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptFailure {
    /// 代理 URL / 认证字段配置错。
    Config,
    /// 407 / 认证被拒。
    Auth,
    /// 连接被拒。
    Connect,
    /// 域名解析失败（DoH 不可用 / 结果被污染）。
    ///
    /// 与 `Connect` 分开：DNS 坏了换代理、换直连都没用（直连同样用本地 DNS），
    /// 而且这不是代理故障，不该记成「代理降级」事件去告警。
    Dns,
    /// 超时。
    Timeout,
}

impl AttemptFailure {
    /// 是否配置错误类。
    ///
    /// **配置错误绝不降级直连**：直连会掩盖问题（用户以为代理在工作，
    /// 实际一直在裸奔），而且凭据错换直连后一切「恢复正常」，问题永久隐身。
    pub fn is_config_error(self) -> bool {
        matches!(self, Self::Config | Self::Auth)
    }

    /// 字面量（日志/指标标签用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Auth => "auth",
            Self::Connect => "connect",
            Self::Dns => "dns",
            Self::Timeout => "timeout",
        }
    }

    /// 中文处置建议。
    pub fn hint(self) -> &'static str {
        match self {
            Self::Config => {
                "代理 URL 或认证字段格式不对，检查 config.yml 的 net.proxies / net.proxy_auth"
            }
            Self::Auth => "代理认证被拒（407），检查用户名与密码；不会降级直连以免掩盖配置错误",
            Self::Connect => "代理端口不通，确认代理进程在运行且监听地址正确",
            Self::Dns => "域名解析失败：DoH 端点不可达或结果异常，直连/换代理都无法修复",
            Self::Timeout => "代理响应超时，可能被墙或带宽耗尽",
        }
    }
}

/// 降级链的下一步。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextStep {
    /// 换下一个备用代理重试。
    TryBackup(String),
    /// 直连兜底（仅 `ProxyFallback::Direct` 且非配置错误）。
    DirectFallback,
    /// 放弃，上抛错误。
    GiveUp,
}

impl NextStep {
    /// 字面量。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TryBackup(_) => "backup",
            Self::DirectFallback => "direct",
            Self::GiveUp => "give_up",
        }
    }
}

/// 决定下一步（22§5.1 的降级链，纯函数便于单测）。
///
/// 顺序：**配置错误立即放弃** → 有备用就换 → 否则按 fallback 决定直连或放弃。
/// 配置错误排第一是关键：一个填错的 URL 后面挂十个备用代理也只是白等十次。
pub fn next_step(
    failure: AttemptFailure,
    remaining: &[String],
    fallback: ProxyFallback,
) -> NextStep {
    if failure.is_config_error() {
        return NextStep::GiveUp;
    }
    if let Some(next) = remaining.first() {
        return NextStep::TryBackup(next.clone());
    }
    // DNS 解析失败换直连也救不了（直连同样走本地 DNS），只会把真实 IP 暴露给
    // 一个本来就连不上的假地址；直接放弃，且不记为代理降级。
    if failure == AttemptFailure::Dns {
        return NextStep::GiveUp;
    }
    match fallback {
        ProxyFallback::Direct => NextStep::DirectFallback,
        ProxyFallback::Fail => NextStep::GiveUp,
    }
}

// ───────────────────────── PX-4 降级计数 + 事件 ─────────────────────────

/// 一次降级记录（app 层转成 `vigilrec_notify::Event`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyDegradeEvent {
    /// 哪条腿。
    pub leg: ProxyLeg,
    /// 失败原因。
    pub reason: AttemptFailure,
    /// 采取的下一步。
    pub step: String,
    /// 时间戳（ms）。
    pub ts: i64,
}

/// 降级计数器（`proxy_degraded_total{leg}`，22§5.1）。
///
/// 为什么计数与事件分开：计数是给 `/metrics` 与告警阈值用的（要能跨重启累加
/// 到磁盘），事件是给人看的（要有原因与时间）。混在一起会让「只看计数的人」
/// 丢掉原因、让「只看事件的人」丢掉趋势。
/// 连续失败计数表：`(腿下标, 失败原因)` → `(连续次数, 最近一次时刻)`。
type StreakTable = HashMap<(usize, &'static str), (u32, i64)>;

#[derive(Debug, Default)]
pub struct ProxyDegradeStats {
    per_leg: [AtomicU64; ProxyLeg::ALL.len()],
    total: AtomicU64,
    pending: Mutex<Vec<ProxyDegradeEvent>>,
    /// `(腿下标, 失败原因)` → `(连续失败次数, 最近一次时刻)`。
    ///
    /// 用途是**事件层**的连续性抑制（不动 `per_leg/total` 累加指标）：代理拥塞
    /// 窗口里几十个请求会同时超时，逐个上报就是刷屏，也让人误以为「代理彻底坏了」。
    streaks: Mutex<StreakTable>,
    /// 关停静音：进程正在优雅退出时置位。
    ///
    /// 关闭阶段会主动取消在途请求，连接是被我们自己掐断的，`connect`/`timeout`
    /// 失败是预期行为而不是代理故障。没有这个开关，每次重启都会留下一条
    /// 「代理质量下降」（事件会落盘，重启后照样可见），纯噪音。
    muted: std::sync::atomic::AtomicBool,
}

/// 待处理事件上限（防止没人 drain 时无限增长）。
pub const MAX_PENDING_DEGRADE_EVENTS: usize = 256;

/// 同一腿同原因**连续**失败多少次才排一条事件。
///
/// 单次 `connect`/`timeout` 不报：那多半是同一拍抖动（7 路共用一个出口时代理
/// 带宽被打满就会出现），下一轮就自愈。连续 3 次才说明该腿真的不可用。
pub const DEGRADE_STREAK_THRESHOLD: u32 = 3;

/// 多久没有同类失败就把连续计数清零（毫秒）。
///
/// 没有这个窗口，「一天里零散失败 3 次」也会凑成一条事件；有了它，只有短时间
/// 内密集失败才算「持续故障」。
pub const DEGRADE_STREAK_RESET_MS: i64 = 10 * 60 * 1000;

impl ProxyDegradeStats {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 关停静音：置位后所有 `record` 直接丢弃（既不计指标也不排事件）。
    ///
    /// 只在进程退出路径调用；不可逆（进程本来就该退出了）。
    pub fn mute(&self) {
        self.muted.store(true, Ordering::Relaxed);
        // 已经排进队列但还没被编排循环取走的也一并丢弃：否则关停前最后一轮
        // flush 仍可能把它们写进落盘事件流。
        self.pending.lock().clear();
    }

    /// 是否已静音（测试与排障用）。
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// 记一次降级；累积计数，并按连续性决定是否排队一条事件。
    pub fn record(&self, leg: ProxyLeg, reason: AttemptFailure, step: &NextStep, ts: i64) {
        // 关停阶段自己掐断的连接不算服务质量，计数与事件都跳过。
        if self.muted.load(Ordering::Relaxed) {
            return;
        }
        self.per_leg[leg_index(leg)].fetch_add(1, Ordering::Relaxed);
        self.total.fetch_add(1, Ordering::Relaxed);
        if !self.should_publish(leg, reason, ts) {
            return;
        }
        let mut q = self.pending.lock();
        if q.len() < MAX_PENDING_DEGRADE_EVENTS {
            q.push(ProxyDegradeEvent {
                leg,
                reason,
                step: step.as_str().to_string(),
                ts,
            });
        }
    }

    /// 这次失败是否值得排一条事件。
    ///
    /// - `Config` / `Auth` 是**确定性**错误（URL 写错、密码错），第一次就要让人
    ///   看到——等「连续 3 次」只是把必须人工修的问题延后 3 个请求；
    /// - `Connect` / `Timeout` / `Dns` 是链路抖动，连续 `DEGRADE_STREAK_THRESHOLD`
    ///   次才报，之后每满该次数再报一条（持续故障仍有周期性可见性）。
    fn should_publish(&self, leg: ProxyLeg, reason: AttemptFailure, ts: i64) -> bool {
        if reason.is_config_error() {
            return true;
        }
        let mut map = self.streaks.lock();
        let entry = map
            .entry((leg_index(leg), reason.as_str()))
            .or_insert((0, ts));
        // 距上次同类失败太久：视为新一段，不把「早上的抖动」和「现在的抖动」拼一起。
        if ts.saturating_sub(entry.1) > DEGRADE_STREAK_RESET_MS {
            *entry = (0, ts);
        }
        entry.0 = entry.0.saturating_add(1);
        entry.1 = ts;
        let n = entry.0;
        n >= DEGRADE_STREAK_THRESHOLD
            && (n - DEGRADE_STREAK_THRESHOLD).is_multiple_of(DEGRADE_STREAK_THRESHOLD)
    }

    /// 某腿累计次数。
    pub fn count(&self, leg: ProxyLeg) -> u64 {
        self.per_leg[leg_index(leg)].load(Ordering::Relaxed)
    }

    /// 总次数。
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// 取走排队的事件。
    pub fn drain(&self) -> Vec<ProxyDegradeEvent> {
        std::mem::take(&mut *self.pending.lock())
    }

    /// 撤回仍在队列里、尚未被 drain 的某腿降级事件。
    ///
    /// 用于「平台根域探活成功」：那次失败是房间级接口（账号已删）而不是网络
    /// 故障，不能让它在 UI 上变成「代理质量下降」。只撤事件、**不回退**
    /// `per_leg/total` 计数器——那是累加指标，回退会让曲线出现负增长。
    pub fn forgive(&self, leg: ProxyLeg) {
        self.pending.lock().retain(|e| e.leg != leg);
        // 连续失败计数也清零：这次失败已判定「不是代理的问题」，不能让它继续
        // 往阈值上凑，否则下一次真抖动会被上一次的假失败推过线、直接报出来。
        self.streaks
            .lock()
            .retain(|(idx, _), _| *idx != leg_index(leg));
    }

    /// 是否超过告警阈值（`threshold` 次）。
    pub fn should_alert(&self, threshold: u64) -> bool {
        threshold > 0 && self.total() >= threshold
    }

    /// Prometheus 文本（`proxy_degraded_total{leg="cdn"} 3`）。
    pub fn render(&self) -> String {
        let mut s = String::from(
            "# HELP proxy_degraded_total 代理降级次数\n# TYPE proxy_degraded_total counter\n",
        );
        for leg in ProxyLeg::ALL {
            s.push_str(&format!(
                "proxy_degraded_total{{leg=\"{}\"}} {}\n",
                leg.as_str(),
                self.count(leg)
            ));
        }
        s
    }
}

fn leg_index(leg: ProxyLeg) -> usize {
    match leg {
        ProxyLeg::Api => 0,
        ProxyLeg::Cdn => 1,
        ProxyLeg::Browse => 2,
        ProxyLeg::Upload => 3,
    }
}

// ───────────────────────── PX-6 出口 IP 漂移 ─────────────────────────

/// 出口漂移类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitDrift {
    /// 出口 IP 变了（代理池在轮换）。
    IpChanged {
        /// 上次。
        previous: String,
        /// 本次。
        current: String,
    },
    /// 出口地区与期望不符（`loc=` 不匹配）。
    LocMismatch {
        /// 期望地区。
        expected: String,
        /// 实际地区。
        actual: String,
    },
}

impl ExitDrift {
    /// 告警键（与 `vigilrec_config::errcode::alert_key` 对齐）。
    pub fn alert_key(&self) -> &'static str {
        match self {
            Self::IpChanged { .. } => "proxy_exit_mismatch",
            Self::LocMismatch { .. } => "proxy_exit_mismatch",
        }
    }

    /// 中文说明。
    pub fn message(&self) -> String {
        match self {
            Self::IpChanged { previous, current } => {
                format!("代理出口 IP 变化: {previous} → {current}（代理池轮换，评估风控）")
            }
            Self::LocMismatch { expected, actual } => {
                format!("代理出口地区不符: 期望 {expected}，实际 {actual}")
            }
        }
    }
}

/// 每腿出口状态跟踪器（22§4.2）。
#[derive(Debug, Default)]
pub struct ExitTracker {
    last: Mutex<BTreeMap<ProxyLeg, (String, String)>>,
    drifts: AtomicU64,
}

impl ExitTracker {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 观察一次探测结果；返回漂移（首次观察不算漂移）。
    ///
    /// `expected_loc` 为空表示不校验地区。
    pub fn observe(
        &self,
        leg: ProxyLeg,
        exit_ip: &str,
        exit_loc: &str,
        expected_loc: Option<&str>,
    ) -> Option<ExitDrift> {
        let ip = exit_ip.trim();
        if ip.is_empty() {
            return None;
        }
        let expected = expected_loc.map(str::trim).filter(|s| !s.is_empty());
        if let Some(exp) = expected {
            if !exit_loc.trim().is_empty() && !exit_loc.trim().eq_ignore_ascii_case(exp) {
                self.drifts.fetch_add(1, Ordering::Relaxed);
                return Some(ExitDrift::LocMismatch {
                    expected: exp.to_string(),
                    actual: exit_loc.trim().to_string(),
                });
            }
        }
        let mut guard = self.last.lock();
        match guard.get(&leg) {
            Some((prev, _)) if prev == ip => None,
            Some((prev, _)) => {
                let drift = ExitDrift::IpChanged {
                    previous: prev.clone(),
                    current: ip.to_string(),
                };
                guard.insert(leg, (ip.to_string(), exit_loc.trim().to_string()));
                self.drifts.fetch_add(1, Ordering::Relaxed);
                Some(drift)
            }
            None => {
                guard.insert(leg, (ip.to_string(), exit_loc.trim().to_string()));
                None
            }
        }
    }

    /// 某腿上次看到的出口。
    pub fn last(&self, leg: ProxyLeg) -> Option<(String, String)> {
        self.last.lock().get(&leg).cloned()
    }

    /// 累计漂移次数。
    pub fn drifts(&self) -> u64 {
        self.drifts.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// 单次链路抖动不报事件：7 路录公共用一个出口时，拥塞窗口里每个请求都会
    /// 超时，逐次上报就是刷屏（线上表现为每 70 秒一条「代理不可用」）。
    #[test]
    fn transient_failures_need_streak_before_event() {
        let s = ProxyDegradeStats::new();
        let step = NextStep::GiveUp;
        s.record(ProxyLeg::Api, AttemptFailure::Timeout, &step, 1_000);
        s.record(ProxyLeg::Api, AttemptFailure::Timeout, &step, 2_000);
        assert!(s.drain().is_empty(), "1~2 次抖动不该报");
        s.record(ProxyLeg::Api, AttemptFailure::Timeout, &step, 3_000);
        assert_eq!(s.drain().len(), 1, "连续 3 次才报一条");
        for ts in [4_000, 5_000] {
            s.record(ProxyLeg::Api, AttemptFailure::Timeout, &step, ts);
        }
        assert!(s.drain().is_empty(), "未满下一档不重复报");
        s.record(ProxyLeg::Api, AttemptFailure::Timeout, &step, 6_000);
        assert_eq!(s.drain().len(), 1, "持续故障每满 3 次报一条");
        assert_eq!(s.total(), 6, "抑制事件不能丢累加指标");
    }

    /// 配置/认证错误是确定性的，第一次就必须报——等 3 次只是把「密码填错」
    /// 这种必须人工修的问题延后。
    #[test]
    fn config_errors_publish_immediately() {
        let s = ProxyDegradeStats::new();
        s.record(ProxyLeg::Cdn, AttemptFailure::Auth, &NextStep::GiveUp, 1);
        assert_eq!(s.drain().len(), 1);
        s.record(ProxyLeg::Cdn, AttemptFailure::Config, &NextStep::GiveUp, 2);
        assert_eq!(s.drain().len(), 1);
    }

    /// 关停静音后，降级既不计指标也不排事件（关闭阶段自己掐断的连接不算故障）。
    #[test]
    fn muted_stats_ignore_everything() {
        let s = ProxyDegradeStats::new();
        s.record(ProxyLeg::Cdn, AttemptFailure::Config, &NextStep::GiveUp, 1);
        assert_eq!(s.drain().len(), 1, "静音前照常");
        s.mute();
        assert!(s.is_muted());
        s.record(ProxyLeg::Cdn, AttemptFailure::Config, &NextStep::GiveUp, 2);
        assert!(s.drain().is_empty(), "静音后不再排事件");
        assert_eq!(s.count(ProxyLeg::Cdn), 1, "计数也不涨");
    }

    /// 长时间没有同类失败就从头计数，不把一天里零散的三次拼成一条事件。
    #[test]
    fn streak_resets_after_idle_window() {
        let s = ProxyDegradeStats::new();
        let step = NextStep::GiveUp;
        s.record(ProxyLeg::Api, AttemptFailure::Timeout, &step, 0);
        s.record(ProxyLeg::Api, AttemptFailure::Timeout, &step, 1_000);
        s.record(
            ProxyLeg::Api,
            AttemptFailure::Timeout,
            &step,
            DEGRADE_STREAK_RESET_MS + 2_000,
        );
        assert!(s.drain().is_empty(), "跨过空闲窗口后重新计数");
    }

    /// `forgive` 既撤事件也清连续计数，避免「假失败」把下一次真抖动推过线。
    #[test]
    fn forgive_clears_streak() {
        let s = ProxyDegradeStats::new();
        let step = NextStep::GiveUp;
        s.record(ProxyLeg::Api, AttemptFailure::Timeout, &step, 1);
        s.record(ProxyLeg::Api, AttemptFailure::Timeout, &step, 2);
        s.forgive(ProxyLeg::Api);
        s.record(ProxyLeg::Api, AttemptFailure::Timeout, &step, 3);
        assert!(s.drain().is_empty(), "清过计数后只剩 1 次，不该报");
    }

    #[test]
    fn empty_means_direct_not_env_proxy() {
        let legs = ProxyLegs::default();
        assert!(legs.all_direct());
        for leg in ProxyLeg::ALL {
            assert_eq!(legs.get(leg), None, "{leg:?} 应直连");
        }
    }

    /// 空白串也算未配置：配置里手敲的空格不该变成非法代理。
    #[test]
    fn whitespace_is_treated_as_unset() {
        let legs = ProxyLegs {
            api: "   ".into(),
            cdn: "\t\n".into(),
            browse: String::new(),
            upload: String::new(),
        };
        assert!(legs.all_direct());
        assert!(legs.validated().is_ok());
    }

    #[test]
    fn legs_are_independent() {
        let legs = ProxyLegs {
            api: "socks5://127.0.0.1:1080".into(),
            cdn: String::new(),
            browse: "http://user:pass@proxy.local:8080".into(),
            upload: String::new(),
        };
        assert_eq!(legs.get(ProxyLeg::Api), Some("socks5://127.0.0.1:1080"));
        assert_eq!(legs.get(ProxyLeg::Cdn), None);
        assert_eq!(
            legs.get(ProxyLeg::Browse),
            Some("http://user:pass@proxy.local:8080")
        );
        assert!(!legs.all_direct());
    }

    #[test]
    fn validate_accepts_supported_schemes() {
        for url in [
            "http://127.0.0.1:8080",
            "https://proxy.example.com:443",
            "socks5://127.0.0.1:1080",
            "socks5://user:pass@127.0.0.1:1080",
            "http://proxy.local:3128/path",
        ] {
            assert!(validate_proxy_url(url).is_ok(), "{url} 应通过");
        }
    }

    #[test]
    fn validate_rejects_bad_urls() {
        for url in [
            "127.0.0.1:1080",     // 缺 scheme
            "ftp://127.0.0.1:21", // scheme 不支持
            "socks4://127.0.0.1:1080",
            "http://",   // 只有 scheme
            "http:///x", // 空 authority
        ] {
            assert!(validate_proxy_url(url).is_err(), "{url} 应被拒绝");
        }
    }

    #[test]
    fn validated_reports_which_leg() {
        let legs = ProxyLegs {
            api: String::new(),
            cdn: "bogus".into(),
            browse: String::new(),
            upload: String::new(),
        };
        let err = legs.validated().unwrap_err().to_string();
        assert!(err.contains("cdn 腿"), "错误必须指明是哪条腿: {err}");
    }

    #[test]
    fn from_config_proxies() {
        let c = vigilrec_config::model::ProxiesConfig {
            api: "socks5://a:1".into(),
            cdn: "socks5://b:2".into(),
            browse: String::new(),
            upload: "socks5://c:3".into(),
            expected_exit_loc: String::new(),
        };
        let legs = ProxyLegs::from(&c);
        assert_eq!(legs.get(ProxyLeg::Api), Some("socks5://a:1"));
        assert_eq!(legs.get(ProxyLeg::Cdn), Some("socks5://b:2"));
        assert_eq!(legs.get(ProxyLeg::Browse), None);
    }

    #[test]
    fn direct_config_is_valid_and_masked_empty() {
        let cfg = ProxyConfig::default();
        assert!(cfg.is_direct());
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.masked(), "");
        assert!(cfg.build_wreq().is_err(), "直连腿不该构造 Proxy");
    }

    #[test]
    fn auth_fields_must_come_in_pairs() {
        let mut cfg = ProxyConfig::new("socks5://127.0.0.1:1080");
        cfg.username = Some("u".into());
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("同时提供"), "{err}");

        cfg.password = Some(String::new());
        assert!(cfg.validate().is_err(), "空密码也算不完整");

        cfg.password = Some("p".into());
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.auth().unwrap().username, "u");
    }

    #[test]
    fn inline_userinfo_is_detected() {
        assert!(ProxyConfig::new("http://u:p@10.0.0.2:8080").has_inline_userinfo());
        assert!(ProxyConfig::new("socks5://u:p@h:1080").has_inline_userinfo());
        assert!(!ProxyConfig::new("socks5://h:1080").has_inline_userinfo());
        assert!(!ProxyConfig::new("socks5://h:1080/path").has_inline_userinfo());
    }

    #[test]
    fn masked_never_leaks_credentials() {
        let cfg = ProxyConfig::with_auth("http://10.0.0.2:8080", "alice", "s3cr3t");
        let m = cfg.masked();
        assert!(!m.contains("alice"), "{m}");
        assert!(!m.contains("s3cr3t"), "{m}");
        assert!(m.contains("10.0.0.2:8080"), "{m}");

        let inline = ProxyConfig::new("http://bob:hunter2@10.0.0.2:8080");
        let mi = inline.masked();
        assert!(!mi.contains("bob"), "{mi}");
        assert!(!mi.contains("hunter2"), "{mi}");
        assert!(mi.starts_with("http://***@"), "{mi}");
    }

    #[test]
    fn build_wreq_applies_separate_auth() {
        let cfg = ProxyConfig::with_auth("socks5://127.0.0.1:1080", "u", "p");
        assert!(cfg.build_wreq().is_ok());
        // URL 本身不带凭据，凭据通过 basic_auth 施加。
        assert!(!cfg.has_inline_userinfo());
    }

    #[test]
    fn to_configs_attaches_per_leg_auth() {
        let legs = ProxyLegs {
            api: String::new(),
            cdn: "socks5://h:1080".into(),
            browse: "http://b:8080".into(),
            upload: String::new(),
        };
        let mut auth = BTreeMap::new();
        auth.insert(ProxyLeg::Cdn, ProxyAuth::new("u", "p"));
        let cfgs = legs.to_configs(&auth);
        assert_eq!(cfgs.len(), 2);
        assert!(!cfgs.contains_key(&ProxyLeg::Api), "直连腿不出现");
        assert_eq!(
            cfgs.get(&ProxyLeg::Cdn).unwrap().auth().unwrap().username,
            "u"
        );
        assert!(cfgs.get(&ProxyLeg::Browse).unwrap().auth().is_none());
    }

    #[test]
    fn leg_parse_roundtrip() {
        for leg in ProxyLeg::ALL {
            assert_eq!(ProxyLeg::parse(leg.as_str()), Some(leg));
        }
        assert_eq!(ProxyLeg::parse("CDN"), Some(ProxyLeg::Cdn));
        assert_eq!(ProxyLeg::parse("nope"), None);
    }

    #[test]
    fn fallback_parse_defaults_to_direct() {
        assert_eq!(ProxyFallback::parse("fail"), ProxyFallback::Fail);
        assert_eq!(ProxyFallback::parse("FAIL"), ProxyFallback::Fail);
        assert_eq!(ProxyFallback::parse("strict"), ProxyFallback::Fail);
        assert_eq!(ProxyFallback::parse("direct"), ProxyFallback::Direct);
        assert_eq!(ProxyFallback::parse(""), ProxyFallback::Direct);
        assert_eq!(ProxyFallback::default(), ProxyFallback::Direct);
    }

    #[test]
    fn config_errors_never_fall_back_to_direct() {
        let backups = vec!["socks5://b:1".to_string()];
        for failure in [AttemptFailure::Config, AttemptFailure::Auth] {
            assert_eq!(
                next_step(failure, &backups, ProxyFallback::Direct),
                NextStep::GiveUp,
                "{failure:?} 不得降级"
            );
        }
        assert!(AttemptFailure::Auth.is_config_error());
        assert!(!AttemptFailure::Timeout.is_config_error());
    }

    #[test]
    fn dns_failure_gives_up_instead_of_exposing_real_ip() {
        assert_eq!(
            next_step(AttemptFailure::Dns, &[], ProxyFallback::Direct),
            NextStep::GiveUp,
            "DNS 失败换直连只会连到被污染的假 IP"
        );
        // 有备用仍可先试备用（不同出口可能拿到不同解析结果前的连接）。
        assert_eq!(
            next_step(
                AttemptFailure::Dns,
                &["socks5://b:1".to_string()],
                ProxyFallback::Direct
            ),
            NextStep::TryBackup("socks5://b:1".into())
        );
        assert!(!AttemptFailure::Dns.is_config_error());
    }

    #[test]
    fn transient_failures_walk_backups_then_fallback() {
        let backups = vec!["socks5://b:1".to_string(), "socks5://c:2".to_string()];
        assert_eq!(
            next_step(AttemptFailure::Connect, &backups, ProxyFallback::Direct),
            NextStep::TryBackup("socks5://b:1".into())
        );
        assert_eq!(
            next_step(AttemptFailure::Timeout, &[], ProxyFallback::Direct),
            NextStep::DirectFallback
        );
        assert_eq!(
            next_step(AttemptFailure::Timeout, &[], ProxyFallback::Fail),
            NextStep::GiveUp
        );
    }

    #[test]
    fn degrade_stats_count_per_leg_and_queue_events() {
        let s = ProxyDegradeStats::new();
        s.record(
            ProxyLeg::Cdn,
            AttemptFailure::Config,
            &NextStep::DirectFallback,
            1,
        );
        s.record(ProxyLeg::Cdn, AttemptFailure::Auth, &NextStep::GiveUp, 2);
        s.record(ProxyLeg::Api, AttemptFailure::Auth, &NextStep::GiveUp, 3);
        assert_eq!(s.count(ProxyLeg::Cdn), 2);
        assert_eq!(s.count(ProxyLeg::Api), 1);
        assert_eq!(s.count(ProxyLeg::Browse), 0);
        assert_eq!(s.total(), 3);
        assert!(s.should_alert(3));
        assert!(!s.should_alert(0));
        let events = s.drain();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].leg, ProxyLeg::Cdn);
        assert_eq!(events[0].reason, AttemptFailure::Config);
        assert_eq!(events[0].step, "direct");
        assert!(s.drain().is_empty(), "drain 后清空");
    }

    #[test]
    fn degrade_render_is_prometheus_text() {
        let s = ProxyDegradeStats::new();
        s.record(ProxyLeg::Browse, AttemptFailure::Auth, &NextStep::GiveUp, 1);
        let text = s.render();
        assert!(text.contains("# TYPE proxy_degraded_total counter"));
        assert!(text.contains("proxy_degraded_total{leg=\"browse\"} 1"));
        assert!(text.contains("proxy_degraded_total{leg=\"cdn\"} 0"));
    }

    #[test]
    fn pending_events_are_capped() {
        let s = ProxyDegradeStats::new();
        for i in 0..(MAX_PENDING_DEGRADE_EVENTS as i64 + 50) {
            // 用确定性错误（`Config`）绕开链路抖动的连续失败抑制：
            // 本测试只验证队列上限，不验证去抖。
            s.record(ProxyLeg::Cdn, AttemptFailure::Config, &NextStep::GiveUp, i);
        }
        assert_eq!(s.drain().len(), MAX_PENDING_DEGRADE_EVENTS);
        assert_eq!(
            s.total() as usize,
            MAX_PENDING_DEGRADE_EVENTS + 50,
            "计数不受上限影响"
        );
    }

    #[test]
    fn exit_drift_detects_ip_change_but_not_first_seen() {
        let t = ExitTracker::new();
        assert_eq!(t.observe(ProxyLeg::Cdn, "1.1.1.1", "JP", None), None);
        assert_eq!(t.observe(ProxyLeg::Cdn, "1.1.1.1", "JP", None), None);
        let drift = t.observe(ProxyLeg::Cdn, "2.2.2.2", "JP", None).unwrap();
        assert_eq!(
            drift,
            ExitDrift::IpChanged {
                previous: "1.1.1.1".into(),
                current: "2.2.2.2".into()
            }
        );
        assert_eq!(drift.alert_key(), "proxy_exit_mismatch");
        assert!(drift.message().contains("2.2.2.2"));
        assert_eq!(t.drifts(), 1);
        assert_eq!(t.last(ProxyLeg::Cdn).unwrap().0, "2.2.2.2");
    }

    #[test]
    fn exit_drift_detects_region_mismatch() {
        let t = ExitTracker::new();
        let drift = t
            .observe(ProxyLeg::Api, "9.9.9.9", "US", Some("JP"))
            .unwrap();
        assert_eq!(
            drift,
            ExitDrift::LocMismatch {
                expected: "JP".into(),
                actual: "US".into()
            }
        );
        // 地区不符时不更新基线，避免下一次再报一遍 IP 变化掩盖真问题。
        assert_eq!(t.observe(ProxyLeg::Api, "9.9.9.9", "JP", Some("JP")), None);
        assert_eq!(t.drifts(), 1);
    }

    #[test]
    fn exit_tracker_ignores_empty_ip() {
        let t = ExitTracker::new();
        assert_eq!(t.observe(ProxyLeg::Cdn, "", "JP", None), None);
        assert_eq!(t.observe(ProxyLeg::Cdn, "   ", "", None), None);
        assert_eq!(t.drifts(), 0);
    }

    /// 环境变量优先级：config.yml 非空时**不读**环境变量。
    #[test]
    fn config_wins_over_env() {
        assert_eq!(
            resolve_leg_proxy(Some("socks5://configured:1080"), None),
            Some("socks5://configured:1080".to_string())
        );
        assert_eq!(resolve_leg_proxy(Some("   "), Some("__no_such_host__")), {
            // 空白配置 = 未配置；没有 NO_PROXY 命中时回退环境变量。
            env_proxy()
        });
    }

    #[test]
    fn no_proxy_star_disables_env_proxy() {
        // 直接测纯函数行为：`*` 命中任意 host。
        let prev = std::env::var("NO_PROXY").ok();
        std::env::set_var("NO_PROXY", "*");
        assert!(no_proxy_matches("example.com"));
        assert!(no_proxy_matches("a.b.c"));
        std::env::set_var("NO_PROXY", ".internal,localhost");
        assert!(no_proxy_matches("svc.internal"));
        assert!(no_proxy_matches("internal"));
        assert!(no_proxy_matches("localhost"));
        assert!(!no_proxy_matches("example.com"));
        match prev {
            Some(v) => std::env::set_var("NO_PROXY", v),
            None => std::env::remove_var("NO_PROXY"),
        }
    }

    #[test]
    fn env_proxy_keys_put_https_first() {
        assert_eq!(ENV_PROXY_KEYS[0], "HTTPS_PROXY");
        assert!(ENV_PROXY_KEYS.contains(&"ALL_PROXY"));
        assert!(ENV_PROXY_KEYS.contains(&"http_proxy"));
    }
}
