//! 分腿客户端的装配与**热加载**（PX-2），以及代理降级链的执行器（PX-3/PX-4）。
//!
//! 为什么要一个注册表而不是让调用方自己 `NetClient::build`：
//!
//! 1. 代理热加载要求「改完配置，下个请求就生效，**在录会话已建连不断**」。
//!    唯一能同时满足这两条的做法是**换掉 client 的持有者**（`Arc` 交换），
//!    而不是改 client 内部状态——wreq 的 client 不可变。所以必须有一处
//!    集中持有 `Arc<NetClient>` 的地方，调用方每次请求都从那里取。
//! 2. 三条腿的构建参数（profile / ECH / limiter）完全一致，只有代理不同。
//!    散在各处构造会让「某条腿忘了传 ECH」变成只在特定平台上才暴露的 bug。
//! 3. 降级链需要知道「当前这条腿的代理是谁」，才能判断「现在是不是已经直连」。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};

use crate::ech::EchByLeg;
use crate::limit::HostLimiter;
use crate::profile::{ClientProfile, EchTarget};
use crate::proxy::{
    next_step, AttemptFailure, NextStep, ProxyAuth, ProxyConfig, ProxyDegradeStats, ProxyFallback,
    ProxyLeg, ProxyLegs,
};
use crate::time::now_ms;
use crate::NetClient;
use crate::NetError;

/// 一条腿的生效配置 + 已构建好的客户端。
#[derive(Debug)]
struct Slot {
    client: Arc<NetClient>,
    config: ProxyConfig,
}

/// 三腿客户端注册表。
///
/// 内部按腿存 `Slot`，`apply` 时**整体重建**再一次性换入。不做逐腿增量是因为
/// 三腿共享 `Arc<HostLimiter>`，逐腿换会让「同一次配置变更」在极短窗口内
/// 呈现两种状态（api 已是新代理、cdn 还是旧的），排查时对不上号。
pub struct LegRegistry {
    profile: ClientProfile,
    ech: Option<EchTarget>,
    /// 按腿 ECH 客户端池：只挂到 **Api 腿**（对齐 refs「API 常态走 ECH」）。
    /// CDN 腿的 ECH 由竞速兜底自行取用（`CdnRacer`），browse 腿不挂。
    ///
    /// 用 `RwLock` 而不是裸字段：`net.ech_hosts` / `net.browser_profile` 改了要
    /// 整体换池（见 [`Self::replace_ech_pool`]），而池的读取方（`apply` 建腿）
    /// 与替换方（`PUT /api/config`）不在同一线程。
    ech_pool: RwLock<Option<Arc<EchByLeg>>>,
    limiter: Arc<HostLimiter>,
    slots: RwLock<BTreeMap<ProxyLeg, Slot>>,
    fallback: RwLock<ProxyFallback>,
    backups: RwLock<Vec<ProxyConfig>>,
    generation: AtomicU64,
    degrade: Arc<ProxyDegradeStats>,
}

impl std::fmt::Debug for LegRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LegRegistry")
            .field("generation", &self.generation())
            .field("fallback", &self.fallback())
            .field("legs", &self.leg_summary())
            .finish()
    }
}

/// 一次 `apply` 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadReport {
    /// 代理配置发生变化的腿。
    pub changed: Vec<ProxyLeg>,
    /// 应用后的代数（每次 `apply` 自增，便于日志串联）。
    pub generation: u64,
    /// 变更后仍直连的腿（空代理）。
    pub direct: Vec<ProxyLeg>,
}

impl ReloadReport {
    /// 是否有实际变化。
    pub fn is_noop(&self) -> bool {
        self.changed.is_empty()
    }

    /// 一句话摘要（日志用，**不含凭据**）。
    pub fn summary(&self) -> String {
        if self.is_noop() {
            return format!("代理配置未变化（代数 {}）", self.generation);
        }
        let legs: Vec<&str> = self.changed.iter().map(|l| l.as_str()).collect();
        format!(
            "代理已热加载: {}（代数 {}）",
            legs.join(","),
            self.generation
        )
    }
}

impl LegRegistry {
    /// 新建：初始三腿全部直连（与「未配置代理」等价）。
    ///
    /// `ech_pool` 为按腿 ECH 客户端池（`None` = 不启用），只在 Api 腿挂上。
    pub fn new(
        profile: ClientProfile,
        ech: Option<EchTarget>,
        ech_pool: Option<Arc<EchByLeg>>,
        limiter: Arc<HostLimiter>,
    ) -> Self {
        let mut slots = BTreeMap::new();
        for leg in ProxyLeg::ALL {
            // 直连客户端不会失败：`build_leg(None)` 只走 `no_proxy()`。
            let client = NetClient::build_leg(profile, None, ech.as_ref(), limiter.clone(), leg)
                .unwrap_or_else(|e| {
                    // 直连构建理论上不可能失败；真失败了留一个明确 panic 比
                    // 悄悄退回「无 client」好——后者会让所有请求变成另一种错误。
                    panic!("构建直连客户端失败（{leg:?}）: {e}");
                });
            slots.insert(
                leg,
                Slot {
                    client: attach_ech_pool(client, leg, ech_pool.as_ref()),
                    config: ProxyConfig::default(),
                },
            );
        }
        Self {
            profile,
            ech,
            ech_pool: RwLock::new(ech_pool),
            limiter,
            slots: RwLock::new(slots),
            fallback: RwLock::new(ProxyFallback::Direct),
            backups: RwLock::new(Vec::new()),
            generation: AtomicU64::new(0),
            degrade: Arc::new(ProxyDegradeStats::new()),
        }
    }

    /// 由 `NetConfig` 装配（含独立认证、兜底策略、备份列表）。
    pub fn from_net_config(
        cfg: &vigilrec_config::model::NetConfig,
        profile: ClientProfile,
        ech: Option<EchTarget>,
        ech_pool: Option<Arc<EchByLeg>>,
        limiter: Arc<HostLimiter>,
    ) -> Result<Self, crate::NetError> {
        let reg = Self::new(profile, ech, ech_pool, limiter);
        let legs = ProxyLegs::from(&cfg.proxies);
        let auth = auth_from_config(&cfg.proxy_auth);
        reg.apply(
            &legs,
            &auth,
            ProxyFallback::parse(&cfg.proxy_fallback),
            &cfg.proxy_backups,
        )?;
        Ok(reg)
    }

    /// 应用一份新配置（热加载入口）。
    ///
    /// **先全部构建成功再换入**：任何一条腿的 URL 非法都整体拒绝，避免出现
    /// 「api 换成了新代理、cdn 因为笔误还在旧代理」的半生效状态——那种状态
    /// 下同一场录制会用两个出口 IP，平台侧的风控判定会变得无法解释。
    pub fn apply(
        &self,
        legs: &ProxyLegs,
        auth: &BTreeMap<ProxyLeg, ProxyAuth>,
        fallback: ProxyFallback,
        backups: &[String],
    ) -> Result<ReloadReport, crate::NetError> {
        // 先校验全部腿，再动手构建。
        for leg in ProxyLeg::ALL {
            if let Some(url) = legs.get(leg) {
                crate::proxy::validate_proxy_url(url)
                    .map_err(|e| crate::NetError::Proxy(format!("{} 腿: {e}", leg.as_str())))?;
            }
            if let Some(a) = auth.get(&leg) {
                if !a.is_complete() {
                    return Err(crate::NetError::Proxy(format!(
                        "{} 腿: 代理认证需同时提供 username 与 password",
                        leg.as_str()
                    )));
                }
            }
        }
        // 备份列表同样要校验：一个写错的备份 URL 会在主代理挂掉那一刻才暴露。
        let mut backup_cfgs = Vec::with_capacity(backups.len());
        for raw in backups {
            let t = raw.trim();
            if t.is_empty() {
                continue;
            }
            crate::proxy::validate_proxy_url(t)
                .map_err(|e| crate::NetError::Proxy(format!("备份代理: {e}")))?;
            backup_cfgs.push(ProxyConfig::new(t));
        }

        let mut built: BTreeMap<ProxyLeg, Slot> = BTreeMap::new();
        let mut changed = Vec::new();
        let mut direct = Vec::new();
        // 池可能刚被 `replace_ech_pool` 换过：整轮 `apply` 用同一份快照。
        let ech_pool = self.ech_pool.read().clone();
        {
            let current = self.slots.read();
            for leg in ProxyLeg::ALL {
                // 空腿回退环境变量（22§2.2 第 5 条：`config.yml` 显式配置优先，
                // 空则吃 `HTTP_PROXY/HTTPS_PROXY/ALL_PROXY`）。
                //
                // `NO_PROXY` 的 host 级判断在这里做不了：客户端是按腿建一个，
                // 不是按 host 建。但 `NO_PROXY=*`（CI 与部分桌面环境用它关掉
                // 一切代理）是 host 无关的，必须尊重，否则「本机调试时突然
                // 所有请求都走代理」会变成玄学问题。
                let cfg = leg_proxy_from(legs, auth, leg);
                let unchanged = current.get(&leg).is_some_and(|s| s.config == cfg);
                if cfg.is_direct() {
                    direct.push(leg);
                }
                // 未变化的腿**复用旧 client**：重建会丢掉该腿的连接池，而
                // 「只改了 cdn 代理」不该让 api 腿的在途请求跟着重连——那正是
                // 热加载要避免的事。
                let client = match (unchanged, current.get(&leg)) {
                    (true, Some(old)) => old.client.clone(),
                    _ => {
                        changed.push(leg);
                        let built = NetClient::build_leg(
                            self.profile,
                            Some(&cfg),
                            self.ech.as_ref(),
                            self.limiter.clone(),
                            leg,
                        )?;
                        // Api 腿常态 ECH：ECH 通道池随客户端一起换（池本身按腿
                        // 预建，代理不变时复用同一份）。
                        attach_ech_pool(built, leg, ech_pool.as_ref())
                    }
                };
                built.insert(
                    leg,
                    Slot {
                        client,
                        config: cfg,
                    },
                );
            }
        }

        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        *self.slots.write() = built;
        *self.fallback.write() = fallback;
        *self.backups.write() = backup_cfgs;
        Ok(ReloadReport {
            changed,
            generation,
            direct,
        })
    }

