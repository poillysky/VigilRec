use super::helpers::{JobHandle, MergeWorkerState};
use super::*;

/// 每个房间的可变状态。
///
/// 从 `Engine` 收进来，方法只依赖本结构字段，不碰 Engine 的 IO/网络，
/// 因此可以脱离 Engine 直接单测。
pub(crate) struct RoomState {
    pub(super) jobs: Mutex<BTreeMap<String, JobHandle>>,
    pub(super) merge_gates: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(super) merge_workers: Mutex<BTreeMap<String, MergeWorkerState>>,
    pub(super) armed: Mutex<BTreeSet<String>>,
    /// 「立即探测」唤醒集合：`arm`/`start` 后由编排器消费，清零退避与终态。
    pub(super) wake: Mutex<BTreeSet<String>>,
    pub(super) split_continue: Mutex<BTreeSet<String>>,
    pub(super) no_media_streak: Mutex<BTreeMap<String, u32>>,
    pub(super) resolve_fail_streak: Mutex<BTreeMap<String, u32>>,
    /// 最近一次「在线但取不到流」的时刻：独立于 `runtime.last_error`（探测成功会清
    /// 那个错误快照），用于 `try_start` 的 5 分钟重开冷却。
    pub(super) no_media_at: Mutex<BTreeMap<String, i64>>,
    pub(super) soft_error_at: Mutex<BTreeMap<String, i64>>,
    pub(super) no_publisher_at: Mutex<BTreeMap<String, i64>>,
    /// 「频道内无人推流」连续次数：用于指数退避（主播迟迟不推流时逐步拉长冷却，
    /// 避免对平台永远报在线的空频道每 90 秒空拉一次）。成功录制/确认下播后清零。
    pub(super) no_publisher_streak: Mutex<BTreeMap<String, u32>>,
    /// 连续鉴权失败次数：Cookie/Token 过期不会自愈，达到阈值后暂停自动重试。
    pub(super) auth_fail_streak: Mutex<BTreeMap<String, u32>>,
    /// 连续离线起始时刻（Unix 毫秒）：满阈值后由 `set_live` 提升为 `LongOffline`。
    pub(super) offline_since: Mutex<BTreeMap<String, i64>>,
    /// 最近一次录制结束时刻（Unix 毫秒）：下播状态滞后时的重开冷却。
    pub(super) session_end_at: Mutex<BTreeMap<String, i64>>,
    /// 同平台启动串行闸：每平台一个容量 1 的信号量。
    ///
    /// 不同平台各持一把，天然并行；同平台必须等上一场进入 `Recording`（或
    /// 失败退出）释放许可后才能开始下一场，避免同时打平台触发风控。
    pub(super) platform_starts: Mutex<BTreeMap<String, Arc<tokio::sync::Semaphore>>>,
    /// 已拿到但尚未释放的启动许可：room_id → (task token, platform, permit)。
    start_permits: Mutex<BTreeMap<String, (u64, String, tokio::sync::OwnedSemaphorePermit)>>,
    /// 每平台上一次「启动许可释放」时刻（即上一房间进入录制）。
    last_platform_release: Mutex<BTreeMap<String, i64>>,
    /// 本轮到 Stop 的 staging 根（多根时只停落在这根上的房间）。
    pub(super) disk_low_roots: Mutex<BTreeSet<PathBuf>>,
    /// archive 单根是否到 Stop（全机共享，满了所有新会话都停）。
    pub(super) disk_low_archive: std::sync::atomic::AtomicBool,
}

