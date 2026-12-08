//! 下载限速与超时（对齐 `docs/2-分层设计/09-L2.5收流协议适配层.md` §6.5.1）。
//!
//! 两个独立设施：
//! - `DownloadRateLimiter`：**按字节预约未来时刻**的令牌桶。不是「每秒补 N 个令牌」，
//!   而是每请求算「这批字节要多久传完、排在队尾何时能开始」，多 worker 天然公平排队；
//! - `DownloadTimeouts`：metadata / segment / mp4 三套独立超时，用原子量热更。
//!   分片卡死与取元数据卡死是两种病，共用一个全局超时会互相误杀。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};

/// 取元数据（清单 / 探测）的默认超时（秒）。
pub const DEFAULT_METADATA_TIMEOUT_SECS: u64 = 5;
/// 单个媒体分片的默认超时（秒）。5 分钟足够慢链路传完一片，又能兜住卡死。
pub const DEFAULT_SEGMENT_TIMEOUT_SECS: u64 = 5 * 60;
/// 整文件（MP4 直链）的默认超时（秒）。
pub const DEFAULT_MP4_TIMEOUT_SECS: u64 = 60 * 60;

/// 三套独立超时（秒），可在运行期热更。
///
/// 用 `Arc<Inner>` + 原子量：克隆成本低，热更立即对所有 worker 生效，
/// 不必把超时参数穿透到每个下载函数的签名里。
#[derive(Debug, Clone)]
pub struct DownloadTimeouts {
    inner: Arc<TimeoutsInner>,
}

#[derive(Debug)]
struct TimeoutsInner {
    metadata: AtomicU64,
    segment: AtomicU64,
    mp4: AtomicU64,
}

impl Default for DownloadTimeouts {
    fn default() -> Self {
        Self::new(
            DEFAULT_METADATA_TIMEOUT_SECS,
            DEFAULT_SEGMENT_TIMEOUT_SECS,
            DEFAULT_MP4_TIMEOUT_SECS,
        )
    }
}

impl DownloadTimeouts {
    /// 新建。
    pub fn new(metadata_secs: u64, segment_secs: u64, mp4_secs: u64) -> Self {
        Self {
            inner: Arc::new(TimeoutsInner {
                metadata: AtomicU64::new(metadata_secs.max(1)),
                segment: AtomicU64::new(segment_secs.max(1)),
                mp4: AtomicU64::new(mp4_secs.max(1)),
            }),
        }
    }

    /// 热更三套超时。
    pub fn set(&self, metadata_secs: u64, segment_secs: u64, mp4_secs: u64) {
        self.inner
            .metadata
            .store(metadata_secs.max(1), Ordering::Relaxed);
        self.inner
            .segment
            .store(segment_secs.max(1), Ordering::Relaxed);
        self.inner.mp4.store(mp4_secs.max(1), Ordering::Relaxed);
    }

    /// 当前三套超时（秒）。
    pub fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.inner.metadata.load(Ordering::Relaxed),
            self.inner.segment.load(Ordering::Relaxed),
            self.inner.mp4.load(Ordering::Relaxed),
        )
    }

    /// 元数据超时。
    pub fn metadata(&self) -> Duration {
        Duration::from_secs(self.inner.metadata.load(Ordering::Relaxed))
    }

    /// 分片超时。
    pub fn segment(&self) -> Duration {
        Duration::from_secs(self.inner.segment.load(Ordering::Relaxed))
    }

    /// 整文件超时。
    pub fn mp4(&self) -> Duration {
        Duration::from_secs(self.inner.mp4.load(Ordering::Relaxed))
    }
}

/// 令牌桶内部状态。
#[derive(Debug)]
struct LimitState {
    /// 限速（KiB/s），0 = 不限速。
    limit_kbps: u64,
    /// 队列尾可开始传输的时刻。
    next_available_at: Instant,
}