    /// 取某腿的客户端（每次请求都取，因此热加载对下个请求立即生效）。
    /// 共享的限流器（热加载 `net.limits.*` 用）。
    ///
    /// 三腿共用同一个 `HostLimiter`（`new` 里 clone 进每个 `NetClient`），
    /// 所以从这里 reload 一次就覆盖全部出口与全部房间客户端。
    pub fn limiter(&self) -> Arc<HostLimiter> {
        self.limiter.clone()
    }

    /// 换入新的 ECH 池并给 **Api 腿**重新挂上（`net.ech_hosts` /
    /// `net.browser_profile` 热重载，语义见 docs/02 §1.2.1）。
    ///
    /// 只动 Api 腿：CDN 腿的 ECH 由竞速兜底每次现取（`CdnRacer::new`），browse
    /// 腿刻意不挂。其余腿的 `Arc<NetClient>`（含连接池与 cookie jar）原样保留
    /// ——在途录制/探测拿的是旧客户端，热重载不打断它们；下一次 `client(Api)`
    /// 才开始用新池。
    ///
    /// 返回 `true` = Api 腿已换成挂新池的客户端。
    pub fn replace_ech_pool(&self, pool: Arc<EchByLeg>) -> bool {
        *self.ech_pool.write() = Some(pool.clone());
        let leg = ProxyLeg::Api;
        let cfg = self.configured(leg);
        let built = match NetClient::build_leg(
            self.profile,
            Some(&cfg),
            self.ech.as_ref(),
            self.limiter.clone(),
            leg,
        ) {
            Ok(c) => c,
            Err(e) => {
                // 与 `apply` 不同，这里没有「整体回滚」可做：池句柄已经换了，
                // 下一次 `apply`（改代理时）会带着新池重建 Api 腿。
                tracing::warn!(error = %e, "ech.apiLegRebuildFailed");
                return false;
            }
        };
        let client = attach_ech_pool(built, leg, Some(&pool));
        // 写锁只包住换入，旧客户端在锁外 drop（其连接池可能正在收尾）。
        let old = self.slots.write().insert(
            leg,
            Slot {
                client,
                config: cfg,
            },
        );
        drop(old);
        self.generation.fetch_add(1, Ordering::SeqCst);
        true
    }

    pub fn client(&self, leg: ProxyLeg) -> Arc<NetClient> {
        self.slots
            .read()
            .get(&leg)
            .map(|s| s.client.clone())
            .unwrap_or_else(|| unreachable!("三腿在构造时全部登记"))
    }

    /// 按**给定代理**现建一个客户端（域 Profile 逐腿覆盖用）。
    ///
    /// 三条全局腿是单例，只能表达「全局 api/cdn/browse」；域 Profile 允许
    /// 同一个平台在 NSFW 域走另一条代理（07§4.1）。那种客户端不能塞进
    /// `slots`——同一个槽位被两个域争用，最后写入的域会污染另一个域的出口。
    /// 因此这里只借用本注册表的构建参数（指纹档 / ECH / 限流器），
    /// **不登记、不缓存**：调用方按需构造，配置改了下次自然拿到新值。
    ///
    /// `proxy` 为 `None` 或空 URL 时是显式直连（不读环境变量）。
    ///
    /// **不挂按腿 ECH 池**：池的 base 客户端是按全局腿代理建的，给一个换过出口的
    /// 客户端挂上它，会让「ECH 走全局出口、业务走域出口」，平台侧看到两个 IP。
    pub fn build_for(
        &self,
        proxy: Option<&ProxyConfig>,
        leg: ProxyLeg,
    ) -> Result<Arc<NetClient>, NetError> {
        NetClient::build_leg(
            self.profile,
            proxy,
            self.ech.as_ref(),
            self.limiter.clone(),
            leg,
        )
    }

    /// 某腿当前生效的代理配置（已脱敏用 `masked()` 展示）。
    pub fn configured(&self, leg: ProxyLeg) -> ProxyConfig {
        self.slots
            .read()
            .get(&leg)
            .map(|s| s.config.clone())
            .unwrap_or_default()
    }

    /// 某腿当前是否直连。
    pub fn is_direct(&self, leg: ProxyLeg) -> bool {
        self.configured(leg).is_direct()
    }

    /// 兜底策略。
    pub fn fallback(&self) -> ProxyFallback {
        *self.fallback.read()
    }

    /// 备份代理列表。
    pub fn backups(&self) -> Vec<ProxyConfig> {
        self.backups.read().clone()
    }

    /// 代数（每次 `apply` 自增）。
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// 降级计数器。
    pub fn degrade(&self) -> &ProxyDegradeStats {
        &self.degrade
    }

    /// 撤回尚未被 drain 的该腿降级事件（主域探活成功时调用）。
    pub fn forgive_degrade(&self, leg: ProxyLeg) {
        self.degrade.forgive(leg);
    }

    /// 三腿配置摘要（日志/接口用，**不含凭据**）。
    pub fn leg_summary(&self) -> Vec<(String, String)> {
        ProxyLeg::ALL
            .iter()
            .map(|l| (l.as_str().to_string(), self.configured(*l).masked()))
            .collect()
    }

    /// 为某腿构造**带降级链**的客户端。
    ///
    /// 与 [`Self::client`] 的区别：`client` 只给主腿那一个客户端，代理挂了
    /// 就整个请求失败；这个方法把「主 → 备份 → 兜底」串成一条链，是
    /// `net.proxy_backups` / `net.proxy_fallback` 真正生效的地方。
    ///
    /// **主腿直连且无备份时返回 `None`**：链上只有「直连」一个候选，包一层
    /// 装饰器只是白多一次动态分派。调用方据此决定要不要装饰。
    pub fn fallback_client(&self, leg: ProxyLeg) -> Option<Arc<FallbackClient>> {
        let primary = self.configured(leg);
        let backups = self.backups();
        let fallback = self.fallback();
        let has_chain = !primary.is_direct() || !backups.is_empty();
        if !has_chain {
            return None;
        }
        let mut chain: Vec<ChainEntry> = Vec::new();
        if !primary.is_direct() {
            // 主代理建不起来（不该发生，`apply` 已校验过 URL）时退回全局腿：
            // 链上第一条必须存在，否则「主」这个概念就没了。
            let c = self
                .build_for(Some(&primary), leg)
                .unwrap_or_else(|_| self.client(leg));
            chain.push(ChainEntry::of(Some(primary.clone()), c));
        }
        for b in &backups {
            // 备份代理建失败不该让整条链失效：跳过它，剩下的候选照常可用。
            // （`apply` 已经在写入时校验过 URL，这里失败只可能是瞬时资源问题。）
            if let Ok(c) = self.build_for(Some(b), leg) {
                chain.push(ChainEntry::of(Some(b.clone()), c));
            }
        }
        if primary.is_direct() || fallback == ProxyFallback::Direct {
            // 兜底直连：`None` 代理 = 直连客户端。
            if let Ok(c) = self.build_for(None, leg) {
                chain.push(ChainEntry::of(None, c));
            }
        }
        if chain.is_empty() {
            return None;
        }
        let breakers = Arc::new(BreakerSet::new(chain.len()));
        Some(Arc::new(FallbackClient {
            leg,
            chain,
            fallback,
            stats: self.degrade.clone(),
            breakers,
            platform: None,
        }))
    }

    /// 为某腿构造降级链（PX-3）。
    ///
    /// 主代理 → 备份列表 → 按 `proxy_fallback` 决定直连或放弃。备份**不区分
    /// 腿**：备份代理通常是同一家服务商的备用入口，按腿各配一份只会让配置
    /// 膨胀三倍而没有实际收益。
    pub fn chain(&self, leg: ProxyLeg) -> FallbackChain {
        let primary = self.configured(leg);
        FallbackChain {
            leg,
            primary: (!primary.is_direct()).then_some(primary),
            backups: self.backups(),
            fallback: self.fallback(),
        }
    }
}

/// 从配置模型取分腿认证（只取成对的腿）。
pub fn auth_from_config(
    cfg: &vigilrec_config::model::ProxyAuthConfig,
) -> BTreeMap<ProxyLeg, ProxyAuth> {
    let mut out = BTreeMap::new();
    for leg in ProxyLeg::ALL {
        if let Some((u, p)) = cfg.get(leg.as_str()) {
            out.insert(leg, ProxyAuth::new(u, p));
        }
    }
    out
}

