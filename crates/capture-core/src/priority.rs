//! 边下边播优先队列（对齐 `docs/2-分层设计/09-L2.5收流协议适配层.md` §6.5.5
//! 与 `docs/3-专题/21-收流协议规范总表.md` §2.1）。
//!
//! 录制时「播放器正在播的那几片」决定了首屏是否卡顿，因此下载顺序不能纯按序号：
//! 用户拖动进度条后，窗口内的分片必须插队。本模块维护一个**有序待办队列**，
//! 把窗口内分片摘到队首，其余保持自然序。
//!
//! 三条不变量：
//! - 同一个分片不会被两个 worker 同时拿到（`in_progress` 去重）。
//! - 失败/跳过的分片不会重复入队（`failed` 集合）。
//! - 重排只影响顺序，不丢也不多（元素集合恒等）。

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::Notify;

/// 播放优先级窗口大小（窗口内 = 当前播放位置往后这么多片）。
pub const PLAYBACK_PRIORITY_WINDOW_SIZE: usize = 4;

/// 内部状态。
#[derive(Debug, Default)]
struct Inner {
    /// 待下载分片（0-based 序号）。
    pending: VecDeque<usize>,
    /// 正在下载。
    in_progress: HashSet<usize>,
    /// 已失败/跳过。
    failed: HashSet<usize>,
    /// 当前高优先级窗口。
    window: Vec<usize>,
}

/// 分片下载优先队列。
#[derive(Debug, Clone)]
pub struct DownloadPriorityState {
    inner: Arc<Mutex<Inner>>,
    notify: Arc<Notify>,
}

