//! 统一 HTTP 客户端（L2 网络层）。
//!
//! 分三层：
//! - **指纹栈**（[`profile`]）：wreq(BoringSSL) + `wreq-util` 模拟档，TLS
//!   (JA3/JA4) / H2(Akamai) / 头序 / UA 全部同版本，直连腿与 ECH 腿不分叉。
//! - **代理分腿**（[`proxy`]）：`api` / `cdn` / `browse` 三条腿独立，空 =
//!   显式 `no_proxy`（不是「回落系统代理」——避免环境变量偷偷生效）。
//! - **限流**（[`limit`]）：每 host 令牌桶 + 全局并发信号量，探测与录制共用预算。
//!
//! L1 适配器只通过 [`HttpClient`] 发起请求；指纹/代理/限流全部在本 crate 统一施加，
//! 平台层看不到也不该看到这些细节。

pub mod cdn;
pub mod cookie;
pub mod doh_resolver;
pub mod ech;
pub mod gbdt;
pub mod legs;
pub mod limit;
pub mod predict;
pub mod pressure;
pub mod profile;
pub mod proxy;
pub mod proxy_probe;
pub mod retry;
pub mod selector;
pub mod time;
pub mod token;
pub mod trust;
pub mod urlx;
pub mod warmup;

use std::sync::Arc;
use std::time::Duration;

/// 幂等请求的最大尝试次数（含首次）。对齐 girlscam `MAX_ATTEMPTS=3`。
const MAX_ATTEMPTS: u32 = 3;
/// 重试退避基数：`base * 2^(attempt-1)`，再叠加 full-jitter。
const BASE_BACKOFF_MS: u64 = 250;

/// 计算第 `attempt` 次（1 起）重试前的退避：`BASE_BACKOFF_MS * 2^(attempt-1)`
/// 叠加 `[0, backoff]` 的 full-jitter，缓解请求同步重放。
fn jitter_backoff(attempt: u32) -> Duration {
    use rand::Rng;
    let base = BASE_BACKOFF_MS.saturating_mul(1u64 << (attempt.saturating_sub(1)).min(6));
    let jitter = rand::thread_rng().gen_range(0..=base);
    Duration::from_millis(base + jitter)
}

pub use cdn::{
    CdnCandidate, CdnError, CdnHttp, CdnRacer, RaceWin, ECH_ATTEMPT_TIMEOUT, ECH_FALLBACK_TIMEOUT,
    FIRST_TRY_TIMEOUT, NOT_FOUND_QUORUM, RACE_COLLECT_TIMEOUT,
};
pub use ech::{EchByLeg, EchClients, EchPool, EchTarget};
pub use gbdt::{
    Gbdt, GbdtError, Model as GbdtModel, ModelSlot, Node as GbdtNode, Task as GbdtTask,
    Tree as GbdtTree,
};
pub use legs::{
    auth_from_config, leg_proxy_config, run_chain, AttemptError, FallbackChain, FallbackClient,
    FallbackOutcome, LegRegistry, ReloadReport,
};
pub use limit::{HostLimiter, LimitConfig};
pub use predict::{
    host_hash, room_hash, PredictionEngine, SampleStore, ScheduleFeatures, ScheduleHistograms,
    TrainReport, CDN_FEATURE_NAMES, MIN_CDN_HOSTS, MIN_CDN_SAMPLES, MIN_SCHEDULE_POSITIVES,
    MIN_SCHEDULE_SAMPLES, SCHEDULE_FEATURE_NAMES,
};
pub use pressure::{
    current as network_pressure, set as set_network_pressure, worst as worst_network_pressure,
    NetworkPressure, DEGRADED_MS, STRESSED_MS,
};
pub use profile::{BrowserEmulation, ClientProfile, CookieJarPolicy, LegProfile};
pub use proxy::{
    env_proxy, next_step, no_proxy_matches, resolve_leg_proxy, validate_proxy_url, AttemptFailure,
    ExitDrift, ExitTracker, NextStep, ProxyAuth, ProxyConfig, ProxyDegradeEvent, ProxyDegradeStats,
    ProxyFallback, ProxyLeg, ProxyLegs, ENV_PROXY_KEYS, MAX_PENDING_DEGRADE_EVENTS,
};
pub use proxy_probe::{
    exit_matches, mask_proxy, parse_trace, probe_proxy, ProxyFailure, ProxyProbe, TraceInfo,
};
pub use retry::retry_after;
pub use selector::{
    hour_and_dow, CdnSelector, EstimateSource, HostSnapshot, HostStat, ANOMALY_COOLDOWN_MS,
    ANOMALY_FACTOR, ANOMALY_MIN_SAMPLES, BASE_COOLDOWN_MS, CONSECUTIVE_ANOMALY_THRESHOLD,
    CONSECUTIVE_FAILURE_THRESHOLD, EWMA_ALPHA, EXPLORE_PROBABILITY, MAX_COOLDOWN_MS,
    MIN_SAMPLES_FOR_CONFIDENCE, PROBE_BLEND, PROBE_MIN_SAMPLES, RECENT_CAP, SPREAD_ABS_MS,
    SPREAD_TOLERANCE,
};
pub use time::now_ms;
pub use token::{RefreshFn, TokenError, TokenManager, TokenRecord};
pub use urlx::{form_encode, percent_encode, split_url};
pub use warmup::WarmupCredential;

/// 网络层错误（L1 `SourceError::Network` 的来源）。
///
/// `Request` 保留**完整 source 链**（见 [`format_send_error`]）——只有顶层
/// "error sending request" 看不出是 DNS 失败、连接重置、超时还是代理拒绝。
#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("请求失败: {0}")]
    Request(String),
    #[error("状态码异常: {status} {url}")]
    Status { status: u16, url: String },
    #[error("响应体解析失败: {0}")]
    Decode(String),
    #[error("超时: {0}")]
    Timeout(String),
    /// ECH 客户端的连接层失败（握手/TLS/被拒）。仅由 ECH 腿的发送路径产生，
    /// 上层据此回退一次到无 ECH 的 base client（base 自身不产生此变体，防循环）。
    #[error("ECH 握手失败: {0}")]
    EchHandshake(String),
    #[error("代理不可用: {0}")]
    Proxy(String),
    #[error("限流等待被取消: {0}")]
    RateLimited(String),
    #[error("响应体超过上限: {max} 字节")]
    BodyTooLarge { max: usize },
}

impl NetError {
    /// 该错误是否**值得重试**（传输层/超时/可重试状态码）。
    ///
    /// 对齐 girlscam `is_retryable`（client.rs:243-268）：只对
    /// 408/425/429/500..=599 状态、超时、传输层失败重试；解码/代理/ECH 等
    /// 结构性错误不在此列（ECH 由 [`NetClient::execute`] 单独做一次回退）。
    pub fn is_retryable(&self) -> bool {
        match self {
            NetError::Timeout(_) => true,
            // 传输层失败（连接重置/对端关闭/流读取中断）归为 Request。
            NetError::Request(_) => true,
            NetError::Status { status, .. } => matches!(*status, 408 | 425 | 429 | 500..=599),
            _ => false,
        }
    }
}