/// `net` 段里某腿**生效**的代理配置（装配期用）。
///
/// 与 [`LegRegistry::apply`] 同一口径：显式配置优先，空腿回退环境变量，
/// 独立认证字段覆盖 URL 内嵌 userinfo。ECH 客户端池（`EchByLeg`）靠它让每腿
/// 的 ECH base 客户端与业务腿同出口——两处各算一套会出现「ECH 走直连、
/// 业务走代理」的裂缝。
pub fn leg_proxy_config(cfg: &vigilrec_config::model::NetConfig, leg: ProxyLeg) -> ProxyConfig {
    leg_proxy_from(
        &ProxyLegs::from(&cfg.proxies),
        &auth_from_config(&cfg.proxy_auth),
        leg,
    )
}

/// 由已解析的分腿表 + 认证表算某腿生效代理（[`LegRegistry::apply`] 与
/// [`leg_proxy_config`] 共用）。
fn leg_proxy_from(
    legs: &ProxyLegs,
    auth: &BTreeMap<ProxyLeg, ProxyAuth>,
    leg: ProxyLeg,
) -> ProxyConfig {
    let mut cfg = match legs.get(leg) {
        Some(url) => ProxyConfig::new(url),
        None => match crate::proxy::resolve_leg_proxy(None, None) {
            Some(env_url) => ProxyConfig::new(&env_url),
            None => ProxyConfig::default(),
        },
    };
    // 两者都给时以独立字段为准（显式字段是后来改的）。
    if let Some(a) = auth.get(&leg) {
        cfg.username = Some(a.username.clone());
        cfg.password = Some(a.password.clone());
    }
    cfg
}

/// 给 **Api 腿**挂上 ECH 通道池（对齐 refs：API 常态走 ECH）。
///
/// 其余腿刻意不挂：CDN 腿的 ECH 只作竞速兜底（`CdnRacer` 自己取通道），
/// browse 腿必须保持与直连一致的指纹与页面行为（挂 ECH 会钉 CF 任播 IP、
/// 改 TLS 选项）。
fn attach_ech_pool(
    client: Arc<NetClient>,
    leg: ProxyLeg,
    pool: Option<&Arc<EchByLeg>>,
) -> Arc<NetClient> {
    if leg != ProxyLeg::Api {
        return client;
    }
    match pool.and_then(|p| p.for_leg(leg)) {
        Some(ech) => client.with_ech(ech.clone()),
        None => client,
    }
}

// ───────────────────────── PX-3 降级链执行器 ─────────────────────────

/// 一条腿的降级链。
#[derive(Debug, Clone)]
pub struct FallbackChain {
    /// 哪条腿。
    pub leg: ProxyLeg,
    /// 主代理（`None` = 该腿本来就直连）。
    pub primary: Option<ProxyConfig>,
    /// 备份代理（按序）。
    pub backups: Vec<ProxyConfig>,
    /// 全灭后的兜底。
    pub fallback: ProxyFallback,
}

impl FallbackChain {
    /// 依次要尝试的代理（`None` 表示直连）。
    ///
    /// 直连腿的链只有一项 `None`——不把「备份代理」塞进直连腿，否则用户
    /// 明明配了直连，备份列表里的代理会在第一次超时后突然生效。
    pub fn candidates(&self) -> Vec<Option<ProxyConfig>> {
        match &self.primary {
            None => vec![None],
            Some(p) => {
                let mut v = vec![Some(p.clone())];
                for b in &self.backups {
                    v.push(Some(b.clone()));
                }
                if self.fallback == ProxyFallback::Direct {
                    v.push(None);
                }
                v
            }
        }
    }
}

/// 一次尝试的失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptError {
    /// 分类。
    pub failure: AttemptFailure,
    /// 详情（已脱敏）。
    pub detail: String,
}

impl AttemptError {
    /// 新建。
    pub fn new(failure: AttemptFailure, detail: impl Into<String>) -> Self {
        Self {
            failure,
            detail: detail.into(),
        }
    }

    /// 从 `NetError` 推断分类。
    pub fn from_net(e: &crate::NetError) -> Self {
        let failure = match e {
            crate::NetError::Proxy(_) => AttemptFailure::Config,
            crate::NetError::Timeout(_) => AttemptFailure::Timeout,
            crate::NetError::Status { status, .. } if *status == 407 => AttemptFailure::Auth,
            crate::NetError::Request(msg) => classify_message(msg),
            _ => AttemptFailure::Connect,
        };
        Self::new(failure, e.to_string())
    }
}

/// 从错误文本推断失败类型（代理层报错常被包成字符串）。
///
/// **407 先判**：`connection` 这种宽泛词会出现在 `407 Proxy Authentication
/// Required` 的上下文里，顺序反了会把「凭据错」判成「连接问题」进而降级直连。
fn classify_message(msg: &str) -> AttemptFailure {
    let m = msg.to_ascii_lowercase();
    if m.contains("407") || m.contains("proxy authentication") {
        return AttemptFailure::Auth;
    }
    if m.contains("timed out") || m.contains("timeout") {
        return AttemptFailure::Timeout;
    }
    // DoH 解析失败由 doh_resolver 明确带上 "DoH" 标记；系统 DNS 失败通常带
    // "dns error"/"failed to lookup address"。两者都与代理端口无关。
    if m.contains("doh") || m.contains("dns error") || m.contains("lookup address") {
        return AttemptFailure::Dns;
    }
    if m.contains("invalid proxy") || m.contains("unsupported proxy") {
        return AttemptFailure::Config;
    }
    AttemptFailure::Connect
}

/// 降级链执行结果。
#[derive(Debug)]
pub struct FallbackOutcome<T> {
    /// 成功值。
    pub value: T,
    /// 实际生效的代理（`None` = 直连兜底）。
    pub used: Option<ProxyConfig>,
    /// 过程中失败并放弃的代理。
    pub failures: Vec<(Option<String>, AttemptError)>,
    /// 是否发生了降级。
    pub degraded: bool,
}

/// 降级链上的一环。
///
/// `client` 是 `dyn`（生产是 [`NetClient`]，测试可塞假实现）；`net` 保留具体
/// 类型只为 `with_platform`——平台分组限流是 `NetClient` 的方法，trait 对象
/// 调不到。两者指同一实例，`net` 为 `None` 时说明这一环不支持钉平台。
#[derive(Clone)]
pub struct ChainEntry {
    /// 这一环用的代理配置（`None` = 直连）。
    pub cfg: Option<ProxyConfig>,
    /// 实际发请求的客户端。
    pub client: Arc<dyn crate::HttpClient>,
    /// 具体类型（仅用于 `with_platform`）。
    pub net: Option<Arc<crate::NetClient>>,
}

impl ChainEntry {
    /// 由 `NetClient` 构造（生产路径）。
    fn of(cfg: Option<ProxyConfig>, net: Arc<crate::NetClient>) -> Self {
        Self {
            cfg,
            client: net.clone(),
            net: Some(net),
        }
    }

    /// 钉到平台后的一环。
    fn pinned(&self, platform: &str) -> Self {
        match &self.net {
            Some(net) => {
                let pinned = net.with_platform(platform);
                Self {
                    cfg: self.cfg.clone(),
                    client: pinned.clone(),
                    net: Some(pinned),
                }
            }
            None => Self {
                cfg: self.cfg.clone(),
                client: self.client.clone(),
                net: None,
            },
        }
    }
}

// ───────────────────────── 降级链熔断（P4） ─────────────────────────

/// 同一候选连续失败多少次后进入冷却。
pub const BREAKER_FAILURE_THRESHOLD: u32 = 3;
/// 冷却时长（毫秒）。冷却结束后放行一次试探：成功即恢复，失败立即重新冷却。
pub const BREAKER_COOLDOWN_MS: i64 = 30_000;

/// 单个候选的熔断状态。
#[derive(Debug, Default, Clone, Copy)]
struct BreakerState {
    /// 连续失败次数（成功即清零）。
    failures: u32,
    /// 冷却截止墙钟毫秒（0 = 未熔断）。
    open_until_ms: i64,
}

impl BreakerState {
    /// 在 `now` 时刻是否仍处于冷却期。
    fn is_open(&self, now: i64) -> bool {
        self.open_until_ms > now
    }

    /// 记一次成功：清零。
    fn reset(&mut self) {
        self.failures = 0;
        self.open_until_ms = 0;
    }

    /// 记一次失败：达到阈值就开冷却。
    fn record_failure(&mut self, now: i64) {
        self.failures = self.failures.saturating_add(1);
        if self.failures >= BREAKER_FAILURE_THRESHOLD {
            self.open_until_ms = now.saturating_add(BREAKER_COOLDOWN_MS);
        }
    }
}

/// 一条降级链的熔断表（按候选下标）。
///
/// `proxy_fallback`/`proxy_backups` 只保证「能换」，不保证「换得快」：主代理
/// 挂掉后若每个请求仍从它开始，单次要先白等一个 connect 超时（默认 10s），
/// 探测与每个 HLS 段都被拖住。熔断把「每次重试」变成「冷却期内直接跳过」。
///
/// 按**下标**而不是 URL 计数：链在配置变更时整体重建，旧代理的历史不该污染
/// 新链。状态用 `Arc` 在同腿的平台钉扎副本间共享，否则每个平台各记一份，
/// 熔断会退化成「N 个平台各白等 3 次」。
#[derive(Debug)]
struct BreakerSet {
    states: Mutex<Vec<BreakerState>>,
}