impl Default for DownloadPriorityState {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadPriorityState {
    /// 新建空队列。
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            notify: Arc::new(Notify::new()),
        }
    }

    /// 按 `[completed, total)` 重建待办队列（已失败的不入队）。
    ///
    /// `completed` 是**已完成分片数**（1-based 语义：前 N 片已落盘），
    /// 内部转成 0-based 起点；`completed > total` 时不做下溢回绕。
    pub fn reinitialize(&self, total: usize, completed: usize) {
        let start = completed.min(total);
        let mut inner = self.inner.lock();
        let failed = inner.failed.clone();
        inner.pending = (start..total)
            .filter(|i| !failed.contains(i))
            .collect::<VecDeque<_>>();
        inner.in_progress.clear();
        inner.window.clear();
        drop(inner);
        self.notify.notify_waiters();
    }

    /// 取下一个待下载分片（标记为 in-progress）。
    pub fn take_next(&self) -> Option<usize> {
        let mut inner = self.inner.lock();
        while let Some(seq) = inner.pending.pop_front() {
            if inner.failed.contains(&seq) || inner.in_progress.contains(&seq) {
                continue;
            }
            inner.in_progress.insert(seq);
            return Some(seq);
        }
        None
    }

    /// 等待并取下一个分片；队列空且无在途任务时返回 `None`。
    ///
    /// 用 `Notify` 而不是轮询：worker 数可能上百，空转代价太大。
    pub async fn take_next_async(&self) -> Option<usize> {
        loop {
            let notified = self.notify.notified();
            if let Some(seq) = self.take_next() {
                return Some(seq);
            }
            {
                let inner = self.inner.lock();
                if inner.pending.is_empty() && inner.in_progress.is_empty() {
                    return None;
                }
            }
            notified.await;
        }
    }

    /// 把某个分片插到队首（播放窗口优先）。
    pub fn prioritize_segment(&self, seq: usize) {
        let mut inner = self.inner.lock();
        if inner.failed.contains(&seq) || inner.in_progress.contains(&seq) {
            return;
        }
        if let Some(pos) = inner.pending.iter().position(|&s| s == seq) {
            inner.pending.remove(pos);
        }
        inner.pending.push_front(seq);
        drop(inner);
        self.notify.notify_waiters();
    }

    /// 标记分片完成（从在途集合移除）。
    pub fn mark_completed(&self, seq: usize) {
        let mut inner = self.inner.lock();
        inner.in_progress.remove(&seq);
        inner.failed.remove(&seq);
        drop(inner);
        self.notify.notify_waiters();
    }

    /// 标记分片永久失败（不再入队）。
    pub fn mark_skipped(&self, seq: usize) {
        let mut inner = self.inner.lock();
        inner.in_progress.remove(&seq);
        inner.failed.insert(seq);
        inner.pending.retain(|&s| s != seq);
        drop(inner);
        self.notify.notify_waiters();
    }

    /// 把在途分片放回队列（worker 被取消时调用，避免永久 in-progress 泄漏）。
    pub fn requeue(&self, seq: usize) {
        let mut inner = self.inner.lock();
        if inner.in_progress.remove(&seq) && !inner.failed.contains(&seq) {
            inner.pending.push_front(seq);
        }
        drop(inner);
        self.notify.notify_waiters();
    }

    /// 设置播放窗口（窗口内分片依次插到队首）。
    pub fn prioritize_window(&self, start: usize, size: usize) {
        let window: Vec<usize> = (start..start.saturating_add(size)).collect();
        self.set_window(window);
    }

    /// 直接设置窗口集合。
    pub fn set_window(&self, window: Vec<usize>) {
        let mut inner = self.inner.lock();
        inner.window = window.clone();
        // 从后往前 push_front，保证窗口内顺序与给定顺序一致
        for seq in window.iter().rev() {
            if inner.failed.contains(seq) || inner.in_progress.contains(seq) {
                continue;
            }
            if let Some(pos) = inner.pending.iter().position(|s| s == seq) {
                inner.pending.remove(pos);
            }
            inner.pending.push_front(*seq);
        }
        drop(inner);
        self.notify.notify_waiters();
    }

    /// 当前窗口。
    pub fn window(&self) -> Vec<usize> {
        self.inner.lock().window.clone()
    }

    /// 待办快照（不含在途）。
    pub fn pending_snapshot(&self) -> Vec<usize> {
        self.inner.lock().pending.iter().copied().collect()
    }

    /// 在途分片数。
    pub fn in_progress_count(&self) -> usize {
        self.inner.lock().in_progress.len()
    }

    /// 是否全部处理完（无待办、无在途）。
    pub fn is_drained(&self) -> bool {
        let inner = self.inner.lock();
        inner.pending.is_empty() && inner.in_progress.is_empty()
    }
}

/// 构造自然序待办列表 `[completed, total)`（跳过失败集合）。
pub fn build_pending_queue(total: usize, completed: usize, failed: &HashSet<usize>) -> Vec<usize> {
    let start = completed.min(total);
    (start..total).filter(|i| !failed.contains(i)).collect()
}

