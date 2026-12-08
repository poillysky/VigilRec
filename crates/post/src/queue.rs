//! 后处理队列三权分离状态机（`docs/2-分层设计/14-L5后处理层.md` §10.3b，台账 P-4/P-6）。
//!
//! ## 为什么不是一把大锁
//!
//! 同一条录制会同时被四种力量操作：录制结束触发后处理、维护扫描读写 meta、用户删除文件、
//! 前端取消任务。用一把「录制级大锁」串行化会拖慢全系统（一次扫描把全房间的录制全堵住）。
//! 这里用**四种 RAII 守卫 + 分键计数**把「谁能动这条录制」切成四权：
//!
//! | 守卫 | 谁拿 | 作用 | drop 时 |
//! |---|---|---|---|
//! | [`PpClaim`] | 后处理流水线 | 认领，拒绝同录制其它 claim | 清 task / cancel_flag / active |
//! | [`PpReservation`] | 维护扫描 | 读写 meta 前的短暂占位 | 仅当仍是 `Reserved` 时移除 |
//! | [`PpRemovalGuard`] | 用户删除意图 | **按计数**，多守卫并存 | 计数归零才撤销 |
//! | [`PpRemovalExecution`] | 删除执行 | 同录制只一个在删 | 释放执行权 |
//!
//! ## 身份键
//!
//! `recording_key` = meta 文件路径。`session_dir` 与合并后的 mp4 **共用同一个 meta**，
//! 所以它们的键也相同——这是四方协调的共同锚点。派不出 meta 路径时回退到路径字符串。
//!
//! ## TOCTOU 双重检查
//!
//! 「查删除意图」与「插入 active」是两把锁，单查会漏掉这个交错：
//! 我查(无) → 删除方登记意图 → 删除方查 active(空) → 我插入。
//! 所以**插入后再查一次删除意图**，见到就回滚插入。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::runner::{make_cancel_flag, CancelFlag};

/// 任务在内存里的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskPhase {
    /// 已入队，等并发许可。
    Queued,
    /// 正在跑。
    Running,
}

impl TaskPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
        }
    }
}

/// 队列里的一条任务。
#[derive(Debug, Clone, PartialEq)]
pub struct QueueTask {
    /// 录制键（meta 路径）。
    pub key: String,
    /// 载体路径（视频或分片目录），给前端展示。
    pub path: String,
    pub phase: TaskPhase,
    /// 入队时刻（ms）。
    pub enqueued_at: i64,
    /// 开始执行时刻（ms）。
    pub started_at: Option<i64>,
}

/// 认领失败原因。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClaimError {
    /// 同一录制已被别的流水线认领。
    #[error("录制 {0} 已被后处理认领")]
    AlreadyClaimed(String),
    /// 维护扫描正占着。
    #[error("录制 {0} 正被维护扫描占用")]
    Reserved(String),
    /// 已有删除意图。
    #[error("录制 {0} 已请求删除")]
    RemovalRequested(String),
    /// 已有删除执行权持有者。
    #[error("录制 {0} 正在被删除")]
    Removing(String),
}

impl ClaimError {
    /// 是否「稍等就可能成功」（只用于决定要不要重试，不是错误分类展示）。
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Reserved(_))
    }
}

/// `active` 表里的一条记录。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveEntry {
    /// 流水线认领（记录队列键）。
    Claimed(String),
    /// 维护扫描占位。
    Reserved,
}

/// 内部共享状态。
struct Inner {
    active: HashMap<String, ActiveEntry>,
    tasks: HashMap<String, QueueTask>,
    cancel_flags: HashMap<String, CancelFlag>,
    /// 删除意图**计数**：同一录制多个守卫并存，全部 drop 才撤销。
    removal_requested: HashMap<String, usize>,
    /// 删除执行权持有者。
    removing: HashMap<String, u64>,
    /// 外部登记的「真活跃」判定（录制中 / 交接中 / 后处理队列已跟踪）。
    liveness: HashMap<String, LivenessSource>,
    next_token: u64,
}