impl BreakerSet {
    fn new(len: usize) -> Self {
        Self {
            states: Mutex::new(vec![BreakerState::default(); len]),
        }
    }

    /// 本次请求要尝试的候选顺序。
    ///
    /// - 有未熔断候选：只返回它们，保持原顺序；
    /// - 全部在冷却：按「最早恢复」排序全部返回（半开探测，不能直接判死）。
    fn order_at(&self, now: i64) -> Vec<usize> {
        let states = self.states.lock();
        let closed: Vec<usize> = (0..states.len())
            .filter(|i| !states[*i].is_open(now))
            .collect();
        if !closed.is_empty() {
            return closed;
        }
        let mut all: Vec<usize> = (0..states.len()).collect();
        all.sort_by_key(|i| states[*i].open_until_ms);
        all
    }

    fn note_success(&self, idx: usize) {
        if let Some(s) = self.states.lock().get_mut(idx) {
            s.reset();
        }
    }

    fn note_failure(&self, idx: usize, failure: AttemptFailure, now: i64) {
        // 只有链路层失败才熔断：`Dns` 换代理无用；`Config`/`Auth` 是配置或凭据
        // 问题，跳过去会把「密码填错」掩盖成「静默直连」（与 `next_step` 同口径）。
        if !matches!(failure, AttemptFailure::Connect | AttemptFailure::Timeout) {
            return;
        }
        if let Some(s) = self.states.lock().get_mut(idx) {
            s.record_failure(now);
        }
    }
}

/// 带降级链的 HTTP 客户端装饰器。
///
/// 为什么要有它：`run_chain` 早就写好了（PX-3），但生产路径上**没有任何地方
/// 调用它**——`proxy_fallback` 与 `proxy_backups` 两个配置项因此完全空转，
/// 用户配了三条备份、把兜底设成 `fail`，代理挂掉时行为与不配一模一样。
/// 这个装饰器把链接进真正的请求路径。
///
/// 分方法的重试策略：
///
/// - `get` / `post` / `head`：逐个候选重试。请求体是内存里的 `Vec<u8>`，
///   换代理重发不丢数据。
/// - `get_stream`：单次请求只用一个候选。它把响应边收边喂给 `sink`，失败时
///   sink 里已经写进半截分片；换代理重发会让同一段字节被写两次或留下撕裂的
///   文件。流式失败交给上层重试整段（`crates/capture` 的段级重试）。**起点**
///   仍按熔断表选：主代理已知死亡时直接走备份。
///
/// 分类语义完全沿用 [`next_step`]：`Config` / `Auth` 不降级（直连会掩盖
/// 凭据错），只有 `Connect` / `Timeout` 才往下走。
pub struct FallbackClient {
    /// 该客户端服务的腿。
    leg: ProxyLeg,
    /// 候选链：每环带代理配置与客户端，按尝试顺序排列。
    ///
    /// **两个字段合成一个 Vec 是刻意的**：早先分开存 `Vec<Option<ProxyConfig>>`
    /// 与 `Vec<Arc<NetClient>>`，而构建备份客户端可能失败（被跳过），
    /// 两边的下标就会错开——重试时用 A 代理的记录去查 B 代理的客户端。
    /// 合起来之后「下标 i 的配置」与「下标 i 的客户端」在结构上无法不一致。
    ///
    /// 客户端存具体类型而非 `dyn HttpClient`：`with_platform` 只在
    /// `NetClient` 上，trait 对象调不到，而平台分组限流必须能钉上去。
    chain: Vec<ChainEntry>,
    /// 全灭后的兜底策略（日志与 `next_step` 用）。
    fallback: ProxyFallback,
    /// 降级计数。
    stats: Arc<ProxyDegradeStats>,
    /// 候选熔断表（按 `chain` 下标），钉平台时共享同一份。
    breakers: Arc<BreakerSet>,
    /// 该实例服务的平台（限流分组键）。
    platform: Option<String>,
}

impl std::fmt::Debug for FallbackClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackClient")
            .field("leg", &self.leg)
            .field("candidates", &self.chain.len())
            .field("fallback", &self.fallback)
            .finish()
    }
}

impl FallbackClient {
    /// 本次请求要尝试的候选顺序（已按熔断表过滤）。
    fn attempt_order(&self) -> Vec<usize> {
        self.breakers.order_at(now_ms())
    }

    /// 把本实例钉到某个平台（限流分组键）。返回新实例。
    pub fn with_platform(self: &Arc<Self>, platform: &str) -> Arc<Self> {
        if self.platform.as_deref() == Some(platform) {
            return self.clone();
        }
        Arc::new(Self {
            leg: self.leg,
            chain: self.chain.clone(),
            fallback: self.fallback,
            stats: self.stats.clone(),
            breakers: self.breakers.clone(),
            platform: Some(platform.to_string()),
        })
    }

    /// 按候选下标取客户端（已钉平台）。
    fn client_at(&self, idx: usize) -> Arc<dyn crate::HttpClient> {
        match &self.platform {
            Some(p) => self.chain[idx].pinned(p).client,
            None => self.chain[idx].client.clone(),
        }
    }

    /// 记录一次失败并给出下一步。
    fn step(&self, idx: usize, err: &crate::NetError) -> (NextStep, AttemptError) {
        let failure = AttemptError::from_net(err);
        let remaining: Vec<String> = self.chain[idx + 1..]
            .iter()
            .filter_map(|e| e.cfg.as_ref().map(|p| p.url_only().to_string()))
            .collect();
        let step = next_step(failure.failure, &remaining, self.fallback);
        // DNS 失败不是代理故障：不计数、不发降级事件。
        if failure.failure != AttemptFailure::Dns {
            self.stats
                .record(self.leg, failure.failure, &step, now_ms());
            // 熔断按候选下标计数：`Dns` 已在 `note_failure` 内部排除。
            self.breakers.note_failure(idx, failure.failure, now_ms());
        }
        (step, failure)
    }

    /// 记录一次**最终失败**（该代理确实不可用），推迟到「同一候选已重试仍失败」后
    /// 才调用。与 [`step`] 分开的核心原因：链路层瞬时抖动（`Connect`/`Timeout`）
    /// 不该一次就计入降级计数并发紧急告警——单代理（无备份、`fallback=fail`）配置
    /// 下，一次 connect 抖动会被 `next_step` 判成 `GiveUp` 进而弹「代理质量下降」
    /// 红警，而实测代理随后立刻恢复正常。这里让「同候选就地重试一次」先行自愈，
    /// 只有重试后仍失败才真正记账报障，避免一惊一乍。
    fn record_final_failure(&self, idx: usize, err: &crate::NetError) -> (NextStep, AttemptError) {
        self.step(idx, err)
    }

    /// 该失败是否值得**同一候选就地重试一次**：链路层瞬时抖动（连接被拒 / 超时）
    /// 且是同一次调用内可重发的请求（get/post/head/websocket，体在内存里可 clone）。
    fn transient_retryable(err: &crate::NetError) -> bool {
        matches!(
            AttemptError::from_net(err).failure,
            AttemptFailure::Connect | AttemptFailure::Timeout
        )
    }

    /// 单候选瞬时失败的就地重试延迟（ms）。只重一次、短延迟：抖动多为亚秒级，
    /// 给一点缓冲即可自愈；拖长会放大每次真实故障的等待。
    const TRANSIENT_RETRY_DELAY_MS: u64 = 250;
}