/// 按字节预约的下载限速器。
///
/// 语义：调用 `wait_for_bytes(n)` 时，先在时间轴上为这 n 字节「预约」一段传输窗口，
/// 等到窗口起点才放行。这样 N 个 worker 并发时不会同时开闸把带宽打满，
/// 而是按到达顺序排成一列，公平且可取消。
#[derive(Debug, Clone)]
pub struct DownloadRateLimiter {
    state: Arc<Mutex<LimitState>>,
    notify: Arc<Notify>,
}

impl DownloadRateLimiter {
    /// 新建（`limit_kbps=0` 表示不限速）。
    pub fn new(limit_kbps: u64) -> Self {
        Self {
            state: Arc::new(Mutex::new(LimitState {
                limit_kbps,
                next_available_at: Instant::now(),
            })),
            notify: Arc::new(Notify::new()),
        }
    }

    /// 热更限速并唤醒所有等待者重新计算。
    pub async fn set_limit_kbps(&self, limit_kbps: u64) {
        let mut st = self.state.lock().await;
        st.limit_kbps = limit_kbps;
        st.next_available_at = Instant::now();
        drop(st);
        self.notify.notify_waiters();
    }

    /// 当前限速（KiB/s）。
    pub async fn limit_kbps(&self) -> u64 {
        self.state.lock().await.limit_kbps
    }

    /// 为 `byte_count` 字节预约带宽，必要时等待。
    ///
    /// 返回 `false` 表示被取消（调用方应中止下载）。
    pub async fn wait_for_bytes(&self, byte_count: usize, cancel: &CancelFlag) -> bool {
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            let notified = self.notify.notified();
            let wait = {
                let mut st = self.state.lock().await;
                reserve_delay(&mut st, byte_count, Instant::now())
            };
            if wait.is_zero() {
                return true;
            }
            tokio::select! {
                _ = cancel.cancelled() => return false,
                _ = tokio::time::sleep(wait) => return true,
                _ = notified => {}
            }
        }
    }
}

/// 计算并预占一段传输窗口，返回需要等待多久。
///
/// 关键：`next_available_at` 只在**真的传了字节**时前进，`limit=0`/`byte=0` 时重置到 now
/// （不限速就不该留下历史欠账，否则解除限速后还要空等）。
fn reserve_delay(st: &mut LimitState, byte_count: usize, now: Instant) -> Duration {
    if st.limit_kbps == 0 || byte_count == 0 {
        st.next_available_at = now;
        return Duration::ZERO;
    }
    let bytes_per_second = st.limit_kbps.saturating_mul(1024);
    if bytes_per_second == 0 {
        st.next_available_at = now;
        return Duration::ZERO;
    }
    let transfer_nanos =
        (byte_count as u128).saturating_mul(1_000_000_000u128) / bytes_per_second as u128;
    let transfer = Duration::from_nanos(transfer_nanos.min(u64::MAX as u128) as u64);
    let start_at = st.next_available_at.max(now);
    let ready_at = start_at + transfer;
    st.next_available_at = ready_at;
    ready_at.saturating_duration_since(now)
}

/// 可取消标志（比 CancellationToken 轻，够本 crate 用）。
#[derive(Debug, Clone, Default)]
pub struct CancelFlag {
    flag: Arc<std::sync::atomic::AtomicBool>,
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::float_cmp)]
mod tests {
    use super::*;

    #[test]
    fn timeouts_are_independent_and_hot_swappable() {
        let t = DownloadTimeouts::default();
        assert_eq!(t.metadata(), Duration::from_secs(5));
        assert_eq!(t.segment(), Duration::from_secs(300));
        assert_eq!(t.mp4(), Duration::from_secs(3600));
        t.set(9, 90, 900);
        assert_eq!(t.snapshot(), (9, 90, 900));
        assert_eq!(t.metadata(), Duration::from_secs(9));
        // 0 会被钳到 1：0 秒超时等于永远失败
        t.set(0, 0, 0);
        assert_eq!(t.snapshot(), (1, 1, 1));
        // 克隆共享同一份状态（热更对老克隆生效）
        let c = t.clone();
        t.set(7, 70, 700);
        assert_eq!(c.segment(), Duration::from_secs(70));
    }