/// 请求头集合（有序、可覆盖）。避免直接依赖 http crate 的重型类型，用轻量别名。
pub type Headers = Vec<(String, String)>;

/// 一个 HTTP 响应（已读取为字节）。
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub headers: Headers,
}

impl HttpResponse {
    pub fn text(&self) -> Result<String, NetError> {
        String::from_utf8(self.body.clone()).map_err(|e| NetError::Decode(e.to_string()))
    }
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// 首个同名响应头（大小写不敏感）。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// L1 用的统一 HTTP 客户端接口。实现可替换（L1 测试注入 mock）。
#[async_trait::async_trait]
pub trait HttpClient: Send + Sync {
    async fn get(&self, url: &str, headers: &Headers) -> Result<HttpResponse, NetError>;

    /// 带上限的 GET：响应体超过 `max_bytes` 立即中止，返回 [`NetError::BodyTooLarge`]。
    ///
    /// 默认实现读完再判（给 mock 用；`NetClient` 覆盖成真的流式截止）。
    async fn get_limited(
        &self,
        url: &str,
        headers: &Headers,
        max_bytes: usize,
    ) -> Result<HttpResponse, NetError> {
        let resp = self.get(url, headers).await?;
        if resp.body.len() > max_bytes {
            return Err(NetError::BodyTooLarge { max: max_bytes });
        }
        Ok(resp)
    }

    async fn post(
        &self,
        url: &str,
        headers: &Headers,
        body: Vec<u8>,
    ) -> Result<HttpResponse, NetError>;
    /// HEAD 请求，用于轻量可达性/状态码探测（对齐 streamget `get_response_status`）。
    async fn head(&self, url: &str, headers: &Headers) -> Result<u16, NetError>;

    /// 流式 GET：边收边喂给 `sink`，返回状态码与响应头。
    ///
    /// 分片下载必须走这条——整读 body 既撑内存又让限速失效。
    async fn get_stream(
        &self,
        url: &str,
        headers: &Headers,
        sink: &mut (dyn ChunkSink + Send),
    ) -> Result<StreamHead, NetError>;

    /// 建立 WebSocket（FC2 等平台用 WS 下发 HLS 清单地址）。
    ///
    /// 默认返回「不支持」：绝大多数 mock 与 [`PlainClient`] 用不到这条能力，
    /// 加一个带默认实现的方法，既避免改动十几个既有 `impl`，又让不支持变成
    /// **显式错误**而不是悄悄走 HTTP。
    async fn websocket(
        &self,
        url: &str,
        headers: &Headers,
    ) -> Result<Box<dyn NetWebSocket>, NetError> {
        let _ = (url, headers);
        Err(NetError::Request("当前客户端不支持 WebSocket".into()))
    }
}

/// 流式下载的分块接收器。
///
/// 为什么不用「返回整个 body」：分片可能有几十 MB，全读进内存再落盘会让
/// 并发 8 路时内存峰值到几百 MB；更要紧的是**限速必须按块生效**——只有边收边
/// 预约带宽，才能把瞬时速度压到 limit 以下，读完再限速等于没限。
#[async_trait::async_trait]
pub trait ChunkSink: Send {
    /// 收到一块数据。返回 `Err` 会中止下载（错误原样上抛）。
    async fn chunk(&mut self, data: &[u8]) -> Result<(), NetError>;

    /// 响应头到达、正文开始之前的钩子。
    ///
    /// 续传场景必须在这里决策：服务器回 `200`（忽略 Range）时要 `truncate` 重写，
    /// 回 `206` 时要 `append`。若等正文到齐再判断，文件已经被写成
    /// 「旧前半段 + 新后半段」的拼接垃圾，播放器只在尾部报错。
    ///
    /// 默认空实现：不需要按状态码分支的 sink 无需关心。
    async fn on_head(&mut self, head: &StreamHead) -> Result<(), NetError> {
        let _ = head;
        Ok(())
    }
}

/// WebSocket 连接抽象（net 层统一建立，L1 适配器只收发文本帧）。
///
/// 为什么不是「返回 wreq::ws::WebSocket」：适配层依赖 `vigilrec_net` 而不是
/// 直接依赖指纹栈，测试注入的假客户端也必须能实现这条能力，否则每个用到
/// WS 的平台适配器测试都得连真网。
#[async_trait::async_trait]
pub trait NetWebSocket: Send {
    /// 发送一条文本帧（JSON 控制消息）。
    async fn send_text(&mut self, text: &str) -> Result<(), NetError>;

    /// 收下一条文本帧。正常关闭返回 `Ok(None)`（对齐 wreq 的 `recv` 语义）。
    async fn recv_text(&mut self) -> Option<Result<String, NetError>>;

    /// 尽力发 close 帧（对端已断也不报错）。
    async fn close(&mut self);
}

/// 流式响应的头部信息（body 已由 [`ChunkSink`] 消费）。
#[derive(Debug, Clone)]
pub struct StreamHead {
    /// 状态码。
    pub status: u16,
    /// 响应头。
    pub headers: Headers,
}

impl StreamHead {
    /// `Content-Length`（若声明）。
    pub fn content_length(&self) -> Option<u64> {
        self.header("content-length")
            .and_then(|v| v.trim().parse().ok())
    }