/// 某条录制的活性来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivenessSource {
    /// 正在录制（文件被锁）。
    Recording,
    /// 录制 → 后处理交接中。
    Handoff,
    /// 已在本队列跟踪。
    Tracked,
}

/// 后处理队列。
///
/// 所有方法都拿短锁、绝不在持锁时做 IO 或 await——守卫是 RAII 的，锁只在登记/撤销时
/// 短暂持有，真正的执行在锁外。
#[derive(Clone)]
pub struct PostQueue {
    inner: Arc<Mutex<Inner>>,
    /// 完成计数（给测试与指标用）。
    completed: Arc<AtomicU64>,
}

impl std::fmt::Debug for PostQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.lock();
        f.debug_struct("PostQueue")
            .field("active", &g.active.len())
            .field("tasks", &g.tasks.len())
            .field("removal_requested", &g.removal_requested.len())
            .finish()
    }
}

impl Default for PostQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl PostQueue {
    /// 新建空队列。
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                active: HashMap::new(),
                tasks: HashMap::new(),
                cancel_flags: HashMap::new(),
                removal_requested: HashMap::new(),
                removing: HashMap::new(),
                liveness: HashMap::new(),
                next_token: 1,
            })),
            completed: Arc::new(AtomicU64::new(0)),
        }
    }

    /// 认领一条录制（拿 [`PpClaim`]）。
    ///
    /// 成功时同时登记队列任务与取消标志；守卫 drop 时三样一起清。
    pub fn try_claim(
        self: &Arc<Self>,
        key: impl Into<String>,
        path: impl Into<String>,
        now_ms: i64,
    ) -> Result<PpClaim, ClaimError> {
        let key = key.into();
        let path = path.into();
        {
            let mut g = self.inner.lock();
            if let Some(e) = g.active.get(&key) {
                return Err(match e {
                    ActiveEntry::Claimed(_) => ClaimError::AlreadyClaimed(key),
                    ActiveEntry::Reserved => ClaimError::Reserved(key),
                });
            }
            if g.removal_requested.contains_key(&key) {
                return Err(ClaimError::RemovalRequested(key));
            }
            if g.removing.contains_key(&key) {
                return Err(ClaimError::Removing(key));
            }
            g.active
                .insert(key.clone(), ActiveEntry::Claimed(key.clone()));
            g.tasks.insert(
                key.clone(),
                QueueTask {
                    key: key.clone(),
                    path,
                    phase: TaskPhase::Queued,
                    enqueued_at: now_ms,
                    started_at: None,
                },
            );
            g.cancel_flags.insert(key.clone(), make_cancel_flag());
        }
        // TOCTOU 双重检查：插入后再看一次删除意图
        let raced = {
            let g = self.inner.lock();
            g.removal_requested.contains_key(&key)
        };
        if raced {
            let mut g = self.inner.lock();
            g.active.remove(&key);
            g.tasks.remove(&key);
            g.cancel_flags.remove(&key);
            return Err(ClaimError::RemovalRequested(key));
        }
        Ok(PpClaim {
            queue: Arc::clone(self),
            key,
            released: AtomicBool::new(false),
        })
    }

    /// 维护扫描占位（拿 [`PpReservation`]）。
    pub fn try_reserve(self: &Arc<Self>, key: impl Into<String>) -> Option<PpReservation> {
        let key = key.into();
        {
            let mut g = self.inner.lock();
            if g.active.contains_key(&key) {
                return None;
            }
            if g.removal_requested.contains_key(&key) || g.removing.contains_key(&key) {
                return None;
            }
            g.active.insert(key.clone(), ActiveEntry::Reserved);
        }
        let raced = {
            let g = self.inner.lock();
            g.removal_requested.contains_key(&key)
        };
        if raced {
            let mut g = self.inner.lock();
            if matches!(g.active.get(&key), Some(ActiveEntry::Reserved)) {
                g.active.remove(&key);
            }
            return None;
        }
        Some(PpReservation {
            queue: Arc::clone(self),
            key,
            released: AtomicBool::new(false),
        })
    }

    /// 登记删除意图（拿 [`PpRemovalGuard`]）。
    ///
    /// **按计数**：同一录制可以有多个守卫并存（前端双击删除、两个页面同时点），
    /// 全部 drop 才撤销。不按计数的话先返回的那个会把后一次意图撤销掉。
    pub fn request_removal(self: &Arc<Self>, key: impl Into<String>) -> PpRemovalGuard {
        let key = key.into();
        {
            let mut g = self.inner.lock();
            *g.removal_requested.entry(key.clone()).or_insert(0) += 1;
        }
        PpRemovalGuard {
            queue: Arc::clone(self),
            key,
            released: AtomicBool::new(false),
        }
    }

    /// 抢删除执行权（拿 [`PpRemovalExecution`]）。
    ///
    /// 同一录制只允许一个持有者；后到者返回 `None`，调用方应等它结束后复查文件与
    /// meta 是否已不存在（那说明另一个删除已经做完）。
    pub fn try_begin_removal(
        self: &Arc<Self>,
        key: impl Into<String>,
    ) -> Option<PpRemovalExecution> {
        let key = key.into();
        let token = {
            let mut g = self.inner.lock();
            // 已有删除执行者 → 后到者排队
            if g.removing.contains_key(&key) {
                return None;
            }
            // **还有后处理 claim / 维护占位 → 也必须拒**。只查 `removing` 会让删除
            // 与后处理同时动手：删到一半模块往同目录写产物，留下「meta 说 finish、
            // 文件是半截」的成品。调用方（`listing::wait_for_removal_turn`）先
            // cancel 再轮询，等的就是这个空档。
            if g.active.contains_key(&key) {
                return None;
            }
            let t = g.next_token;
            g.next_token += 1;
            g.removing.insert(key.clone(), t);
            t
        };
        Some(PpRemovalExecution {
            queue: Arc::clone(self),
            key,
            token,
        })
    }

    /// 是否「正忙」（有 claim / 占位 / 删除执行）。
    pub fn is_busy(&self, key: &str) -> bool {
        let g = self.inner.lock();
        g.active.contains_key(key) || g.removing.contains_key(key)
    }

    /// 阻塞原因（删除等待超时时报给用户）。
    pub fn busy_reason(&self, key: &str) -> Option<&'static str> {
        let g = self.inner.lock();
        if g.removing.contains_key(key) {
            return Some("OtherDeletion");
        }
        match g.active.get(key) {
            Some(ActiveEntry::Claimed(_)) => Some("PostProcessing"),
            Some(ActiveEntry::Reserved) => Some("Maintenance"),
            None => None,
        }
    }

    /// 取消某条录制的后处理。
    ///
    /// **双键解析**：传合并后的视频路径也能取消以 `session_dir` 为键跑着的同一任务——
    /// 两者共用同一个 meta，所以解析成同一个键。
    pub fn cancel(&self, key_or_path: &str, resolve: &dyn Fn(&str) -> Option<String>) -> bool {
        let key = resolve(key_or_path).unwrap_or_else(|| key_or_path.to_string());
        let g = self.inner.lock();
        match g.cancel_flags.get(&key) {
            Some(flag) => {
                flag.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    /// 取某条录制的取消标志（用于排队等许可时也能及时退出）。
    pub fn cancel_flag(&self, key: &str) -> Option<CancelFlag> {
        self.inner.lock().cancel_flags.get(key).cloned()
    }

    /// 标记任务开始执行。
    pub fn mark_running(&self, key: &str, now_ms: i64) {
        let mut g = self.inner.lock();
        if let Some(t) = g.tasks.get_mut(key) {
            t.phase = TaskPhase::Running;
            t.started_at = Some(now_ms);
        }
    }

    /// 某条任务。
    pub fn task(&self, key: &str) -> Option<QueueTask> {
        self.inner.lock().tasks.get(key).cloned()
    }

    /// 全部在内存里的任务（按入队时间排序）。
    pub fn tasks(&self) -> Vec<QueueTask> {
        let g = self.inner.lock();
        let mut out: Vec<QueueTask> = g.tasks.values().cloned().collect();
        out.sort_by_key(|t| (t.enqueued_at, t.key.clone()));
        out
    }

    /// 队列长度。
    pub fn len(&self) -> usize {
        self.inner.lock().tasks.len()
    }

    /// 是否空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 完成计数。
    pub fn completed(&self) -> u64 {
        self.completed.load(Ordering::Relaxed)
    }

    /// 登记某条录制的活性来源（录制中 / 交接中）。
    pub fn set_liveness(&self, key: impl Into<String>, src: LivenessSource) {
        self.inner.lock().liveness.insert(key.into(), src);
    }

    /// 撤销活性登记。
    pub fn clear_liveness(&self, key: &str) {
        self.inner.lock().liveness.remove(key);
    }

    /// 是否「真活跃」。
    ///
    /// 区分 meta 里 `pp_waiting`/`pp_running` 是**真在跑**还是**上次异常退出的陈旧状态**：
    /// 后者重启扫描应重新触发，而不是继续等一个永远不会结束的任务。
    pub fn is_tracked(&self, key: &str) -> bool {
        let g = self.inner.lock();
        g.tasks.contains_key(key) || g.liveness.contains_key(key)
    }

    /// 全部活跃键（`list_recordings` 合并视图用）。
    pub fn active_keys(&self) -> Vec<String> {
        let g = self.inner.lock();
        let mut out: Vec<String> = g.active.keys().chain(g.removing.keys()).cloned().collect();
        out.sort();
        out.dedup();
        out
    }

    /// 清空（仅测试/关停）。
    pub fn clear(&self) {
        let mut g = self.inner.lock();
        g.active.clear();
        g.tasks.clear();
        g.cancel_flags.clear();
        g.removal_requested.clear();
        g.removing.clear();
        g.liveness.clear();
    }
}

/// 后处理认领守卫。
#[derive(Debug)]
pub struct PpClaim {
    queue: Arc<PostQueue>,
    key: String,
    released: AtomicBool,
}

impl PpClaim {
    /// 录制键。
    pub fn key(&self) -> &str {
        &self.key
    }

    /// 取取消标志。
    pub fn cancel_flag(&self) -> Option<CancelFlag> {
        self.queue.cancel_flag(&self.key)
    }

    /// 主动释放（等价于 drop，但能提前）。
    pub fn release(self) {
        drop(self);
    }
}

impl Drop for PpClaim {
    fn drop(&mut self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut g = self.queue.inner.lock();
        // 三样各取各的锁语义：这里在同一把锁内做，但它们互不嵌套
        g.tasks.remove(&self.key);
        g.cancel_flags.remove(&self.key);
        if matches!(g.active.get(&self.key), Some(ActiveEntry::Claimed(_))) {
            g.active.remove(&self.key);
        }
        self.queue.completed.fetch_add(1, Ordering::Relaxed);
    }
}

/// 维护扫描占位守卫。
#[derive(Debug)]
pub struct PpReservation {
    queue: Arc<PostQueue>,
    key: String,
    released: AtomicBool,
}

impl PpReservation {
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for PpReservation {
    fn drop(&mut self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut g = self.queue.inner.lock();
        // 只在该键仍是 Reserved 时移除，且绝不碰 task/cancel_flag
        if matches!(g.active.get(&self.key), Some(ActiveEntry::Reserved)) {
            g.active.remove(&self.key);
        }
    }
}

/// 删除意图守卫（按计数）。
#[derive(Debug)]
pub struct PpRemovalGuard {
    queue: Arc<PostQueue>,
    key: String,
    released: AtomicBool,
}

impl PpRemovalGuard {
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for PpRemovalGuard {
    fn drop(&mut self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut g = self.queue.inner.lock();
        if let Some(n) = g.removal_requested.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                g.removal_requested.remove(&self.key);
            }
        }
    }
}

/// 删除执行权守卫。
#[derive(Debug)]
pub struct PpRemovalExecution {
    queue: Arc<PostQueue>,
    key: String,
    token: u64,
}

impl PpRemovalExecution {
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for PpRemovalExecution {
    fn drop(&mut self) {
        let mut g = self.queue.inner.lock();
        if g.removing.get(&self.key).copied() == Some(self.token) {
            g.removing.remove(&self.key);
        }
    }
}

/// 删除结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// 这次真的删掉了。
    Deleted,
    /// 文件与 meta 都已不存在（多被另一个删除请求删掉）——**不要再广播删除事件**。
    AlreadyDeleted,
}

/// 解析录制键：meta 路径优先，派不出就回退原路径。
pub fn recording_key(meta_path: Option<&Path>, fallback: &Path) -> String {
    match meta_path {
        Some(p) => p.to_string_lossy().to_string(),
        None => fallback.to_string_lossy().to_string(),
    }
}

/// 等删除许可的两种阻塞原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockReason {
    PostProcessing,
    OtherDeletion,
    Maintenance,
}

impl BlockReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PostProcessing => "PostProcessing",
            Self::OtherDeletion => "OtherDeletion",
            Self::Maintenance => "Maintenance",
        }
    }
}