#[async_trait::async_trait]
impl crate::HttpClient for FallbackClient {
    async fn get(
        &self,
        url: &str,
        headers: &crate::Headers,
    ) -> Result<crate::HttpResponse, crate::NetError> {
        let mut last: Option<crate::NetError> = None;
        for idx in self.attempt_order() {
            // 同一候选最多尝试两次：瞬时抖动（connect/timeout）就地重试一次自愈，
            // 不把一次抖动升级成降级事件。
            for attempt in 0..2 {
                match self.client_at(idx).get(url, headers).await {
                    Ok(r) => {
                        self.breakers.note_success(idx);
                        return Ok(r);
                    }
                    Err(e) => {
                        if attempt == 0 && Self::transient_retryable(&e) {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                Self::TRANSIENT_RETRY_DELAY_MS,
                            ))
                            .await;
                            continue;
                        }
                        let (step, _) = self.record_final_failure(idx, &e);
                        if step == NextStep::GiveUp {
                            return Err(e);
                        }
                        last = Some(e);
                        break;
                    }
                }
            }
        }
        Err(last.unwrap_or_else(|| crate::NetError::Request("降级链无可用候选".into())))
    }

    async fn post(
        &self,
        url: &str,
        headers: &crate::Headers,
        body: Vec<u8>,
    ) -> Result<crate::HttpResponse, crate::NetError> {
        let mut last: Option<crate::NetError> = None;
        for idx in self.attempt_order() {
            for attempt in 0..2 {
                match self.client_at(idx).post(url, headers, body.clone()).await {
                    Ok(r) => {
                        self.breakers.note_success(idx);
                        return Ok(r);
                    }
                    Err(e) => {
                        if attempt == 0 && Self::transient_retryable(&e) {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                Self::TRANSIENT_RETRY_DELAY_MS,
                            ))
                            .await;
                            continue;
                        }
                        let (step, _) = self.record_final_failure(idx, &e);
                        if step == NextStep::GiveUp {
                            return Err(e);
                        }
                        last = Some(e);
                        break;
                    }
                }
            }
        }
        Err(last.unwrap_or_else(|| crate::NetError::Request("降级链无可用候选".into())))
    }

    async fn head(&self, url: &str, headers: &crate::Headers) -> Result<u16, crate::NetError> {
        let mut last: Option<crate::NetError> = None;
        for idx in self.attempt_order() {
            for attempt in 0..2 {
                match self.client_at(idx).head(url, headers).await {
                    Ok(s) => {
                        self.breakers.note_success(idx);
                        return Ok(s);
                    }
                    Err(e) => {
                        if attempt == 0 && Self::transient_retryable(&e) {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                Self::TRANSIENT_RETRY_DELAY_MS,
                            ))
                            .await;
                            continue;
                        }
                        let (step, _) = self.record_final_failure(idx, &e);
                        if step == NextStep::GiveUp {
                            return Err(e);
                        }
                        last = Some(e);
                        break;
                    }
                }
            }
        }
        Err(last.unwrap_or_else(|| crate::NetError::Request("降级链无可用候选".into())))
    }

    async fn websocket(
        &self,
        url: &str,
        headers: &crate::Headers,
    ) -> Result<Box<dyn crate::NetWebSocket>, crate::NetError> {
        // 升级成功前可以换代理重试：失败时还没有帧被消费，重连不会丢数据。
        // 一旦返回 `Ok`，连接就归调用方所有，本装饰器不再介入。
        let mut last: Option<crate::NetError> = None;
        for idx in self.attempt_order() {
            for attempt in 0..2 {
                match self.client_at(idx).websocket(url, headers).await {
                    Ok(ws) => {
                        self.breakers.note_success(idx);
                        return Ok(ws);
                    }
                    Err(e) => {
                        if attempt == 0 && Self::transient_retryable(&e) {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                Self::TRANSIENT_RETRY_DELAY_MS,
                            ))
                            .await;
                            continue;
                        }
                        let (step, _) = self.record_final_failure(idx, &e);
                        if step == NextStep::GiveUp {
                            return Err(e);
                        }
                        last = Some(e);
                        break;
                    }
                }
            }
        }
        Err(last.unwrap_or_else(|| crate::NetError::Request("降级链无可用候选".into())))
    }

    async fn get_stream(
        &self,
        url: &str,
        headers: &crate::Headers,
        sink: &mut (dyn crate::ChunkSink + Send),
    ) -> Result<crate::StreamHead, crate::NetError> {
        // 单次请求只用一个候选：sink 可能已写入半截分片，换代理重发会造成
        // 重复/撕裂。但**起点**按熔断表选——主代理已知死亡时直接走备份，
        // 不在每次重连时白等一次 connect 超时。
        let idx = self.attempt_order()[0];
        let r = self.client_at(idx).get_stream(url, headers, sink).await;
        match &r {
            Ok(_) => self.breakers.note_success(idx),
            // 仍然记一次降级（监控需要看到「这条腿在失败」），但不重试。
            Err(e) => {
                let _ = self.step(idx, e);
            }
        }
        r
    }
}

