//! 限流（L2 §5.3）：每 host 令牌桶 + 平台分组令牌桶 + 全局并发信号量。
//!
//! 三道闸串联，任何一道先到就等：
//! 1. **全局并发**（`net.limits.global_concurrency`）：同时在飞的请求上限，
//!    保护本机 fd/内存，也避免对上游形成突发。
//! 2. **每 host 令牌桶**（`net.limits.per_host_rps`）：同一 CDN 主机/API 域的
//!    每秒请求上限——反爬最敏感的就是「同 host 高频」。
//! 3. **平台分组令牌桶**（`per_platform_rps`，可选）：同一平台下多个 host
//!    （如 stripchat 的 5 个 CDN TLD + API 域）合计的上限，防止竞速本身把
//!    总速率打爆。可按平台名单独覆盖；未列出的平台回落到全局 RPS。
//!
//! 探测与录制**共用**同一个 limiter 实例——预算是一份，不是两份；否则探测
//! 高峰会叠加到录制之上，正好是最容易被判异常的时段。

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

/// 限流参数。`0` 表示「该维度不限」。
#[derive(Debug, Clone)]
pub struct LimitConfig {
    /// 每 host 每秒请求上限。`0` = 不限。
    pub per_host_rps: f64,
    /// 全局平台分组 RPS：平台未列入 `per_platform_rps_by_platform` 时的回落值。
    /// `0` = 不限。
    pub per_platform_rps: f64,
    /// 按平台名指定的合计 RPS 覆盖表；键 = 平台名，值 = 该平台每秒请求上限。
    pub per_platform_rps_by_platform: BTreeMap<String, f64>,
    /// 全局并发上限。至少按 1 处理（0 会让所有请求永久阻塞）。
    pub global_concurrency: usize,
}

impl Default for LimitConfig {
    fn default() -> Self {
        // 与 config.yml 默认值一致：per_host_rps=8 / global_concurrency=64。
        // per_platform_rps 默认不限——平台差异太大，统一值只会误伤或放空。
        Self {
            per_host_rps: 8.0,
            per_platform_rps: 0.0,
            per_platform_rps_by_platform: BTreeMap::new(),
            global_concurrency: 64,
        }
    }
}

impl LimitConfig {
    /// 由 L0 配置构造（`net.limits`）。平台级 RPS 读 `per_platform_rps`，
    /// 按平台的差异化覆盖仍走 [`Self::from_net_with_platform_rps`]。
    pub fn from_net(limits: &vigilrec_config::model::LimitsConfig) -> Self {
        let mut cfg = Self::from_net_with_platform_rps(limits, &BTreeMap::new());
        cfg.per_platform_rps = limits.per_platform_rps.max(0) as f64;
        cfg
    }

    /// 由 L0 配置 + 平台 RPS 表构造。
    ///
    /// 表中列出的平台用其专属 RPS；未列出的平台回落到全局 `per_platform_rps`。
    /// 负值按 `0`（不限）钳制。
    pub fn from_net_with_platform_rps(
        limits: &vigilrec_config::model::LimitsConfig,
        platform_rps: &BTreeMap<String, f64>,
    ) -> Self {
        Self {
            per_host_rps: limits.per_host_rps.max(0) as f64,
            per_platform_rps: Self::default().per_platform_rps,
            per_platform_rps_by_platform: platform_rps
                .iter()
                .map(|(platform, rps)| (platform.clone(), rps.max(0.0)))
                .collect(),
            global_concurrency: (limits.global_concurrency.max(0) as usize).max(1),
        }
    }

    /// 平台实际生效的 RPS：优先平台覆盖，未声明则回落全局。
    pub fn platform_rps(&self, platform: &str) -> f64 {
        self.per_platform_rps_by_platform
            .get(platform.trim())
            .copied()
            .unwrap_or(self.per_platform_rps)
    }
}

/// 令牌桶。
///
/// 容量固定为 `max(1, rate)`（1 秒的量），这样短突发最多超前 1 秒预算——再多
/// 就失去限流意义了。`rate == 0` 时不建桶（调用方不取）。
struct Bucket {
    rate: f64,
    capacity: f64,
    state: Mutex<BucketState>,
}

struct BucketState {
    tokens: f64,
    last: Instant,
}

impl Bucket {
    fn new(rate: f64) -> Self {
        let capacity = rate.max(1.0);
        Self {
            rate,
            capacity,
            state: Mutex::new(BucketState {
                tokens: capacity,
                last: vigilrec_config::clock::mono(),
            }),
        }
    }