    /// 首个同名响应头（大小写不敏感）。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// 展开完整 `source` 原因链：`top → source → ...`。
///
/// `e.to_string()` 只给顶层 "error sending request"，看不出 DNS 失败 / 连接
/// 重置 / 超时 / 代理拒绝。对 `Error` 泛型——reqwest 与 wreq 共用同一实现
/// （对齐 `refs/StripchatRecorder/backend/src/platform/stripchat/net.rs:153`）。
pub fn format_send_error(e: &(impl std::error::Error + ?Sized)) -> String {
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        msg.push_str(" → ");
        msg.push_str(&s.to_string());
        src = s.source();
    }
    msg
}

/// 带限流与代理分腿的 HTTP 客户端。
///
/// 一个实例对应一条**代理腿**（api / cdn / browse 各一个实例）：wreq 的
/// `Proxy` 是 client 级配置，换腿必须换 client——这也正是分腿的物理意义
/// （不同出口 = 不同 TCP 连接池，不能混用）。
pub struct NetClient {
    inner: wreq::Client,
    limiter: Arc<HostLimiter>,
    /// 该实例绑定的腿（日志/排障用）。
    leg: ProxyLeg,
    /// 该腿实际生效的指纹档（Api 腿 H2 优先、其余默认；见 [`LegProfile`]）。
    tier: LegProfile,
    /// ECH 腿专用：无 ECH 的同档 base 客户端，握手失败时回退一次。
    ///
    /// 仅当本实例由 `ech: Some(...)` 构建时为 `Some`；base 自身的这个字段
    /// 恒为 `None`——回退链只有一级，结构上杜绝来回弹跳。
    ech_base: Option<Arc<NetClient>>,
    /// ECH 通道池（按主机名按需探活）：**API 腿常态 ECH**（对齐 refs
    /// `api_client_for`）。`None` = 本腿不挂 ECH（CDN 腿走竞速兜底、
    /// browse 腿要保指纹与页面行为），或 `net.ech_hosts` 为空（ECH 关闭）。
    ech: Option<Arc<EchClients>>,
    /// 该实例服务的平台（平台分组限流键）；全局腿为 `None`，由
    /// [`Self::with_platform`] 在按房间装配时钉上。
    platform: Option<String>,
}

impl std::fmt::Debug for NetClient {
    /// 手写而非 derive：`wreq::Client` 无 `Debug`，且**不能**把代理凭据
    /// 打出来——这个类型出现在 `LegRegistry` 的 `Debug` 里，会被日志与
    /// panic 信息原样输出。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetClient")
            .field("leg", &self.leg)
            .field("tier", &self.tier)
            .field("ech_fallback", &self.ech_base.is_some())
            .field("ech_pool", &self.ech.is_some())
            .finish()
    }
}

impl NetClient {
    /// 用一条腿的代理（空 = 直连）构造客户端。
    ///
    /// `ech` 为 `Some` 时注入借用 ECH 栈并把目标主机钉到 CF 任播 IP
    /// （见 [`profile::EchTarget`]）。
    pub fn build(
        profile: ClientProfile,
        proxy_url: Option<&str>,
        ech: Option<&profile::EchTarget>,
        limiter: Arc<HostLimiter>,
    ) -> Result<Arc<Self>, NetError> {
        let leg = ProxyLeg::Api; // 调用方通常用 `with_leg` 覆盖，仅作默认
        Self::build_with_leg(profile, proxy_url, ech, limiter, leg)
    }

    /// 构造并标注该实例所属的腿。
    pub fn build_with_leg(
        profile: ClientProfile,
        proxy_url: Option<&str>,
        ech: Option<&profile::EchTarget>,
        limiter: Arc<HostLimiter>,
        leg: ProxyLeg,
    ) -> Result<Arc<Self>, NetError> {
        // 按腿显式选档：Api 腿用 H2 优先指纹，其余腿保持默认（见 `build_leg`）。
        let tier = LegProfile::for_leg(leg);
        let cookie = CookieJarPolicy::for_leg(leg);
        let inner = if tier.is_h2_priority() {
            profile.build_api_with_cookie(proxy_url, ech, cookie)?
        } else {
            profile.build_with_cookie(proxy_url, ech, cookie)?
        };
        // ECH 腿额外备一份无 ECH 的同档客户端：握手失败时回退一次（22§2.2）。
        // base 自身以 `ech: None` 构造，其 ech_base 必为 None（只回退一级）。
        let ech_base = wrap_ech_base(
            || {
                if tier.is_h2_priority() {
                    profile.build_api_with_cookie(proxy_url, None, cookie)
                } else {
                    profile.build_with_cookie(proxy_url, None, cookie)
                }
            },
            &limiter,
            leg,
            tier,
            ech.is_some(),
        )?;
        Ok(Arc::new(Self {
            inner,
            limiter,
            leg,
            tier,
            ech_base,
            ech: None,
            platform: None,
        }))
    }

    /// 同 `get_limited`，但**不跟随重定向**（返回 3xx + Location）。
    ///
    /// 供用户可控 URL（如 `/api/cover?u=`）逐跳校验目标后再取下一跳，防止公网
    /// URL 302 到 `127.0.0.1` / 内网绕过 SSRF 防护。
    pub async fn get_limited_no_redirect(
        &self,
        url: &str,
        headers: &Headers,
        max_bytes: usize,
    ) -> Result<HttpResponse, NetError> {
        let req =
            apply_headers(self.inner.get(url), headers).redirect(wreq::redirect::Policy::none());
        let r = self.execute(req, url, true).await?;
        read_limited_body(r, url, max_bytes).await
    }

    /// 把全局腿客户端钉到某个平台，使请求走平台分组令牌桶（08§5.3）。
    ///
    /// 不修改 `LegRegistry` 里的共享实例——那会把 A 房间的平台键污染到 B 房间；
    /// 这里克隆出一份只换 `platform`，连接与限流器仍共享。
    #[must_use]
    pub fn with_platform(self: &Arc<Self>, platform: &str) -> Arc<Self> {
        if self.platform.as_deref() == Some(platform) {
            return self.clone();
        }
        Arc::new(Self {
            inner: self.inner.clone(),
            limiter: self.limiter.clone(),
            leg: self.leg,
            tier: self.tier,
            ech_base: self.ech_base.clone(),
            ech: self.ech.clone(),
            platform: Some(platform.to_string()),
        })
    }

    /// 给本腿挂上 ECH 通道池（装配层只对 Api 腿调用）。
    ///
    /// 与 [`Self::with_platform`] 同为「克隆一份换字段」：连接、限流器、
    /// ECH 池都是 `Arc` 共享，不重建任何客户端。
    #[must_use]
    pub fn with_ech(self: &Arc<Self>, ech: Arc<EchClients>) -> Arc<Self> {
        if self.ech.is_some() {
            return self.clone();
        }
        Arc::new(Self {
            inner: self.inner.clone(),
            limiter: self.limiter.clone(),
            leg: self.leg,
            tier: self.tier,
            ech_base: self.ech_base.clone(),
            ech: Some(ech),
            platform: self.platform.clone(),
        })
    }

    /// 按腿构造 ECH 客户端集合（22§2.2 / L2-6）。
    ///
    /// `base` 走无 ECH 的同档客户端，兼作 DoH 传输与 fail-open 回退；`build` 用
    /// `ClientProfile::build_with_proxy` 保证 ECH 注入发生在 `emulation()` 之后
    /// （`tls_options` 整组替换，提前调会被模拟档覆盖）。
    ///
    /// `proxy` 为该腿生效代理——对齐 refs `build_api_client(proxy, Some(target))`：
    /// ECH 腿必须与业务腿同出口，否则同一平台会看到两个 IP（业务走代理、ECH
    /// 走直连），风控判定无法解释。`None`/直连配置 → 显式 `no_proxy()`。
    pub fn build_ech_clients_for_leg(
        profile: ClientProfile,
        hosts: &[String],
        proxy: Option<proxy::ProxyConfig>,
    ) -> Arc<EchClients> {
        let base = profile
            .build_with_proxy(proxy.as_ref(), None)
            .unwrap_or_else(|_| wreq::Client::new());
        Arc::new(
            EchClients::new(base, move |target| {
                profile.build_with_proxy(proxy.as_ref(), Some(target))
            })
            .with_hosts(hosts.iter().cloned()),
        )
    }

