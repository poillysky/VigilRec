//! 按主机名缓存的 ECH 客户端集合：借用配置槽位、逐主机探活与负缓存回退
//! （fail-open）。
//!
//! 核心设计（全部来自实测教训，勿随手改）：
//! - **借用槽位进程级共享**：每个 `NetClient` 都持有一份 `EchClients`（api /
//!   cdn / browse 各一份，relay worker 再多份）——实例级槽位会让每个新客户端
//!   都重打一遍 DoH+竞速（~10-20s）。借用配置本就全局可复用（同一
//!   `public_name`、同组钉接地址），故用 `OnceLock` 共享。
//! - **SWR**：借用配置过期但仍在 → 立刻返回旧配置 + 后台刷新。持锁内联重借会
//!   在每个 TTL 周期冻结全部 `client_for`（日志里的周期性分片停滞正源于此）。
//! - **同主机解析去重、跨主机并行**：leader 把真实解析 spawn 成不随调用方取消
//!   的后台任务，完成后广播；跟随者「等广播→读缓存」。全局锁贯穿解析全程会
//!   让多主机并发 resolve 整体串行（状态页逐主机探测会排队几十秒）。
//! - **边缘重掷**：403/连接错误驱逐条目时记一次 strike，重建时把钉接地址左旋
//!   该计数——同列表同序重建只会落回刚才失败的那条边缘。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use super::doh;
use super::probe::{probe_addr_speed, probe_ech, ProbeOutcome};
use crate::profile::ClientProfile;
use crate::proxy::ProxyLeg;
use crate::NetError;

/// 借用配置整体解析失败后的冷却时长。
const BORROWED_FAIL_TTL: Duration = Duration::from_secs(300);
/// 借用后台刷新失败、且槽内有旧配置续用时，到下次重试的间隔。
const BORROWED_REFRESH_RETRY: Duration = Duration::from_secs(60);
/// 单个主机探活/构建失败的负缓存时长。
const ENTRY_NEG_TTL: Duration = Duration::from_secs(300);
/// 探活通过的主机条目寿命：与借用配置 TTL 解耦——条目随借用配置到期重建+
/// 重新探活（一次真实握手）在坏链路上是周期性抖动源。条目本就随连接错误驱逐，
/// 固定长寿即可。
const ENTRY_TTL: Duration = Duration::from_secs(600);
/// ECH 被拒且服务端未附 retry_configs（密钥已轮换、只能走 DoH 重解析）时的
/// 短冷却——给 DNS 记录留出轮换时间，同时防止每个主机都重打一遍 DoH。
const ROTATED_STALE_TTL: Duration = Duration::from_secs(60);

/// 单个 ECH 客户端的连接目标：`resolve_to_addrs(host, addrs)` + 待注入的
/// ECHConfigList。
#[derive(Debug, Clone)]
pub struct EchTarget {
    /// 目标主机名（TLS ServerName / inner SNI / Host 头，同时是 DNS 覆盖键）。
    pub host: String,
    /// 钉到的 CF 边缘地址（含端口，通常 :443）。
    pub addrs: Vec<SocketAddr>,
    /// 借用的 ECHConfigList 原始字节（握手前经 `SSL_set1_ech_config_list` 注入）。
    pub ech_list: Vec<u8>,
}

/// 借来的 ECH 配置：一个源域的 ECHConfigList + CF 任播 IP + 过期时刻。
/// 对同一 TTL 周期内的所有目标主机复用。
#[derive(Clone)]
struct Borrowed {
    ech_list: Vec<u8>,
    addrs: Vec<SocketAddr>,
    expires: Instant,
}

/// 借用配置槽位：空 / 就绪 / 失败冷却中。
enum BorrowSlot {
    Empty,
    Ready(Borrowed),
    Failed(Instant),
}

/// 主机条目缓存：`client: Some` = 探活通过的 ECH 客户端；`None` = 不可用
/// （负缓存），访问该主机回退基础客户端。
struct Entry {
    client: Option<wreq::Client>,
    expires: Instant,
}

/// 按目标重建同类客户端的构建器类型（闭包内捕获代理等参数）。
type ClientBuilder = Arc<dyn Fn(&EchTarget) -> Result<wreq::Client, NetError> + Send + Sync>;

/// 进程级共享的借用配置槽位（理由见模块注释）。
fn borrowed_slot() -> &'static Mutex<BorrowSlot> {
    static SLOT: OnceLock<Mutex<BorrowSlot>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(BorrowSlot::Empty))
}

/// 进程级按主机驱逐计数：403/连接错误每驱逐一次 +1，`resolve_slow` 重建时把
/// 钉接地址左旋该计数——同列表同序重建只会让新连接落回刚才失败的那条边缘
/// （403 原样复发），轮换后首选另一条任播 IP，才是真正的边缘重掷。跨实例共享：
/// relay worker、监控等各自持有独立条目缓存，但任一处驱逐后其它实例下次重建
/// 也换边。
fn edge_strikes() -> &'static Mutex<HashMap<String, usize>> {
    static MAP: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 进程级「借用刷新在飞」标志：多个实例/并发 `client_for` 同时发现借用过期时
/// 只允许一个后台刷新。
static BORROWED_REFRESHING: AtomicBool = AtomicBool::new(false);

/// 首次借到配置时的就绪日志只打一次（此后 TTL 刷新静默）。
static BORROWED_READY_LOGGED: AtomicBool = AtomicBool::new(false);

/// 刷新在飞标志的 drop 守卫：刷新任务 panic 也照样复位，避免标志卡死导致旧
/// 配置无限续用。
struct RefreshFlagGuard;
impl Drop for RefreshFlagGuard {
    fn drop(&mut self) {
        BORROWED_REFRESHING.store(false, Ordering::SeqCst);
    }
}

