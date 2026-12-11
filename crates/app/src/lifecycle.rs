//! 优雅关闭：取消树 + 分阶段超时（对齐 `docs/2-分层设计/17-横切基础设施.md` §8 关闭表）。
//!
//! 核心约束：**关闭必须分阶段、每阶段有独立超时、且超时后继续往下走**。
//! 一个「一把 cancel 然后 join 全部任务」的实现在正常情况看不出问题，但在
//! 「磁盘满 + 某个房间的写线程卡在 NFS 上」时会把整个进程挂死，最后被 systemd
//! SIGKILL —— 那等于丢掉所有房间的成品收尾（meta 停在 `recording`，下次启动
//! 被 reconcile 当孤儿清理）。
//!
//! 所以这里的 `run_shutdown` 逐阶段推进：某阶段超时只记一条 warn 并继续，
//! 让后面的 flush/finalize 至少有机会跑完自己能跑的部分。

use std::sync::Arc;
use std::time::Duration;

use vigilrec_config::status::Liveness;

use crate::concurrency::ShutdownPhase;

/// 关闭原因（写进日志与事件，便于事后归因）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownReason {
    /// 收到 SIGINT/SIGTERM。
    Signal,
    /// 通过 HTTP 触发的重启/退出。
    ApiRequest,
    /// 致命错误（redb 损坏、配置无法修复）。
    Fatal,
}

impl ShutdownReason {
    pub fn as_str(self) -> &'static str {
        match self {
            ShutdownReason::Signal => "signal",
            ShutdownReason::ApiRequest => "api_request",
            ShutdownReason::Fatal => "fatal",
        }
    }

    /// 是否允许跳过 flush（只有致命错误时才可以）。
    ///
    /// 即使 redb 坏了，正在写的 mp4 也得尽量 flush 完——用户手里的视频比
    /// 我们的数据库重要。
    pub fn may_skip_flush(self) -> bool {
        matches!(self, ShutdownReason::Fatal)
    }
}

/// 单阶段执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseOutcome {
    pub phase: ShutdownPhase,
    pub ok: bool,
    /// 是否超时（`ok=false` 且超时）。
    pub timed_out: bool,
    pub elapsed_ms: u64,
    pub detail: Option<String>,
}

impl PhaseOutcome {
    pub fn success(phase: ShutdownPhase, elapsed_ms: u64) -> Self {
        Self {
            phase,
            ok: true,
            timed_out: false,
            elapsed_ms,
            detail: None,
        }
    }

    pub fn timeout(phase: ShutdownPhase, elapsed_ms: u64) -> Self {
        Self {
            phase,
            ok: false,
            timed_out: true,
            elapsed_ms,
            detail: Some(format!("阶段超时（预算 {}ms）", phase.budget_ms())),
        }
    }

    pub fn failed(phase: ShutdownPhase, elapsed_ms: u64, detail: impl Into<String>) -> Self {
        Self {
            phase,
            ok: false,
            timed_out: false,
            elapsed_ms,
            detail: Some(detail.into()),
        }
    }
}

/// 关闭总报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownReport {
    pub reason: ShutdownReason,
    pub outcomes: Vec<PhaseOutcome>,
    pub total_ms: u64,
}

impl ShutdownReport {
    /// 是否干净关闭（全部阶段成功）。
    pub fn is_clean(&self) -> bool {
        self.outcomes.iter().all(|o| o.ok)
    }

    /// 有超时的阶段名。
    pub fn timed_out_phases(&self) -> Vec<&'static str> {
        self.outcomes
            .iter()
            .filter(|o| o.timed_out)
            .map(|o| o.phase.as_str())
            .collect()
    }

    /// 失败阶段名。
    pub fn failed_phases(&self) -> Vec<&'static str> {
        self.outcomes
            .iter()
            .filter(|o| !o.ok)
            .map(|o| o.phase.as_str())
            .collect()
    }

    /// 一行摘要（退出时打最后一条日志）。
    pub fn summary(&self) -> String {
        if self.is_clean() {
            format!(
                "关闭完成（{}，{}ms，{} 阶段）",
                self.reason.as_str(),
                self.total_ms,
                self.outcomes.len()
            )
        } else {
            format!(
                "关闭不完整（{}，{}ms，失败阶段：{}）",
                self.reason.as_str(),
                self.total_ms,
                self.failed_phases().join(", ")
            )
        }
    }
}

/// 一个阶段的处理函数。
///
/// **同步**：关闭时进程已经在收尾，再引入 async 只会在「worker 正在退出」
/// 这个最坏的时机上赌调度器。真要异步由实现内部 `block_on`。
pub type PhaseFn = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// 关闭协调器：按 [`ShutdownPhase::all`] 顺序执行注册的处理函数。
pub struct ShutdownCoordinator {
    phases: Vec<(ShutdownPhase, PhaseFn)>,
    liveness: Option<Arc<Liveness>>,
}