    #[test]
    fn zero_limit_never_waits() {
        let mut st = LimitState {
            limit_kbps: 0,
            next_available_at: Instant::now() - Duration::from_secs(60),
        };
        let now = Instant::now();
        assert_eq!(reserve_delay(&mut st, 1 << 20, now), Duration::ZERO);
        assert_eq!(st.next_available_at, now, "不限速应重置欠账");
        assert_eq!(reserve_delay(&mut st, 0, now), Duration::ZERO);
    }

    #[test]
    fn reservation_queues_bytes_on_one_timeline() {
        // 100 KiB/s，一次传 100 KiB 需要 1s
        let now = Instant::now();
        let mut st = LimitState {
            limit_kbps: 100,
            next_available_at: now,
        };
        // 第一笔也要等满自己的传输时间（睡完再发，这就是节流本身）
        let first = reserve_delay(&mut st, 100 * 1024, now);
        assert_eq!(first, Duration::from_secs(1));
        // 第二笔排在 1s 起点之后，再花 1s 传完 → 2s
        let second = reserve_delay(&mut st, 100 * 1024, now);
        assert_eq!(second, Duration::from_secs(2));
        // 第三笔 → 3s
        let third = reserve_delay(&mut st, 100 * 1024, now);
        assert_eq!(third, Duration::from_secs(3));
    }

    #[test]
    fn small_chunks_share_one_second() {
        let now = Instant::now();
        let mut st = LimitState {
            limit_kbps: 100,
            next_available_at: now,
        };
        // 4 笔 25 KiB = 100 KiB，应全部落在同一秒内且逐步递增
        let a = reserve_delay(&mut st, 25 * 1024, now);
        let b = reserve_delay(&mut st, 25 * 1024, now);
        let c = reserve_delay(&mut st, 25 * 1024, now);
        let d = reserve_delay(&mut st, 25 * 1024, now);
        assert_eq!(a, Duration::from_millis(250));
        assert_eq!(b, Duration::from_millis(500));
        assert_eq!(c, Duration::from_millis(750));
        assert_eq!(d, Duration::from_secs(1));
    }

    #[tokio::test]
    async fn wait_returns_immediately_without_limit() {
        let l = DownloadRateLimiter::new(0);
        let c = CancelFlag::new();
        assert!(l.wait_for_bytes(1 << 20, &c).await);
        assert_eq!(l.limit_kbps().await, 0);
    }

    #[tokio::test]
    async fn wait_is_cancellable() {
        let l = DownloadRateLimiter::new(1024); // 1024 KiB/s，1 KiB 只需 1ms
        let c = CancelFlag::new();
        // 先占一个窗口，让下一次必须排到后面
        assert!(l.wait_for_bytes(1024, &c).await);
        let c2 = c.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            c2.cancel();
        });
        let t0 = Instant::now();
        assert!(!l.wait_for_bytes(1024 * 1024, &c).await, "应被取消");
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "取消必须立刻生效，不能等满窗口"
        );
    }

    #[tokio::test]
    async fn set_limit_resets_backlog() {
        let l = DownloadRateLimiter::new(1);
        let c = CancelFlag::new();
        assert!(l.wait_for_bytes(1024, &c).await); // 预约 1 秒窗口
        l.set_limit_kbps(0).await; // 解除限速
        let t0 = Instant::now();
        assert!(l.wait_for_bytes(1024 * 100, &c).await);
        assert!(
            t0.elapsed() < Duration::from_millis(100),
            "解除限速应立即放行"
        );
    }

    #[tokio::test]
    async fn cancel_flag_is_observable() {
        let c = CancelFlag::new();
        assert!(!c.is_cancelled());
        c.cancel();
        assert!(c.is_cancelled());
        // cancelled() 在已取消时立即返回
        tokio::time::timeout(Duration::from_millis(50), c.cancelled())
            .await
            .expect("已取消应立即返回");
    }
}