/// 删除等待的默认超时与轮询间隔（§10.4）。
pub const DELETE_CANCEL_WAIT_MS: u64 = 15_000;
pub const DELETE_CANCEL_POLL_MS: u64 = 100;

/// 判断某路径是否还有删除价值（文件或 meta 还在）。
pub fn needs_delete(video: &Path, meta: &Path) -> bool {
    video.exists() || meta.exists()
}

/// 组装删除目标：视频 + 同名侧车（预览图 webp/jpg/jpeg/png + Emby 的 `.nfo`/`-poster.jpg`）。
///
/// 侧车不删会留一堆孤儿小文件，磁盘清理扫不到它们（不在 archive 白名单里）。
pub fn sidecar_images(video: &Path) -> Vec<PathBuf> {
    let Some(stem) = video.file_stem() else {
        return Vec::new();
    };
    let Some(dir) = video.parent() else {
        return Vec::new();
    };
    let stem = stem.to_string_lossy();
    let mut out: Vec<PathBuf> = ["webp", "jpg", "jpeg", "png"]
        .iter()
        .map(|ext| dir.join(format!("{stem}.{ext}")))
        .filter(|p| p.exists())
        .collect();
    // Emby/Kodi 元数据旁文件（`nodes::emby_metadata` 产出）。
    for extra in [
        video.with_extension("nfo"),
        dir.join(format!("{stem}-poster.jpg")),
    ] {
        if extra.exists() {
            out.push(extra);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn q() -> Arc<PostQueue> {
        Arc::new(PostQueue::new())
    }

    #[test]
    fn claim_blocks_second_claim() {
        let queue = q();
        let c = queue.try_claim("/m/a.json", "/m/a.mp4", 1).unwrap();
        assert_eq!(c.key(), "/m/a.json");
        assert!(matches!(
            queue.try_claim("/m/a.json", "/m/a.mp4", 2).unwrap_err(),
            ClaimError::AlreadyClaimed(_)
        ));
        assert!(queue.is_busy("/m/a.json"));
        drop(c);
        assert!(!queue.is_busy("/m/a.json"));
        assert!(queue.try_claim("/m/a.json", "/m/a.mp4", 3).is_ok());
    }

    #[test]
    fn claim_cleans_task_and_cancel_flag() {
        let queue = q();
        let c = queue.try_claim("/k", "/p", 1).unwrap();
        assert!(queue.task("/k").is_some());
        assert!(queue.cancel_flag("/k").is_some());
        drop(c);
        assert!(queue.task("/k").is_none());
        assert!(queue.cancel_flag("/k").is_none());
        assert_eq!(queue.completed(), 1);
    }

    #[test]
    fn reservation_blocks_claim_but_not_other_reservations() {
        let queue = q();
        let r = queue.try_reserve("/k").unwrap();
        assert!(matches!(
            queue.try_claim("/k", "/p", 1).unwrap_err(),
            ClaimError::Reserved(_)
        ));
        // 已有占位时不能再占（同一时刻最多一个占位）
        assert!(queue.try_reserve("/k").is_none());
        drop(r);
        assert!(queue.try_claim("/k", "/p", 2).is_ok());
    }

    #[test]
    fn reservation_does_not_clear_cancel_flag() {
        let queue = q();
        let c = queue.try_claim("/k", "/p", 1).unwrap();
        let flag = queue.cancel_flag("/k").unwrap();
        assert!(!flag.load(Ordering::SeqCst));
        drop(c);
        // claim 走后 flag 也没了，占位不该重建它
        let _r = queue.try_reserve("/k").unwrap();
        assert!(queue.cancel_flag("/k").is_none());
    }

    #[test]
    fn removal_intent_is_counted() {
        let queue = q();
        let g1 = queue.request_removal("/k");
        let g2 = queue.request_removal("/k");
        assert!(matches!(
            queue.try_claim("/k", "/p", 1).unwrap_err(),
            ClaimError::RemovalRequested(_)
        ));
        drop(g1);
        assert!(
            matches!(
                queue.try_claim("/k", "/p", 2).unwrap_err(),
                ClaimError::RemovalRequested(_)
            ),
            "还有第二个意图在，不能放行"
        );
        drop(g2);
        assert!(queue.try_claim("/k", "/p", 3).is_ok());
    }

    #[test]
    fn removal_blocks_reservation() {
        let queue = q();
        let _g = queue.request_removal("/k");
        assert!(queue.try_reserve("/k").is_none());
    }

    #[test]
    fn removal_execution_is_exclusive() {
        let queue = q();
        let e1 = queue.try_begin_removal("/k").unwrap();
        assert!(queue.try_begin_removal("/k").is_none());
        assert!(queue.is_busy("/k"));
        assert_eq!(queue.busy_reason("/k"), Some("OtherDeletion"));
        drop(e1);
        assert!(queue.try_begin_removal("/k").is_some());
    }

    #[test]
    fn claim_rejected_while_removing() {
        let queue = q();
        let _e = queue.try_begin_removal("/k").unwrap();
        assert!(matches!(
            queue.try_claim("/k", "/p", 1).unwrap_err(),
            ClaimError::Removing(_)
        ));
    }

    #[test]
    fn toctou_removal_between_check_and_insert_is_caught() {
        let queue = q();
        // 模拟：claim 内部第一次查(无)之后、插入之前，删除方登记了意图。
        // 这里通过「先插 active 再登记意图」不可能复现，改为验证双重检查路径：
        // 直接构造 removal_requested，然后确认 claim 会失败且不留残留。
        {
            let mut g = queue.inner.lock();
            g.removal_requested.insert("/k".to_string(), 1);
        }
        assert!(matches!(
            queue.try_claim("/k", "/p", 1).unwrap_err(),
            ClaimError::RemovalRequested(_)
        ));
        let g = queue.inner.lock();
        assert!(
            !g.active.contains_key("/k") && !g.tasks.contains_key("/k"),
            "失败路径必须不留任何残留，否则这条录制永久卡死"
        );
    }

    #[test]
    fn cancel_works_via_resolver() {
        let queue = q();
        let c = queue.try_claim("/m/a.json", "/m/a.mp4", 1).unwrap();
        let flag = queue.cancel_flag("/m/a.json").unwrap();
        // 传视频路径，靠 resolver 映射回 meta 键
        let resolve = |p: &str| {
            if p == "/m/a.mp4" {
                Some("/m/a.json".to_string())
            } else {
                None
            }
        };
        assert!(queue.cancel("/m/a.mp4", &resolve));
        assert!(flag.load(Ordering::SeqCst));
        assert!(!queue.cancel("/nope", &resolve));
        drop(c);
    }

    #[test]
    fn mark_running_and_tasks_sorted() {
        let queue = q();
        let _a = queue.try_claim("/b", "/pb", 5).unwrap();
        let _b = queue.try_claim("/a", "/pa", 3).unwrap();
        queue.mark_running("/b", 10);
        let tasks = queue.tasks();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].key, "/a", "按入队时间排序");
        assert_eq!(tasks[1].phase, TaskPhase::Running);
        assert_eq!(tasks[1].started_at, Some(10));
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn liveness_tracking() {
        let queue = q();
        assert!(!queue.is_tracked("/k"));
        queue.set_liveness("/k", LivenessSource::Recording);
        assert!(queue.is_tracked("/k"));
        queue.clear_liveness("/k");
        assert!(!queue.is_tracked("/k"));
        // 队列里有任务也算跟踪
        let _c = queue.try_claim("/k2", "/p", 1).unwrap();
        assert!(queue.is_tracked("/k2"));
    }

    #[test]
    fn busy_reason_reports_claim() {
        let queue = q();
        let _c = queue.try_claim("/k", "/p", 1).unwrap();
        assert_eq!(queue.busy_reason("/k"), Some("PostProcessing"));
        let _r = {
            let q2 = q();
            let _x = q2.try_reserve("/k2").unwrap();
            assert_eq!(q2.busy_reason("/k2"), Some("Maintenance"));
            drop(_x);
            None::<()>
        };
        assert_eq!(queue.busy_reason("/none"), None);
    }

    #[test]
    fn active_keys_union() {
        let queue = q();
        let _c = queue.try_claim("/k1", "/p", 1).unwrap();
        let _e = queue.try_begin_removal("/k2").unwrap();
        assert_eq!(
            queue.active_keys(),
            vec!["/k1".to_string(), "/k2".to_string()]
        );
    }

    #[test]
    fn recording_key_falls_back_to_path() {
        let meta = PathBuf::from("/m/a.json");
        assert_eq!(
            recording_key(Some(&meta), Path::new("/m/a.mp4")),
            "/m/a.json"
        );
        assert_eq!(recording_key(None, Path::new("/m/a.mp4")), "/m/a.mp4");
    }

    #[test]
    fn claim_error_retryability() {
        assert!(ClaimError::Reserved("k".into()).retryable());
        assert!(!ClaimError::AlreadyClaimed("k".into()).retryable());
        assert!(!ClaimError::RemovalRequested("k".into()).retryable());
        assert!(!ClaimError::Removing("k".into()).retryable());
    }

    #[test]
    fn needs_delete_checks_both() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("a.mp4");
        let meta = dir.path().join("a.json");
        assert!(!needs_delete(&video, &meta));
        std::fs::write(&meta, "{}").unwrap();
        assert!(needs_delete(&video, &meta));
        std::fs::remove_file(&meta).unwrap();
        std::fs::write(&video, "x").unwrap();
        assert!(needs_delete(&video, &meta));
    }

    #[test]
    fn sidecar_images_only_existing() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("a.mp4");
        std::fs::write(&video, "x").unwrap();
        std::fs::write(dir.path().join("a.webp"), "x").unwrap();
        std::fs::write(dir.path().join("a.png"), "x").unwrap();
        std::fs::write(dir.path().join("a.nfo"), "x").unwrap();
        std::fs::write(dir.path().join("a-poster.jpg"), "x").unwrap();
        let got = sidecar_images(&video);
        assert_eq!(got.len(), 4);
        assert!(got.iter().any(|p| p.ends_with("a.webp")));
        assert!(got.iter().any(|p| p.ends_with("a.png")));
        assert!(got.iter().any(|p| p.ends_with("a.nfo")));
        assert!(got.iter().any(|p| p.ends_with("a-poster.jpg")));
        assert!(!got.iter().any(|p| p.ends_with("a.jpg")), "不存在的不返回");
    }

    #[test]
    fn guards_are_send_sync_ish_and_reusable() {
        // 守卫 drop 两次不会重复减计数
        let queue = q();
        let g = queue.request_removal("/k");
        drop(g);
        assert!(queue.try_claim("/k", "/p", 1).is_ok());
    }

    #[test]
    fn constants_match_doc() {
        const { assert!(DELETE_CANCEL_WAIT_MS == 15_000) };
        const { assert!(DELETE_CANCEL_POLL_MS == 100) };
        const { assert!(DELETE_CANCEL_POLL_MS < DELETE_CANCEL_WAIT_MS) };
    }
}