    /// 构造（支持独立认证字段，见 `docs/3-专题/22-代理与网络穿透.md` §2.1）。
    ///
    /// 与 [`Self::build_with_leg`] 的区别只在代理怎么施加：这条走
    /// [`proxy::ProxyConfig`]，URL 未内嵌凭据时可另给 `username`/`password`。
    pub fn build_leg(
        profile: ClientProfile,
        proxy: Option<&proxy::ProxyConfig>,
        ech: Option<&profile::EchTarget>,
        limiter: Arc<HostLimiter>,
        leg: ProxyLeg,
    ) -> Result<Arc<Self>, NetError> {
        Self::build_leg_with_cookie(
            profile,
            proxy,
            ech,
            limiter,
            leg,
            CookieJarPolicy::for_leg(leg),
        )
    }

    /// 同 [`Self::build_leg`]，但允许显式指定 cookie jar 策略。
    ///
    /// 默认路径下 Api 腿启用进程内内存 jar（跨状态轮询复用登录态），Cdn/Browse
    /// 腿无状态；传 [`CookieJarPolicy::disabled()`] 可显式关掉 Api 腿的 jar。
    pub fn build_leg_with_cookie(
        profile: ClientProfile,
        proxy: Option<&proxy::ProxyConfig>,
        ech: Option<&profile::EchTarget>,
        limiter: Arc<HostLimiter>,
        leg: ProxyLeg,
        cookie: CookieJarPolicy,
    ) -> Result<Arc<Self>, NetError> {
        // API 腿承担跨轮状态轮询：两次探测之间连接空闲，若对端悄悄断开，
        // 下一轮所有共用连接的请求会一起失败。走 api 构建路径在模拟档的完整
        // H2 指纹上原地补 PING 保活（22§2.2 / refs/StripchatRecorder net.rs），
        // 并在 emulation() 之后施加 cookie 策略（emulation 不设置 cookie store）。
        // 其余腿保持普通构建，避免给短连接的小文件下载平白增加 PING 开销。
        // 选档收敛到显式 `LegProfile`：Api→H2Priority，其余→Default。
        let tier = LegProfile::for_leg(leg);
        let inner = if tier.is_h2_priority() {
            profile.build_api_with_proxy_and_cookie(proxy, ech, cookie)?
        } else {
            profile.build_with_proxy_and_cookie(proxy, ech, cookie)?
        };
        // ECH 腿的失败回退：同 profile/代理/cookie 但 ech=None 的 base client。
        // 握手失败（ECH 被拒/TLS 错误）时上层用它重发一次，避免整条腿直接失败。
        let ech_base = wrap_ech_base(
            || {
                if tier.is_h2_priority() {
                    profile.build_api_with_proxy_and_cookie(proxy, None, cookie)
                } else {
                    profile.build_with_proxy_and_cookie(proxy, None, cookie)
                }
            },
            &limiter,
            leg,
            tier,
            ech.is_some(),
        )?;
        Ok(Arc::new(Self {
            inner,
            limiter,
            leg,
            tier,
            ech_base,
            ech: None,
            platform: None,
        }))
    }

    /// 该实例绑定的代理腿。
    pub fn leg(&self) -> ProxyLeg {
        self.leg
    }

    /// 该腿实际生效的指纹档（Api→[`LegProfile::H2Priority`]，其余默认值）。
    pub fn tier(&self) -> LegProfile {
        self.tier
    }

    /// 请求前拿「host 令牌桶 + 全局并发」双闸。
    async fn acquire(&self, url: &str) -> Result<limit::Permit, NetError> {
        let host = host_of(url);
        self.limiter
            .acquire_scoped(self.platform.as_deref(), &host)
            .await
    }

    /// 实际发一次请求（拿限流许可）。ECH 腿的连接层错误统一标记为
    /// [`NetError::EchHandshake`]，交给 [`Self::execute`] 决定是否回退。
    async fn execute_once(
        &self,
        client: &wreq::Client,
        req: wreq::RequestBuilder,
        url: &str,
    ) -> Result<wreq::Response, NetError> {
        let _permit = self.acquire(url).await?;
        let request = req
            .build()
            .map_err(|e| NetError::Request(format!("构建请求失败 ← {e}")))?;
        client.execute(request).await.map_err(|e| {
            Self::classify_send_error(
                self.ech_base.is_some(),
                e.is_timeout(),
                &format_send_error(&e),
                url,
            )
        })
    }

