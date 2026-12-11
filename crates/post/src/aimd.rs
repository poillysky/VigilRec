//! 后处理并发的 AIMD 决策与同步信号量（`docs/2-分层设计/14-L5后处理层.md` §10.3，台账 P-5）。
//!
//! ## 为什么用 AIMD 而不是固定并发
//!
//! 后处理是 CPU/磁盘密集的：外部模块里常跑 ffmpeg 转码/抽帧。固定并发 4 在空闲机器上
//! 浪费 3/4 的算力，在同时开 6 条录制收尾的机器上又把 CPU 压到 100%、让录制写盘开始
//! 掉帧（录制是实时流，掉帧不可补）。所以并发上限必须跟着压力走：
//!
//! - **加性增长**（AIMD 的 AI）：压力舒适且**已用满**当前上限时才 +max/8。
//!   没跑满说明队列里没有待处理任务，加许可没意义。
//! - **乘性下降**（AIMD 的 MD）：压力高就砍掉 1/3，压力临界直接压到 1。
//!
//! ## 为什么是纯同步信号量
//!
//! 许可等待发生在「录制收尾」的同步上下文里（可能从维护线程或测试里直接调），
//! 用 `tokio::sync::Semaphore` 会把整条路径绑死到 async runtime。`parking_lot::Condvar`
//! 的 `wait_timeout` 让等待可取消：每 200ms 醒一次查取消标志，取消能在一秒内生效，
//! 而不是等到某个模块跑完 20 分钟。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

use crate::runner::CancelFlag;

/// CPU 使用率临界线（百分比）：到这就不再新增任何后处理。
pub const CPU_CRITICAL: f32 = 95.0;
/// CPU 使用率高压线：开始乘性下降。
pub const CPU_HIGH_PP: f32 = 75.0;
/// CPU 使用率舒适线：可以加性增长。
pub const CPU_LOW_PP: f32 = 55.0;

/// 内存可用比例临界（低于它立刻压到 1 并发）。
pub const MEM_CRITICAL_RATIO: f32 = 0.05;
/// 内存可用比例高压（低于它乘性下降）。
pub const MEM_HIGH_RATIO: f32 = 0.15;
/// 内存可用比例舒适（高于它才考虑增长）。
pub const MEM_COMFORTABLE_RATIO: f32 = 0.25;

/// EMA 平滑系数：新样本权重。
pub const EMA_ALPHA: f32 = 0.3;

/// 许可等待轮询上限：取消能多快生效。
pub const ACQUIRE_POLL: Duration = Duration::from_millis(200);

/// 压力档。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PressureLevel {
    /// 舒适：可以增长。
    Comfortable,
    /// 正常：保持不动。
    Normal,
    /// 高压：乘性下降。
    High,
    /// 临界：压到 1。
    Critical,
}

impl PressureLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Comfortable => "comfortable",
            Self::Normal => "normal",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

/// 一次压力采样。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PressureSample {
    /// CPU 使用率百分比（0..=100）。
    pub cpu_pct: f32,
    /// 可用内存比例（0..=1）。
    pub mem_available_ratio: f32,
}

impl PressureSample {
    pub fn new(cpu_pct: f32, mem_available_ratio: f32) -> Self {
        Self {
            cpu_pct,
            mem_available_ratio,
        }
    }
}

/// 压力采样平滑器（EMA）。
#[derive(Debug, Clone)]
pub struct PressureEma {
    cpu: Option<f32>,
    mem: Option<f32>,
    alpha: f32,
}

impl Default for PressureEma {
    fn default() -> Self {
        Self::new(EMA_ALPHA)
    }
}

impl PressureEma {
    pub fn new(alpha: f32) -> Self {
        Self {
            cpu: None,
            mem: None,
            alpha: alpha.clamp(0.01, 1.0),
        }
    }

    /// 吃一个样本，返回平滑后的压力。
    ///
    /// 首个样本直接采用：`0.3*首次值 + 0.7*0` 会让刚启动时永远显示「舒适」，
    /// 而那一刻恰恰可能正在 6 条录制同时收尾。
    pub fn observe(&mut self, s: PressureSample) -> PressureSample {
        let cpu = match self.cpu {
            None => s.cpu_pct.clamp(0.0, 100.0),
            Some(old) => self.alpha * s.cpu_pct.clamp(0.0, 100.0) + (1.0 - self.alpha) * old,
        };
        let mem = match self.mem {
            None => s.mem_available_ratio.clamp(0.0, 1.0),
            Some(old) => {
                self.alpha * s.mem_available_ratio.clamp(0.0, 1.0) + (1.0 - self.alpha) * old
            }
        };
        self.cpu = Some(cpu);
        self.mem = Some(mem);
        PressureSample::new(cpu, mem)
    }

