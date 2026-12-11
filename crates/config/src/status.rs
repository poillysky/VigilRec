//! 状态/就绪探针（对齐 `docs/2-分层设计/17-横切基础设施.md` §13.2）。
//!
//! 两个端点语义必须分清，混用会直接造成线上事故：
//!
//! - **`/healthz`（liveness）**：进程还活着吗？只看「主循环没卡死、事件总线还在
//!   转」这类**自证**信号。它绝不能依赖磁盘/网络/redb —— 依赖挂了应该报
//!   `readyz` 失败，而不是让编排层把进程重启一遍（重启救不了满盘）。
//! - **`/readyz`（readiness）**：现在能接活吗？要求 redb 可写、磁盘水位 `Ok`、
//!   配置已加载。`Warn` 也判不就绪：还能录但马上要满，新任务该被调度器挡在
//!   外面（`WaterLevel::can_start` 已是这个口径）。
//!
//! 探针延迟口径（§13.2）：**`< 500ms` 判可达**。这个数不是随便定的——
//! 探测请求走 `plain + ECH` 双腿，任一腿在 500ms 内回包就算平台可达；
//! 超过 500ms 的响应对「要不要开录」这个决策已经没有价值（等它回来，
//! 直播可能已经开播 30 秒了）。整体超时 `PROBE_TIMEOUT = 8s` 是兜底上限。

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// 平台可达性判定阈值：`< 500ms` 判可达。
pub const REACHABLE_MS: u64 = 500;

/// 探测总超时（兜底上限）。
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// 就绪检查里「redb 写入探测」的超时。
///
/// 不能给太长：`/readyz` 会被负载均衡器每秒打一次，卡住的 redb 会让探针
/// 自己也堆积成雪崩。500ms 足够一次内存/页缓存写入，超过就是真出问题。
pub const DB_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// 可达性判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reachability {
    /// 在 [`REACHABLE_MS`] 内回包。
    Reachable,
    /// 回包了但超过阈值（能用但慢）。
    Slow,
    /// 超时/拒绝/不可达。
    Unreachable,
}

impl Reachability {
    pub fn as_str(self) -> &'static str {
        match self {
            Reachability::Reachable => "reachable",
            Reachability::Slow => "slow",
            Reachability::Unreachable => "unreachable",
        }
    }

    /// 是否可开录。`Slow` 也算可开——慢总比不开好，由录制层自己用
    /// stall watchdog 兜住卡死的情况。
    pub fn can_start(self) -> bool {
        matches!(self, Reachability::Reachable | Reachability::Slow)
    }

    /// 由耗时判定。
    pub fn from_latency(elapsed: Duration) -> Self {
        if elapsed <= Duration::from_millis(REACHABLE_MS) {
            Reachability::Reachable
        } else if elapsed < PROBE_TIMEOUT {
            Reachability::Slow
        } else {
            Reachability::Unreachable
        }
    }
}

/// 单个探针的结论。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeOutcome {
    /// 探针名（`"db"` / `"disk"` / `"config"` / `"bus"`）。
    pub name: String,
    /// 是否通过。
    pub ok: bool,
    /// 耗时毫秒。
    pub latency_ms: u64,
    /// 失败原因（通过时为 `None`）。
    pub detail: Option<String>,
}

impl ProbeOutcome {
    pub fn pass(name: impl Into<String>, latency_ms: u64) -> Self {
        Self {
            name: name.into(),
            ok: true,
            latency_ms,
            detail: None,
        }
    }

    pub fn fail(name: impl Into<String>, latency_ms: u64, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok: false,
            latency_ms,
            detail: Some(detail.into()),
        }
    }

    /// 是否慢（通过但超过阈值）。
    pub fn is_slow(&self) -> bool {
        self.ok && self.latency_ms > REACHABLE_MS
    }
}

/// 整体健康状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthReport {
    /// `true` 表示全部探针通过。
    pub ready: bool,
    /// 各探针结论（顺序即执行顺序，便于日志对照）。
    pub probes: Vec<ProbeOutcome>,
    /// 总耗时毫秒。
    pub total_ms: u64,
    /// 进程已运行秒数（由调用方注入，探针模块不持时钟）。
    pub uptime_secs: u64,
}

impl HealthReport {
    /// 首个失败探针的原因（日志/响应体里直接给人看）。
    pub fn first_failure(&self) -> Option<&ProbeOutcome> {
        self.probes.iter().find(|p| !p.ok)
    }

    /// 是否全部通过。
    pub fn all_ok(&self) -> bool {
        self.probes.iter().all(|p| p.ok)
    }

    /// 汇总一行文本（`/readyz` 失败时回给运维）。
    pub fn summary(&self) -> String {
        match self.first_failure() {
            None => format!(
                "ready（{} 项探针全部通过，{}ms）",
                self.probes.len(),
                self.total_ms
            ),
            Some(p) => format!(
                "not ready：{} 失败（{}）",
                p.name,
                p.detail.as_deref().unwrap_or("无详情")
            ),
        }
    }
}