impl ShutdownCoordinator {
    pub fn new() -> Self {
        Self {
            phases: Vec::new(),
            liveness: None,
        }
    }

    /// 绑定存活信号：关闭期间继续打心跳，避免 liveness 探针在收尾的 30 秒里
    /// 判定进程已死并触发外部重启（重启会打断正在 flush 的成品）。
    pub fn with_liveness(mut self, liveness: Arc<Liveness>) -> Self {
        self.liveness = Some(liveness);
        self
    }

    /// 注册某阶段的处理函数。同阶段多次注册按注册顺序依次执行。
    pub fn on<F>(mut self, phase: ShutdownPhase, f: F) -> Self
    where
        F: FnOnce() -> Result<(), String> + Send + 'static,
    {
        self.phases.push((phase, Box::new(f)));
        self
    }

    /// 已注册的阶段（去重后按执行顺序）。
    pub fn registered(&self) -> Vec<ShutdownPhase> {
        let mut out: Vec<ShutdownPhase> = self.phases.iter().map(|(p, _)| *p).collect();
        out.sort();
        out.dedup();
        out
    }

    pub fn is_empty(&self) -> bool {
        self.phases.is_empty()
    }

    /// 执行关闭。**消耗 self**：关闭只能跑一次，允许重入等于允许把已经
    /// flush 过的写线程再 join 一遍。
    pub fn run(mut self, reason: ShutdownReason) -> ShutdownReport {
        let started = vigilrec_config::clock::mono();
        // 按阶段顺序稳定排序，保证「先停探测再停取流」。
        self.phases.sort_by_key(|(p, _)| *p);

        let mut outcomes = Vec::with_capacity(self.phases.len());
        for (phase, f) in self.phases {
            let t0 = vigilrec_config::clock::mono();
            // 打一次心跳：让外部 liveness 在长阶段（finalize 可能 10s）里
            // 仍看到进程活着。
            if let Some(l) = &self.liveness {
                l.beat();
            }
            let budget = Duration::from_millis(phase.budget_ms());
            let outcome = match run_with_budget(budget, f) {
                Ok(Ok(())) => PhaseOutcome::success(phase, t0.elapsed().as_millis() as u64),
                Ok(Err(e)) => PhaseOutcome::failed(phase, t0.elapsed().as_millis() as u64, e),
                Err(()) => PhaseOutcome::timeout(phase, t0.elapsed().as_millis() as u64),
            };
            if !outcome.ok {
                // 失败不中断：后面的阶段还有自己的活要干。
                tracing::warn!(
                    phase = phase.as_str(),
                    timed_out = outcome.timed_out,
                    elapsed_ms = outcome.elapsed_ms,
                    detail = outcome.detail.as_deref().unwrap_or(""),
                    "关闭阶段未成功，继续后续阶段"
                );
            }
            outcomes.push(outcome);
        }

        ShutdownReport {
            reason,
            outcomes,
            total_ms: started.elapsed().as_millis() as u64,
        }
    }
}

impl Default for ShutdownCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