    /// 当前平滑值。
    pub fn current(&self) -> Option<PressureSample> {
        match (self.cpu, self.mem) {
            (Some(c), Some(m)) => Some(PressureSample::new(c, m)),
            _ => None,
        }
    }
}

/// 判定压力档。
///
/// **内存优先于 CPU**：CPU 高压只是慢，内存耗尽会触发 OOM killer 把正在录制的进程
/// 一起杀掉。所以内存到临界线时不管 CPU 多闲都判 `Critical`。
pub fn judge_pressure(s: PressureSample) -> PressureLevel {
    if s.mem_available_ratio < MEM_CRITICAL_RATIO || s.cpu_pct >= CPU_CRITICAL {
        return PressureLevel::Critical;
    }
    if s.mem_available_ratio < MEM_HIGH_RATIO || s.cpu_pct >= CPU_HIGH_PP {
        return PressureLevel::High;
    }
    if s.mem_available_ratio >= MEM_COMFORTABLE_RATIO && s.cpu_pct < CPU_LOW_PP {
        return PressureLevel::Comfortable;
    }
    PressureLevel::Normal
}

/// 判定压力档（可配 CPU 阈值版本）。
///
/// 与 [`judge_pressure`] 同构，但 `cpu_high`/`cpu_low` 由调用方（配置）给定，
/// 供生产自适应使用；`cpu_high <= cpu_low` 时落入与 [`judge_pressure`] 等价的
/// 内置常量，杜绝迟滞带为空导致「加并发略早于降并发」。
///
/// **内存阈值仍走内置常量**：内存耗尽会 OOM 杀进程，这档保护不交给用户配置。
pub fn judge_pressure_with(s: PressureSample, cpu_high: f32, cpu_low: f32) -> PressureLevel {
    let (cpu_high, cpu_low) = if cpu_high > cpu_low {
        (cpu_high, cpu_low)
    } else {
        (CPU_HIGH_PP, CPU_LOW_PP)
    };
    if s.mem_available_ratio < MEM_CRITICAL_RATIO || s.cpu_pct >= CPU_CRITICAL {
        return PressureLevel::Critical;
    }
    if s.mem_available_ratio < MEM_HIGH_RATIO || s.cpu_pct >= cpu_high {
        return PressureLevel::High;
    }
    if s.mem_available_ratio >= MEM_COMFORTABLE_RATIO && s.cpu_pct < cpu_low {
        return PressureLevel::Comfortable;
    }
    PressureLevel::Normal
}

/// 下一轮并发许可数（AIMD）。
///
/// - `Critical` → 1
/// - `High` → `current - max(1, current/3)`
/// - `Comfortable` **且已跑满** → `current + max(1, max/8)`
/// - 其余（含 Comfortable 但没跑满）→ 保持
///
/// 结果恒 `clamp(1, max)`：`max` 为 0 时按 1 处理，否则会算出「0 个许可」把队列饿死。
pub fn next_pp_permits(level: PressureLevel, current: usize, running: usize, max: usize) -> usize {
    let cap = max.max(1);
    let cur = current.clamp(1, cap);
    let next = match level {
        PressureLevel::Critical => 1,
        PressureLevel::High => cur.saturating_sub((cur / 3).max(1)),
        PressureLevel::Comfortable if running >= cur => cur + (cap / 8).max(1),
        _ => cur,
    };
    next.clamp(1, cap)
}

/// 同步信号量（可在同步上下文等待，可取消）。
pub struct SyncSemaphore {
    state: Mutex<SemState>,
    cv: Condvar,
    /// 观察到的最大并发（指标）。
    peak: AtomicU64,
}

#[derive(Debug)]
struct SemState {
    /// 当前上限。
    permits: usize,
    /// 已发出、未归还的许可。
    in_use: usize,
}

impl std::fmt::Debug for SyncSemaphore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.state.lock();
        f.debug_struct("SyncSemaphore")
            .field("permits", &g.permits)
            .field("in_use", &g.in_use)
            .finish()
    }
}

