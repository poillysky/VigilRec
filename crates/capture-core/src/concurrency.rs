//! 下载并发控制（对齐 `docs/2-分层设计/09-L2.5收流协议适配层.md` §6.5.1）。
//!
//! 并发许可不是固定值：实时流的分片发布节奏在变（开场密、稳定期疏），
//! 固定并发要么开场积压、要么稳定期空转。本模块每 [`REBALANCE_INTERVAL_MS`]
//! 按「积压 / 在途」重算目标并发，并通过 `Semaphore` 许可增删落地。
//!
//! 关键实现约束（照 `refs/M3U8Quicker` 的做法）：
//! - **许可必须由调用方持有**（`OwnedSemaphorePermit`），否则刚 acquire 就被本结构 drop。
//! - **缩容优先于扩容**：先还许可再申请，避免短暂超发把带宽打满。
//! - `try_acquire_owned` 返回 `NoPermits` 是正常现象（说明当前已满），不是错误。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// 重算并发的间隔（毫秒）。
pub const REBALANCE_INTERVAL_MS: u64 = 25;
/// 并发上限（防止配置错误把 CDN 打挂）。
pub const MAX_DOWNLOAD_CONCURRENCY: usize = 64;
/// 并发下限。
pub const MIN_DOWNLOAD_CONCURRENCY: usize = 1;

/// 并发调度的可观测快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConcurrencySnapshot {
    /// 目标并发。
    pub target: usize,
    /// 已持有许可数。
    pub held: usize,
    /// 当前可用许可数。
    pub available: usize,
}

/// 动态并发闸门。
#[derive(Debug, Clone)]
pub struct ConcurrencyGate {
    sem: Arc<Semaphore>,
    target: Arc<parking_lot::Mutex<usize>>,
    max: usize,
}

impl ConcurrencyGate {
    /// 新建：初始即给满 `initial` 个许可。
    pub fn new(initial: usize, max: usize) -> Self {
        let max = max.clamp(MIN_DOWNLOAD_CONCURRENCY, MAX_DOWNLOAD_CONCURRENCY);
        let initial = initial.clamp(MIN_DOWNLOAD_CONCURRENCY, max);
        Self {
            sem: Arc::new(Semaphore::new(initial)),
            target: Arc::new(parking_lot::Mutex::new(initial)),
            max,
        }
    }

    /// 用默认上限新建。
    pub fn with_initial(initial: usize) -> Self {
        Self::new(initial, MAX_DOWNLOAD_CONCURRENCY)
    }

    /// 上限。
    pub fn max(&self) -> usize {
        self.max
    }

    /// 当前目标并发。
    pub fn target(&self) -> usize {
        *self.target.lock()
    }

    /// 申请一个许可（阻塞直到可用）。
    ///
    /// 返回 `None` 表示信号量已关闭（任务收尾）。
    pub async fn acquire(&self) -> Option<OwnedSemaphorePermit> {
        self.sem.clone().acquire_owned().await.ok()
    }

    /// 尝试申请（不阻塞），满了返回 `None`。
    pub fn try_acquire(&self) -> Option<OwnedSemaphorePermit> {
        self.sem.clone().try_acquire_owned().ok()
    }

    /// 当前可用许可数。
    pub fn available(&self) -> usize {
        self.sem.available_permits()
    }

    /// 重算并落地目标并发，返回新目标。
    ///
    /// `backlog` = 待下载分片数，`in_flight` = 已派出但未完成数。
    /// 规则（对齐 ref 的 `rebalance_concurrency_permits` 语义 + 文档 §6.5.1）：
    /// - 积压为 0 → 目标 = 1（不留空闲许可，避免下一轮突然开闸冲击 CDN）。
    /// - 否则目标 = `in_flight + min(backlog, max)`，再钳到 `[1, max]`。
    pub fn rebalance(&self, backlog: usize, in_flight: usize) -> usize {
        let desired = if backlog == 0 {
            MIN_DOWNLOAD_CONCURRENCY
        } else {
            in_flight.saturating_add(backlog.min(self.max))
        }
        .clamp(MIN_DOWNLOAD_CONCURRENCY, self.max);

        let mut target = self.target.lock();
        *target = desired;
        drop(target);
        self.apply_target(desired);
        desired
    }