    /// 统一的发送入口：先走本实例（可能是 ECH 腿），连接失败则**只用 base 重发一次**。
    ///
    /// 只回退一级由结构保证——base 实例的 `ech_base` 为 `None`，其
    /// `execute_once` 不会产生 [`NetError::EchHandshake`]，因此不存在 ECH→base→ECH
    /// 的来回弹跳。warn 日志的 URL 一律先经 `strip_userinfo`，避免代理/鉴权 URL
    /// 里的 `user:pass@` 落进日志与告警。
    /// 携带请求级重试的发送入口。
    ///
    /// `idempotent` 决定重试预算：幂等方法（GET/HEAD）最多 [`MAX_ATTEMPTS`] 次，
    /// 非幂等（POST，除非调用方声明幂等）只发 1 次——避免重复下单/重复提交。
    /// 每次尝试内部先走本实例（可能是 ECH 腿），ECH 握手失败再只用 base 重发
    /// 一次（见 [`Self::execute_attempt`]）。重试条件用 [`NetError::is_retryable`]，
    /// 并对**响应状态码**（408/425/429/5xx）也做重试——因为 `execute_once` 只在
    /// 传输层失败时返回 Err，429/5xx 会作为正常 Response 返回。退避为
    /// `BASE_BACKOFF * 2^(n-1)` 加 full-jitter。
    ///
    /// 中间重试只记 DEBUG：CDN/API 偶发超时重试成功属于常态，逐次 WARN 会把日志
    /// 刷成告警风暴（实测一次 TCP 抖动 3 次尝试刷 2 条 WARN）。最终失败仍以 `Err`
    /// 返回，由调用方按业务严重级别记录/上报，告警不丢失。
    async fn execute(
        &self,
        mut req: wreq::RequestBuilder,
        url: &str,
        idempotent: bool,
    ) -> Result<wreq::Response, NetError> {
        let max_attempts = if idempotent { MAX_ATTEMPTS } else { 1 };
        let mut attempt = 1u32;
        loop {
            // 每次尝试都要一份干净的 builder：try_clone 失败（body 不可克隆）
            // 时退化为单次，不再重试。
            let cloned = req.try_clone();
            match self.execute_attempt(req, url).await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let retryable_status = matches!(status, 408 | 425 | 429 | 500..=599);
                    if retryable_status && idempotent && attempt < max_attempts {
                        let backoff = jitter_backoff(attempt);
                        tracing::debug!(
                            url = %vigilrec_config::security::redact_url(url),
                            status,
                            attempt,
                            backoff_ms = backoff.as_millis() as u64,
                            "net.retryOnStatus"
                        );
                        tokio::time::sleep(backoff).await;
                        attempt += 1;
                        match cloned {
                            Some(next) => {
                                req = next;
                                continue;
                            }
                            None => return Ok(resp),
                        }
                    }
                    return Ok(resp);
                }
                Err(e) => {
                    if e.is_retryable() && idempotent && attempt < max_attempts {
                        let backoff = jitter_backoff(attempt);
                        tracing::debug!(
                            url = %vigilrec_config::security::redact_url(url),
                            error = %e,
                            attempt,
                            backoff_ms = backoff.as_millis() as u64,
                            "net.retryOnError"
                        );
                        tokio::time::sleep(backoff).await;
                        attempt += 1;
                        match cloned {
                            Some(next) => {
                                req = next;
                                continue;
                            }
                            None => return Err(e),
                        }
                    }
                    return Err(e);
                }
            }
        }
    }

    /// 单次「逻辑尝试」：API 腿 ECH 常态优先 → ECH 握手失败则只用 base 重发一次。
    async fn execute_attempt(
        &self,
        req: wreq::RequestBuilder,
        url: &str,
    ) -> Result<wreq::Response, NetError> {
        // API 腿常态 ECH（对齐 refs `api_client_for`）：该主机在 `net.ech_hosts`
        // 名单内且已探活出通道时优先走 ECH 腿。通道不可用（未命中/负缓存/
        // 借用失败）时**不消费** req，原样走下面的直连逻辑（fail-open）。
        if let Some(ech) = self.ech.as_deref() {
            let host = host_of(url);
            if ech.allows(&host) {
                if let Some(client) = ech.ech_client_for(&host).await {
                    return self.execute_over_ech(ech, &host, &client, req, url).await;
                }
            }
        }
        let fallback = req.try_clone();
        match self.execute_once(&self.inner, req, url).await {
            Err(NetError::EchHandshake(detail)) => {
                if let (Some(base), Some(retry)) = (self.ech_base.as_deref(), fallback) {
                    let safe = vigilrec_config::security::redact_url(url);
                    tracing::warn!(
                        url = %safe,
                        error = %detail,
                        "ech.handshakeFallbackToBase"
                    );
                    // 注意用 base 的 client 发 clone 出来的 request：try_clone
                    // 里的 client 仍是 ECH client，必须显式覆盖。
                    base.execute_once(&base.inner, retry, url).await
                } else {
                    Err(NetError::EchHandshake(detail))
                }
            }
            other => other,
        }
    }

    /// 经 ECH 通道发一次请求，并把结果反馈给 ECH 缓存。
    ///
    /// 对齐 refs `api_get` + `note_ech_result`：
    /// - 5xx（CF 边缘→源站失败，如 530 zone-miss）→ 该主机降级回普通连接；
    /// - 403（CF WAF 按边缘标记）→ 驱逐条目，下次重掷边缘；
    /// - 连接层失败（TLS/ECH 密钥轮换被拒）→ 驱逐条目，并**只用 base 重发一次**。
    ///
    /// 限流/超时/重试预算完全沿用 [`Self::execute`] 的外层循环——这里只替换
    /// 「用哪个 client 发」，不改任何预算。
    async fn execute_over_ech(
        &self,
        ech: &EchClients,
        host: &str,
        client: &wreq::Client,
        req: wreq::RequestBuilder,
        url: &str,
    ) -> Result<wreq::Response, NetError> {
        let fallback = req.try_clone();
        match self.execute_once(client, req, url).await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if (500..=599).contains(&status) {
                    ech.note_server_error(host).await;
                } else if status == 403 {
                    ech.note_forbidden(host).await;
                }
                Ok(resp)
            }
            Err(e) => {
                // 只有连接层失败才驱逐条目：超时（慢边缘）不该把整条通道判死
                // （与 refs 的 `e.is_connect()` 判据一致）。
                if matches!(&e, NetError::Request(m) if m.to_ascii_lowercase().contains("connect"))
                {
                    ech.evict(host).await;
                }
                let safe = vigilrec_config::security::redact_url(url);
                match fallback {
                    Some(retry) => {
                        tracing::warn!(
                            url = %safe,
                            error = %e,
                            "ech.apiLegFallbackToBase"
                        );
                        self.execute_once(&self.inner, retry, url).await
                    }
                    None => Err(e),
                }
            }
        }
    }

    /// 发送错误分类：ECH 腿的连接失败 → [`NetError::EchHandshake`]（触发一次回退）；
    /// 非 ECH 腿按原语义分为 Timeout / Request。URL userinfo 一律先剥离。
    fn classify_send_error(
        is_ech_leg: bool,
        is_timeout: bool,
        err_text: &str,
        url: &str,
    ) -> NetError {
        // URL 里可能带 user:pass@（代理腿/鉴权 URL），错误串会一路进日志与
        // 告警 detail，先剥 userinfo（22§135）。
        let safe = vigilrec_config::security::redact_url(url);
        let detail = format!("{safe} ← {err_text}");
        if is_ech_leg {
            NetError::EchHandshake(detail)
        } else if is_timeout {
            NetError::Timeout(detail)
        } else {
            NetError::Request(detail)
        }
    }

    /// 建立 WebSocket：复用本实例的代理分腿、TLS 指纹与连接池配置。
    ///
    /// FC2 的 WS 只用于取 HLS 清单地址（数秒内完成），不承担长时间拉流，
    /// 因此不需要绕过客户端的 30s 超时设置。
    pub async fn open_websocket(
        &self,
        url: &str,
        headers: &Headers,
    ) -> Result<Box<dyn NetWebSocket>, NetError> {
        let mut req = self.inner.websocket(url);
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| NetError::Request(format_send_error(&e)))?;
        let ws = resp
            .into_websocket()
            .await
            .map_err(|e| NetError::Request(format_send_error(&e)))?;
        Ok(Box::new(WreqWebSocket { inner: ws }))
    }
}

/// [`NetWebSocket`] 的 wreq 实现。
struct WreqWebSocket {
    inner: wreq::ws::WebSocket,
}

#[async_trait::async_trait]
impl NetWebSocket for WreqWebSocket {
    async fn send_text(&mut self, text: &str) -> Result<(), NetError> {
        use wreq::ws::message::{Message, Utf8Bytes};
        self.inner
            .send(Message::Text(Utf8Bytes::from(text)))
            .await
            .map_err(|e| NetError::Request(format_send_error(&e)))
    }