impl SyncSemaphore {
    /// 新建，初始上限 `permits`（钳到 ≥1）。
    pub fn new(permits: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SemState {
                permits: permits.max(1),
                in_use: 0,
            }),
            cv: Condvar::new(),
            peak: AtomicU64::new(0),
        })
    }

    /// 当前上限。
    pub fn permits(&self) -> usize {
        self.state.lock().permits
    }

    /// 当前占用数。
    pub fn in_use(&self) -> usize {
        self.state.lock().in_use
    }

    /// 观察到的峰值占用。
    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed) as usize
    }

    /// 改上限。
    ///
    /// **只改上限、不动占用**：把上限从 8 砍到 2 时若连带强收 6 个已发出的许可，
    /// 那些后处理正跑到一半，强收只会让它们的状态机停在半路（模块进程还在跑，
    /// 输出目录半成品）。所以占用降到新上限以下靠自然归还，`acquire` 会因此阻塞。
    pub fn set_permits(&self, permits: usize) {
        let mut g = self.state.lock();
        let new = permits.max(1);
        if new == g.permits {
            return;
        }
        let shrinking = new < g.permits;
        g.permits = new;
        drop(g);
        // 扩容要唤醒等待者；缩容不唤醒（唤醒也拿不到）
        if !shrinking {
            self.cv.notify_all();
        }
    }

    /// 阻塞抢一个许可，可取消。
    ///
    /// 返回 `None` = 被取消（调用方应放弃这条录制，而不是当失败重试）。
    ///
    /// 收 `self: &Arc<Self>` 而不是 `&self`：守卫要持 `Arc` 才能在 `Drop` 里安全归还，
    /// 而 workspace 禁 `unsafe`，不能用裸指针绕生命周期。
    pub fn acquire_cancellable(self: &Arc<Self>, cancel: Option<&CancelFlag>) -> Option<SemGuard> {
        let mut g = self.state.lock();
        loop {
            if cancel.is_some_and(|f| f.load(Ordering::SeqCst)) {
                return None;
            }
            if g.in_use < g.permits {
                g.in_use += 1;
                let cur = g.in_use as u64;
                drop(g);
                self.peak.fetch_max(cur, Ordering::Relaxed);
                return Some(SemGuard {
                    sem: Arc::clone(self),
                    released: false,
                });
            }
            // 等一轮；超时是为了让取消能生效
            self.cv.wait_for(&mut g, ACQUIRE_POLL);
        }
    }

    /// 抢许可（不可取消），内部用 1 小时兜底超时防止永久挂死。
    pub fn acquire(self: &Arc<Self>) -> Option<SemGuard> {
        let start = vigilrec_config::clock::mono();
        let mut g = self.state.lock();
        loop {
            if g.in_use < g.permits {
                g.in_use += 1;
                let cur = g.in_use as u64;
                drop(g);
                self.peak.fetch_max(cur, Ordering::Relaxed);
                return Some(SemGuard {
                    sem: Arc::clone(self),
                    released: false,
                });
            }
            if start.elapsed() > Duration::from_secs(3600) {
                return None;
            }
            self.cv.wait_for(&mut g, ACQUIRE_POLL);
        }
    }

    /// 归还一个许可。
    fn release(&self) {
        let mut g = self.state.lock();
        g.in_use = g.in_use.saturating_sub(1);
        drop(g);
        self.cv.notify_one();
    }
}

/// 许可守卫。**`Drop` 归还**，所以取消/panic 路径都不会漏许可。
#[derive(Debug)]
pub struct SemGuard {
    sem: Arc<SyncSemaphore>,
    released: bool,
}

impl SemGuard {
    /// 主动归还（等价于 drop）。
    pub fn release(mut self) {
        self.do_release();
    }

    fn do_release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.sem.release();
    }
}