impl Default for RoomState {
    fn default() -> Self {
        Self {
            jobs: Mutex::new(BTreeMap::new()),
            merge_gates: Mutex::new(BTreeMap::new()),
            merge_workers: Mutex::new(BTreeMap::new()),
            armed: Mutex::new(BTreeSet::new()),
            wake: Mutex::new(BTreeSet::new()),
            split_continue: Mutex::new(BTreeSet::new()),
            no_media_streak: Mutex::new(BTreeMap::new()),
            resolve_fail_streak: Mutex::new(BTreeMap::new()),
            no_media_at: Mutex::new(BTreeMap::new()),
            soft_error_at: Mutex::new(BTreeMap::new()),
            no_publisher_at: Mutex::new(BTreeMap::new()),
            no_publisher_streak: Mutex::new(BTreeMap::new()),
            auth_fail_streak: Mutex::new(BTreeMap::new()),
            offline_since: Mutex::new(BTreeMap::new()),
            session_end_at: Mutex::new(BTreeMap::new()),
            platform_starts: Mutex::new(BTreeMap::new()),
            start_permits: Mutex::new(BTreeMap::new()),
            last_platform_release: Mutex::new(BTreeMap::new()),
            disk_low_roots: Mutex::new(BTreeSet::new()),
            disk_low_archive: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

fn now_ms() -> i64 {
    vigilrec_config::clock::wall_ms()
}

impl RoomState {
    /// 该房间是否已武装（探测到在播时允许自动开录）。
    pub(super) fn is_armed(&self, room_id: &str) -> bool {
        self.armed.lock().contains(room_id)
    }

    /// 该房间实际落根的 staging 是否已进入低水位（`Stop`）。
    pub(super) fn disk_low_at(&self, root: &std::path::Path) -> bool {
        self.disk_low_roots.lock().contains(root)
    }

    /// archive 根是否低水位（全机共享）。
    pub(super) fn disk_low_archive(&self) -> bool {
        self.disk_low_archive
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 由 `disk_guard` 每轮 tick 后写入：记录本轮到 `Stop` 的 staging 根与 archive。
    pub(super) fn set_disk_low(&self, roots: BTreeSet<PathBuf>, archive_low: bool) {
        let mut cur = self.disk_low_roots.lock();
        if *cur != roots {
            *cur = roots;
        }
        drop(cur);
        self.disk_low_archive
            .store(archive_low, std::sync::atomic::Ordering::Relaxed);
    }

    /// 该房间的合并串行锁。
    ///
    /// 惰性创建并复用：滚动合并与 run 结束合并必须排队执行，否则同一批
    /// staging 分片会被两个 ffmpeg 同时读取、先后删源，产出重复成品。
    pub(super) fn merge_gate(&self, room_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.merge_gates
            .lock()
            .entry(room_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// 设置武装状态。新加房间不在集合里，即默认未武装。
    pub(super) fn set_armed(&self, room_id: &str, on: bool) {
        let mut armed = self.armed.lock();
        if on {
            armed.insert(room_id.to_string());
        } else {
            armed.remove(room_id);
        }
    }

    /// 请求编排器立刻探测该房间（清退避与终态用）。
    pub(super) fn wake(&self, room_id: &str) {
        self.wake.lock().insert(room_id.to_string());
    }

    /// 取出并清空唤醒集合。
    pub(super) fn take_wakes(&self) -> BTreeSet<String> {
        std::mem::take(&mut *self.wake.lock())
    }

    /// 标记房间处于「切分续录」（对齐 girlscam `split_continue`）。
    ///
    /// 编排器 `try_start` 见到在册就跳过 `start_gate` 串行闸门，避免每切一段
    /// 就空等 `start_gate_seconds` 秒，接缝处丢内容。
    pub(super) fn set_split_continue(&self, room_id: &str, on: bool) {
        let mut set = self.split_continue.lock();
        if on {
            set.insert(room_id.to_string());
        } else {
            set.remove(room_id);
        }
    }

    /// 该房间当前是否处于切分续录（编排器据此免等启动闸门）。
    pub(super) fn is_split_continue(&self, room_id: &str) -> bool {
        self.split_continue.lock().contains(room_id)
    }

    /// 连续「在线但无视频」计数 +1，返回新值。
    pub(super) fn bump_no_media(&self, room_id: &str) -> u32 {
        let mut m = self.no_media_streak.lock();
        let n = m.entry(room_id.to_string()).or_insert(0);
        *n = n.saturating_add(1);
        *n
    }

    /// 记录一次「平台在线但取不到流」（供 `try_start` 5 分钟重开冷却）。
    pub(super) fn note_no_media(&self, room_id: &str) {
        self.no_media_at
            .lock()
            .insert(room_id.to_string(), now_ms());
    }

    /// 最近一次「在线但取不到流」的时刻（Unix 毫秒）。
    pub(super) fn last_no_media_at(&self, room_id: &str) -> Option<i64> {
        self.no_media_at.lock().get(room_id).copied()
    }

    /// 成功录到媒体 / 确认下播后清零连续异常计数。
    pub(super) fn reset_no_media(&self, room_id: &str) {
        self.no_media_streak.lock().remove(room_id);
        self.no_media_at.lock().remove(room_id);
    }

    /// 记录一次上游解析失败，返回连续失败次数。
    pub(super) fn bump_resolve_fail(&self, room_id: &str) -> u32 {
        let mut m = self.resolve_fail_streak.lock();
        let n = m.entry(room_id.to_string()).or_insert(0);
        *n = n.saturating_add(1);
        *n
    }

    /// 解析成功 / 确认离线后清零上游连续失败计数。
    pub(super) fn reset_resolve_fail(&self, room_id: &str) {
        self.resolve_fail_streak.lock().remove(room_id);
        self.soft_error_at.lock().remove(room_id);
    }

    /// 上游连续失败次数（调度器据此做指数退避）。
    pub(super) fn resolve_fail_streak(&self, room_id: &str) -> u32 {
        self.resolve_fail_streak
            .lock()
            .get(room_id)
            .copied()
            .unwrap_or(0)
    }

    /// 累加一次连续鉴权失败，返回累计次数。
    pub(super) fn bump_auth_fail(&self, room_id: &str) -> u32 {
        let mut m = self.auth_fail_streak.lock();
        let n = m.entry(room_id.to_string()).or_insert(0);
        *n = n.saturating_add(1);
        *n
    }

    /// 成功录到媒体后清零连续鉴权失败计数。
    pub(super) fn reset_auth_fail(&self, room_id: &str) {
        self.auth_fail_streak.lock().remove(room_id);
    }

    /// 记录「首次进入离线」的时刻；已存在则返回原值（不重置计时）。
    pub(super) fn offline_since(&self, room_id: &str, now: i64) -> i64 {
        *self
            .offline_since
            .lock()
            .entry(room_id.to_string())
            .or_insert(now)
    }

    /// 退出离线（在播/未知/终态）时清零离线计时。
    pub(super) fn clear_offline_since(&self, room_id: &str) {
        self.offline_since.lock().remove(room_id);
    }

    /// 记录一次软失败时刻（不写面板错误，只供调度器退避）。
    pub(super) fn note_soft_error(&self, room_id: &str) {
        self.soft_error_at
            .lock()
            .insert(room_id.to_string(), now_ms());
    }

    /// 最近一次软失败时刻（Unix 毫秒）。
    pub(super) fn last_soft_error_at(&self, room_id: &str) -> Option<i64> {
        self.soft_error_at.lock().get(room_id).copied()
    }

    /// 记录「频道内无人推流」（正常未开播，不报警），供调度器冷却。
    ///
    /// 每次调用递增连续次数，冷却时长按次数指数退避：第 n 次冷却 = 基础值 × 2^(n-1)，
    /// 封顶 `NO_PUBLISHER_BACKOFF_MAX_MS`。这样对「平台列表永远报在线、主播却迟迟
    /// 不推流」的空频道不会每 90 秒空拉一次，而是逐步拉长到 30 分钟级。
    pub(super) fn note_no_publisher(&self, room_id: &str) {
        self.no_publisher_at
            .lock()
            .insert(room_id.to_string(), now_ms());
        let mut s = self.no_publisher_streak.lock();
        let e = s.entry(room_id.to_string()).or_insert(0);
        *e = e.saturating_add(1);
    }

    /// 最近一次「频道内无人推流」的时刻（Unix 毫秒）。
    pub(super) fn last_no_publisher_at(&self, room_id: &str) -> Option<i64> {
        self.no_publisher_at.lock().get(room_id).copied()
    }

    /// 当前该房「频道内无人推流」的连续次数（用于指数退避；1 表示第一次）。
    pub(super) fn no_publisher_streak(&self, room_id: &str) -> u32 {
        self.no_publisher_streak
            .lock()
            .get(room_id)
            .copied()
            .unwrap_or(0)
    }

    /// 当前该房应有的冷却时长（毫秒）：基础值 × 2^(streak-1)，封顶上限。
    /// streak=0（从无记录）返回基础值。
    pub(super) fn no_publisher_retry_ms(&self, room_id: &str) -> i64 {
        let n = self.no_publisher_streak(room_id);
        no_publisher_backoff_ms(n)
    }

    /// 确认下播 / 成功录制后清掉空频道冷却，主播一上线就能立即开录。
    pub(super) fn clear_no_publisher(&self, room_id: &str) {
        self.no_publisher_at.lock().remove(room_id);
        self.no_publisher_streak.lock().remove(room_id);
    }

    /// 是否处于「频道空、平台状态滞后」的覆盖窗口内。
    pub(super) fn no_publisher_active(&self, room_id: &str) -> bool {
        self.last_no_publisher_at(room_id)
            .is_some_and(|at| now_ms().saturating_sub(at) < self.no_publisher_retry_ms(room_id))
    }

    /// 记录一场录制结束（主播下播/断流/失败），供调度器做重开冷却。
    pub(super) fn note_session_end(&self, room_id: &str) {
        self.session_end_at
            .lock()
            .insert(room_id.to_string(), now_ms());
    }

    /// 最近一次录制结束时刻（Unix 毫秒）。
    pub(super) fn last_session_end_at(&self, room_id: &str) -> Option<i64> {
        self.session_end_at.lock().get(room_id).copied()
    }

    /// 取某平台的启动串行信号量（容量 1，惰性创建并复用）。
    pub(super) fn platform_start_sem(&self, platform: &str) -> Arc<tokio::sync::Semaphore> {
        self.platform_starts
            .lock()
            .entry(platform.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(1)))
            .clone()
    }

    /// 登记本场持有的启动许可。`token` 是本任务的唯一代号，用于防止旧任务
    /// 收尾时误释放新场次的许可。
    pub(super) fn stash_start_permit(
        &self,
        room_id: &str,
        platform: &str,
        permit: tokio::sync::OwnedSemaphorePermit,
        token: u64,
    ) {
        self.start_permits
            .lock()
            .insert(room_id.to_string(), (token, platform.to_string(), permit));
    }

    /// 释放本场的启动许可（进入录制 / 会话结束 / 用户取消时调用）。
    pub(super) fn release_start(&self, room_id: &str) {
        let removed = self.start_permits.lock().remove(room_id);
        if let Some((_, platform, permit)) = removed {
            self.last_platform_release.lock().insert(platform, now_ms());
            drop(permit);
        }
    }

    /// 仅当任务代号匹配时释放，避免旧任务/看门狗误放掉新场次的许可。
    pub(super) fn release_start_if(&self, room_id: &str, token: u64) {
        let mut permits = self.start_permits.lock();
        if permits.get(room_id).is_some_and(|(t, _, _)| *t == token) {
            if let Some((_, platform, permit)) = permits.remove(room_id) {
                self.last_platform_release.lock().insert(platform, now_ms());
                drop(permit);
            }
        }
    }

    /// 该平台上一次启动许可释放时刻（Unix 毫秒，0 表示还没有）。
    pub(super) fn last_platform_release(&self, platform: &str) -> i64 {
        self.last_platform_release
            .lock()
            .get(platform)
            .copied()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn armed_toggles_independently_per_room() {
        let st = RoomState::default();
        assert!(!st.is_armed("a"));
        st.set_armed("a", true);
        st.set_armed("b", false);
        assert!(st.is_armed("a"));
        assert!(!st.is_armed("b"));
        st.set_armed("a", false);
        assert!(!st.is_armed("a"));
    }

    #[test]
    fn split_continue_toggles() {
        let st = RoomState::default();
        assert!(!st.is_split_continue("r"));
        st.set_split_continue("r", true);
        assert!(st.is_split_continue("r"));
        st.set_split_continue("r", false);
        assert!(!st.is_split_continue("r"));
    }

    #[test]
    fn no_media_streak_bumps_and_resets() {
        let st = RoomState::default();
        assert_eq!(st.bump_no_media("r"), 1);
        assert_eq!(st.bump_no_media("r"), 2);
        st.reset_no_media("r");
        assert_eq!(st.bump_no_media("r"), 1);
    }

    #[test]
    fn no_media_timestamp_drives_cooldown_and_clears_on_reset() {
        let st = RoomState::default();
        assert!(st.last_no_media_at("r").is_none());
        st.note_no_media("r");
        assert!(st.last_no_media_at("r").is_some());
        st.reset_no_media("r");
        assert!(
            st.last_no_media_at("r").is_none(),
            "成功录制/确认下播必须清掉重开冷却"
        );
    }

    #[test]
    fn auth_fail_streak_bumps_and_resets() {
        let st = RoomState::default();
        assert_eq!(st.bump_auth_fail("r"), 1);
        assert_eq!(st.bump_auth_fail("r"), 2);
        st.reset_auth_fail("r");
        assert_eq!(st.bump_auth_fail("r"), 1, "清零后从 1 重新计");
    }

    #[test]
    fn offline_since_keeps_first_stamp_until_cleared() {
        let st = RoomState::default();
        assert_eq!(st.offline_since("r", 1_000), 1_000);
        assert_eq!(
            st.offline_since("r", 5_000),
            1_000,
            "连续离线期间不重置起始时刻，否则永远到不了 long_offline 阈值"
        );
        st.clear_offline_since("r");
        assert_eq!(st.offline_since("r", 9_000), 9_000, "清零后重新计时");
    }

    #[test]
    fn resolve_fail_streak_clears_soft_error_too() {
        let st = RoomState::default();
        assert_eq!(st.bump_resolve_fail("r"), 1);
        st.note_soft_error("r");
        assert!(st.last_soft_error_at("r").is_some());
        st.reset_resolve_fail("r");
        assert_eq!(st.resolve_fail_streak("r"), 0);
        assert_eq!(st.last_soft_error_at("r"), None);
    }

    #[test]
    fn no_publisher_note_and_clear() {
        let st = RoomState::default();
        assert!(!st.no_publisher_active("r"));
        st.note_no_publisher("r");
        assert!(st.no_publisher_active("r"));
        assert!(st.last_no_publisher_at("r").is_some());
        st.clear_no_publisher("r");
        assert!(!st.no_publisher_active("r"));
    }

    #[test]
    fn no_publisher_backoff_grows_exponentially_and_caps() {
        let st = RoomState::default();
        // 无记录 → 基础值 90s。
        assert_eq!(st.no_publisher_retry_ms("r"), 90_000);
        // 连续次数递增，冷却按 2^(n-1) 指数增长。
        for (expect_streak, expect_ms) in [
            (1u32, 90_000i64),
            (2, 180_000),
            (3, 360_000),
            (4, 720_000),
            (5, 1_440_000),
        ] {
            st.note_no_publisher("r");
            assert_eq!(st.no_publisher_streak("r"), expect_streak);
            assert_eq!(st.no_publisher_retry_ms("r"), expect_ms);
        }
        // 再多也封顶 30 分钟。
        for _ in 0..20 {
            st.note_no_publisher("r");
        }
        assert_eq!(st.no_publisher_retry_ms("r"), 30 * 60 * 1_000);
        // clear 后 streak 归零、冷却回落到基础值（主播真开播复位）。
        st.clear_no_publisher("r");
        assert_eq!(st.no_publisher_streak("r"), 0);
        assert_eq!(st.no_publisher_retry_ms("r"), 90_000);
    }

    #[test]
    fn no_publisher_backoff_pure_fn_matches_sequence() {
        // 直接验证纯函数：streak 0/1 → 90s；2→180s；……封顶 30min。
        assert_eq!(no_publisher_backoff_ms(0), 90_000);
        assert_eq!(no_publisher_backoff_ms(1), 90_000);
        assert_eq!(no_publisher_backoff_ms(2), 180_000);
        assert_eq!(no_publisher_backoff_ms(3), 360_000);
        assert_eq!(no_publisher_backoff_ms(11), 30 * 60 * 1_000);
        assert_eq!(no_publisher_backoff_ms(99), 30 * 60 * 1_000);
    }

    #[test]
    fn merge_gate_is_reused_per_room_and_distinct_across_rooms() {
        let st = RoomState::default();
        let a1 = st.merge_gate("a");
        let a2 = st.merge_gate("a");
        let b = st.merge_gate("b");
        assert!(Arc::ptr_eq(&a1, &a2));
        assert!(!Arc::ptr_eq(&a1, &b));
    }

    #[test]
    fn platform_start_gate_is_per_platform_and_token_guarded() {
        let st = RoomState::default();
        let p1 = st.platform_start_sem("twitch");
        let p2 = st.platform_start_sem("twitch");
        let other = st.platform_start_sem("stripchat");
        assert!(Arc::ptr_eq(&p1, &p2), "同平台必须复用同一把锁");
        assert!(!Arc::ptr_eq(&p1, &other), "不同平台必须互相独立");

        let permit = p1
            .clone()
            .try_acquire_owned()
            .expect("首次获取平台启动许可必须成功");
        st.stash_start_permit("r", "twitch", permit, 7);
        assert!(p1.try_acquire().is_err(), "上一场没释放前同平台不能再开");
        assert!(other.try_acquire().is_ok(), "不同平台不受影响");

        st.release_start_if("r", 8);
        assert!(p1.try_acquire().is_err(), "旧 token 不能释放新场次的许可");
        st.release_start_if("r", 7);
        assert!(p1.try_acquire().is_ok(), "本场 token 释放后下一场可进");
        assert!(st.last_platform_release("twitch") > 0);
    }

    #[test]
    fn disk_low_roots_replace_on_set() {
        let st = RoomState::default();
        let r1 = PathBuf::from("/mnt/d1/staging");
        assert!(!st.disk_low_at(&r1));
        assert!(!st.disk_low_archive());
        let mut set = BTreeSet::new();
        set.insert(r1.clone());
        st.set_disk_low(set, true);
        assert!(st.disk_low_at(&r1));
        assert!(!st.disk_low_at(std::path::Path::new("/mnt/d2/staging")));
        assert!(st.disk_low_archive());
        st.set_disk_low(BTreeSet::new(), false);
        assert!(!st.disk_low_at(&r1));
    }
}
