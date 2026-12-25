//! 任务注册表：所有长生命周期 `tokio` 任务都必须从这里出发。
//!
//! # 为什么不能裸 `tokio::spawn`
//!
//! 裸 spawn 返回的 `JoinHandle` 一旦被丢弃，任务就彻底脱离掌控：
//!
//! 1. **退出时数不清**：进程收到 SIGTERM 后，我们只能等自己记得住的那几个句柄，
//!    记不住的任务要么被 runtime 直接砍掉（写了一半的分片），要么把进程拖住。
//! 2. **出问题查不到**：日志里只有一个 `JoinHandle`，没有名字，现场无法回答
//!    「这条 warn 是谁打的」「关闭时还剩几个任务」。
//! 3. **panic 静默**：任务 panic 只会让句柄返回 `Err`，没人 await 就等于没人知道。
//!
//! 所以这里提供 [`TaskSet`]：命名、登记、可枚举、可等待、可中止。规则见
//! `docs/01-架构分层与跨层契约.md` §8「任务与锁」。
//!
//! # 三种用法
//!
//! ```ignore
//! // 1. 进程级常驻任务（调度、磁盘循环、采样）——退出时要能枚举出来
//! let tasks = TaskSet::process_global();
//! let handle = tasks.spawn("scheduler", async move { sched.run(cancel).await });
//!
//! // 2. 房间级任务——用独立 TaskSet 便于整组收尾
//! let room_tasks = TaskSet::new(format!("room:{room_id}"));
//! room_tasks.spawn("part-bridge", async move { ... });
//!
//! // 3. 关闭：先 cancel，再等，超时才 abort
//! let outcome = room_tasks.shutdown(Duration::from_secs(20)).await;
//! ```
//!
//! # 取消语义
//!
//! [`TaskSet::shutdown`] 先拉 `cancel` 标志（任务可用 [`TaskSet::cancelled`] 观察），
//! 再按**总预算**等待全部任务结束；预算耗尽的任务会被 `abort`（丢弃其 future）。
//! 录制写盘路径不要依赖 `abort`，要先走自己的 `CancelFlag` 让写线程 flush，
//! 最后才用本表的 `shutdown` 兜底。

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinHandle};

/// 一个已登记任务的快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskInfo {
    /// 所属任务集（进程 / 房间）。
    pub group: String,
    /// 任务名（同一组内可重名，如多个 `part-bridge`）。
    pub name: String,
    /// 组内自增 id，用于区分同名任务。
    pub id: u64,
    /// 已运行时长（毫秒，单调时钟）。
    pub age_ms: u64,
}

/// 关闭结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownOutcome {
    /// 在预算内正常结束的任务数。
    pub finished: usize,
    /// 超预算被中止的任务名。
    pub aborted: Vec<String>,
    /// 实际耗时（毫秒）。
    pub elapsed_ms: u64,
}

impl ShutdownOutcome {
    /// 是否全部任务在预算内退出（没有任务被强行中止）。
    pub fn is_clean(&self) -> bool {
        self.aborted.is_empty()
    }
}

/// 单个任务的登记信息。放在 `Arc` 里，因为关闭流程会先取出快照再逐个等待。
struct Entry {
    name: String,
    started: std::time::Instant,
    /// `tokio::spawn` 之后才拿得到，用 `Mutex<Option>` 补写。
    abort: Mutex<Option<AbortHandle>>,
    /// 完成信号：任务结束（含 panic）时发送端被丢弃，接收端立刻 `Err`。
    done: Mutex<Option<oneshot::Receiver<()>>>,
}

struct Inner {
    group: String,
    cancel: Cancelled,
    next_id: AtomicU64,
    tasks: Mutex<BTreeMap<u64, Arc<Entry>>>,
    closed: AtomicBool,
    spawned: AtomicU64,
    /// `shutdown` 串行化：并发调用者等前一个结束，避免「第二个看着空表立刻
    /// 返回 clean」而任务其实还在跑。
    shutdown_lock: tokio::sync::Mutex<()>,
    /// 有任务结束（含 panic/abort）时 notify_waiters，让 shutdown 的等待能被唤醒。
    task_done: tokio::sync::Notify,
}

/// 极简取消标志（与 `media::CancelFlag` 同语义，避免 Infra 之间互相依赖）。
struct Cancelled {
    flag: AtomicBool,
    notify: tokio::sync::Notify,
}