impl Drop for SemGuard {
    fn drop(&mut self) {
        self.do_release();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::Duration as StdDuration;

    #[test]
    fn judge_with_uses_configurable_band() {
        // 自定义窄带：cpu_high=60, cpu_low=30。
        assert_eq!(
            judge_pressure_with(PressureSample::new(65.0, 0.9), 60.0, 30.0),
            PressureLevel::High
        );
        assert_eq!(
            judge_pressure_with(PressureSample::new(20.0, 0.9), 60.0, 30.0),
            PressureLevel::Comfortable
        );
        assert_eq!(
            judge_pressure_with(PressureSample::new(45.0, 0.9), 60.0, 30.0),
            PressureLevel::Normal
        );
        // 非法带（high<=low）：回落内置常量，行为与 judge_pressure 一致。
        let s = PressureSample::new(80.0, 0.9);
        assert_eq!(judge_pressure_with(s, 50.0, 60.0), judge_pressure(s));
        // 内存临界仍优先：与 CPU 阈值无关。
        assert_eq!(
            judge_pressure_with(PressureSample::new(5.0, 0.03), 60.0, 30.0),
            PressureLevel::Critical
        );
    }

    #[test]
    fn pressure_levels_match_thresholds() {
        // 临界
        assert_eq!(
            judge_pressure(PressureSample::new(96.0, 0.9)),
            PressureLevel::Critical
        );
        assert_eq!(
            judge_pressure(PressureSample::new(10.0, 0.04)),
            PressureLevel::Critical,
            "内存临界优先于 CPU 空闲"
        );
        // 高压
        assert_eq!(
            judge_pressure(PressureSample::new(80.0, 0.9)),
            PressureLevel::High
        );
        assert_eq!(
            judge_pressure(PressureSample::new(10.0, 0.10)),
            PressureLevel::High
        );
        // 舒适
        assert_eq!(
            judge_pressure(PressureSample::new(30.0, 0.5)),
            PressureLevel::Comfortable
        );
        // 正常：CPU 舒适但内存不舒适
        assert_eq!(
            judge_pressure(PressureSample::new(30.0, 0.20)),
            PressureLevel::Normal
        );
        // 正常：内存舒适但 CPU 在中间
        assert_eq!(
            judge_pressure(PressureSample::new(60.0, 0.5)),
            PressureLevel::Normal
        );
    }

    #[test]
    fn critical_drops_to_one() {
        assert_eq!(next_pp_permits(PressureLevel::Critical, 8, 8, 8), 1);
        assert_eq!(next_pp_permits(PressureLevel::Critical, 1, 0, 8), 1);
    }

    #[test]
    fn high_reduces_by_third() {
        assert_eq!(next_pp_permits(PressureLevel::High, 9, 9, 16), 6);
        assert_eq!(next_pp_permits(PressureLevel::High, 3, 3, 16), 2);
        // 至少减 1，不会因为整数除法原地不动
        assert_eq!(next_pp_permits(PressureLevel::High, 2, 2, 16), 1);
        assert_eq!(next_pp_permits(PressureLevel::High, 1, 1, 16), 1);
    }

    #[test]
    fn comfortable_grows_only_when_saturated() {
        // 跑满 → 增长
        assert_eq!(next_pp_permits(PressureLevel::Comfortable, 8, 8, 16), 10);
        // 没跑满 → 不动（加了也没任务跑）
        assert_eq!(next_pp_permits(PressureLevel::Comfortable, 8, 3, 16), 8);
        // 增长量至少 1
        assert_eq!(next_pp_permits(PressureLevel::Comfortable, 1, 1, 2), 2);
    }

    #[test]
    fn normal_holds() {
        assert_eq!(next_pp_permits(PressureLevel::Normal, 5, 5, 16), 5);
    }

    #[test]
    fn permits_are_clamped() {
        assert_eq!(next_pp_permits(PressureLevel::Comfortable, 16, 16, 16), 16);
        assert_eq!(next_pp_permits(PressureLevel::Critical, 0, 0, 0), 1);
        assert_eq!(next_pp_permits(PressureLevel::Normal, 99, 0, 4), 4);
    }

    #[test]
    fn ema_first_sample_is_adopted_directly() {
        let mut e = PressureEma::default();
        let s = e.observe(PressureSample::new(80.0, 0.1));
        assert!((s.cpu_pct - 80.0).abs() < 1e-4, "首样本不能被 0 稀释");
        assert!((s.mem_available_ratio - 0.1).abs() < 1e-4);
    }

    #[test]
    fn ema_smooths_subsequent_samples() {
        let mut e = PressureEma::new(0.3);
        e.observe(PressureSample::new(0.0, 0.5));
        let s = e.observe(PressureSample::new(100.0, 0.5));
        // 0.3*100 + 0.7*0 = 30
        assert!((s.cpu_pct - 30.0).abs() < 1e-3);
    }

    #[test]
    fn ema_clamps_out_of_range_input() {
        let mut e = PressureEma::default();
        let s = e.observe(PressureSample::new(500.0, 5.0));
        assert!((s.cpu_pct - 100.0).abs() < 1e-4);
        assert!((s.mem_available_ratio - 1.0).abs() < 1e-4);
    }

    #[test]
    fn semaphore_limits_concurrency() {
        let sem = SyncSemaphore::new(2);
        let g1 = sem.acquire().unwrap();
        let g2 = sem.acquire().unwrap();
        assert_eq!(sem.in_use(), 2);
        assert_eq!(sem.peak(), 2);
        drop(g1);
        assert_eq!(sem.in_use(), 1);
        let g3 = sem.acquire().unwrap();
        assert_eq!(sem.in_use(), 2);
        drop(g2);
        drop(g3);
        assert_eq!(sem.in_use(), 0);
    }

    #[test]
    fn semaphore_zero_is_treated_as_one() {
        let sem = SyncSemaphore::new(0);
        assert_eq!(sem.permits(), 1);
    }

    #[test]
    fn set_permits_does_not_reclaim_held() {
        let sem = SyncSemaphore::new(4);
        let g1 = sem.acquire().unwrap();
        let g2 = sem.acquire().unwrap();
        let g3 = sem.acquire().unwrap();
        sem.set_permits(1);
        assert_eq!(sem.permits(), 1);
        assert_eq!(sem.in_use(), 3, "缩容不强收已发出的许可");
        drop(g1);
        drop(g2);
        drop(g3);
        assert_eq!(sem.in_use(), 0);
    }

    #[test]
    fn growth_wakes_waiter() {
        let sem = SyncSemaphore::new(1);
        let g = sem.acquire().unwrap();
        let s2 = Arc::clone(&sem);
        let handle = thread::spawn(move || {
            let g2 = s2.acquire().unwrap();
            drop(g2);
        });
        thread::sleep(StdDuration::from_millis(50));
        sem.set_permits(2);
        // 扩容后等待者能拿到
        handle.join().unwrap();
        drop(g);
    }

    #[test]
    fn acquire_returns_none_when_cancelled() {
        let sem = SyncSemaphore::new(1);
        let _g = sem.acquire().unwrap();
        let flag: CancelFlag = Arc::new(AtomicBool::new(true));
        assert!(sem.acquire_cancellable(Some(&flag)).is_none());
    }

    #[test]
    fn acquire_cancellable_sees_late_cancel() {
        let sem = SyncSemaphore::new(1);
        let g = sem.acquire().unwrap();
        let flag: CancelFlag = Arc::new(AtomicBool::new(false));
        let f2 = Arc::clone(&flag);
        let s2 = Arc::clone(&sem);
        let handle = thread::spawn(move || s2.acquire_cancellable(Some(&f2)).is_none());
        thread::sleep(StdDuration::from_millis(50));
        flag.store(true, Ordering::SeqCst);
        // 轮询 200ms 内必须醒来
        let cancelled = handle.join().unwrap();
        assert!(cancelled, "等待中的抢许可必须能被取消");
        drop(g);
    }

    #[test]
    fn explicit_release_does_not_double_count() {
        let sem = SyncSemaphore::new(1);
        let g = sem.acquire().unwrap();
        g.release();
        assert_eq!(sem.in_use(), 0);
        // 再抢一次证明计数没被减成负数
        let g2 = sem.acquire().unwrap();
        assert_eq!(sem.in_use(), 1);
        drop(g2);
        assert_eq!(sem.in_use(), 0);
    }

    #[test]
    fn constants_match_doc() {
        const { assert!(CPU_CRITICAL as i32 == 95) };
        const { assert!(CPU_HIGH_PP as i32 == 75) };
        const { assert!(CPU_LOW_PP as i32 == 55) };
        assert!((MEM_CRITICAL_RATIO - 0.05).abs() < f32::EPSILON);
        assert!((MEM_HIGH_RATIO - 0.15).abs() < f32::EPSILON);
        assert!((MEM_COMFORTABLE_RATIO - 0.25).abs() < f32::EPSILON);
        assert!((EMA_ALPHA - 0.3).abs() < f32::EPSILON);
        const { assert!(ACQUIRE_POLL.as_millis() == 200) };
    }
}