    async fn recv_text(&mut self) -> Option<Result<String, NetError>> {
        use wreq::ws::message::Message;
        loop {
            match self.inner.recv().await? {
                Ok(Message::Text(text)) => return Some(Ok(text.to_string())),
                // 控制帧（Ping/Pong）由底层自动处理，这里只跳过；二进制帧
                // 按 UTF-8 解，解不开就报错误——FC2 只发文本，出现二进制帧
                // 说明协议行为变了，静默吞掉会让上层等消息等到超时。
                Ok(Message::Ping(_) | Message::Pong(_)) => continue,
                Ok(Message::Binary(data)) => {
                    return Some(match String::from_utf8(data.to_vec()) {
                        Ok(s) => Ok(s),
                        Err(e) => Err(NetError::Decode(e.to_string())),
                    })
                }
                Ok(Message::Close(_)) => return None,
                Err(e) => return Some(Err(NetError::Request(format_send_error(&e)))),
            }
        }
    }

    async fn close(&mut self) {
        use wreq::ws::message::Message;
        let _ = self.inner.send(Message::Close(None)).await;
    }
}

/// 为 ECH 腿构建一份无 ECH 的回退客户端；非 ECH 腿返回 `None`。
///
/// `build_base` 复用本腿的 profile / 代理 / cookie 策略，只把 ECH 目标设为
/// `None`——回退后除 ECH 通道外，TLS/H2 指纹与出口都与原腿一致。base 自身
/// 的 `ech_base` 恒为 `None`，回退链只有一级。
fn wrap_ech_base(
    build_base: impl FnOnce() -> Result<wreq::Client, NetError>,
    limiter: &Arc<HostLimiter>,
    leg: ProxyLeg,
    tier: LegProfile,
    has_ech: bool,
) -> Result<Option<Arc<NetClient>>, NetError> {
    if !has_ech {
        return Ok(None);
    }
    Ok(Some(Arc::new(NetClient {
        inner: build_base()?,
        limiter: limiter.clone(),
        leg,
        tier,
        ech_base: None,
        ech: None,
        platform: None,
    })))
}

/// 从 URL 取 host（限流键）。解析失败退化为整串，保证不同 URL 不会共用桶。
fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_string()))
        .unwrap_or_else(|| url.to_string())
}

fn apply_headers(mut req: wreq::RequestBuilder, headers: &Headers) -> wreq::RequestBuilder {
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    req
}