impl Cancelled {
    fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    async fn wait(&self) {
        if self.is_cancelled() {
            return;
        }
        // 先注册再复查，避免「注册前已取消」丢唤醒。
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// 任务退出时把自己从登记表摘掉（正常结束、panic、被 abort 都会走到 Drop）。
struct TaskGuard {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.inner.tasks.lock().remove(&self.id);
        self.inner.task_done.notify_waiters();
    }
}

/// 任务集：一组共享取消标志与登记表的任务。
#[derive(Clone)]
pub struct TaskSet {
    inner: Arc<Inner>,
}

impl TaskSet {
    /// 建一个任务集并登记到全局表，`group` 只用于日志与枚举（如 `room:123`）。
    pub fn new(group: impl Into<String>) -> Self {
        let inner = Arc::new(Inner {
            group: group.into(),
            cancel: Cancelled::new(),
            next_id: AtomicU64::new(1),
            tasks: Mutex::new(BTreeMap::new()),
            closed: AtomicBool::new(false),
            spawned: AtomicU64::new(0),
            shutdown_lock: tokio::sync::Mutex::new(()),
            task_done: tokio::sync::Notify::new(),
        });
        let mut sets = registry().lock();
        // 顺手清理已消失的组，避免长跑进程里 Weak 越积越多。
        sets.retain(|w| w.strong_count() > 0);
        sets.push(Arc::downgrade(&inner));
        Self { inner }
    }

    /// 进程级任务集：常驻任务（调度、磁盘、采样、serve）统一挂这里。
    pub fn process_global() -> &'static TaskSet {
        static GLOBAL: OnceLock<TaskSet> = OnceLock::new();
        GLOBAL.get_or_init(|| TaskSet::new("process"))
    }

    /// 组名。
    pub fn group(&self) -> &str {
        &self.inner.group
    }