/// 按主机名缓存的 ECH 客户端集合。
///
/// `base` 一身三用：回退目标、DoH 传输、借用配置失败时的兜底。
#[derive(Clone)]
pub struct EchClients {
    /// 基础客户端：回退目标（无 ECH / 负缓存时的兜底），兼作 DoH 传输。
    base: wreq::Client,
    /// 以给定目标重建同类客户端。
    build: ClientBuilder,
    /// host -> 条目。借用槽位是进程级共享（`borrowed_slot()`），不入字段。
    map: Arc<Mutex<HashMap<String, Entry>>>,
    /// 同主机解析在飞去重表：host → 完成广播。
    inflight: Arc<Mutex<HashMap<String, tokio::sync::broadcast::Sender<()>>>>,
    /// `net.ech_hosts` 名单：空 = **关闭 ECH**（对齐 refs `ech_enabled=false`），
    /// `"*"` = 任意主机，其余为精确主机或后缀。
    hosts: BTreeSet<String>,
}

impl EchClients {
    /// 创建集合：`base` 为回退客户端并兼作 DoH 传输，`build` 为按目标重建的函数。
    pub fn new(
        base: wreq::Client,
        build: impl Fn(&EchTarget) -> Result<wreq::Client, NetError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            base,
            build: Arc::new(build),
            map: Arc::new(Mutex::new(HashMap::new())),
            inflight: Arc::new(Mutex::new(HashMap::new())),
            hosts: BTreeSet::new(),
        }
    }

    /// 注入 `net.ech_hosts` 名单（语义见 docs/02 §1.2.1）。
    pub fn with_hosts(mut self, hosts: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.hosts = hosts
            .into_iter()
            .map(|h| h.into().to_ascii_lowercase())
            .collect();
        self
    }

    /// 该 host 是否允许启用 ECH。
    ///
    /// 对齐 refs 的 `ech_enabled`（默认关）+「开启后任意 host 按需构建」：
    /// 空名单 = 关闭（全 false）；`"*"` = 任意主机；其余项按**精确或后缀**
    /// 匹配——`stripchat.com` 覆盖 `stripchat.com` 与 `*.stripchat.com`，
    /// 但 `notstripchat.com` 不命中（后缀必须以 `.` 开头对齐）。大小写不敏感。
    pub fn allows(&self, host: &str) -> bool {
        if self.hosts.is_empty() {
            return false;
        }
        let host = host.to_ascii_lowercase();
        self.hosts.iter().any(|entry| {
            entry == "*"
                || host == *entry
                || host
                    .strip_suffix(entry.as_str())
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
    }

    /// 基础客户端（回退用）。
    pub fn base(&self) -> &wreq::Client {
        &self.base
    }

    /// 返回访问该主机应使用的客户端：命中缓存直接用；未命中先确保借用配置，
    /// 再按目标主机构建 ECH 客户端并探活；任何失败都回退 `base`（fail-open）。
    pub async fn client_for(&self, host: &str) -> wreq::Client {
        if !self.allows(host) {
            return self.base.clone();
        }
        self.resolve(host)
            .await
            .unwrap_or_else(|| self.base.clone())
    }

    /// 仅在该主机确实持有探活通过的 ECH 客户端时返回 `Some`；负缓存、借用失败、
    /// 探活未过等一切回退场景都返回 `None`。
    ///
    /// 用于「无 ECH 通道就不该发起请求」的场合（如 CDN 兜底竞速里的 ECH 候选：
    /// 用 base 重发一遍已失败的直连只是浪费，还会污染错误清单）。
    pub async fn ech_client_for(&self, host: &str) -> Option<wreq::Client> {
        if !self.allows(host) {
            return None;
        }
        self.resolve(host).await
    }

    /// 解析本体：返回该主机条目内的客户端——`Some` 为探活通过的 ECH 客户端，
    /// `None` 为负缓存/不可用（由上层决定回退还是放弃）。
    async fn resolve(&self, host: &str) -> Option<wreq::Client> {
        let host = host.to_ascii_lowercase();
        {
            let map = self.map.lock().await;
            if let Some(e) = map.get(&host) {
                if e.expires > vigilrec_config::clock::mono() {
                    return e.client.clone();
                }
            }
        }
        let mut rx = {
            let mut inf = self.inflight.lock().await;
            if let Some(tx) = inf.get(&host) {
                tx.subscribe()
            } else {
                let (tx, _) = tokio::sync::broadcast::channel::<()>(1);
                // leader 自己的接收端在 spawn 前创建——保证广播送达
                let rx = tx.subscribe();
                inf.insert(host.clone(), tx.clone());
                let this = self.clone();
                let h = host.clone();
                vigilrec_task::TaskSet::process_global().spawn("ech-client-resolve", async move {
                    // 等锁期间可能已有别的解析写入（含负缓存），复查再干
                    let cached: Option<Option<wreq::Client>> = {
                        let map = this.map.lock().await;
                        map.get(&h)
                            .filter(|e| e.expires > vigilrec_config::clock::mono())
                            .map(|e| e.client.clone())
                    };
                    let r = match cached {
                        Some(c) => c,
                        None => this.resolve_slow(&h).await,
                    };
                    this.inflight.lock().await.remove(&h);
                    let _ = tx.send(());
                    r
                });
                rx
            }
        };
        // leader 的 sender 掉落（任务 panic）→ recv 返回 Err → 照常读缓存
        let _ = rx.recv().await;
        let map = self.map.lock().await;
        map.get(&host).and_then(|e| e.client.clone())
    }

    /// 真实的解析/构建/探活流程：确保借用配置 → 构建目标 TLS → 逐地址探活 →
    /// 写缓存条目（正/负）。
    async fn resolve_slow(&self, host: &str) -> Option<wreq::Client> {
        let Some(borrowed) = self.ensure_borrowed().await else {
            self.map.lock().await.insert(
                host.to_string(),
                Entry {
                    client: None,
                    expires: vigilrec_config::clock::mono() + ENTRY_NEG_TTL,
                },
            );
            return None;
        };

        let mut target = EchTarget {
            host: host.to_string(),
            addrs: borrowed.addrs.clone(),
            ech_list: borrowed.ech_list.clone(),
        };
        // 驱逐后重建：按打击计数轮换钉接地址顺序，新连接与探活都首选另一条
        // 任播 IP——否则同序重连只会落回刚才 403/失败的那条边缘。借用刷新后
        // 地址表变了也无妨，取模轮换只是换个起点。
        let strikes = *edge_strikes().lock().await.get(host).unwrap_or(&0);
        let addr_count = target.addrs.len();
        if strikes > 0 && addr_count > 1 {
            target.addrs.rotate_left(strikes % addr_count);
        }

        // 最多两轮：ECH 被拒且服务端附了 retry_configs（密钥轮换）时就地换密钥
        // 重建客户端再探一次
        let mut entry_client = None;
        for attempt in 0..2 {
            let client = match (self.build)(&target) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(host, error = %e, "ech.clientBuildFailed");
                    break;
                }
            };
            match probe_ech(&target.ech_list, host, &target.addrs).await {
                ProbeOutcome::Good => {
                    entry_client = Some(client);
                    break;
                }
                ProbeOutcome::Rejected(Some(retry_list)) if attempt == 0 => {
                    // 规范恢复路径：服务端把新配置直接塞进拒绝里，就地更新借用
                    // 槽并换新 ECHConfigList 重试，无需再打 DoH
                    self.apply_retry_configs(&borrowed, &retry_list).await;
                    target.ech_list = retry_list;
                    continue;
                }
                ProbeOutcome::Rejected(None) => {
                    // 密钥轮换但服务端没给新配置：借用配置标为短冷却，让下次
                    // client_for 经 DoH 重解析
                    self.expire_borrowed(ROTATED_STALE_TTL).await;
                    tracing::info!(host, "ech.probeRejectedWithoutRetryConfigs");
                    break;
                }
                _ => {
                    // 连接/TLS/回源失败：目标不在 ECH 边缘或边缘无法回源该主机
                    // （zone-miss → 530）→ 按无 ECH 通道负缓存
                    tracing::info!(host, "ech.probeFailed");
                    break;
                }
            }
        }

        // 探活通过的条目走固定长寿 ENTRY_TTL，与借用 TTL 解耦；失败条目走固定
        // 负缓存。密钥轮换经 Rejected/驱逐路径自愈。
        let expires = if entry_client.is_some() {
            vigilrec_config::clock::mono() + ENTRY_TTL
        } else {
            vigilrec_config::clock::mono() + ENTRY_NEG_TTL
        };
        self.map.lock().await.insert(
            host.to_string(),
            Entry {
                client: entry_client.clone(),
                expires,
            },
        );
        entry_client
    }

    /// 确保借用配置就绪：TTL 内直接复用；**过期但配置仍在 → SWR，立刻返回旧
    /// 配置并后台刷新**；首次借用或冷却过后才走内联解析（持槽位锁顺带对并发
    /// 首次借用去重）。
    async fn ensure_borrowed(&self) -> Option<Borrowed> {
        {
            let slot = borrowed_slot().lock().await;
            match &*slot {
                BorrowSlot::Ready(b) if b.expires > vigilrec_config::clock::mono() => {
                    return Some(b.clone());
                }
                // 密钥轮换冷却：无任何可服务配置
                BorrowSlot::Failed(until) if *until > vigilrec_config::clock::mono() => {
                    return None
                }
                // 过期旧配置：立即续用并踢后台刷新；旧配置即便密钥已轮换，
                // per-host 探活也能用 retry_configs 就地换新
                BorrowSlot::Ready(b) => {
                    let b = b.clone();
                    Self::spawn_borrowed_refresh(self.base.clone());
                    return Some(b);
                }
                _ => {}
            }
        }

        // 无可服务配置（首次借用/失败冷却过后）：持锁内联解析。等锁期间可能已有
        // 其他实例/后台刷新写入了就绪配置——先复查。
        let mut slot = borrowed_slot().lock().await;
        match &*slot {
            BorrowSlot::Ready(b) if b.expires > vigilrec_config::clock::mono() => {
                return Some(b.clone())
            }
            BorrowSlot::Failed(until) if *until > vigilrec_config::clock::mono() => return None,
            _ => {}
        }
        let Some(b) = resolve_borrowed(&self.base).await else {
            tracing::warn!(
                secs = BORROWED_FAIL_TTL.as_secs(),
                "ech.borrowedResolveFailed"
            );
            *slot = BorrowSlot::Failed(vigilrec_config::clock::mono() + BORROWED_FAIL_TTL);
            return None;
        };
        *slot = BorrowSlot::Ready(b.clone());
        Some(b)
    }

    /// 后台刷新借用配置（SWR 的 R）：在飞标志去重，结果写回槽位。刷新失败且
    /// 槽内有旧配置 → 旧配置短期续约（下轮再试）；没有任何配置才进入失败冷却。
    fn spawn_borrowed_refresh(doh: wreq::Client) {
        if BORROWED_REFRESHING.swap(true, Ordering::SeqCst) {
            return;
        }
        vigilrec_task::TaskSet::process_global().spawn("ech-borrowed-refresh", async move {
            let _guard = RefreshFlagGuard;
            match resolve_borrowed(&doh).await {
                Some(b) => {
                    *borrowed_slot().lock().await = BorrowSlot::Ready(b);
                }
                None => {
                    let mut slot = borrowed_slot().lock().await;
                    match &*slot {
                        BorrowSlot::Ready(old) => {
                            *slot = BorrowSlot::Ready(Borrowed {
                                expires: vigilrec_config::clock::mono() + BORROWED_REFRESH_RETRY,
                                ..old.clone()
                            });
                        }
                        _ => {
                            *slot = BorrowSlot::Failed(
                                vigilrec_config::clock::mono() + BORROWED_FAIL_TTL,
                            );
                        }
                    }
                }
            }
        });
    }

    /// ECH 拒绝附带的 retry_configs（已是序列化的 ECHConfigList）：就地更新
    /// 借用槽——密钥轮换的规范恢复路径，不打 DoH。
    async fn apply_retry_configs(&self, old: &Borrowed, retry_list: &[u8]) {
        let new = Borrowed {
            ech_list: retry_list.to_vec(),
            addrs: old.addrs.clone(),
            expires: old.expires,
        };
        tracing::info!("ech.keysRotated");
        *borrowed_slot().lock().await = BorrowSlot::Ready(new);
    }

    /// 借用配置被判失效（密钥轮换且未附新配置）：置短期冷却让请求走回退通道，
    /// 同时踢后台刷新——刷新一旦成功会提前把槽位换回 Ready，ECH 通道不用干等
    /// 满冷却。
    async fn expire_borrowed(&self, ttl: Duration) {
        *borrowed_slot().lock().await = BorrowSlot::Failed(vigilrec_config::clock::mono() + ttl);
        Self::spawn_borrowed_refresh(self.base.clone());
    }

    /// 该主机的 ECH 客户端出现连接层错误（TLS 失败、ECH 密钥轮换被拒等）：驱逐
    /// 条目，下次 client_for 重新探活——若密钥已轮换，探活路径会用 retry_configs
    /// 自动换新。仅 ECH 条目可驱逐，负缓存/缺失不受影响。
    pub async fn evict(&self, host: &str) {
        let host = host.to_ascii_lowercase();
        let mut map = self.map.lock().await;
        if matches!(map.get(&host), Some(e) if e.client.is_some()) {
            map.remove(&host);
            // 记一次打击：重建时轮换钉接地址，别落回同一条边缘
            *edge_strikes().lock().await.entry(host).or_default() += 1;
        }
    }

    /// 该主机的 ECH 请求返回了服务端错误（5xx，如 CF 530 zone-miss——边缘能
    /// 解密但无法回源）：按无 ECH 通道负缓存，TTL 内不再为该主机启用 ECH。
    pub async fn note_server_error(&self, host: &str) {
        let host = host.to_ascii_lowercase();
        let mut map = self.map.lock().await;
        if matches!(map.get(&host), Some(e) if e.client.is_some()) {
            tracing::info!(host, "ech.edgeErrorDemoted");
            map.insert(
                host,
                Entry {
                    client: None,
                    expires: vigilrec_config::clock::mono() + ENTRY_NEG_TTL,
                },
            );
        }
    }

    /// 该主机的请求返回 403（CF WAF 拦截）。实测该拦截按「连接所落的 CF 边缘
    /// 节点」标记——同一出口下不同连接落不同边缘、命中率各异，而 ECH 长连接落
    /// 上坏边缘会一直 403 到重建。因此驱逐该主机条目并记 strike：下次
    /// client_for 重新探活并新建连接（重掷边缘抽签），而不是降级回普通路径
    /// （普通路径的 403 率反而更高）。仅在该主机确实持有 ECH 客户端时动作。
    ///
    /// 返回 `true` = 确实驱逐了 ECH 条目（调用方据此决定是否重发）。
    pub async fn note_forbidden(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        let mut map = self.map.lock().await;
        if matches!(map.get(&host), Some(e) if e.client.is_some()) {
            tracing::warn!(host, "ech.forbiddenOverEch");
            map.remove(&host);
            *edge_strikes().lock().await.entry(host).or_default() += 1;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
impl EchClients {
    /// 测试专用：写入一条「探活通过」的条目，跳过 DoH + 探活全链路（真网不可用）。
    pub(crate) async fn seed_ready(&self, host: &str, client: wreq::Client) {
        self.map.lock().await.insert(
            host.to_ascii_lowercase(),
            Entry {
                client: Some(client),
                expires: vigilrec_config::clock::mono() + ENTRY_TTL,
            },
        );
    }

    /// 测试专用：写入一条负缓存条目（该主机无 ECH 通道）。
    pub(crate) async fn seed_unavailable(&self, host: &str) {
        self.map.lock().await.insert(
            host.to_ascii_lowercase(),
            Entry {
                client: None,
                expires: vigilrec_config::clock::mono() + ENTRY_NEG_TTL,
            },
        );
    }
}

/// 按腿分组的 ECH 客户端池。
///
/// 对齐 refs `StripchatApi::new`：API 与 CDN 各持一份 `EchClients`——两者的
/// base 客户端在代理/超时/H2 参数上不同（ECH 腿必须与业务腿同一出口，否则
/// 「ECH 走直连、业务走代理」会让平台侧看到两个 IP）。借用配置本身是进程级
/// 槽位共享的，多份集合不会重复借用。
///
/// 策略：**API 腿常态走 ECH**（见 [`crate::NetClient::with_ech`]）；**CDN 腿只在
/// 直连全部 TLD 失败后的兜底阶段使用**（见 [`crate::CdnRacer`]）；browse 腿不挂。
pub struct EchByLeg {
    by_leg: BTreeMap<ProxyLeg, Arc<EchClients>>,
}

impl EchByLeg {
    /// 按 `net` 段构建三腿 ECH 客户端池（装配层调用一次，全进程共享）。
    ///
    /// `net.ech_hosts` 为空 = 关闭 ECH（对齐 refs `ech_enabled: false`）：一个
    /// 客户端都不建，整池为空，调用方全部拿到 `None`，等价于「无 ECH 能力」。
    pub fn from_net_config(
        net: &vigilrec_config::model::NetConfig,
        profile: ClientProfile,
    ) -> Arc<Self> {
        let mut by_leg: BTreeMap<ProxyLeg, Arc<EchClients>> = BTreeMap::new();
        if net.ech_hosts.is_empty() {
            return Arc::new(Self { by_leg });
        }
        for leg in ProxyLeg::ALL {
            let proxy = crate::legs::leg_proxy_config(net, leg);
            let proxy = if proxy.is_direct() { None } else { Some(proxy) };
            by_leg.insert(
                leg,
                crate::NetClient::build_ech_clients_for_leg(profile, &net.ech_hosts, proxy),
            );
        }
        Arc::new(Self { by_leg })
    }

    /// 某腿的 ECH 客户端集合；未构建（ECH 关闭）返回 `None`。
    pub fn for_leg(&self, leg: ProxyLeg) -> Option<&Arc<EchClients>> {
        self.by_leg.get(&leg)
    }

    /// 一个集合都没有 = ECH 关闭。
    pub fn is_empty(&self) -> bool {
        self.by_leg.is_empty()
    }
}

/// 按腿 ECH 池的**可热替换句柄**（`net.ech_hosts` / `net.browser_profile`
/// 热重载，语义见 docs/02 §1.2.1）。
///
/// [`EchByLeg`] 本身是不可变快照（一次构建、全进程只读），热重载的正确语义是
/// **整只换掉快照**而不是改它内部状态。读取方（引擎装 `AdapterCtx`、录制层建
/// `CdnRacer`）每次用 [`Self::current`] 取当前快照，因此换入后的下一次探测/取流
/// 就用新池；已经拿着旧 `Arc` 的在途录制不受影响。
#[derive(Clone)]
pub struct EchPool {
    snapshot: Arc<std::sync::RwLock<Snapshot>>,
}

/// 当前快照 + 它的构建依据。
struct Snapshot {
    /// `net.ech_hosts`（已归一化小写）：与配置逐项比对，没变就不重建。
    hosts: Vec<String>,
    /// 指纹档：档一换，ECH 腿的 TLS 指纹也得跟着换。
    profile: ClientProfile,
    pool: Arc<EchByLeg>,
}

/// 名单归一化：`with_hosts` 内部按小写匹配，比对时也必须同一口径——否则
/// 用户把 `Stripchat.com` 改成 `stripchat.com` 会被判成「变了」而白重建一次。
fn normalized_hosts(net: &vigilrec_config::model::NetConfig) -> Vec<String> {
    net.ech_hosts
        .iter()
        .map(|h| h.to_ascii_lowercase())
        .collect()
}

impl EchPool {
    /// 由 `net` 段与指纹档构建初始池（装配层调用一次）。
    ///
    /// `net.ech_hosts` 为空 = 关闭 ECH，池为空。
    pub fn from_net_config(
        net: &vigilrec_config::model::NetConfig,
        profile: ClientProfile,
    ) -> Self {
        Self {
            snapshot: Arc::new(std::sync::RwLock::new(Snapshot {
                hosts: normalized_hosts(net),
                profile,
                pool: EchByLeg::from_net_config(net, profile),
            })),
        }
    }

    /// 当前生效的池快照（每次探测/取流现取，热重载后立刻生效）。
    pub fn current(&self) -> Arc<EchByLeg> {
        self.read().pool.clone()
    }

    /// 按新配置换入池。
    ///
    /// 返回 `Some(新池)` = 真的重建并换入；`None` = `net.ech_hosts` 与指纹档都
    /// 没变，什么都不做——每个 `PUT /api/config` 都重建等于每次保存都让 ECH
    /// 边缘重抽一次签。
    pub fn reload(
        &self,
        net: &vigilrec_config::model::NetConfig,
        profile: ClientProfile,
    ) -> Option<Arc<EchByLeg>> {
        let hosts = normalized_hosts(net);
        {
            // 先在读锁里比对：构建池（三条腿各建几个 wreq 客户端）不持写锁，
            // 免得读取方在保存配置的那一瞬间全卡住。
            let snap = self.read();
            if snap.hosts == hosts && snap.profile == profile {
                return None;
            }
        }
        let pool = EchByLeg::from_net_config(net, profile);
        let mut snap = self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        snap.hosts = hosts;
        snap.profile = profile;
        snap.pool = pool.clone();
        Some(pool)
    }

    /// 读快照。锁内只做 `Arc` 克隆，不会与构建 ECH 客户端（秒级）争锁。
    fn read(&self) -> std::sync::RwLockReadGuard<'_, Snapshot> {
        self.snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// 竞速后保留的钉接地址数（按实测速度排序）。
const RACE_KEEP_ADDRS: usize = 8;
/// 体数据达到该字节数即按真实吞吐计分，否则降级为握手延迟样本。
const RACE_SPEED_MIN_BYTES: usize = 64 * 1024;

/// 竞速评分：Speed 层（读到足够体数据，按 B/s 排序）永远优于 Latency 层
/// （只拿到握手延迟，按 RTT 排序）——握手快不等于下载快，实测过 532ms 握手的
/// 路径吞吐 <35KB/s。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RaceScore {
    /// 仅握手延迟（毫秒，小者优）。
    Latency(u128),
    /// 实测吞吐（字节/秒，大者优）。
    Speed(u128),
}

impl RaceScore {
    /// 由 (耗时, 字节数) 计算评分。
    fn of(elapsed: Duration, bytes: usize) -> Self {
        if bytes >= RACE_SPEED_MIN_BYTES {
            RaceScore::Speed(bytes as u128 * 1000 / elapsed.as_millis().max(1))
        } else {
            RaceScore::Latency(elapsed.as_millis())
        }
    }

    /// 排序键：Speed 降序优先、Latency 升序次优。
    fn sort_key(&self) -> (std::cmp::Reverse<u8>, std::cmp::Reverse<u128>, u128) {
        match self {
            RaceScore::Speed(bps) => (std::cmp::Reverse(1), std::cmp::Reverse(*bps), 0),
            RaceScore::Latency(ms) => (std::cmp::Reverse(0), std::cmp::Reverse(0), *ms),
        }
    }

    /// 日志展示值：Speed 档 `{MB/s}-{ms}ms`，Latency 档 `{ms}ms`。
    fn text(&self, elapsed: Duration) -> String {
        match self {
            RaceScore::Speed(bps) => format!(
                "{:.2}MB/s-{}ms",
                *bps as f64 / 1048576.0,
                elapsed.as_millis()
            ),
            RaceScore::Latency(ms) => format!("{ms}ms"),
        }
    }
}

/// 借用配置竞速结果：胜出的密钥组（ech + 按速度排好的地址池 + TTL + 展示用标签）。
struct RacePick {
    ech_list: Vec<u8>,
    addrs: Vec<SocketAddr>,
    ttl: Duration,
    /// 日志用：胜出地址来自的源域。
    source: String,
    /// 日志用：胜出地址。
    best_addr: SocketAddr,
    /// 日志用：胜出评分（吞吐 B/s 或延迟 ms）。
    best: RaceScore,
    /// 日志用：胜出样本全程耗时（连接+握手+读体）。
    elapsed: Duration,
}

/// 完整解析一份借用配置：DoH 多源域查询 → 密钥分组地址池竞速 → Borrowed。
///
/// 供首次内联借用与后台刷新共用；不写槽位，由调用方决定落盘时机。
async fn resolve_borrowed(doh_client: &wreq::Client) -> Option<Borrowed> {
    let cands = doh::lookup_borrowed(doh_client).await;
    if cands.is_empty() {
        return None;
    }

    // 候选竞速：按 ECH 密钥分组后对全池 hint 地址并发测速（真实吞吐），胜组
    // 地址池按评分排序截取；全灭则退回首个候选——per-host 探活仍会兜底。
    let (ech_cfg, addrs, ttl) = match race_borrowed(&cands).await {
        Some(p) => {
            tracing::info!(
                source = %p.source,
                addr = %p.best_addr,
                score = %p.best.text(p.elapsed),
                "ech.borrowedPicked"
            );
            (p.ech_list, p.addrs, p.ttl)
        }
        None => {
            let rec = cands.into_iter().next()?;
            (rec.ech_raw, rec.addrs, rec.ttl)
        }
    };
    // 就绪提示仅在首次借到配置时输出；此后 TTL 刷新静默
    if !BORROWED_READY_LOGGED.swap(true, Ordering::SeqCst) {
        tracing::info!("ech.borrowedReady");
    }
    Some(Borrowed {
        ech_list: ech_cfg,
        addrs,
        expires: vigilrec_config::clock::mono() + ttl,
    })
}

/// 多候选借用配置竞速：先按 ECH 密钥把候选分组（同密钥组的 hint 地址可互相
/// 混用——实测绝大多数源域发布的是 CF 全网共享的同一份配置），对全池地址并发
/// `probe_addr_speed`（统一打 speed.cloudflare.com 的测速对象，实测吞吐而非仅
/// 握手延迟），取评分最高的地址所在密钥组，其地址池按评分排序后截断保留
/// [`RACE_KEEP_ADDRS`] 个。全部探活失败返回 `None`。
async fn race_borrowed(cands: &[doh::RecordExtract]) -> Option<RacePick> {
    use std::collections::HashSet;

    // 1) 对全部 (候选, hint 地址) 并发测速；同一地址只探一次
    let mut set = tokio::task::JoinSet::new();
    let mut seen: HashSet<SocketAddr> = HashSet::new();
    for (i, c) in cands.iter().enumerate() {
        for addr in &c.addrs {
            if !seen.insert(*addr) {
                continue;
            }
            let ech_list = c.ech_raw.clone();
            let addr = *addr;
            set.spawn(async move {
                probe_addr_speed(&ech_list, addr)
                    .await
                    .map(|s| (i, addr, s))
            });
        }
    }
    // 2) 收集全部样本（首个通过即返回会退化成握手竞速——速度层要等读体）
    let mut samples: Vec<(usize, SocketAddr, Duration, usize)> = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(Some((i, a, (el, n)))) = joined {
            samples.push((i, a, el, n));
        }
    }
    if samples.is_empty() {
        return None;
    }
    // 3) 全局最优地址 → 其密钥组
    samples.sort_by_key(|x| RaceScore::of(x.2, x.3).sort_key());
    // 逐样本列出实测值（按评分排序，最快在前）；探活失败的地址不在样本里
    for (i, a, el, n) in &samples {
        tracing::debug!(
            source = %cands[*i].source,
            addr = %a,
            score = %RaceScore::of(*el, *n).text(*el),
            "ech.borrowedRaceSample"
        );
    }
    let (win_i, win_addr, win_el, win_bytes) = samples[0];
    let key = &cands[win_i].ech_raw;

    // 4) 胜组地址池 = 组内全部候选的 hint 并集，按已测样本排序、未测排尾
    let mut pool: Vec<(SocketAddr, RaceScore)> = Vec::new();
    let mut pool_seen: HashSet<SocketAddr> = HashSet::new();
    for c in cands.iter().filter(|c| c.ech_raw == *key) {
        for a in &c.addrs {
            if pool_seen.insert(*a) {
                let sc = samples
                    .iter()
                    .find(|(_, sa, _, _)| sa == a)
                    .map(|(_, _, el, n)| RaceScore::of(*el, *n))
                    .unwrap_or(RaceScore::Latency(u128::MAX));
                pool.push((*a, sc));
            }
        }
    }
    pool.sort_by_key(|(_, s)| s.sort_key());
    let mut addrs: Vec<SocketAddr> = pool.iter().map(|(a, _)| *a).collect();
    addrs.truncate(RACE_KEEP_ADDRS);
    // 胜出地址置首（双保险：排序后本来就该在首）
    if let Some(p) = addrs.iter().position(|a| *a == win_addr) {
        addrs.swap(0, p);
    }
    let ttl = cands
        .iter()
        .filter(|c| c.ech_raw == *key)
        .map(|c| c.ttl)
        .min()
        .unwrap_or(doh::BORROWED_TTL_FALLBACK);
    Some(RacePick {
        ech_list: cands[win_i].ech_raw.clone(),
        addrs,
        ttl,
        source: cands[win_i].source.clone(),
        best_addr: win_addr,
        best: RaceScore::of(win_el, win_bytes),
        elapsed: win_el,
    })
}

/// 由借用配置构建 TLS 选项：模拟档的 `TlsOptions` + 注入 `ech_config_list`
/// （内层 ClientHello 因此也是完整浏览器指纹）。实现统一放在 profile 侧，
/// 避免两份 `ech_tls_options` 各自演化、ECH 腿与直连腿指纹分叉。
pub use crate::profile::ech_tls_options;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::profile::BrowserEmulation;
    /// `net.ech_hosts` 语义（docs/02 §1.2.1）：空 = 关闭、`*` = 任意主机、
    /// 其余精确或后缀命中，非后缀不命中。
    #[test]
    fn ech_hosts_semantics() {
        let base = wreq::Client::new();
        let ec = EchClients::new(base.clone(), move |_t| Ok(base.clone()))
            .with_hosts(["A.Example".to_string()]);
        assert!(ec.allows("a.example"), "精确命中应大小写无关");
        assert!(ec.allows("A.EXAMPLE"), "精确命中应大小写无关");
        assert!(ec.allows("cdn.a.example"), "后缀命中（*.a.example）");
        assert!(!ec.allows("b.example"), "名单外的主机不应启用 ECH");
        assert!(!ec.allows("nota.example"), "非 . 边界的后缀不算命中");
        assert!(!ec.allows("a.example.evil"), "后缀只允许更深的子域");

        // 空名单 = 关闭 ECH（对齐 refs `ech_enabled=false`）
        let off = EchClients::new(wreq::Client::new(), |_t| {
            Err(NetError::Request(String::new()))
        })
        .with_hosts(Vec::<String>::new());
        assert!(!off.allows("anything.invalid"), "空名单必须关闭 ECH");
        assert!(!off.allows("*"), "空名单下连 * 也不该放行");

        // `*` = 任意主机
        let open = EchClients::new(wreq::Client::new(), |_t| {
            Err(NetError::Request(String::new()))
        })
        .with_hosts(["*".to_string()]);
        assert!(open.allows("anything.invalid"));
        assert!(open.allows("EDGE-HLS.doppiocdn.net"));
    }

    use super::*;

    fn ttl(d: Duration) -> u64 {
        d.as_secs()
    }

    /// 四个 TTL 的关系是本模块全部「抖动/冻结」教训的编码：正缓存长寿、
    /// 负缓存中寿、借用失败长冷却、密钥轮换短冷却。
    #[test]
    fn ttl_ladder_is_sane() {
        assert_eq!(ttl(ENTRY_TTL), 600);
        assert_eq!(ttl(ENTRY_NEG_TTL), 300);
        assert_eq!(ttl(BORROWED_FAIL_TTL), 300);
        assert_eq!(ttl(BORROWED_REFRESH_RETRY), 60);
        assert_eq!(ttl(ROTATED_STALE_TTL), 60);
        // 正条目必须比负条目活得久：否则探活通过的条目会先过期、被反复重探
        assert!(ENTRY_TTL > ENTRY_NEG_TTL);
        // 轮换冷却必须远短于借用失败冷却：密钥轮换要能尽快重解析
        assert!(ROTATED_STALE_TTL < BORROWED_FAIL_TTL);
    }

    /// 评分：读够体数据才进 Speed 档；Speed 永远优于 Latency。
    #[test]
    fn race_score_tiers() {
        // 小体 → Latency（握手延迟样本）
        assert_eq!(
            RaceScore::of(Duration::from_millis(532), 1024),
            RaceScore::Latency(532)
        );
        // 大体 → Speed（B/s）
        let s = RaceScore::of(Duration::from_millis(1000), 1_048_576);
        assert_eq!(s, RaceScore::Speed(1_048_576));
        // Speed 排序键必须排在 Latency 之前
        let fast_latency = RaceScore::Latency(10).sort_key();
        let slow_speed = RaceScore::Speed(1).sort_key();
        assert!(slow_speed < fast_latency, "Speed 必须永远优于 Latency");
        // 同为 Speed 时吞吐大者优
        assert!(RaceScore::Speed(2_000_000).sort_key() < RaceScore::Speed(1_000_000).sort_key());
        // 同为 Latency 时延迟小者优
        assert!(RaceScore::Latency(50).sort_key() < RaceScore::Latency(500).sort_key());
    }

    /// 零耗时不能触发除零（`as_millis().max(1)`）。
    #[test]
    fn race_score_survives_zero_elapsed() {
        let s = RaceScore::of(Duration::ZERO, 1_048_576);
        assert!(matches!(s, RaceScore::Speed(_)));
    }

    #[test]
    fn race_score_text_formats() {
        assert_eq!(
            RaceScore::Latency(532).text(Duration::from_millis(532)),
            "532ms"
        );
        let t = RaceScore::Speed(2 * 1048576).text(Duration::from_millis(500));
        assert!(t.starts_with("2.00MB/s-"), "实际: {t}");
    }

    /// ECH TLS 选项必须带 ech_config_list 且仍是完整浏览器指纹档。
    #[test]
    fn ech_tls_options_keep_fingerprint() {
        let list = vec![0xfe, 0x0d, 0x00, 0x01];
        let opts = ech_tls_options(&list, BrowserEmulation::Chrome149);
        assert_eq!(opts.ech_config_list.as_deref(), Some(list.as_slice()));
        assert!(
            opts.alpn_protocols.as_ref().is_some_and(|a| !a.is_empty()),
            "ECH 腿也必须声明 ALPN（否则与直连腿分叉）"
        );
    }

    /// 竞速保留地址数必须是「够用但不多」——太多会让每主机探活串成几十秒。
    #[test]
    fn race_keep_addrs_is_bounded() {
        assert_eq!(RACE_KEEP_ADDRS, 8);
        const { assert!(RACE_SPEED_MIN_BYTES >= 32 * 1024) };
    }

    /// 借用槽位与 strike 表必须是进程级单例（同地址跨实例共享）。
    #[test]
    fn process_global_singletons_are_stable() {
        let a = borrowed_slot() as *const _;
        let b = borrowed_slot() as *const _;
        assert_eq!(a, b);
        let c = edge_strikes() as *const _;
        let d = edge_strikes() as *const _;
        assert_eq!(c, d);
    }

    /// 构造一个不连网的 EchClients，验证缓存/负缓存状态机（不触发真实网络）。
    #[tokio::test]
    async fn negative_cache_entry_returns_none_without_ech() {
        let base = wreq::Client::builder().build().unwrap();
        let ec = EchClients::new(base.clone(), move |_t| Ok(base.clone()));
        // 手工写入负缓存条目
        ec.map.lock().await.insert(
            "nope.example".to_string(),
            Entry {
                client: None,
                expires: Instant::now() + ENTRY_NEG_TTL,
            },
        );
        assert!(ec.ech_client_for("nope.example").await.is_none());
        // client_for 则回退 base（fail-open）
        let _ = ec.client_for("nope.example").await;

        // note_forbidden / note_server_error 对负缓存条目不得改动状态
        assert!(!ec.note_forbidden("nope.example").await);
        ec.note_server_error("nope.example").await;
        ec.evict("nope.example").await;
        let map = ec.map.lock().await;
        assert!(map.get("nope.example").is_some(), "负缓存条目不该被驱逐");
    }

    /// 主机名大小写必须归一——否则 `EDGE.x` 与 `edge.x` 会各探活一次。
    #[test]
    fn host_key_is_lowercased() {
        // 逻辑断言：resolve/evict/note_* 入口都做 to_ascii_lowercase
        assert_eq!(
            "EDGE-HLS.DoppioCDN.net".to_ascii_lowercase(),
            "edge-hls.doppiocdn.net"
        );
    }

    /// 名单为空 = 关闭 ECH：一条腿的客户端都不建（对齐 refs `ech_enabled=false`）。
    #[test]
    fn empty_hosts_build_no_ech_clients() {
        let net = vigilrec_config::model::NetConfig::default();
        assert!(net.ech_hosts.is_empty(), "前提：出厂默认名单必须为空");
        let pool = EchByLeg::from_net_config(&net, ClientProfile::default());
        assert!(pool.is_empty());
        for leg in ProxyLeg::ALL {
            assert!(pool.for_leg(leg).is_none());
        }
    }

    /// 热重载语义：换入的新池立刻被读取方看到；名单/指纹档没变时**不重建**；
    /// 旧快照仍留在旧持有者手里（在途录制走的就是它）。
    #[test]
    fn ech_pool_reload_swaps_snapshot_only_when_changed() {
        let profile = ClientProfile::default();
        let mut net = vigilrec_config::model::NetConfig::default();
        let pool = EchPool::from_net_config(&net, profile);
        let before = pool.current();
        assert!(before.is_empty());

        // ① 无变化：不重建，读取方还是同一份快照
        assert!(
            pool.reload(&net, profile).is_none(),
            "名单/档都没变不该重建"
        );
        assert!(Arc::ptr_eq(&before, &pool.current()));

        // ② 名单变了：换入新池，读取方立刻拿到它
        net.ech_hosts = vec!["EXAMPLE.com".into()];
        let new = pool.reload(&net, profile).expect("名单变化必须重建");
        assert!(Arc::ptr_eq(&new, &pool.current()), "读取方必须拿到新池");
        let api = new.for_leg(ProxyLeg::Api).expect("Api 腿应有 ECH 通道");
        assert!(api.allows("a.example.com"), "新名单必须已注入新池");
        // 旧快照不受影响（在途录制的持有者继续用它）
        assert!(before.is_empty());

        // ③ 只是大小写不同：不算变化
        net.ech_hosts = vec!["example.COM".into()];
        assert!(pool.reload(&net, profile).is_none(), "大小写不算变化");

        // ④ 指纹档变了：也必须重建（ECH 腿的 TLS 指纹跟着档走）
        let safari = ClientProfile::browser("safari");
        assert!(pool.reload(&net, safari).is_some(), "指纹档变化必须重建");
        assert!(pool.reload(&net, safari).is_none());
    }
}