/// 一个探针：同步闭包，返回 `Ok(())` 或失败原因。
///
/// **刻意用同步闭包**：就绪检查的每一项（写 redb、statvfs、读配置快照）
/// 本身都是阻塞操作，塞进 async 只会在 `.await` 点前后各加一次调度开销，
/// 还容易被误以为是可并行的。真要并行由调用方自己起线程。
pub type ProbeFn = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

/// 探针集合：按注册顺序执行，**全部执行**（不短路）。
///
/// 为什么不短路：`/readyz` 失败时运维最想知道的是「到底几项挂了」。
/// 短路只报第一项，第二次修完又冒出第二项，来来回回重启。
pub struct Readiness {
    probes: Vec<(String, ProbeFn)>,
    started: Instant,
}

impl Readiness {
    pub fn new() -> Self {
        Self {
            probes: Vec::new(),
            started: crate::clock::mono(),
        }
    }

    /// 注册一个探针。同名覆盖（热重载时重建探针不会越堆越多）。
    pub fn register<F>(&mut self, name: impl Into<String>, probe: F) -> &mut Self
    where
        F: Fn() -> Result<(), String> + Send + Sync + 'static,
    {
        let name = name.into();
        if let Some(slot) = self.probes.iter_mut().find(|(n, _)| *n == name) {
            slot.1 = Box::new(probe);
        } else {
            self.probes.push((name, Box::new(probe)));
        }
        self
    }

    pub fn names(&self) -> Vec<&str> {
        self.probes.iter().map(|(n, _)| n.as_str()).collect()
    }

    pub fn len(&self) -> usize {
        self.probes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.probes.is_empty()
    }

    /// 跑一遍全部探针。
    pub fn check(&self) -> HealthReport {
        let t0 = crate::clock::mono();
        let mut probes = Vec::with_capacity(self.probes.len());
        for (name, f) in &self.probes {
            let s = crate::clock::mono();
            let outcome = match f() {
                Ok(()) => ProbeOutcome::pass(name.clone(), s.elapsed().as_millis() as u64),
                Err(e) => ProbeOutcome::fail(name.clone(), s.elapsed().as_millis() as u64, e),
            };
            probes.push(outcome);
        }
        let total_ms = t0.elapsed().as_millis() as u64;
        let ready = probes.iter().all(|p| p.ok);
        HealthReport {
            ready,
            probes,
            total_ms,
            uptime_secs: self.started.elapsed().as_secs(),
        }
    }
}

impl Default for Readiness {
    fn default() -> Self {
        Self::new()
    }
}

/// 存活信号：进程自证「主循环还在转」。
///
/// 用**单调时钟**而不是墙钟：NTP 校正把墙钟往回拨 1 小时时，墙钟口径的
/// 「最后心跳」会变成未来时间，liveness 永远判活——正好在系统时间乱跳
/// 这种最需要重启的场景失效。
#[derive(Debug)]
pub struct Liveness {
    last_beat: parking_lot::Mutex<Instant>,
}

impl Liveness {
    pub fn new() -> Self {
        Self {
            last_beat: parking_lot::Mutex::new(crate::clock::mono()),
        }
    }

    /// 打一次心跳（主循环每轮调用）。
    pub fn beat(&self) {
        *self.last_beat.lock() = crate::clock::mono();
    }

    /// 距上次心跳多久。
    pub fn idle(&self) -> Duration {
        self.last_beat.lock().elapsed()
    }

    /// 是否还活着（`max_idle` 内有过心跳）。
    pub fn is_alive(&self, max_idle: Duration) -> bool {
        self.idle() <= max_idle
    }
}

impl Default for Liveness {
    fn default() -> Self {
        Self::new()
    }
}