/// 在预算内跑一个同步闭包；超时返 `Err(())`。
///
/// **用独立线程而不是计时检查**：阶段函数内部是一次阻塞调用（join 写线程、
/// 提交 redb 事务），没有任何地方能插进去查时钟。只能另起线程 + `recv_timeout`，
/// 超时后**放弃那个线程**（detach）而不是 join —— 它卡在 IO 上，join 等于
/// 把超时白设一遍。
fn run_with_budget(budget: Duration, f: PhaseFn) -> Result<Result<(), String>, ()> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("shutdown-phase".into())
        .spawn(move || {
            let r = f();
            // 接收端可能已因超时离开，发送失败无所谓。
            let _ = tx.send(r);
        })
        .map_err(|_| ())?;
    match rx.recv_timeout(budget) {
        Ok(r) => Ok(r),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(()),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            // 线程 panic 了：当作失败但不算超时。
            Ok(Err("关闭阶段线程异常退出".to_string()))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn phases_run_in_documented_order() {
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mut c = ShutdownCoordinator::new();
        // 故意倒序注册。
        for phase in [
            ShutdownPhase::Exit,
            ShutdownPhase::FlushWrites,
            ShutdownPhase::StopProbing,
        ] {
            let o = order.clone();
            c = c.on(phase, move || {
                o.lock().push(phase);
                Ok(())
            });
        }
        let rep = c.run(ShutdownReason::Signal);
        assert!(rep.is_clean());
        assert_eq!(
            *order.lock(),
            vec![
                ShutdownPhase::StopProbing,
                ShutdownPhase::FlushWrites,
                ShutdownPhase::Exit
            ]
        );
    }

    #[test]
    fn failure_does_not_stop_later_phases() {
        let ran = Arc::new(AtomicBool::new(false));
        let r2 = ran.clone();
        let c = ShutdownCoordinator::new()
            .on(ShutdownPhase::StopProbing, || {
                Err("探测停不下来".to_string())
            })
            .on(ShutdownPhase::FlushWrites, move || {
                r2.store(true, Ordering::SeqCst);
                Ok(())
            });
        let rep = c.run(ShutdownReason::Signal);
        assert!(!rep.is_clean());
        assert!(ran.load(Ordering::SeqCst), "flush 仍应执行");
        assert_eq!(rep.failed_phases(), vec!["stop_probing"]);
        assert!(rep.summary().starts_with("关闭不完整"));
    }

    #[test]
    fn timeout_is_recorded_and_phase_abandoned() {
        let c = ShutdownCoordinator::new().on(ShutdownPhase::StopProbing, || {
            // 预算 2s，睡 3s 必然超时。
            std::thread::sleep(Duration::from_secs(3));
            Ok(())
        });
        let t0 = std::time::Instant::now();
        let rep = c.run(ShutdownReason::Signal);
        // 不能等满 3 秒。
        assert!(t0.elapsed() < Duration::from_millis(2_900));
        assert_eq!(rep.timed_out_phases(), vec!["stop_probing"]);
        assert!(rep.outcomes[0].timed_out);
    }

    #[test]
    fn multiple_handlers_for_one_phase_all_run() {
        let n = Arc::new(AtomicUsize::new(0));
        let a = n.clone();
        let b = n.clone();
        let c = ShutdownCoordinator::new()
            .on(ShutdownPhase::FlushWrites, move || {
                a.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .on(ShutdownPhase::FlushWrites, move || {
                b.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        let rep = c.run(ShutdownReason::Signal);
        assert_eq!(n.load(Ordering::SeqCst), 2);
        assert_eq!(rep.outcomes.len(), 2);
        assert!(rep.is_clean());
    }

    #[test]
    fn registered_phases_are_deduped_and_ordered() {
        let c = ShutdownCoordinator::new()
            .on(ShutdownPhase::Finalize, || Ok(()))
            .on(ShutdownPhase::StopFetching, || Ok(()))
            .on(ShutdownPhase::Finalize, || Ok(()));
        assert_eq!(
            c.registered(),
            vec![ShutdownPhase::StopFetching, ShutdownPhase::Finalize]
        );
        assert!(!c.is_empty());
        assert!(ShutdownCoordinator::new().is_empty());
    }

    #[test]
    fn liveness_keeps_beating_during_shutdown() {
        let live = Arc::new(Liveness::new());
        let l2 = live.clone();
        let c = ShutdownCoordinator::new().with_liveness(live.clone()).on(
            ShutdownPhase::Finalize,
            move || {
                // 阶段内部不看 liveness，但协调器应在调用前 beat 过。
                assert!(l2.is_alive(Duration::from_secs(5)));
                Ok(())
            },
        );
        let rep = c.run(ShutdownReason::Signal);
        assert!(rep.is_clean());
        assert!(live.is_alive(Duration::from_secs(5)));
    }

    #[test]
    fn clean_report_summary() {
        let c = ShutdownCoordinator::new().on(ShutdownPhase::Exit, || Ok(()));
        let rep = c.run(ShutdownReason::ApiRequest);
        assert!(rep.is_clean());
        assert!(rep.summary().contains("api_request"));
        assert!(rep.timed_out_phases().is_empty());
    }

    #[test]
    fn reasons_and_flush_policy() {
        assert_eq!(ShutdownReason::Signal.as_str(), "signal");
        assert_eq!(ShutdownReason::ApiRequest.as_str(), "api_request");
        assert_eq!(ShutdownReason::Fatal.as_str(), "fatal");
        // 只有致命错误才允许跳过 flush。
        assert!(!ShutdownReason::Signal.may_skip_flush());
        assert!(!ShutdownReason::ApiRequest.may_skip_flush());
        assert!(ShutdownReason::Fatal.may_skip_flush());
    }

    #[test]
    fn empty_coordinator_is_clean() {
        let rep = ShutdownCoordinator::new().run(ShutdownReason::Signal);
        assert!(rep.is_clean());
        assert!(rep.outcomes.is_empty());
        // 不写死 0：`run` 用 `Instant::elapsed` 计时，机器繁忙时一个空协调器
        // 也可能跨过 1ms。断言「没超时」才有意义。
        assert!(rep.total_ms < 1_000, "空协调器不该耗时：{}ms", rep.total_ms);
    }

    #[test]
    fn phase_outcome_constructors() {
        let s = PhaseOutcome::success(ShutdownPhase::Exit, 3);
        assert!(s.ok && !s.timed_out && s.detail.is_none());
        let t = PhaseOutcome::timeout(ShutdownPhase::FlushWrites, 8_000);
        assert!(!t.ok && t.timed_out);
        assert!(t.detail.unwrap().contains("8000ms"));
        let f = PhaseOutcome::failed(ShutdownPhase::Finalize, 5, "boom");
        assert!(!f.ok && !f.timed_out);
        assert_eq!(f.detail.as_deref(), Some("boom"));
    }
}