    /// 该组是否已被要求取消。
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancel.is_cancelled()
    }

    /// 任务集是否已进入停止阶段（已取消或已完成关闭）。
    ///
    /// 关闭收尾期间仍可能有任务在跑（如录制收尾触发滚动合并），新任务应先查
    /// 这里再决定是否 `spawn`，避免关闭后仍启动后台任务并刷告警。
    pub fn is_stopping(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst) || self.inner.cancel.is_cancelled()
    }

    /// 等该组被取消（供 `select!` 使用）。
    pub async fn cancelled(&self) {
        self.inner.cancel.wait().await;
    }

    /// 手动取消整个组（不等待结束）。
    pub fn cancel(&self) {
        self.inner.cancel.cancel();
    }

    /// 当前登记在册的任务数。
    pub fn active(&self) -> usize {
        self.inner.tasks.lock().len()
    }

    /// 累计已启动任务数（含已结束的），用于排障计数。
    pub fn spawned_total(&self) -> u64 {
        self.inner.spawned.load(Ordering::Relaxed)
    }

    /// 登记并启动一个任务，返回原样的 `JoinHandle`。
    ///
    /// 返回值保留 `JoinHandle<T>`：调用方仍然可以 `.await` 取结果或 `.abort()`，
    /// 迁就既有调用点；区别只是任务同时被登记，退出时数得清、叫得出名字。
    pub fn spawn<F>(&self, name: impl Into<String>, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let name = name.into();
        if self.inner.closed.load(Ordering::SeqCst) {
            tracing::warn!(
                group = %self.inner.group,
                task = %name,
                "任务集已关闭后仍有任务启动"
            );
        }
        self.inner.spawned.fetch_add(1, Ordering::Relaxed);

        let (done_tx, done_rx) = oneshot::channel();
        let entry = Arc::new(Entry {
            name: name.clone(),
            started: vigilrec_config::clock::mono(),
            abort: Mutex::new(None),
            done: Mutex::new(Some(done_rx)),
        });
        self.inner.tasks.lock().insert(id, Arc::clone(&entry));
        tracing::trace!(group = %self.inner.group, task = %name, id, "任务启动");

        let guard = TaskGuard {
            inner: Arc::clone(&self.inner),
            id,
        };
        let handle = tokio::spawn(async move {
            // `_done_tx` 必须活到 future 结束：它被丢弃就是「任务已结束」的信号。
            let _done_tx = done_tx;
            let _guard = guard;
            fut.await
        });
        // 任务可能已经跑完并自行摘除登记；此处补写只影响仍存活的那条。
        *entry.abort.lock() = Some(handle.abort_handle());
        handle
    }

    /// 当前任务快照（按 id 升序）。
    pub fn snapshot(&self) -> Vec<TaskInfo> {
        snapshot_of(&self.inner)
    }

    /// 取消并等待全部任务退出；超预算的任务被中止。
    ///
    /// 总预算是**整组共用**的（不是每个任务各一份），否则 64 个房间串行等待
    /// 会把关闭时间放大到不可接受。
    pub async fn shutdown(&self, timeout: Duration) -> ShutdownOutcome {
        let started = vigilrec_config::clock::mono();
        // 并发 shutdown：串行化，后来者等前一个真正结束（否则它看到 done 已被
        // 取走会「跳过所有任务」并返回 clean，可任务还在跑）。
        let _shutdown_guard = self.inner.shutdown_lock.lock().await;
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.cancel.cancel();

        let deadline = tokio::time::Instant::now() + timeout;
        let mut finished = 0usize;
        let mut aborted = Vec::new();
        loop {
            let entries: Vec<(u64, Arc<Entry>)> = {
                let tasks = self.inner.tasks.lock();
                tasks.iter().map(|(id, e)| (*id, Arc::clone(e))).collect()
            };
            if entries.is_empty() {
                break;
            }
            let mut awaited = 0usize;
            for (_id, entry) in entries {
                let Some(rx) = entry.done.lock().take() else {
                    // 已被另一处等待取走（重复 shutdown），视为已处理。
                    continue;
                };
                awaited += 1;
                match tokio::time::timeout_at(deadline, rx).await {
                    // 发送端主动发送或直接丢弃（panic / abort）都算结束。
                    Ok(_) => finished += 1,
                    Err(_) => {
                        if let Some(handle) = entry.abort.lock().take() {
                            handle.abort();
                        }
                        tracing::warn!(
                            group = %self.inner.group,
                            task = %entry.name,
                            "任务未在关闭预算内退出，已中止"
                        );
                        aborted.push(entry.name.clone());
                    }
                }
            }
            // 超预算/无新进展：退出等待。否则再扫一遍，接住 shutdown 启动或
            // 等待期间新 spawn 登记的任务（上一轮快照可能漏掉它们）。
            if !aborted.is_empty() || awaited == 0 {
                break;
            }
        }
        if !aborted.is_empty() {
            // abort 是异步的：等被中止的任务真正退出（登记表清空）再返回，
            // 最多再给 200ms；否则「已中止」只代表发出了 abort。
            let grace = tokio::time::Instant::now() + Duration::from_millis(200);
            loop {
                let notified = self.inner.task_done.notified();
                if self.inner.tasks.lock().is_empty() || tokio::time::Instant::now() >= grace {
                    break;
                }
                let _ = tokio::time::timeout_at(grace, notified).await;
            }
        }

        ShutdownOutcome {
            finished,
            aborted,
            elapsed_ms: started.elapsed().as_millis() as u64,
        }
    }
}

/// 全局枚举：所有仍存活任务集里的所有任务。
///
/// 这是「进程退出可枚举所有在跑任务」的实现点——关闭流程打一条日志就能看到
/// 到底还剩什么，而不用逐个句柄排查。
pub fn all_tasks() -> Vec<TaskInfo> {
    let inners: Vec<Arc<Inner>> = {
        let sets = registry().lock();
        sets.iter().filter_map(Weak::upgrade).collect()
    };
    let mut out: Vec<TaskInfo> = inners.iter().flat_map(snapshot_of).collect();
    out.sort_by(|a, b| (&a.group, a.id).cmp(&(&b.group, b.id)));
    out
}

fn snapshot_of(inner: &Arc<Inner>) -> Vec<TaskInfo> {
    let tasks = inner.tasks.lock();
    let mut out: Vec<TaskInfo> = tasks
        .iter()
        .map(|(id, e)| TaskInfo {
            group: inner.group.clone(),
            name: e.name.clone(),
            id: *id,
            age_ms: e.started.elapsed().as_millis() as u64,
        })
        .collect();
    out.sort_by_key(|t| t.id);
    out
}