/// 默认存活阈值：主循环每 30s 一轮，给 3 轮余量。
///
/// 太紧会在机器负载高时误杀（重启一个其实健康的进程，正在录的 20 路全断）；
/// 太松则进程真卡死也发现不了。90s 是「明显不正常但还没到用户投诉」的窗口。
pub const DEFAULT_MAX_IDLE_SECS: u64 = 90;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn latency_thresholds_match_doc() {
        assert_eq!(
            Reachability::from_latency(Duration::from_millis(100)),
            Reachability::Reachable
        );
        assert_eq!(
            Reachability::from_latency(Duration::from_millis(500)),
            Reachability::Reachable
        );
        // 501ms 就慢了一档。
        assert_eq!(
            Reachability::from_latency(Duration::from_millis(501)),
            Reachability::Slow
        );
        assert_eq!(
            Reachability::from_latency(Duration::from_secs(8)),
            Reachability::Unreachable
        );
    }

    #[test]
    fn slow_is_still_startable() {
        assert!(Reachability::Reachable.can_start());
        assert!(Reachability::Slow.can_start());
        assert!(!Reachability::Unreachable.can_start());
    }

    #[test]
    fn empty_readiness_is_ready() {
        let r = Readiness::new();
        let rep = r.check();
        assert!(rep.ready);
        assert!(rep.probes.is_empty());
        assert_eq!(rep.summary(), "ready（0 项探针全部通过，0ms）");
    }

    #[test]
    fn failing_probe_makes_report_not_ready() {
        let mut r = Readiness::new();
        r.register("db", || Ok(()));
        r.register("disk", || Err("剩余 2%（低于 stop_pct 5%）".to_string()));
        let rep = r.check();
        assert!(!rep.ready);
        assert_eq!(rep.probes.len(), 2);
        assert_eq!(rep.first_failure().unwrap().name, "disk");
        assert!(rep.summary().starts_with("not ready：disk 失败"));
    }

    #[test]
    fn all_probes_run_even_after_failure() {
        // 不短路：两个都挂时都要报出来。
        let hits = Arc::new(AtomicUsize::new(0));
        let mut r = Readiness::new();
        for name in ["a", "b", "c"] {
            let h = hits.clone();
            r.register(name, move || {
                h.fetch_add(1, Ordering::SeqCst);
                Err("boom".to_string())
            });
        }
        let rep = r.check();
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(rep.probes.iter().filter(|p| !p.ok).count(), 3);
    }

    #[test]
    fn registering_same_name_replaces_probe() {
        let mut r = Readiness::new();
        r.register("db", || Err("old".to_string()));
        r.register("db", || Ok(()));
        assert_eq!(r.len(), 1);
        assert!(r.check().ready);
    }

    #[test]
    fn names_preserve_registration_order() {
        let mut r = Readiness::new();
        r.register("config", || Ok(()));
        r.register("db", || Ok(()));
        r.register("disk", || Ok(()));
        assert_eq!(r.names(), vec!["config", "db", "disk"]);
    }

    #[test]
    fn slow_probe_is_flagged() {
        let mut r = Readiness::new();
        r.register("slow", || {
            std::thread::sleep(Duration::from_millis(520));
            Ok(())
        });
        let rep = r.check();
        assert!(rep.ready, "慢但通过仍算就绪");
        assert!(rep.probes[0].is_slow());
    }

    #[test]
    fn liveness_beats_and_expires() {
        let l = Liveness::new();
        assert!(l.is_alive(Duration::from_secs(1)));
        assert!(l.idle() < Duration::from_secs(1));
        l.beat();
        assert!(l.is_alive(Duration::from_millis(0)) || l.idle().as_millis() < 5);
        // 阈值 0 且已过一点时间 → 判死。
        std::thread::sleep(Duration::from_millis(5));
        assert!(!l.is_alive(Duration::from_millis(0)));
    }

    #[test]
    fn liveness_uses_monotonic_clock() {
        // 这里只能间接验证：idle() 不依赖墙钟（墙钟回拨时 Instant 不受影响）。
        let l = Liveness::new();
        let before = l.idle();
        l.beat();
        let after = l.idle();
        assert!(after <= before + Duration::from_millis(1));
    }

    #[test]
    fn outcome_constructors() {
        let p = ProbeOutcome::pass("db", 3);
        assert!(p.ok);
        assert!(p.detail.is_none());
        assert!(!p.is_slow());

        let f = ProbeOutcome::fail("disk", 9, "满了");
        assert!(!f.ok);
        assert_eq!(f.detail.as_deref(), Some("满了"));
        // 失败的探针不该被标成 slow（slow 只对通过的有意义）。
        assert!(!f.is_slow());
    }

    #[test]
    fn constants_match_doc() {
        assert_eq!(REACHABLE_MS, 500);
        assert_eq!(PROBE_TIMEOUT, Duration::from_secs(8));
        assert_eq!(DEFAULT_MAX_IDLE_SECS, 90);
        assert!(DB_PROBE_TIMEOUT < PROBE_TIMEOUT);
    }

    #[test]
    fn report_serialises_expected_shape() {
        let rep = HealthReport {
            ready: false,
            probes: vec![ProbeOutcome::fail("disk", 1, "low")],
            total_ms: 1,
            uptime_secs: 42,
        };
        let j = serde_json::to_value(&rep).unwrap();
        assert_eq!(j["ready"], false);
        assert_eq!(j["probes"][0]["name"], "disk");
        assert_eq!(j["probes"][0]["detail"], "low");
        assert_eq!(j["uptime_secs"], 42);
    }

    #[test]
    fn reachability_labels_are_stable() {
        assert_eq!(Reachability::Reachable.as_str(), "reachable");
        assert_eq!(Reachability::Slow.as_str(), "slow");
        assert_eq!(Reachability::Unreachable.as_str(), "unreachable");
    }
}