    /// 取一个令牌，不足则睡到够为止。
    async fn acquire(&self) {
        loop {
            let wait = {
                let mut st = self.state.lock().await;
                let now = vigilrec_config::clock::mono();
                let elapsed = now.saturating_duration_since(st.last).as_secs_f64();
                st.last = now;
                st.tokens = (st.tokens + elapsed * self.rate).min(self.capacity);
                if st.tokens >= 1.0 {
                    st.tokens -= 1.0;
                    return;
                }
                // 差额按当前速率折算成等待时长；锁在 await 前释放。
                Duration::from_secs_f64((1.0 - st.tokens) / self.rate)
            };
            tokio::time::sleep(wait).await;
        }
    }
}

/// 一次请求占用的配额。drop 时自动归还全局并发槽（令牌桶的令牌是消耗式的，
/// 无需归还）。
pub struct Permit {
    /// 持有到请求结束，drop 归还并发槽。
    _global: OwnedSemaphorePermit,
}

impl std::fmt::Debug for Permit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Permit").finish_non_exhaustive()
    }
}

/// 限流器（进程内单例，探测与录制共用）。
pub struct HostLimiter {
    /// 当前限流参数。用 `RwLock` 而非裸字段是为了支持热加载：
    /// `net.limits.*` 改完必须立刻生效，重启一次进程才能调并发上限
    /// 对「24h 不间断录制」是硬伤。
    cfg: std::sync::RwLock<LimitConfig>,
    global: std::sync::RwLock<Arc<Semaphore>>,
    hosts: Mutex<HashMap<String, Arc<Bucket>>>,
    platforms: Mutex<HashMap<String, Arc<Bucket>>>,
}

impl HostLimiter {
    /// 构造限流器。
    pub fn new(cfg: LimitConfig) -> Arc<Self> {
        let permits = cfg.global_concurrency.max(1);
        Arc::new(Self {
            cfg: std::sync::RwLock::new(cfg),
            global: std::sync::RwLock::new(Arc::new(Semaphore::new(permits))),
            hosts: Mutex::new(HashMap::new()),
            platforms: Mutex::new(HashMap::new()),
        })
    }

    /// 热加载限流参数。
    ///
    /// 三件事：换 `cfg`、按新并发上限重建全局信号量、清空 host/platform
    /// 桶（桶的速率是在构造时定死的，不清就得重建整个 map）。
    ///
    /// **重建信号量期间在飞的请求不受影响**：它们持有的是旧 `Arc<Semaphore>`
    /// 的 permit，归还时还给旧实例。代价是过渡窗口内新旧两个信号量各有
    /// 一部分许可，实际并发可能短暂略高于新上限——比「改配置卡住所有请求」
    /// 好得多，且窗口只有一次请求的时长。
    pub fn reload(&self, cfg: LimitConfig) {
        let permits = cfg.global_concurrency.max(1);
        if let Ok(mut g) = self.global.write() {
            *g = Arc::new(Semaphore::new(permits));
        }
        if let Ok(mut c) = self.cfg.write() {
            *c = cfg;
        }
        // 桶的 rps 是构造参数，只能整体丢弃重建。
        if let Ok(mut h) = self.hosts.try_lock() {
            h.clear();
        }
        if let Ok(mut p) = self.platforms.try_lock() {
            p.clear();
        }
    }

    /// 由 L0 配置构造。
    pub fn from_config(cfg: &vigilrec_config::Config) -> Arc<Self> {
        Self::new(LimitConfig::from_net(&cfg.net.limits))
    }

