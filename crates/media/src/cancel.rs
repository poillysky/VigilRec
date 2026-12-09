//! 可取消标志（比 `CancellationToken` 轻，够录制各层共用）。
//!
//! 放在 `media` 而不是 `capture`：私有协议 crate（`bigo` / `agora`）也要用它，
//! 而它们不能反向依赖 L3 的 `capture`。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::Notify;

/// 可取消标志：一个原子布尔 + 一个唤醒器。
#[derive(Debug, Clone, Default)]
pub struct CancelFlag {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelFlag {
    /// 新建未取消。
    pub fn new() -> Self {
        Self::default()
    }

    /// 触发取消并唤醒所有等待者。
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// 是否已取消。
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// 等待取消（供 `select!` 使用）。
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        // 先注册再复查，避免「注册前已取消」丢事件
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}