/// 把窗口内元素重排到队首（纯函数，便于单测）。
pub fn reorder_pending(pending: &[usize], window: &[usize]) -> Vec<usize> {
    let win: HashSet<usize> = window.iter().copied().collect();
    let mut head: Vec<usize> = window
        .iter()
        .copied()
        .filter(|s| pending.contains(s))
        .collect();
    head.dedup();
    let tail: Vec<usize> = pending
        .iter()
        .copied()
        .filter(|s| !win.contains(s))
        .collect();
    head.extend(tail);
    head
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn natural_queue_starts_after_completed() {
        let failed = HashSet::new();
        assert_eq!(build_pending_queue(5, 2, &failed), vec![2, 3, 4]);
    }

    #[test]
    fn natural_queue_skips_failed() {
        let failed: HashSet<usize> = [1usize, 3].into_iter().collect();
        assert_eq!(build_pending_queue(5, 0, &failed), vec![0, 2, 4]);
    }

    #[test]
    fn natural_queue_does_not_underflow() {
        let failed = HashSet::new();
        assert_eq!(build_pending_queue(3, 99, &failed), Vec::<usize>::new());
    }

    #[test]
    fn reorder_moves_window_to_front() {
        let pending = vec![0, 1, 2, 3, 4, 5];
        let window = vec![3, 4];
        assert_eq!(reorder_pending(&pending, &window), vec![3, 4, 0, 1, 2, 5]);
    }

    #[test]
    fn reorder_ignores_absent_items() {
        let pending = vec![0, 1, 2];
        let window = vec![7, 1];
        assert_eq!(reorder_pending(&pending, &window), vec![1, 0, 2]);
    }

    #[test]
    fn take_next_marks_in_progress() {
        let q = DownloadPriorityState::new();
        q.reinitialize(3, 0);
        assert_eq!(q.take_next(), Some(0));
        assert_eq!(q.take_next(), Some(1));
        assert_eq!(q.in_progress_count(), 2);
        assert_eq!(q.pending_snapshot(), vec![2]);
    }

    #[test]
    fn prioritize_inserts_at_head() {
        let q = DownloadPriorityState::new();
        q.reinitialize(6, 0);
        q.prioritize_window(4, 2);
        assert_eq!(q.pending_snapshot(), vec![4, 5, 0, 1, 2, 3]);
        assert_eq!(q.take_next(), Some(4));
    }

    #[test]
    fn prioritize_ignores_in_progress() {
        let q = DownloadPriorityState::new();
        q.reinitialize(3, 0);
        assert_eq!(q.take_next(), Some(0));
        q.prioritize_segment(0);
        // 0 在途，不能重复插队
        assert_eq!(q.pending_snapshot(), vec![1, 2]);
        assert_eq!(q.take_next(), Some(1));
    }

    #[test]
    fn skipped_never_returns() {
        let q = DownloadPriorityState::new();
        q.reinitialize(3, 0);
        assert_eq!(q.take_next(), Some(0));
        q.mark_skipped(0);
        assert_eq!(q.take_next(), Some(1));
        q.prioritize_segment(0);
        assert_eq!(q.pending_snapshot(), vec![2]);
    }

    #[test]
    fn requeue_restores_cancelled_work() {
        let q = DownloadPriorityState::new();
        q.reinitialize(2, 0);
        assert_eq!(q.take_next(), Some(0));
        q.requeue(0);
        assert_eq!(q.in_progress_count(), 0);
        assert_eq!(q.pending_snapshot(), vec![0, 1]);
    }

    #[test]
    fn drained_only_when_nothing_left() {
        let q = DownloadPriorityState::new();
        q.reinitialize(1, 0);
        assert!(!q.is_drained());
        assert_eq!(q.take_next(), Some(0));
        // 有在途任务时不算 drain
        assert!(!q.is_drained());
        q.mark_completed(0);
        assert!(q.is_drained());
    }

    #[tokio::test]
    async fn async_take_wakes_on_prioritize() {
        let q = DownloadPriorityState::new();
        q.reinitialize(2, 0);
        assert_eq!(q.take_next(), Some(0));
        let waiter = {
            let q = q.clone();
            tokio::spawn(async move { q.take_next_async().await })
        };
        // 队列里还有 1，立即返回
        assert_eq!(waiter.await.unwrap(), Some(1));
        // 在途的 0 还没完成 → 队列未排空，不能返回 None
        q.mark_completed(1);
        q.mark_completed(0);
        assert!(q.is_drained());
        assert_eq!(q.take_next_async().await, None);
    }

    #[test]
    fn window_is_recorded() {
        let q = DownloadPriorityState::new();
        q.reinitialize(10, 0);
        q.prioritize_window(6, PLAYBACK_PRIORITY_WINDOW_SIZE);
        assert_eq!(q.window(), vec![6, 7, 8, 9]);
        assert_eq!(q.pending_snapshot()[..4], [6, 7, 8, 9]);
    }
}