    /// 当前配置。
    pub fn config(&self) -> LimitConfig {
        self.cfg
            .read()
            .map(|c| c.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// 读一份快照做判断（读锁失败时用中毒前的值：限流参数读错不该让请求失败）。
    fn snapshot(&self) -> LimitConfig {
        self.cfg
            .read()
            .map(|c| c.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// 申请一个请求配额：全局并发 → 平台分组 → 每 host。
    ///
    /// 顺序是刻意的：先占最稀缺的全局槽（避免排队到一半才发现没槽），再按
    /// 分组/主机速率节流。全程不持有锁跨 await。
    pub async fn acquire(&self, host: &str) -> Result<Permit, crate::NetError> {
        self.acquire_scoped(None, host).await
    }

    /// 带平台分组的配额申请。
    pub async fn acquire_scoped(
        &self,
        platform: Option<&str>,
        host: &str,
    ) -> Result<Permit, crate::NetError> {
        let global = self
            .global_sem()
            .acquire_owned()
            .await
            .map_err(|e| crate::NetError::RateLimited(format!("并发信号量已关闭: {e}")))?;

        let cfg = self.snapshot();
        if let Some(p) = platform.map(str::trim).filter(|s| !s.is_empty()) {
            let rps = cfg.platform_rps(p);
            if rps > 0.0 {
                let bucket = self.platform_bucket(p, rps).await;
                bucket.acquire().await;
            }
        }
        if cfg.per_host_rps > 0.0 {
            let bucket = self.host_bucket(host).await;
            bucket.acquire().await;
        }
        Ok(Permit { _global: global })
    }

    /// 全局信号量（读锁失败时退回中毒前的实例）。
    fn global_sem(&self) -> Arc<Semaphore> {
        self.global
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    async fn host_bucket(&self, host: &str) -> Arc<Bucket> {
        let rps = self.snapshot().per_host_rps;
        let mut map = self.hosts.lock().await;
        map.entry(host.to_string())
            .or_insert_with(|| Arc::new(Bucket::new(rps)))
            .clone()
    }

    async fn platform_bucket(&self, platform: &str, rps: f64) -> Arc<Bucket> {
        let mut map = self.platforms.lock().await;
        map.entry(platform.to_string())
            .or_insert_with(|| Arc::new(Bucket::new(rps)))
            .clone()
    }

    /// 当前在飞请求数（观测用）。
    pub fn in_flight(&self) -> usize {
        let total = self.snapshot().global_concurrency.max(1);
        total - self.global_sem().available_permits()
    }

    /// 已登记的主机数（观测用；桶永不回收——主机集合本身有界）。
    pub async fn tracked_hosts(&self) -> usize {
        self.hosts.lock().await.len()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn limiter(per_host_rps: f64, global: usize) -> Arc<HostLimiter> {
        HostLimiter::new(LimitConfig {
            per_host_rps,
            per_platform_rps: 0.0,
            per_platform_rps_by_platform: BTreeMap::new(),
            global_concurrency: global,
        })
    }

    #[tokio::test]
    async fn unlimited_passes_immediately() {
        let l = limiter(0.0, 8);
        let t0 = Instant::now();
        for _ in 0..50 {
            let _p = l.acquire("a.b.c").await.unwrap();
        }
        assert!(t0.elapsed() < Duration::from_millis(200));
    }

    /// 每 host 速率必须真实生效：容量 = rate，超出部分按 1/rate 排队。
    #[tokio::test]
    async fn per_host_rate_is_enforced() {
        let l = limiter(10.0, 64);
        let t0 = Instant::now();
        // 桶初始满（10 个令牌）→ 前 10 个零等待，第 15 个约等 0.5s
        for _ in 0..15 {
            let _p = l.acquire("h").await.unwrap();
        }
        let el = t0.elapsed();
        assert!(
            el >= Duration::from_millis(300),
            "15 次 @10rps 应排队, 实测 {el:?}"
        );
        assert!(el < Duration::from_millis(1500), "排队过久: {el:?}");
    }

    /// 不同 host 的桶互相独立——否则并发竞速会被单桶串行化。
    #[tokio::test]
    async fn buckets_are_per_host() {
        let l = limiter(1.0, 64);
        let t0 = Instant::now();
        for h in ["a", "b", "c", "d", "e", "f"] {
            let _p = l.acquire(h).await.unwrap();
        }
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "各 host 首令牌应零等待"
        );
        assert_eq!(l.tracked_hosts().await, 6);
    }

    /// 全局并发是硬上限：信号量不释放时第 N+1 个必须阻塞。
    #[tokio::test]
    async fn global_concurrency_blocks() {
        let l = limiter(0.0, 2);
        let p1 = l.acquire("h").await.unwrap();
        let p2 = l.acquire("h").await.unwrap();
        assert_eq!(l.in_flight(), 2);
        let blocked = tokio::time::timeout(Duration::from_millis(100), l.acquire("h")).await;
        assert!(blocked.is_err(), "第 3 个应被并发闸挡住");
        drop(p1);
        let p3 = tokio::time::timeout(Duration::from_millis(200), l.acquire("h")).await;
        assert!(p3.is_ok(), "释放后应可继续");
        drop(p2);
        drop(p3.unwrap());
    }

    /// 平台分组桶跨 host 生效（同一平台多个 TLD 合计受限）。
    #[tokio::test]
    async fn platform_bucket_spans_hosts() {
        let l = HostLimiter::new(LimitConfig {
            per_host_rps: 0.0,
            per_platform_rps: 10.0,
            per_platform_rps_by_platform: BTreeMap::new(),
            global_concurrency: 64,
        });
        let t0 = Instant::now();
        for i in 0..15 {
            let host = format!("edge{i}.cdn");
            let _p = l.acquire_scoped(Some("stripchat"), &host).await.unwrap();
        }
        assert!(
            t0.elapsed() >= Duration::from_millis(300),
            "平台分组应跨 host 节流"
        );
    }

    #[test]
    fn config_from_net_clamps_zero_concurrency() {
        let limits = vigilrec_config::model::LimitsConfig {
            per_host_rps: 8,
            per_platform_rps: 0,
            global_concurrency: 0,
        };
        let cfg = LimitConfig::from_net(&limits);
        assert_eq!(cfg.global_concurrency, 1, "0 并发必须钳到 1，否则永久阻塞");
        assert_eq!(cfg.per_host_rps, 8.0);
    }

    /// L2-11：`net.limits.per_platform_rps` 必须被 `from_net` 读到（否则
    /// 配置里的平台级闸永远是默认值 0=关，按平台分组形同虚设）。
    #[test]
    fn config_global_platform_rps_is_read_by_from_net() {
        let limits = vigilrec_config::model::LimitsConfig {
            per_host_rps: 8,
            per_platform_rps: 3,
            global_concurrency: 64,
        };
        let cfg = LimitConfig::from_net(&limits);
        assert_eq!(cfg.per_platform_rps, 3.0);
        assert_eq!(cfg.platform_rps("undeclared"), 3.0);
    }

    /// 平台覆盖生效：from_net_with_platform_rps 按平台读入专属 RPS。
    #[test]
    fn platform_rps_override_is_read_from_config() {
        let limits = vigilrec_config::model::LimitsConfig {
            per_host_rps: 8,
            per_platform_rps: 0,
            global_concurrency: 32,
        };
        let mut map = BTreeMap::new();
        map.insert("stripchat".to_string(), 5.0);
        map.insert("bad".to_string(), -1.0);
        let cfg = LimitConfig::from_net_with_platform_rps(&limits, &map);
        assert_eq!(cfg.platform_rps("stripchat"), 5.0, "平台覆盖应生效");
        assert_eq!(cfg.platform_rps("bad"), 0.0, "负值应钳到 0（不限）");
        assert_eq!(cfg.platform_rps("unknown"), 0.0, "未声明平台应回落全局默认");
        assert_eq!(cfg.per_host_rps, 8.0);
        assert_eq!(cfg.global_concurrency, 32);
    }

    /// 未声明平台回落全局 RPS，而非被硬编码的 0。
    #[test]
    fn undeclared_platform_falls_back_to_global_rps() {
        let cfg = LimitConfig {
            per_host_rps: 4.0,
            per_platform_rps: 2.0,
            per_platform_rps_by_platform: BTreeMap::new(),
            global_concurrency: 8,
        };
        assert_eq!(
            cfg.platform_rps("anything"),
            2.0,
            "未声明平台应回落全局 per_platform_rps"
        );
    }

    /// 真实限流器：覆盖平台按覆盖值节流，未声明平台回落全局（此处 0 = 不限）。
    #[tokio::test]
    async fn platform_override_enforced_only_for_declared_platform() {
        let mut map = BTreeMap::new();
        map.insert("slow".to_string(), 10.0);
        let cfg = LimitConfig::from_net_with_platform_rps(
            &vigilrec_config::model::LimitsConfig {
                per_host_rps: 0,
                per_platform_rps: 0,
                global_concurrency: 64,
            },
            &map,
        );
        let l = HostLimiter::new(cfg);
        let t0 = Instant::now();
        for i in 0..15 {
            let host = format!("e{i}.cdn");
            let _p = l.acquire_scoped(Some("slow"), &host).await.unwrap();
        }
        assert!(
            t0.elapsed() >= Duration::from_millis(300),
            "覆盖平台应按 10rps 节流, 实测 {:?}",
            t0.elapsed()
        );
        let t1 = Instant::now();
        for i in 0..15 {
            let host = format!("f{i}.cdn");
            let _p = l.acquire_scoped(Some("other"), &host).await.unwrap();
        }
        assert!(
            t1.elapsed() < Duration::from_millis(200),
            "未声明平台回落全局 0（不限）, 实测 {:?}",
            t1.elapsed()
        );
    }
}