fn registry() -> &'static Mutex<Vec<Weak<Inner>>> {
    static REG: OnceLock<Mutex<Vec<Weak<Inner>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Vec::new()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spawn_registers_then_removes() {
        let set = TaskSet::new("t-register");
        let (tx, rx) = oneshot::channel::<()>();
        let handle = set.spawn("worker", async move {
            let _ = rx.await;
        });
        assert_eq!(set.active(), 1);
        assert_eq!(set.spawned_total(), 1);
        assert!(set.snapshot().iter().any(|t| t.name == "worker"));
        tx.send(()).unwrap();
        handle.await.unwrap();
        assert_eq!(set.active(), 0, "任务结束后必须自动摘除");
    }

    #[tokio::test]
    async fn spawn_returns_output() {
        let set = TaskSet::new("t-output");
        let handle = set.spawn("answer", async { 7u32 });
        assert_eq!(handle.await.unwrap(), 7);
        assert_eq!(set.active(), 0);
    }

    #[tokio::test]
    async fn shutdown_waits_for_cooperative_tasks() {
        let set = TaskSet::new("t-coop");
        let (tx, rx) = oneshot::channel::<()>();
        set.spawn("stoppable", async move {
            let _ = rx.await;
        });
        // 关闭预算内由别的任务放行，属于正常退出而不是中止。
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = tx.send(());
        });
        let out = set.shutdown(Duration::from_millis(500)).await;
        assert!(out.is_clean(), "应正常结束：{out:?}");
        assert_eq!(out.finished, 1);
        assert_eq!(set.active(), 0);
    }

    #[tokio::test]
    async fn shutdown_aborts_stuck_task() {
        let set = TaskSet::new("t-stuck");
        set.spawn("stuck", async {
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let out = set.shutdown(Duration::from_millis(30)).await;
        assert!(!out.is_clean());
        assert_eq!(out.aborted, vec!["stuck".to_string()]);
        assert!(out.elapsed_ms < 1_000, "超时预算不能被串行放大");
        assert_eq!(set.active(), 0, "被中止的任务也要摘除登记");
    }

    #[tokio::test]
    async fn shutdown_catches_task_spawned_while_waiting() {
        let set = TaskSet::new("t-late-spawn");
        let (tx, rx) = oneshot::channel::<()>();
        set.spawn("first", async move {
            let _ = rx.await;
        });
        let s2 = set.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            s2.spawn("late", async {
                tokio::time::sleep(Duration::from_millis(20)).await;
            });
            let _ = tx.send(());
        });
        let out = set.shutdown(Duration::from_millis(500)).await;
        assert!(out.is_clean(), "应等到晚启动的任务也正常结束：{out:?}");
        assert_eq!(out.finished, 2);
        assert_eq!(set.active(), 0);
    }

    #[tokio::test]
    async fn panic_does_not_leak_entry() {
        let set = TaskSet::new("t-panic");
        let handle = set.spawn("boom", async {
            panic!("故意 panic");
        });
        assert!(handle.await.is_err());
        assert_eq!(set.active(), 0);
    }

    #[tokio::test]
    async fn cancel_wakes_awaiters() {
        let set = TaskSet::new("t-cancel");
        let waiter = {
            let s = set.clone();
            tokio::spawn(async move {
                s.cancelled().await;
                s.is_cancelled()
            })
        };
        assert!(!set.is_cancelled());
        set.cancel();
        assert!(waiter.await.unwrap());
    }

    #[tokio::test]
    async fn all_tasks_enumerates_every_group() {
        let a = TaskSet::new("t-enum-a");
        let b = TaskSet::new("t-enum-b");
        let (tx_a, rx_a) = oneshot::channel::<()>();
        let (tx_b, rx_b) = oneshot::channel::<()>();
        a.spawn("a-worker", async move {
            let _ = rx_a.await;
        });
        b.spawn("b-worker", async move {
            let _ = rx_b.await;
        });

        let listed: Vec<(String, String)> = all_tasks()
            .into_iter()
            .filter(|t| t.group.starts_with("t-enum-"))
            .map(|t| (t.group, t.name))
            .collect();
        assert!(
            listed.contains(&("t-enum-a".to_string(), "a-worker".to_string())),
            "{listed:?}"
        );
        assert!(
            listed.contains(&("t-enum-b".to_string(), "b-worker".to_string())),
            "{listed:?}"
        );

        let _ = tx_a.send(());
        let _ = tx_b.send(());
        assert!(a.shutdown(Duration::from_millis(200)).await.is_clean());
        assert!(b.shutdown(Duration::from_millis(200)).await.is_clean());
    }

    #[test]
    fn shutdown_outcome_clean_flag() {
        let clean = ShutdownOutcome {
            finished: 2,
            aborted: Vec::new(),
            elapsed_ms: 3,
        };
        assert!(clean.is_clean());
        let dirty = ShutdownOutcome {
            finished: 0,
            aborted: vec!["x".into()],
            elapsed_ms: 3,
        };
        assert!(!dirty.is_clean());
    }
}