    /// 强制设置目标并发。
    pub fn set_target(&self, target: usize) -> usize {
        let target = target.clamp(MIN_DOWNLOAD_CONCURRENCY, self.max);
        *self.target.lock() = target;
        self.apply_target(target);
        target
    }

    /// 把信号量许可数调整到 `target`。
    ///
    /// 缩容时 `forget` 掉多余的许可（`Semaphore` 没有「减少许可」的 API，
    /// `forget` 是唯一安全做法——直接 drop permit 会把它还回去）。
    fn apply_target(&self, target: usize) {
        let current = self.sem.available_permits();
        if current < target {
            self.sem.add_permits(target - current);
        } else if current > target {
            let mut excess = current - target;
            while excess > 0 {
                match self.sem.clone().try_acquire_owned() {
                    Ok(p) => {
                        p.forget();
                        excess -= 1;
                    }
                    Err(_) => break,
                }
            }
        }
    }

    /// 可观测快照。
    pub fn snapshot(&self, held: usize) -> ConcurrencySnapshot {
        ConcurrencySnapshot {
            target: self.target(),
            held,
            available: self.available(),
        }
    }
}

/// 由积压推算目标并发（纯函数，便于单测）。
pub fn desired_concurrency(backlog: usize, in_flight: usize, max: usize) -> usize {
    let max = max.clamp(MIN_DOWNLOAD_CONCURRENCY, MAX_DOWNLOAD_CONCURRENCY);
    if backlog == 0 {
        return MIN_DOWNLOAD_CONCURRENCY;
    }
    in_flight.saturating_add(backlog.min(max)).clamp(1, max)
}

/// 重算周期。
pub fn rebalance_interval() -> Duration {
    Duration::from_millis(REBALANCE_INTERVAL_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desired_clamps_to_range() {
        assert_eq!(desired_concurrency(0, 0, 8), 1);
        assert_eq!(desired_concurrency(0, 5, 8), 1);
        assert_eq!(desired_concurrency(3, 0, 8), 3);
        assert_eq!(desired_concurrency(100, 0, 8), 8);
        assert_eq!(desired_concurrency(3, 6, 8), 8);
    }

    #[test]
    fn desired_respects_absolute_cap() {
        // 传入超过绝对上限的 max 会被钳住
        assert_eq!(
            desired_concurrency(10_000, 0, 10_000),
            MAX_DOWNLOAD_CONCURRENCY
        );
    }

    #[test]
    fn gate_starts_with_initial_permits() {
        let g = ConcurrencyGate::new(4, 8);
        assert_eq!(g.target(), 4);
        assert_eq!(g.available(), 4);
    }

    #[test]
    fn rebalance_grows_permits() {
        let g = ConcurrencyGate::new(1, 8);
        let t = g.rebalance(4, 0);
        assert_eq!(t, 4);
        assert_eq!(g.available(), 4);
    }

    #[test]
    fn rebalance_shrinks_permits() {
        let g = ConcurrencyGate::new(8, 8);
        let t = g.rebalance(0, 0);
        assert_eq!(t, 1);
        assert_eq!(g.available(), 1);
    }

    #[test]
    fn shrink_does_not_reclaim_held_permits() {
        let g = ConcurrencyGate::new(4, 8);
        let p1 = g.try_acquire();
        assert!(p1.is_some());
        assert_eq!(g.available(), 3);
        // 目标降到 1，但已有 3 个空闲许可 → 只能回收 3 个，1 个在调用方手上
        g.set_target(1);
        assert_eq!(g.available(), 1);
        drop(p1);
        // 调用方还回来的许可会回到池里
        assert_eq!(g.available(), 2);
    }

    #[test]
    fn try_acquire_fails_when_exhausted() {
        let g = ConcurrencyGate::new(1, 4);
        let p = g.try_acquire();
        assert!(p.is_some());
        assert!(g.try_acquire().is_none());
    }

    #[test]
    fn snapshot_reports_state() {
        let g = ConcurrencyGate::new(2, 4);
        let s = g.snapshot(0);
        assert_eq!(s.target, 2);
        assert_eq!(s.available, 2);
        assert_eq!(s.held, 0);
    }

    #[test]
    fn interval_matches_doc() {
        assert_eq!(rebalance_interval(), Duration::from_millis(25));
        const { assert!(REBALANCE_INTERVAL_MS < 100) };
    }
}