/// 流式读取响应体并施加字节上限（`get_limited` / `get_limited_no_redirect` 共用）。
async fn read_limited_body(
    r: wreq::Response,
    url: &str,
    max_bytes: usize,
) -> Result<HttpResponse, NetError> {
    use futures::StreamExt;
    let status = r.status().as_u16();
    let mut out_headers: Headers = Vec::new();
    for (k, v) in r.headers().iter() {
        out_headers.push((k.as_str().to_string(), v.to_str().unwrap_or("").to_string()));
    }
    if let Some(len) = r.content_length() {
        if len > max_bytes as u64 {
            return Err(NetError::BodyTooLarge { max: max_bytes });
        }
    }
    let mut body = Vec::new();
    let mut stream = r.bytes_stream();
    while let Some(item) = stream.next().await {
        let chunk = item.map_err(|e| {
            // URL 可能带签名 query（`?sign=...`），错误串会进日志/负缓存/前端，
            // 必须走 redact_url 脱敏。
            let safe = vigilrec_config::security::redact_url(url);
            NetError::Request(format!("读响应体失败 {safe} ← {}", format_send_error(&e)))
        })?;
        if body.len() + chunk.len() > max_bytes {
            return Err(NetError::BodyTooLarge { max: max_bytes });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(HttpResponse {
        status,
        body,
        headers: out_headers,
    })
}

async fn to_resp(r: wreq::Response) -> Result<HttpResponse, NetError> {
    let status = r.status().as_u16();
    let mut out_headers: Headers = Vec::new();
    for (k, v) in r.headers().iter() {
        out_headers.push((k.as_str().to_string(), v.to_str().unwrap_or("").to_string()));
    }
    let body = r
        .bytes()
        .await
        .map_err(|e| NetError::Request(format!("读响应体失败 ← {}", format_send_error(&e))))?
        .to_vec();
    Ok(HttpResponse {
        status,
        body,
        headers: out_headers,
    })
}

#[async_trait::async_trait]
impl HttpClient for NetClient {
    async fn get(&self, url: &str, headers: &Headers) -> Result<HttpResponse, NetError> {
        // 统一走 execute：ECH 握手失败时内部只回退 base 一次（含 warn 日志）；
        // GET 幂等，允许请求级重试。
        let req = apply_headers(self.inner.get(url), headers);
        to_resp(self.execute(req, url, true).await?).await
    }

    async fn get_limited(
        &self,
        url: &str,
        headers: &Headers,
        max_bytes: usize,
    ) -> Result<HttpResponse, NetError> {
        let req = apply_headers(self.inner.get(url), headers);
        let r = self.execute(req, url, true).await?;
        read_limited_body(r, url, max_bytes).await
    }

    async fn post(
        &self,
        url: &str,
        headers: &Headers,
        body: Vec<u8>,
    ) -> Result<HttpResponse, NetError> {
        // POST 非幂等，默认不重试（避免重复提交）。
        let req = apply_headers(self.inner.post(url), headers).body(body);
        to_resp(self.execute(req, url, false).await?).await
    }

    async fn head(&self, url: &str, headers: &Headers) -> Result<u16, NetError> {
        let req = apply_headers(self.inner.head(url), headers);
        Ok(self.execute(req, url, true).await?.status().as_u16())
    }

    async fn get_stream(
        &self,
        url: &str,
        headers: &Headers,
        sink: &mut (dyn ChunkSink + Send),
    ) -> Result<StreamHead, NetError> {
        use futures::StreamExt;
        // 直播流是长连接：客户端级 30s 总超时会把正常直播在 30s 处掐断
        // （FLV 实测每次开录后约 30s 重连、画面跳 2s）。这里按请求覆盖为
        // 一年，真正的空闲由调用方看门狗兜底（FLV 15s 无数据即判死、分片
        // 下载有独立超时）；普通 GET/POST 仍保留客户端 30s。
        let req = apply_headers(self.inner.get(url), headers)
            .timeout(Duration::from_secs(365 * 24 * 60 * 60));
        let r = self.execute(req, url, true).await?;
        let status = r.status().as_u16();
        let mut out_headers: Headers = Vec::new();
        for (k, v) in r.headers().iter() {
            out_headers.push((k.as_str().to_string(), v.to_str().unwrap_or("").to_string()));
        }
        let head = StreamHead {
            status,
            headers: out_headers,
        };
        sink.on_head(&head).await?;
        let mut stream = r.bytes_stream();
        while let Some(item) = stream.next().await {
            let chunk = item.map_err(|e| {
                NetError::Request(format!("读流失败 {url} ← {}", format_send_error(&e)))
            })?;
            sink.chunk(&chunk).await?;
        }
        Ok(head)
    }

    async fn websocket(
        &self,
        url: &str,
        headers: &Headers,
    ) -> Result<Box<dyn NetWebSocket>, NetError> {
        self.open_websocket(url, headers).await
    }
}

/// 兼容旧调用的极简客户端（无指纹、无代理、无限流）：仅测试与离线工具用。
///
/// **生产路径必须走 [`NetClient`]**——纯 reqwest 的 JA3/JA4 与 Chrome 不同，
/// 反爬站点会直接 403。
pub struct PlainClient {
    inner: reqwest::Client,
}

impl PlainClient {
    pub fn new() -> Arc<Self> {
        let inner = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(10))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
            .build()
            .expect("reqwest client build");
        Arc::new(Self { inner })
    }
}

fn plain_apply(mut req: reqwest::RequestBuilder, headers: &Headers) -> reqwest::RequestBuilder {
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    req
}

async fn plain_resp(r: reqwest::Response) -> Result<HttpResponse, NetError> {
    let status = r.status().as_u16();
    let mut out_headers: Headers = Vec::new();
    for (k, v) in r.headers().iter() {
        out_headers.push((k.as_str().to_string(), v.to_str().unwrap_or("").to_string()));
    }
    let body = r
        .bytes()
        .await
        .map_err(|e| NetError::Request(format_send_error(&e)))?
        .to_vec();
    Ok(HttpResponse {
        status,
        body,
        headers: out_headers,
    })
}

#[async_trait::async_trait]
impl HttpClient for PlainClient {
    async fn get(&self, url: &str, headers: &Headers) -> Result<HttpResponse, NetError> {
        let r = plain_apply(self.inner.get(url), headers)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    NetError::Timeout(url.to_string())
                } else {
                    NetError::Request(format_send_error(&e))
                }
            })?;
        plain_resp(r).await
    }

    async fn post(
        &self,
        url: &str,
        headers: &Headers,
        body: Vec<u8>,
    ) -> Result<HttpResponse, NetError> {
        let r = plain_apply(self.inner.post(url), headers)
            .body(body)
            .send()
            .await
            .map_err(|e| NetError::Request(format_send_error(&e)))?;
        plain_resp(r).await
    }

    async fn head(&self, url: &str, headers: &Headers) -> Result<u16, NetError> {
        let r = plain_apply(self.inner.head(url), headers)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    NetError::Timeout(url.to_string())
                } else {
                    NetError::Request(format_send_error(&e))
                }
            })?;
        Ok(r.status().as_u16())
    }

    async fn get_stream(
        &self,
        url: &str,
        headers: &Headers,
        sink: &mut (dyn ChunkSink + Send),
    ) -> Result<StreamHead, NetError> {
        use futures::StreamExt;
        let r = plain_apply(self.inner.get(url), headers)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    NetError::Timeout(url.to_string())
                } else {
                    NetError::Request(format_send_error(&e))
                }
            })?;
        let status = r.status().as_u16();
        let mut out_headers: Headers = Vec::new();
        for (k, v) in r.headers().iter() {
            out_headers.push((k.as_str().to_string(), v.to_str().unwrap_or("").to_string()));
        }
        let head = StreamHead {
            status,
            headers: out_headers,
        };
        sink.on_head(&head).await?;
        let mut stream = r.bytes_stream();
        while let Some(item) = stream.next().await {
            let chunk = item.map_err(|e| NetError::Request(format_send_error(&e)))?;
            sink.chunk(&chunk).await?;
        }
        Ok(head)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// `is_retryable` 只认传输层/超时/可重试状态码，其余结构错误不重试。
    #[test]
    fn is_retryable_covers_transient_only() {
        assert!(NetError::Timeout("t".into()).is_retryable());
        assert!(NetError::Request("r".into()).is_retryable());
        for s in [408u16, 425, 429, 500, 502, 503, 599] {
            assert!(
                NetError::Status {
                    status: s,
                    url: String::new()
                }
                .is_retryable(),
                "status {s} 应可重试"
            );
        }
        for s in [400u16, 401, 403, 404, 410, 200, 301] {
            assert!(
                !NetError::Status {
                    status: s,
                    url: String::new()
                }
                .is_retryable(),
                "status {s} 不应重试"
            );
        }
        assert!(!NetError::Decode("d".into()).is_retryable());
        assert!(!NetError::Proxy("p".into()).is_retryable());
        assert!(!NetError::EchHandshake("e".into()).is_retryable());
        assert!(!NetError::RateLimited("l".into()).is_retryable());
    }

    /// 退避随尝试次数增长且带 jitter：结果落在 [base, 2*base] 区间。
    #[test]
    fn jitter_backoff_grows_and_bounded() {
        // attempt=1 → base=250，jitter∈[0,250] → 总落在 [250,500]
        for _ in 0..50 {
            let d = jitter_backoff(1).as_millis() as u64;
            assert!((250..=500).contains(&d), "attempt1 backoff {d} 越界");
        }
        // attempt=3 → base=1000，总落在 [1000,2000]
        for _ in 0..50 {
            let d = jitter_backoff(3).as_millis() as u64;
            assert!((1000..=2000).contains(&d), "attempt3 backoff {d} 越界");
        }
    }

    /// API 腿与普通腿都用同一个 `build_leg` 入口；H2 PING 的注入由
    /// `profile.rs::h2_keepalive_options_preserved` 单独验证，这里只保证分腿标记正确。
    #[test]
    fn build_leg_binds_expected_leg() {
        let limiter = crate::limit::HostLimiter::new(crate::limit::LimitConfig::default());
        for leg in [ProxyLeg::Api, ProxyLeg::Cdn, ProxyLeg::Browse] {
            let client = NetClient::build_leg(
                crate::profile::ClientProfile::default(),
                None,
                None,
                limiter.clone(),
                leg,
            )
            .expect("默认档构建必须成功");
            assert_eq!(client.leg(), leg);
        }
    }

    /// 生产路径 build_leg 必须按腿显式选档：只有 Api 腿拿 H2 优先指纹，
    /// Cdn/Browse 保持默认档。
    #[test]
    fn build_leg_selects_h2_priority_for_api_only() {
        let limiter = crate::limit::HostLimiter::new(crate::limit::LimitConfig::default());
        let profile = ClientProfile::default();
        let expected = [
            (ProxyLeg::Api, LegProfile::H2Priority),
            (ProxyLeg::Cdn, LegProfile::Default),
            (ProxyLeg::Browse, LegProfile::Default),
        ];
        for (leg, tier) in expected {
            let client = NetClient::build_leg(profile, None, None, limiter.clone(), leg)
                .expect("默认档构建必须成功");
            assert_eq!(client.leg(), leg);
            assert_eq!(client.tier(), tier, "腿 {leg:?} 的档位选错");
        }
    }

    /// 另一条生产构造入口 build_with_leg 同样按腿选档，保证档位标注与
    /// 实际构建路径一致（不会只标注、不生效）。
    #[test]
    fn build_with_leg_binds_tier_per_leg() {
        let limiter = crate::limit::HostLimiter::new(crate::limit::LimitConfig::default());
        let profile = ClientProfile::default();
        let expected = [
            (ProxyLeg::Api, LegProfile::H2Priority),
            (ProxyLeg::Cdn, LegProfile::Default),
            (ProxyLeg::Browse, LegProfile::Default),
        ];
        for (leg, tier) in expected {
            let client = NetClient::build_with_leg(profile, None, None, limiter.clone(), leg)
                .expect("默认档构建必须成功");
            assert_eq!(client.tier(), tier, "腿 {leg:?} 的档位选错");
        }
    }

    /// 显式策略路径必须能开关 Api 腿的 cookie jar，且 Debug 不泄漏任何凭据。
    #[test]
    fn build_leg_with_cookie_policy_supports_explicit_disable() {
        let limiter = crate::limit::HostLimiter::new(crate::limit::LimitConfig::default());
        let profile = ClientProfile::default();
        for cookie in [CookieJarPolicy::InMemory, CookieJarPolicy::disabled()] {
            let client = NetClient::build_leg_with_cookie(
                profile,
                None,
                None,
                limiter.clone(),
                ProxyLeg::Api,
                cookie,
            )
            .expect("带/不带 jar 的 Api 腿都应构建成功");
            assert_eq!(client.leg(), ProxyLeg::Api);
            let debug = format!("{client:?}");
            assert!(!debug.to_ascii_lowercase().contains("password"));
            assert!(!debug.to_ascii_lowercase().contains("cookie"));
        }
    }

    #[test]
    fn response_text_and_success() {
        let r = HttpResponse {
            status: 200,
            body: b"hi".to_vec(),
            headers: vec![("Content-Type".into(), "text/plain".into())],
        };
        assert!(r.is_success());
        assert_eq!(r.text().expect("body is valid utf-8"), "hi");
        assert_eq!(r.header("content-type"), Some("text/plain"));
        let e = HttpResponse {
            status: 404,
            body: vec![],
            headers: vec![],
        };
        assert!(!e.is_success());
        assert_eq!(e.header("content-type"), None);
    }

    #[test]
    fn host_of_extracts_host() {
        assert_eq!(host_of("https://a.b.com/x/y?z=1"), "a.b.com");
        assert_eq!(host_of("not a url"), "not a url");
    }

    /// 错误链展开必须带上 source（否则排障只能看到顶层 "error sending request"）。
    #[test]
    fn format_send_error_walks_source_chain() {
        #[derive(Debug)]
        struct Inner;
        impl std::fmt::Display for Inner {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("connection reset by peer")
            }
        }
        impl std::error::Error for Inner {}

        #[derive(Debug)]
        struct Outer(Inner);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("error sending request")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let msg = format_send_error(&Outer(Inner));
        assert_eq!(msg, "error sending request → connection reset by peer");
    }

    #[test]
    fn stream_head_reads_content_length() {
        let h = StreamHead {
            status: 200,
            headers: vec![
                ("Content-Length".into(), "1234".into()),
                ("Content-Type".into(), "video/mp2t".into()),
            ],
        };
        assert_eq!(h.content_length(), Some(1234));
        assert_eq!(h.header("content-type"), Some("video/mp2t"));
        let none = StreamHead {
            status: 200,
            headers: vec![],
        };
        assert_eq!(none.content_length(), None);
        // 非法 Content-Length 不能 panic，也不能当成 0
        let bad = StreamHead {
            status: 200,
            headers: vec![("content-length".into(), "abc".into())],
        };
        assert_eq!(bad.content_length(), None);
    }

    /// ECH 腿必须备一份无 ECH 的 base client；base 自身不能再带 base，
    /// 否则握手失败回退会 ECH→base→ECH 来回弹跳。
    #[test]
    fn ech_leg_has_single_level_base_fallback() {
        let limiter = crate::limit::HostLimiter::new(crate::limit::LimitConfig::default());
        let ech = EchTarget {
            host: "ech.example".to_string(),
            addrs: vec!["1.1.1.1:443".parse().unwrap()],
            ech_list: vec![0xfe, 0x0d, 0x00, 0x01],
        };
        let client = NetClient::build_leg(
            ClientProfile::default(),
            None,
            Some(&ech),
            limiter.clone(),
            ProxyLeg::Api,
        )
        .expect("ECH 腿构建成功");
        let base = client
            .ech_base
            .as_ref()
            .expect("ECH 腿必须带无 ECH 的 base client");
        assert!(
            base.ech_base.is_none(),
            "base 不能再带 base，否则回退会循环"
        );
        assert_eq!(base.leg(), ProxyLeg::Api);
        assert!(format!("{client:?}").contains("ech_fallback: true"));

        // 非 ECH 腿不该为此多付一个 client 的构建成本
        let plain =
            NetClient::build_leg(ClientProfile::default(), None, None, limiter, ProxyLeg::Cdn)
                .expect("非 ECH 腿构建成功");
        assert!(plain.ech_base.is_none());
    }

    /// ECH 腿的连接失败必须标记为 EchHandshake 才能触发回退；非 ECH 腿保持
    /// 原有 Timeout/Request 分类。URL userinfo 一律剥离，避免凭据进日志。
    #[test]
    fn classify_send_error_marks_ech_and_strips_userinfo() {
        let url = "https://user:secret@ech.example/path?token=abc";
        let ech = NetClient::classify_send_error(true, false, "TLS handshake failure", url);
        assert!(matches!(ech, NetError::EchHandshake(_)));
        let text = ech.to_string();
        assert!(text.contains("ech.example/path?…"), "实际: {text}");
        assert!(
            !text.contains("token=abc"),
            "query 里的 token 也必须被抹掉: {text}"
        );
        assert!(!text.contains("user:secret"), "userinfo 必须被剥离: {text}");
        assert!(!text.contains("secret@"), "userinfo 必须被剥离: {text}");
        assert!(text.contains("TLS handshake failure"));

        let timeout = NetClient::classify_send_error(false, true, "timed out", url);
        assert!(matches!(timeout, NetError::Timeout(_)));
        let plain = NetClient::classify_send_error(false, false, "reset", url);
        assert!(matches!(plain, NetError::Request(_)));
    }

    /// 不支持 WS 的客户端必须显式报错，而不是悄悄退化成 HTTP。
    #[tokio::test]
    async fn plain_client_websocket_is_unsupported() {
        let c = PlainClient::new();
        let err = c.websocket("wss://example.invalid/", &Vec::new()).await;
        assert!(matches!(err, Err(NetError::Request(_))));
    }
}