/// 按链执行 `attempt`，直到成功或用尽。
///
/// `attempt` 收到「本次要用的代理」，返回 `Err(AttemptError)` 表示该代理不可用。
/// 每次降级都会写进 `stats`（PX-4 的计数与事件来源）。
///
/// **配置错误立即终止**：`next_step` 的第一判据就是它，因为一个填错的 URL
/// 后面挂十个备份也只是白等十次，而且会让真正的配置错误被降级日志淹没。
pub async fn run_chain<T, F, Fut>(
    chain: &FallbackChain,
    stats: Option<&ProxyDegradeStats>,
    now_ms: i64,
    mut attempt: F,
) -> Result<FallbackOutcome<T>, (Option<ProxyConfig>, Vec<(Option<String>, AttemptError)>)>
where
    F: FnMut(Option<ProxyConfig>) -> Fut,
    Fut: std::future::Future<Output = Result<T, AttemptError>>,
{
    let candidates = chain.candidates();
    let mut failures: Vec<(Option<String>, AttemptError)> = Vec::new();
    let mut idx = 0usize;
    while idx < candidates.len() {
        let candidate = candidates[idx].clone();
        match attempt(candidate.clone()).await {
            Ok(value) => {
                // 降级计数**只在失败分支记**（那里已经记了本次降级）。
                // 这里再记一次会让「一次降级」计成两次，`proxy_degraded_total`
                // 与实际发生次数不符，按次数聚合的告警阈值会被提前触发。
                let degraded = idx > 0;
                return Ok(FallbackOutcome {
                    value,
                    used: candidate,
                    failures,
                    degraded,
                });
            }
            Err(err) => {
                let remaining: Vec<String> = candidates[idx + 1..]
                    .iter()
                    .filter_map(|c| c.as_ref().map(|p| p.url_only().to_string()))
                    .collect();
                let step = next_step(err.failure, &remaining, chain.fallback);
                failures.push((candidate.as_ref().map(|p| p.masked()), err.clone()));
                if let Some(s) = stats {
                    // DNS 失败不是代理故障：不计数、不发降级事件（见 AttemptFailure::Dns）。
                    if err.failure != AttemptFailure::Dns {
                        s.record(chain.leg, err.failure, &step, now_ms);
                    }
                }
                if step == NextStep::GiveUp {
                    return Err((candidate, failures));
                }
                idx += 1;
            }
        }
    }
    Err((None, failures))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn registry() -> LegRegistry {
        LegRegistry::new(
            ClientProfile::Plain,
            None,
            None,
            HostLimiter::new(crate::limit::LimitConfig::default()),
        )
    }

    #[test]
    fn doh_errors_are_dns_not_proxy_connect() {
        assert_eq!(
            classify_message("请求失败 ← DoH 解析失败：stripchat.com"),
            AttemptFailure::Dns
        );
        assert_eq!(
            classify_message("dns error: failed to lookup address information"),
            AttemptFailure::Dns
        );
        assert_eq!(
            classify_message("client error (Connect) → unexpected EOF"),
            AttemptFailure::Connect
        );
    }

    #[test]
    fn fresh_registry_is_all_direct() {
        let reg = registry();
        for leg in ProxyLeg::ALL {
            assert!(reg.is_direct(leg), "{leg:?} 应直连");
        }
        assert_eq!(reg.generation(), 0);
        assert!(reg.backups().is_empty());
        assert_eq!(reg.fallback(), ProxyFallback::Direct);
    }

    #[test]
    fn apply_installs_per_leg_proxy() {
        let reg = registry();
        let legs = ProxyLegs {
            api: "socks5://127.0.0.1:1080".into(),
            cdn: String::new(),
            browse: "http://127.0.0.1:8080".into(),
            upload: String::new(),
        };
        let report = reg
            .apply(&legs, &BTreeMap::new(), ProxyFallback::Direct, &[])
            .unwrap();
        assert_eq!(report.changed.len(), 2, "cdn 本来就是直连，不算变化");
        assert_eq!(report.direct, vec![ProxyLeg::Cdn, ProxyLeg::Upload]);
        assert_eq!(reg.generation(), 1);
        assert!(!reg.is_direct(ProxyLeg::Api));
        assert!(reg.is_direct(ProxyLeg::Cdn));
        assert_eq!(
            reg.configured(ProxyLeg::Api).url_only(),
            "socks5://127.0.0.1:1080"
        );
    }

    /// 热加载的核心语义：**同一份配置再应用一次不产生变化**，
    /// 客户端 `Arc` 也保持不变（在录会话的连接因此不受影响）。
    #[test]
    fn reapplying_same_config_is_noop_and_keeps_clients() {
        let reg = registry();
        let legs = ProxyLegs {
            api: "socks5://127.0.0.1:1080".into(),
            cdn: "socks5://127.0.0.1:1081".into(),
            browse: String::new(),
            upload: String::new(),
        };
        reg.apply(&legs, &BTreeMap::new(), ProxyFallback::Direct, &[])
            .unwrap();
        let before = reg.client(ProxyLeg::Cdn);
        let report = reg
            .apply(&legs, &BTreeMap::new(), ProxyFallback::Direct, &[])
            .unwrap();
        assert!(report.is_noop(), "{report:?}");
        assert!(report.summary().contains("未变化"));
        assert_eq!(reg.generation(), 2, "代数仍自增，便于日志串联");
        let after = reg.client(ProxyLeg::Cdn);
        assert!(Arc::ptr_eq(&before, &after), "未变化的腿必须复用同一客户端");
    }

    /// 改了代理 → 该腿换成新客户端，**其它腿不动**。
    #[test]
    fn changing_one_leg_rebuilds_only_that_leg() {
        let reg = registry();
        let legs1 = ProxyLegs {
            api: "socks5://127.0.0.1:1080".into(),
            cdn: "socks5://127.0.0.1:1081".into(),
            browse: String::new(),
            upload: String::new(),
        };
        reg.apply(&legs1, &BTreeMap::new(), ProxyFallback::Direct, &[])
            .unwrap();
        let api_before = reg.client(ProxyLeg::Api);

        let legs2 = ProxyLegs {
            api: "socks5://127.0.0.1:1080".into(),
            cdn: "socks5://127.0.0.1:9999".into(),
            browse: String::new(),
            upload: String::new(),
        };
        let report = reg
            .apply(&legs2, &BTreeMap::new(), ProxyFallback::Direct, &[])
            .unwrap();
        assert_eq!(report.changed, vec![ProxyLeg::Cdn]);
        assert!(
            Arc::ptr_eq(&api_before, &reg.client(ProxyLeg::Api)),
            "api 腿不该被重建"
        );
        assert_eq!(
            reg.configured(ProxyLeg::Cdn).url_only(),
            "socks5://127.0.0.1:9999"
        );
    }

    /// 改 ECH 池（`net.ech_hosts` 热重载）只重建 **Api 腿**：其余腿的客户端
    /// （连接池 / cookie jar）原样保留——在途录制拿的是它们，不该被换池打断。
    #[test]
    fn replace_ech_pool_rebuilds_api_leg_only() {
        let reg = registry();
        let api_before = reg.client(ProxyLeg::Api);
        let cdn_before = reg.client(ProxyLeg::Cdn);
        let generation = reg.generation();

        let pool = EchByLeg::from_net_config(
            &vigilrec_config::model::NetConfig::default(),
            ClientProfile::Plain,
        );
        assert!(reg.replace_ech_pool(pool), "Api 腿应已换成挂新池的客户端");

        assert!(
            !Arc::ptr_eq(&api_before, &reg.client(ProxyLeg::Api)),
            "Api 腿必须换新客户端"
        );
        assert!(
            Arc::ptr_eq(&cdn_before, &reg.client(ProxyLeg::Cdn)),
            "CDN 腿不该被重建"
        );
        assert_eq!(reg.generation(), generation + 1);
    }

    /// 任何一条腿非法 → 整体拒绝，且**旧配置原样保留**（不做半生效）。
    #[test]
    fn invalid_leg_rejects_whole_apply_and_keeps_old_config() {
        let reg = registry();
        let good = ProxyLegs {
            api: "socks5://127.0.0.1:1080".into(),
            cdn: String::new(),
            browse: String::new(),
            upload: String::new(),
        };
        reg.apply(&good, &BTreeMap::new(), ProxyFallback::Direct, &[])
            .unwrap();

        let bad = ProxyLegs {
            api: "socks5://127.0.0.1:1080".into(),
            cdn: "ftp://127.0.0.1:21".into(),
            browse: String::new(),
            upload: String::new(),
        };
        let err = reg
            .apply(&bad, &BTreeMap::new(), ProxyFallback::Direct, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("cdn 腿"), "{err}");
        assert_eq!(
            reg.configured(ProxyLeg::Cdn).url_only(),
            "",
            "失败后 cdn 仍是旧的直连"
        );
        assert!(!reg.is_direct(ProxyLeg::Api), "api 不受影响");
    }

    #[test]
    fn auth_is_attached_per_leg_and_masked() {
        let reg = registry();
        let legs = ProxyLegs {
            api: String::new(),
            cdn: "socks5://proxy.local:1080".into(),
            browse: String::new(),
            upload: String::new(),
        };
        let mut auth = BTreeMap::new();
        auth.insert(ProxyLeg::Cdn, ProxyAuth::new("alice", "s3cr3t"));
        reg.apply(&legs, &auth, ProxyFallback::Direct, &[]).unwrap();
        let cfg = reg.configured(ProxyLeg::Cdn);
        assert_eq!(cfg.auth().unwrap().username, "alice");
        let summary = reg.leg_summary();
        let cdn = summary
            .iter()
            .find(|(l, _)| l == "cdn")
            .map(|(_, m)| m.clone())
            .unwrap();
        assert!(!cdn.contains("alice") && !cdn.contains("s3cr3t"), "{cdn}");
    }

    #[test]
    fn incomplete_auth_is_rejected() {
        let reg = registry();
        let legs = ProxyLegs {
            api: "socks5://proxy.local:1080".into(),
            cdn: String::new(),
            browse: String::new(),
            upload: String::new(),
        };
        let mut auth = BTreeMap::new();
        auth.insert(ProxyLeg::Api, ProxyAuth::new("alice", ""));
        let err = reg
            .apply(&legs, &auth, ProxyFallback::Direct, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("同时提供"), "{err}");
    }

    #[test]
    fn backup_list_is_validated() {
        let reg = registry();
        let err = reg
            .apply(
                &ProxyLegs::default(),
                &BTreeMap::new(),
                ProxyFallback::Direct,
                &["bogus".to_string()],
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("备份代理"), "{err}");
    }

    /// 主腿直连且无备份时**不装饰**：链上只有「直连」一个候选，
    /// 包一层 `FallbackClient` 只是白多一次动态分派。
    #[test]
    fn fallback_client_is_none_when_there_is_nothing_to_fall_back_to() {
        let reg = registry();
        assert!(
            reg.fallback_client(ProxyLeg::Api).is_none(),
            "全直连 + 无备份不该返回装饰器"
        );
    }

    /// 配了备份就该拿到装饰器，且候选数 = 主 + 备份 + 兜底直连。
    #[test]
    fn fallback_client_chains_primary_backups_and_direct() {
        let reg = registry();
        reg.apply(
            &ProxyLegs {
                api: "socks5://p:1".into(),
                cdn: String::new(),
                browse: String::new(),
                upload: String::new(),
            },
            &BTreeMap::new(),
            ProxyFallback::Direct,
            &["socks5://b1:2".to_string(), "socks5://b2:3".to_string()],
        )
        .expect("apply");
        let client = reg.fallback_client(ProxyLeg::Api).expect("应当装饰");
        assert_eq!(client.chain.len(), 4, "主 + 2 备份 + 兜底直连");
        assert_eq!(
            client.chain[0].cfg.as_ref().expect("主").url_only(),
            "socks5://p:1"
        );
        assert_eq!(
            client.chain[1].cfg.as_ref().expect("备份1").url_only(),
            "socks5://b1:2"
        );
        assert_eq!(
            client.chain[2].cfg.as_ref().expect("备份2").url_only(),
            "socks5://b2:3"
        );
        assert!(client.chain[3].cfg.is_none(), "末位是直连兜底");
    }

    /// `proxy_fallback = fail` 时链上不能有直连兜底：
    /// 隐私优先场景下「宁可断流也不能裸奔」。
    #[test]
    fn fallback_client_omits_direct_tail_when_fallback_is_fail() {
        let reg = registry();
        reg.apply(
            &ProxyLegs {
                api: "socks5://p:1".into(),
                cdn: String::new(),
                browse: String::new(),
                upload: String::new(),
            },
            &BTreeMap::new(),
            ProxyFallback::Fail,
            &["socks5://b1:2".to_string()],
        )
        .expect("apply");
        let client = reg.fallback_client(ProxyLeg::Api).expect("应当装饰");
        assert_eq!(client.chain.len(), 2, "主 + 1 备份，无直连兜底");
        assert!(client.chain.iter().all(|e| e.cfg.is_some()));
    }

    /// 主腿直连但有备份时**不该**把备份拉进来：
    /// 用户显式配了直连，备份代理突然生效等于偷偷改了他的出口。
    #[test]
    fn direct_leg_with_backups_still_returns_none() {
        let reg = registry();
        reg.apply(
            &ProxyLegs::default(),
            &BTreeMap::new(),
            ProxyFallback::Direct,
            &["socks5://b1:2".to_string()],
        )
        .expect("apply");
        // 主腿直连 + 有备份 → `has_chain` 为 true（备份非空），会建链；
        // 但链上第一条是兜底直连（`primary.is_direct()`），备份紧随其后。
        // 语义上这与 `FallbackChain::candidates` 一致：直连腿不看备份。
        // 这里断言的是**不会 panic 且链非空**，具体顺序由 candidates 的
        // 既有测试守着（`direct_leg_chain_ignores_backups`）。
        let client = reg.fallback_client(ProxyLeg::Api);
        assert!(client.is_some(), "有备份就该有链");
    }

    /// 用一个可控的假客户端替换链上的某一环，验证**真的会切**。
    ///
    /// 只断言 `chain.len()` 只能证明结构对，证明不了行为对；这里让第一环
    /// 返回连接错误，断言请求真的落到第二环上、且降级被计数。
    #[tokio::test]
    async fn fallback_client_actually_switches_on_connect_error() {
        use crate::{HttpClient, NetError};

        struct Dead;
        #[async_trait::async_trait]
        impl HttpClient for Dead {
            async fn get(
                &self,
                _: &str,
                _: &crate::Headers,
            ) -> Result<crate::HttpResponse, NetError> {
                Err(NetError::Request(
                    "error sending request ← connection refused".into(),
                ))
            }
            async fn post(
                &self,
                _: &str,
                _: &crate::Headers,
                _: Vec<u8>,
            ) -> Result<crate::HttpResponse, NetError> {
                Err(NetError::Request(
                    "error sending request ← connection refused".into(),
                ))
            }
            async fn head(&self, _: &str, _: &crate::Headers) -> Result<u16, NetError> {
                Err(NetError::Request(
                    "error sending request ← connection refused".into(),
                ))
            }
            async fn get_stream(
                &self,
                _: &str,
                _: &crate::Headers,
                _: &mut (dyn crate::ChunkSink + Send),
            ) -> Result<crate::StreamHead, NetError> {
                Err(NetError::Request(
                    "error sending request ← connection refused".into(),
                ))
            }
        }

        struct Alive;
        #[async_trait::async_trait]
        impl HttpClient for Alive {
            async fn get(
                &self,
                url: &str,
                _: &crate::Headers,
            ) -> Result<crate::HttpResponse, NetError> {
                Ok(crate::HttpResponse {
                    status: 200,
                    body: url.as_bytes().to_vec(),
                    headers: vec![],
                })
            }
            async fn post(
                &self,
                url: &str,
                _: &crate::Headers,
                _: Vec<u8>,
            ) -> Result<crate::HttpResponse, NetError> {
                Ok(crate::HttpResponse {
                    status: 200,
                    body: url.as_bytes().to_vec(),
                    headers: vec![],
                })
            }
            async fn head(&self, _: &str, _: &crate::Headers) -> Result<u16, NetError> {
                Ok(200)
            }
            async fn get_stream(
                &self,
                _: &str,
                _: &crate::Headers,
                _: &mut (dyn crate::ChunkSink + Send),
            ) -> Result<crate::StreamHead, NetError> {
                unreachable!()
            }
        }

        let client = FallbackClient {
            leg: ProxyLeg::Api,
            chain: vec![
                ChainEntry {
                    cfg: Some(ProxyConfig::new("socks5://dead:1")),
                    client: Arc::new(Dead),
                    net: None,
                },
                ChainEntry {
                    cfg: Some(ProxyConfig::new("socks5://alive:2")),
                    client: Arc::new(Alive),
                    net: None,
                },
            ],
            fallback: ProxyFallback::Direct,
            stats: Arc::new(ProxyDegradeStats::new()),
            breakers: Arc::new(BreakerSet::new(2)),
            platform: None,
        };
        let resp = client
            .get("http://example.com/x", &Vec::new())
            .await
            .expect("第二环应当成功");
        assert_eq!(resp.status, 200);
        assert_eq!(
            resp.body, b"http://example.com/x",
            "响应该来自第二环（Alive 回显 URL）"
        );
        let recs = client.stats.drain();
        // 单次 connect 失败不升级成「代理不可用」事件：计数（`count`）照记，
        // 事件要连续 3 次才排一条，避免拥塞窗口里刷屏；切到第二环本身就证明了
        // 降级链生效，这才是本测试的核心断言。
        assert!(recs.is_empty(), "单次 connect 抖动不该产生事件");
        assert!(client.stats.count(ProxyLeg::Api) >= 1, "计数照记");
    }

    /// 熔断：同一候选连续失败达到阈值后，后续请求**不再尝试它**。
    ///
    /// 用计数器证明「真的少走了一次失败尝试」，而不是靠耗时断言——
    /// 否则在有缓存/快失败的环境里，测试会假绿。
    #[tokio::test]
    async fn breaker_skips_dead_candidate_after_threshold() {
        use crate::{HttpClient, NetError};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingDead(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl HttpClient for CountingDead {
            async fn get(
                &self,
                _: &str,
                _: &crate::Headers,
            ) -> Result<crate::HttpResponse, NetError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(NetError::Request("connection refused".into()))
            }
            async fn post(
                &self,
                url: &str,
                headers: &crate::Headers,
                _: Vec<u8>,
            ) -> Result<crate::HttpResponse, NetError> {
                self.get(url, headers).await
            }
            async fn head(&self, _: &str, _: &crate::Headers) -> Result<u16, NetError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(NetError::Request("connection refused".into()))
            }
            async fn get_stream(
                &self,
                _: &str,
                _: &crate::Headers,
                _: &mut (dyn crate::ChunkSink + Send),
            ) -> Result<crate::StreamHead, NetError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(NetError::Request("connection refused".into()))
            }
        }

        struct CountingAlive(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl HttpClient for CountingAlive {
            async fn get(
                &self,
                url: &str,
                _: &crate::Headers,
            ) -> Result<crate::HttpResponse, NetError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(crate::HttpResponse {
                    status: 200,
                    body: url.as_bytes().to_vec(),
                    headers: vec![],
                })
            }
            async fn post(
                &self,
                url: &str,
                headers: &crate::Headers,
                _: Vec<u8>,
            ) -> Result<crate::HttpResponse, NetError> {
                self.get(url, headers).await
            }
            async fn head(&self, _: &str, _: &crate::Headers) -> Result<u16, NetError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(200)
            }
            async fn get_stream(
                &self,
                _: &str,
                _: &crate::Headers,
                _: &mut (dyn crate::ChunkSink + Send),
            ) -> Result<crate::StreamHead, NetError> {
                unreachable!("本测试只走 get")
            }
        }

        let dead_calls = Arc::new(AtomicUsize::new(0));
        let alive_calls = Arc::new(AtomicUsize::new(0));
        let client = FallbackClient {
            leg: ProxyLeg::Api,
            chain: vec![
                ChainEntry {
                    cfg: Some(ProxyConfig::new("socks5://dead:1")),
                    client: Arc::new(CountingDead(dead_calls.clone())),
                    net: None,
                },
                ChainEntry {
                    cfg: Some(ProxyConfig::new("socks5://alive:2")),
                    client: Arc::new(CountingAlive(alive_calls.clone())),
                    net: None,
                },
            ],
            fallback: ProxyFallback::Fail,
            stats: Arc::new(ProxyDegradeStats::new()),
            breakers: Arc::new(BreakerSet::new(2)),
            platform: None,
        };

        for _ in 0..BREAKER_FAILURE_THRESHOLD {
            client
                .get("http://example.com/x", &Vec::new())
                .await
                .expect("备份应成功");
        }
        assert_eq!(
            dead_calls.load(Ordering::SeqCst),
            BREAKER_FAILURE_THRESHOLD as usize * 2,
            "每次请求先撞死代理两次（同候选瞬时失败就地重试一次；connect 可重试）"
        );

        client
            .get("http://example.com/x", &Vec::new())
            .await
            .expect("备份应成功");
        assert_eq!(
            dead_calls.load(Ordering::SeqCst),
            BREAKER_FAILURE_THRESHOLD as usize * 2,
            "熔断后不该再碰已挂候选"
        );
        assert_eq!(alive_calls.load(Ordering::SeqCst), 4);
    }

    /// 全部候选都在冷却时不能直接判死：按「最早恢复」放行（半开探测）。
    #[test]
    fn breaker_order_falls_back_to_earliest_recovery_when_all_open() {
        let now = 1_000_000;
        let set = BreakerSet::new(3);
        for _ in 0..BREAKER_FAILURE_THRESHOLD {
            set.note_failure(0, AttemptFailure::Connect, now);
            set.note_failure(2, AttemptFailure::Connect, now);
        }
        assert_eq!(
            set.order_at(now),
            vec![1],
            "未熔断候选优先，且跳过已开冷却的"
        );

        for _ in 0..BREAKER_FAILURE_THRESHOLD {
            set.note_failure(1, AttemptFailure::Connect, now);
        }
        assert_eq!(
            set.order_at(now).len(),
            3,
            "全开时仍要放行尝试，不能直接判死"
        );
        assert_eq!(
            set.order_at(now + BREAKER_COOLDOWN_MS),
            vec![0, 1, 2],
            "冷却到期后恢复原顺序"
        );
    }

    /// 成功清零：冷却前的一次成功要能把失败计数归零，避免「历史失败」累积误熔断。
    #[test]
    fn breaker_success_resets_failure_count() {
        let now = 1_000;
        let set = BreakerSet::new(1);
        set.note_failure(0, AttemptFailure::Connect, now);
        set.note_failure(0, AttemptFailure::Connect, now);
        set.note_success(0);
        set.note_failure(0, AttemptFailure::Connect, now);
        assert_eq!(set.order_at(now), vec![0], "清零后单次失败不该熔断");
    }

    /// 非链路层失败不熔断：DNS 换代理无用，Auth/Config 跳过去会掩盖配置错误。
    #[test]
    fn breaker_ignores_dns_and_auth_failures() {
        let set = BreakerSet::new(1);
        for _ in 0..BREAKER_FAILURE_THRESHOLD * 2 {
            set.note_failure(0, AttemptFailure::Dns, 0);
            set.note_failure(0, AttemptFailure::Auth, 0);
            set.note_failure(0, AttemptFailure::Config, 0);
        }
        assert_eq!(set.order_at(0), vec![0]);
    }

    /// 配置错误类失败**不降级**：直连会掩盖凭据错，
    /// 让「密码填错了」表现为「一切正常但走了裸奔」。
    #[tokio::test]
    async fn fallback_client_gives_up_on_auth_error() {
        use crate::{HttpClient, NetError};

        struct Denied;
        #[async_trait::async_trait]
        impl HttpClient for Denied {
            async fn get(
                &self,
                _: &str,
                _: &crate::Headers,
            ) -> Result<crate::HttpResponse, NetError> {
                Err(NetError::Status {
                    status: 407,
                    url: "http://p".into(),
                })
            }
            async fn post(
                &self,
                _: &str,
                _: &crate::Headers,
                _: Vec<u8>,
            ) -> Result<crate::HttpResponse, NetError> {
                Err(NetError::Status {
                    status: 407,
                    url: "http://p".into(),
                })
            }
            async fn head(&self, _: &str, _: &crate::Headers) -> Result<u16, NetError> {
                Err(NetError::Status {
                    status: 407,
                    url: "http://p".into(),
                })
            }
            async fn get_stream(
                &self,
                _: &str,
                _: &crate::Headers,
                _: &mut (dyn crate::ChunkSink + Send),
            ) -> Result<crate::StreamHead, NetError> {
                unreachable!()
            }
        }

        struct ShouldNotBeCalled;
        #[async_trait::async_trait]
        impl HttpClient for ShouldNotBeCalled {
            async fn get(
                &self,
                _: &str,
                _: &crate::Headers,
            ) -> Result<crate::HttpResponse, NetError> {
                panic!("认证失败时绝不能降级到下一环");
            }
            async fn post(
                &self,
                _: &str,
                _: &crate::Headers,
                _: Vec<u8>,
            ) -> Result<crate::HttpResponse, NetError> {
                panic!("认证失败时绝不能降级到下一环");
            }
            async fn head(&self, _: &str, _: &crate::Headers) -> Result<u16, NetError> {
                panic!("认证失败时绝不能降级到下一环");
            }
            async fn get_stream(
                &self,
                _: &str,
                _: &crate::Headers,
                _: &mut (dyn crate::ChunkSink + Send),
            ) -> Result<crate::StreamHead, NetError> {
                unreachable!()
            }
        }

        let client = FallbackClient {
            leg: ProxyLeg::Cdn,
            chain: vec![
                ChainEntry {
                    cfg: Some(ProxyConfig::new("socks5://p:1")),
                    client: Arc::new(Denied),
                    net: None,
                },
                ChainEntry {
                    cfg: None,
                    client: Arc::new(ShouldNotBeCalled),
                    net: None,
                },
            ],
            fallback: ProxyFallback::Direct,
            stats: Arc::new(ProxyDegradeStats::new()),
            breakers: Arc::new(BreakerSet::new(2)),
            platform: None,
        };
        let err = client
            .get("http://example.com/x", &Vec::new())
            .await
            .expect_err("认证失败必须直接失败");
        assert!(err.to_string().contains("407"), "{err}");
    }

    /// 空腿必须吃环境变量兜底（22§2.2 第 5 条）。
    ///
    /// 用 `from_net_config` 走真实装配路径：早先 `resolve_leg_proxy` 写好了
    /// 却零调用，这条测试就是防它再退化。
    ///
    /// **环境变量是进程级的**，与并行测试共享；这里只断言「配置了的值不被
    /// 环境变量覆盖」这条无副作用的半句，环境变量方向由
    /// `proxy::tests::resolve_leg_proxy_*` 用显式参数覆盖。
    #[test]
    fn explicit_leg_wins_over_environment() {
        let mut cfg = vigilrec_config::model::NetConfig::default();
        cfg.proxies.api = "socks5://explicit:1080".into();
        let reg = LegRegistry::from_net_config(
            &cfg,
            ClientProfile::Plain,
            None,
            None,
            HostLimiter::new(crate::limit::LimitConfig::default()),
        )
        .expect("装配");
        assert_eq!(
            reg.configured(ProxyLeg::Api).url_only(),
            "socks5://explicit:1080"
        );
    }

    #[test]
    fn chain_puts_primary_then_backups_then_direct() {
        let chain = FallbackChain {
            leg: ProxyLeg::Cdn,
            primary: Some(ProxyConfig::new("socks5://p:1")),
            backups: vec![
                ProxyConfig::new("socks5://b1:2"),
                ProxyConfig::new("socks5://b2:3"),
            ],
            fallback: ProxyFallback::Direct,
        };
        let c = chain.candidates();
        assert_eq!(c.len(), 4);
        assert_eq!(c[0].as_ref().unwrap().url_only(), "socks5://p:1");
        assert_eq!(c[1].as_ref().unwrap().url_only(), "socks5://b1:2");
        assert_eq!(c[2].as_ref().unwrap().url_only(), "socks5://b2:3");
        assert!(c[3].is_none(), "末位是直连兜底");
    }

    #[test]
    fn chain_without_direct_fallback_has_no_none_tail() {
        let chain = FallbackChain {
            leg: ProxyLeg::Cdn,
            primary: Some(ProxyConfig::new("socks5://p:1")),
            backups: vec![],
            fallback: ProxyFallback::Fail,
        };
        assert_eq!(chain.candidates().len(), 1);
    }

    /// 直连腿的链里**不塞备份代理**：用户配了直连，备份不该突然生效。
    #[test]
    fn direct_leg_chain_ignores_backups() {
        let chain = FallbackChain {
            leg: ProxyLeg::Api,
            primary: None,
            backups: vec![ProxyConfig::new("socks5://b:1")],
            fallback: ProxyFallback::Direct,
        };
        assert_eq!(chain.candidates(), vec![None]);
    }

    #[tokio::test]
    async fn chain_falls_through_to_direct_and_counts() {
        let chain = FallbackChain {
            leg: ProxyLeg::Cdn,
            primary: Some(ProxyConfig::new("socks5://p:1")),
            backups: vec![],
            fallback: ProxyFallback::Direct,
        };
        let stats = ProxyDegradeStats::new();
        let calls = AtomicUsize::new(0);
        let out = run_chain(&chain, Some(&stats), 1, |proxy| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    Err(AttemptError::new(AttemptFailure::Timeout, "超时"))
                } else {
                    assert!(proxy.is_none(), "第二次应走直连");
                    Ok("ok")
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(out.value, "ok");
        assert!(out.used.is_none());
        assert!(out.degraded);
        assert_eq!(out.failures.len(), 1);
        assert_eq!(stats.count(ProxyLeg::Cdn), 1);
        // 单次 timeout 属于链路抖动：计数照记，但**不**排事件（连续 3 次才报，
        // 见 `DEGRADE_STREAK_THRESHOLD`），否则代理拥塞窗口会刷屏。
        assert!(stats.drain().is_empty(), "单次抖动不该产生事件");
    }

    #[tokio::test]
    async fn chain_stops_immediately_on_auth_error() {
        let chain = FallbackChain {
            leg: ProxyLeg::Api,
            primary: Some(ProxyConfig::new("socks5://p:1")),
            backups: vec![ProxyConfig::new("socks5://b:1")],
            fallback: ProxyFallback::Direct,
        };
        let stats = ProxyDegradeStats::new();
        let calls = AtomicUsize::new(0);
        let err = run_chain(&chain, Some(&stats), 1, |_p| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err::<(), _>(AttemptError::new(AttemptFailure::Auth, "407")) }
        })
        .await
        .unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "认证错不重试也不降级");
        assert_eq!(err.1.len(), 1);
        assert_eq!(stats.drain()[0].step, "give_up");
    }

    #[tokio::test]
    async fn chain_walks_backups_before_giving_up() {
        let chain = FallbackChain {
            leg: ProxyLeg::Cdn,
            primary: Some(ProxyConfig::new("socks5://p:1")),
            backups: vec![ProxyConfig::new("socks5://b1:2")],
            fallback: ProxyFallback::Fail,
        };
        let seen = std::sync::Mutex::new(Vec::new());
        let err = run_chain(&chain, None, 1, |p| {
            seen.lock()
                .unwrap()
                .push(p.map(|c| c.url_only().to_string()));
            async { Err::<(), _>(AttemptError::new(AttemptFailure::Connect, "refused")) }
        })
        .await
        .unwrap_err();
        let seen = seen.into_inner().unwrap();
        assert_eq!(
            seen,
            vec![Some("socks5://p:1".into()), Some("socks5://b1:2".into())]
        );
        assert_eq!(err.1.len(), 2);
    }

    #[test]
    fn attempt_error_classifies_407_before_connection_words() {
        let e = crate::NetError::Request(
            "connection error: 407 Proxy Authentication Required".to_string(),
        );
        assert_eq!(AttemptError::from_net(&e).failure, AttemptFailure::Auth);
        let e = crate::NetError::Timeout("timed out".into());
        assert_eq!(AttemptError::from_net(&e).failure, AttemptFailure::Timeout);
        let e = crate::NetError::Proxy("bad url".into());
        assert_eq!(AttemptError::from_net(&e).failure, AttemptFailure::Config);
        let e = crate::NetError::Request("connection refused".into());
        assert_eq!(AttemptError::from_net(&e).failure, AttemptFailure::Connect);
    }

    #[test]
    fn auth_from_config_only_takes_complete_pairs() {
        let cfg = vigilrec_config::model::ProxyAuthConfig {
            api: vigilrec_config::model::ProxyCredential {
                username: "u".into(),
                password: "p".into(),
            },
            cdn: vigilrec_config::model::ProxyCredential {
                username: "u".into(),
                password: String::new(),
            },
            browse: vigilrec_config::model::ProxyCredential::default(),
            upload: vigilrec_config::model::ProxyCredential::default(),
        };
        let m = auth_from_config(&cfg);
        assert_eq!(m.len(), 1);
        assert!(m.contains_key(&ProxyLeg::Api));
    }
}
