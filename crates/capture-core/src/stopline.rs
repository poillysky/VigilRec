//! 三条判停线 + 跨轮记账（对齐 `docs/2-分层设计/10-L3录制核心.md` §7.2 / §7.3 / §7.3.1）。
//!
//! 判停是录制核最容易写错的地方，错法只有两种：
//! - **判早了**：CDN 抖动几秒就判下播，一次直播被切成十几个残片；
//! - **判晚了**：清单健康但分片永远写不进，房间挂着一动不动，看着在录其实没录。
//!
//! 所以这里把「进展」的定义钉死：
//!
//! > **只有真正写盘成功才算进展。**
//!
//! 清单拉到了不算、分片入队了不算、缺口上报了不算——`last_progress_ms` 只由
//! [`StopLines::on_written`] 刷新。理由在 §7.3 写得很清楚：否则「清单一直健康、
//! CDN 全死」这种情况会无限空转，永远不退出。
//!
//! 四个计数器各管一条线、互不连坐（§7.3 的「四计数落地」）：
//!
//! | 计数器 | 谁喂它 | 达阈值动作 |
//! |---|---|---|
//! | `last_progress_ms` | 真写盘 | 静默 `STALL_TIMEOUT` → 停 |
//! | `consecutive_cdn_failures` | `DownloadFailed` | `3` → **只刷新清单 URL**，不判死 |
//! | `playlist_refresh_failures` | 同 URL / NoUrl / Failed | `5` → 判下播 |
//! | `empty_rounds` | 真无新分片 | `10` → 判下播 |
//!
//! 缺口（[`crate::gap`]）**不进这张表**：缺口不是 CDN 故障，既不该刷新 URL 也不该
//! 喂任何阈值，只计入统计。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use vigilrec_contract::RoundOutcome;

/// 轮询间隔（毫秒），与 `docs/2-分层设计/10-L3录制核心.md` §7.2 一致。
///
/// `TARGETDURATION=2` 的直播窗口约 3 条，1.2s 一拍使相邻快照重叠约 40%，
/// 单条分片最多错一拍——**这是「不被甩出窗口」的节奏下限**。
pub const POLL_INTERVAL_MS: u64 = 1200;
/// 单房间分片并发封顶。
pub const SEG_JOB_PERMITS: usize = 8;
/// 纯兜底卡死判定（毫秒）。
pub const STALL_TIMEOUT_MS: u64 = 45_000;
/// CDN 故障加速判死倍数（`stall_timeout / 该值`），默认 3；0/1 不加速。
pub const STALL_ERR_DIVISOR: u32 = 3;
/// 分片重试线性退避（毫秒）。
pub const RETRY_DELAYS_MS: [u64; 3] = [500, 1000, 2000];
/// `EXT-X-MAP` 去重缓存容量。
pub const INIT_CACHE_CAP: usize = 16;
/// 连续空清单达此数判下播。
pub const MAX_EMPTY_PLAYLISTS: u32 = 10;
/// 单分片跨轮失败达此数永久放弃（该位置留缺口）。
pub const MAX_SEGMENT_FAILURES: u32 = 5;
/// 清单刷新连续失败达此数判下播。
pub const MAX_PLAYLIST_ERRORS: u32 = 10;
/// 单分片单次下载超时（毫秒）。
pub const SEGMENT_TIMEOUT_MS: u64 = 30_000;
/// 有效分片最小字节，低于视为无效。
pub const MIN_SEGMENT_SIZE: usize = 128;
/// 有分片但全失败，连续达此数判 CDN 全面故障。
pub const MAX_CONSECUTIVE_PENDING_RETRIES: u32 = 20;
/// 连续 CDN 失败达此数触发清单 URL 刷新（不判死）。
pub const CDN_FAILURE_REFRESH_THRESHOLD: u32 = 3;
/// 清单刷新连续失败达此数判下播（§7.3 响应式刷新口径）。
pub const MAX_PLAYLIST_REFRESH_FAILURES: u32 = 5;
/// 预热刷新间隔（毫秒）：让在用 URL 的年龄有上界。
pub const WARM_REFRESH_INTERVAL_MS: u64 = 30_000;

/// 卡顿软刷新：静默这么多毫秒后先重解析播放地址（参考实现 20s 触发）。
///
/// 与 45s 判死线分工：20s 先自救（换 CDN/换清单 URL），45s 仍无写盘才停录。
pub const STALL_REFRESH_AFTER_MS: u64 = 20_000;

/// 两次卡顿软刷新的最小间隔（对齐参考 `sourceCooldown = 10s`：
/// 换源/刷新失败后先冷却，避免同一死源每拍重试）。
pub const STALL_REFRESH_INTERVAL_MS: u64 = 10_000;

/// 一段卡顿最多软刷新几次（参考每段 3 次）；一有写盘进展即清零。
pub const MAX_STALL_REFRESHES: u32 = 3;
/// 小分片残体阈值：`<=1000` 字节视为占位/残体页，归一化为失败走重试。
pub const TINY_SEGMENT_BYTES: usize = 1000;

/// 判停原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// 连续空清单达 `MAX_EMPTY_PLAYLISTS`：真下播。
    EmptyPlaylists,
    /// 有分片但全失败达 `MAX_CONSECUTIVE_PENDING_RETRIES`：CDN 全面故障。
    PendingRetries,
    /// 清单刷新连续失败达 `MAX_PLAYLIST_REFRESH_FAILURES`：清单源已死。
    PlaylistErrors,
    /// 超过 `STALL_TIMEOUT_MS` 无任何写盘：清单健康但数据进不来。
    Stall,
}

impl StopReason {
    /// 短名（日志/事件字段）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EmptyPlaylists => "empty_playlists",
            Self::PendingRetries => "pending_retries",
            Self::PlaylistErrors => "playlist_errors",
            Self::Stall => "stall",
        }
    }
}

/// 每轮结论 → 主循环动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopVerdict {
    /// 继续下一轮。
    Continue,
    /// 继续，但**先刷新清单 URL 再继续**（CDN 连续失败，URL 可能已换）。
    RefreshPlaylist,
    /// 停录。
    Stop(StopReason),
}

impl StopVerdict {
    /// 是否停录。
    pub fn is_stop(self) -> bool {
        matches!(self, Self::Stop(_))
    }

    /// 停录原因。
    pub fn reason(self) -> Option<StopReason> {
        match self {
            Self::Stop(r) => Some(r),
            _ => None,
        }
    }
}

/// 一轮的语义（对齐 §7.3「三态归约法」）。
///
/// **`NoNewSegments` 与 `PendingRetry` 必须分开**：前者是「清单里真的没有新东西」，
/// 后者是「有新东西但一个都没下下来」。混成一个计数器的话，网络抖动几秒就会
/// 被当成下播。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundKind {
    /// 本轮至少一片写盘成功。
    Downloaded,
    /// 清单里确实没有新分片（全部 URI 已知）。
    NoNewSegments,
    /// 有新分片但本轮全失败（网络抖动），下轮重试。
    PendingRetry,
    /// 清单本身拉取失败。
    PlaylistFailed,
    /// 清单刷新拿到了**同一个** URL：不构成进展（§7.3 响应式刷新）。
    PlaylistSameUrl,
    /// 清单刷新拿到不同 URL：算一次有效进展。
    PlaylistSwapped,
}

impl RoundKind {
    /// 是否刷新 `last_progress`。
    ///
    /// **只有 `Downloaded` 算**。`PlaylistSwapped` 换到新 URL 也不刷新——URL 换新
    /// 不代表数据流得进来，让它去喂 `STALL_TIMEOUT` 正是要抓「URL 换了还是不通」。
    pub fn is_progress(self) -> bool {
        matches!(self, Self::Downloaded)
    }

    /// L2 六类轮次语义 → L1 三态结论（对齐 `vigilrec_sources::RoundOutcome`）。
    ///
    /// 归约规则：
    /// - `Downloaded` → `Progress`（带上本轮真实分片/字节数）。
    /// - `NoNewSegments` / `PlaylistSwapped` → `Idle`：都没写盘；`PlaylistSwapped`
    ///   虽清清单失败线，但不刷 `last_progress`（§7.3），所以不算 `Progress`。
    /// - `PendingRetry` / `PlaylistFailed` / `PlaylistSameUrl` → `Retry`：三者都
    ///   喂某条失败计数，`after` 给主循环一个可执行的退避建议。
    ///
    /// L1 三态不区分三种失败来源，细分仍由调用方保留 `RoundKind` 完成。
    pub fn into_outcome(self, segments: u32, bytes: u64) -> RoundOutcome {
        match self {
            Self::Downloaded => RoundOutcome::progress(segments, bytes),
            Self::NoNewSegments | Self::PlaylistSwapped => RoundOutcome::Idle,
            Self::PendingRetry => {
                RoundOutcome::retry("pending_retry", Duration::from_millis(RETRY_DELAYS_MS[0]))
            }
            Self::PlaylistFailed => {
                RoundOutcome::retry("playlist_failed", Duration::from_millis(POLL_INTERVAL_MS))
            }
            Self::PlaylistSameUrl => {
                RoundOutcome::retry("playlist_same_url", Duration::from_millis(POLL_INTERVAL_MS))
            }
        }
    }
}

impl From<RoundKind> for RoundOutcome {
    /// 无计数场景的归约：`Downloaded` 用「至少 1 片」作标记。
    /// 需要真实分片/字节数时用 [`RoundKind::into_outcome`]。
    fn from(kind: RoundKind) -> Self {
        kind.into_outcome(1, 0)
    }
}

/// 四计数判停状态机。
#[derive(Debug, Clone)]
pub struct StopLines {
    last_progress_ms: u64,
    empty_rounds: u32,
    pending_retries: u32,
    playlist_refresh_failures: u32,
    consecutive_cdn_failures: u32,
    stall_timeout_ms: u64,
    /// CDN 持续报错时的加速判死倍数；`<=1` 表示不加速。
    stall_err_divisor: u32,
    max_empty: u32,
    max_pending: u32,
    max_playlist_failures: u32,
    cdn_refresh_threshold: u32,
    /// 是否已写出过至少一片（首片落盘前处于「启动就绪期」）。
    ///
    /// 首片写出前，平台（如 FC2）播放器要转圈十几到几十秒才吐首个可下载分片，
    /// 这段 CDN 拉不到分片是**正常的启动延迟**，不能套用「CDN 失败加速判死」，
    /// 否则开录 ~15s 就自我了断。首片之前的静默一律走完整 `stall_timeout_ms`、
    /// 不加速；一旦有首片写出，恢复正常（写了首片后再断才是真故障，要快速重连）。
    written_once: bool,
}

impl Default for StopLines {
    fn default() -> Self {
        Self::new(0)
    }
}

impl StopLines {
    /// 以 `now_ms` 为起点建立（开录时刻即视为刚有进展，否则首轮就会被 45s 判死）。
    pub fn new(now_ms: u64) -> Self {
        Self {
            last_progress_ms: now_ms,
            empty_rounds: 0,
            pending_retries: 0,
            playlist_refresh_failures: 0,
            consecutive_cdn_failures: 0,
            stall_timeout_ms: STALL_TIMEOUT_MS,
            stall_err_divisor: 1,
            max_empty: MAX_EMPTY_PLAYLISTS,
            max_pending: MAX_CONSECUTIVE_PENDING_RETRIES,
            max_playlist_failures: MAX_PLAYLIST_REFRESH_FAILURES,
            cdn_refresh_threshold: CDN_FAILURE_REFRESH_THRESHOLD,
            written_once: false,
        }
    }

    /// 覆盖卡死超时（测试/配置）。
    pub fn with_stall_timeout(mut self, ms: u64) -> Self {
        self.stall_timeout_ms = ms;
        self
    }

    /// 覆盖 CDN 故障加速倍数（`recorder.stall_err_divisor`，`<=1` 关闭）。
    pub fn with_stall_err_divisor(mut self, divisor: u32) -> Self {
        self.stall_err_divisor = divisor.max(1);
        self
    }

    /// 覆盖各阈值（测试用）。
    pub fn with_limits(mut self, max_empty: u32, max_pending: u32, max_playlist: u32) -> Self {
        self.max_empty = max_empty;
        self.max_pending = max_pending;
        self.max_playlist_failures = max_playlist;
        self
    }

    /// 真写盘：唯一刷新 `last_progress` 的入口。
    ///
    /// 同时清零两条「失败」线——写进去了就证明 CDN 与清单都活着。
    pub fn on_written(&mut self, now_ms: u64) {
        self.last_progress_ms = now_ms;
        self.consecutive_cdn_failures = 0;
        self.playlist_refresh_failures = 0;
        self.written_once = true;
    }

    /// 清零「连续 CDN 失败」线（清单拉取失败 / 发起重解析前调用）。
    ///
    /// 对齐参考：这两处都会把 `consecutive_cdn_failures` 归零，避免把
    /// 上一轮的分片失败叠加到新一轮的刷新判断上。
    pub fn reset_cdn_failures(&mut self) {
        self.consecutive_cdn_failures = 0;
    }

    /// 单独喂「连续 CDN 失败」（`DownloadFailed` 终判才调，`Evicted` 不调）。
    ///
    /// 返回 `true` 表示已达刷新阈值，主循环应去换清单 URL。
    pub fn on_cdn_failure(&mut self) -> bool {
        self.consecutive_cdn_failures = self.consecutive_cdn_failures.saturating_add(1);
        self.consecutive_cdn_failures >= self.cdn_refresh_threshold
    }

    /// 记一次 CDN 终判失败并给出主循环动作（生产路径入口）。
    ///
    /// 达 [`CDN_FAILURE_REFRESH_THRESHOLD`] 时返回 [`StopVerdict::RefreshPlaylist`]，
    /// 由主循环**真的重拉一次清单**；触发后计数清零，下一轮重新累计，避免刷新风暴。
    /// 只有 `DownloadFailed` 终判会走到这里——`Evicted`（尾片被逐出）不喂这条线。
    pub fn observe_cdn_failure(&mut self) -> StopVerdict {
        if self.on_cdn_failure() {
            self.consecutive_cdn_failures = 0;
            StopVerdict::RefreshPlaylist
        } else {
            StopVerdict::Continue
        }
    }

    /// 只做卡死判定，不动任何失败/空轮计数。
    ///
    /// 对齐参考 `refs/StripchatRecorder` `fetch_loop`：主循环**没有**「连续空轮」
    /// 与「连续 pending」两条提前判死线，只有「45s 没有任何分片写盘」这一条。
    /// 1.2s 节拍下，旧的 `empty_round_limit=10` / `pending_limit=20` 分别会在
    /// ~12s / ~24s 误停正常直播（CDN 抖动、清单短暂冻结）。
    pub fn check_idle(&self, now_ms: u64) -> StopVerdict {
        self.check_stall(now_ms)
    }

    /// 响应式/预热重解析失败一次（同 URL、无 URL、请求失败）。
    ///
    /// 返回 `true` 表示达到 `MAX_PLAYLIST_REFRESH_FAILURES`，应判源已结束。
    pub fn on_playlist_refresh_failure(&mut self) -> bool {
        self.playlist_refresh_failures = self.playlist_refresh_failures.saturating_add(1);
        self.playlist_refresh_failures >= self.max_playlist_failures
    }

    /// 重解析拿到**不同** URL：清单线**不清零**，也不刷新 `last_progress`。
    ///
    /// 换 URL 不等于数据流得进来：CDN 会对同一路流反复下发仅签名不同的
    /// 新地址（`txSecret`/`txTime`），若把「换到新 URL」当恢复，就会形成
    /// 「失败 → 换签名 → 清零 → 再失败」的无限空转——既不判停也不产出
    /// （实测 baoyu 房间如此卡成 0 字节）。真正算恢复的只有两条：
    /// 清单拉取成功（[`Self::on_playlist_fetched`]）与确实写盘
    /// （[`Self::on_written`]）。
    pub fn on_playlist_swapped(&mut self) {
        self.empty_rounds = 0;
        self.pending_retries = 0;
    }

    /// 清单**真正拉取成功**：清零清单失败线。
    ///
    /// 只有它和 [`Self::on_written`] 能把 [`Self::on_playlist_refresh_failure`]
    /// 累计的失败数清掉；重解析换 URL 不算（见 [`Self::on_playlist_swapped`]）。
    pub fn on_playlist_fetched(&mut self) {
        self.playlist_refresh_failures = 0;
    }

    /// 单轮结算：更新计数器并给出动作。
    ///
    /// `now_ms` 用于卡死判定，**每个计数器都按 §7.3 的口径只吃自己的信号**。
    /// 内部先把 `RoundKind` 归约为 L1 三态，再由三态的 `is_progress` / `is_retry`
    /// 驱动判定；`RoundKind` 仅用于在三态内部细分失败落在哪条线。
    pub fn observe(&mut self, kind: RoundKind, now_ms: u64) -> StopVerdict {
        let outcome = RoundOutcome::from(kind);
        self.observe_outcome(&outcome, kind, now_ms)
    }

    /// 以 L1 三态为判定权威结算一轮。
    ///
    /// `outcome` 由 [`RoundKind::into_outcome`] 得到；`is_progress` / `is_retry`
    /// 是唯一的分支条件，`kind` 只负责在三态内部选计数器，避免六类语义各自
    /// 再写一遍「是否算进展 / 是否算失败」——那正是三态分叉的根源。
    ///
    /// 真实录制路径（`SessionRunner::settle_round`）走的就是这里；`observe`
    /// 是同一逻辑的便捷入口（由 `RoundKind` 现场归约）。
    pub fn observe_outcome(
        &mut self,
        outcome: &RoundOutcome,
        kind: RoundKind,
        now_ms: u64,
    ) -> StopVerdict {
        if outcome.is_progress() {
            self.on_written(now_ms);
            self.empty_rounds = 0;
            self.pending_retries = 0;
            return StopVerdict::Continue;
        }
        if outcome.is_retry() {
            match kind {
                RoundKind::PendingRetry => {
                    // 不动 empty：有新片只是没下下来，不是「没内容」
                    self.pending_retries = self.pending_retries.saturating_add(1);
                    if self.pending_retries >= self.max_pending {
                        return StopVerdict::Stop(StopReason::PendingRetries);
                    }
                }
                RoundKind::PlaylistFailed => {
                    self.playlist_refresh_failures =
                        self.playlist_refresh_failures.saturating_add(1);
                    if self.playlist_refresh_failures >= self.max_playlist_failures {
                        return StopVerdict::Stop(StopReason::PlaylistErrors);
                    }
                    // 清单拉不到也算「本轮没新片」，但要受 empty 线约束
                    self.empty_rounds = self.empty_rounds.saturating_add(1);
                    if self.empty_rounds >= self.max_empty {
                        return StopVerdict::Stop(StopReason::EmptyPlaylists);
                    }
                }
                RoundKind::PlaylistSameUrl => {
                    // 同 URL = 媒体列表仍在刚失败的状态，不构成进展（§7.3）
                    self.playlist_refresh_failures =
                        self.playlist_refresh_failures.saturating_add(1);
                    if self.playlist_refresh_failures >= self.max_playlist_failures {
                        return StopVerdict::Stop(StopReason::PlaylistErrors);
                    }
                }
                RoundKind::Downloaded | RoundKind::NoNewSegments | RoundKind::PlaylistSwapped => {
                    unreachable!("Downloaded/NoNewSegments/PlaylistSwapped 不归约为 Retry")
                }
            }
            return self.check_stall(now_ms);
        }
        // Idle：无进展但非错误。
        match kind {
            RoundKind::NoNewSegments => {
                // 清 pending：本轮没新片，谈不上失败
                self.pending_retries = 0;
                self.empty_rounds = self.empty_rounds.saturating_add(1);
                if self.empty_rounds >= self.max_empty {
                    return StopVerdict::Stop(StopReason::EmptyPlaylists);
                }
            }
            RoundKind::PlaylistSwapped => {
                // 换到新 URL **不是恢复**：清单失败线保留（CDN 会反复下发仅签名
                // 不同的地址，清零就等于无限重试）；只清空轮/待重试，且仍不刷新
                // `last_progress`。
                self.empty_rounds = 0;
                self.pending_retries = 0;
            }
            RoundKind::Downloaded
            | RoundKind::PendingRetry
            | RoundKind::PlaylistFailed
            | RoundKind::PlaylistSameUrl => {
                unreachable!("以上三类不归约为 Idle")
            }
        }
        self.check_stall(now_ms)
    }

    /// 卡死兜底：只在两条真进度信号都静默时触发。
    ///
    /// 若连续 CDN 失败尚未清零（`consecutive_cdn_failures > 0`），说明不是
    /// 「安静的下播」而是「CDN 一直在报错但进程没退」，此时用 `stall/divisor`
    /// 的短窗口（下限 8s）提前判死重连——等满 `stall_timeout` 会把整场直播拖死。
    fn check_stall(&self, now_ms: u64) -> StopVerdict {
        let idle_ms = now_ms.saturating_sub(self.last_progress_ms);
        if idle_ms >= self.stall_timeout_ms {
            return StopVerdict::Stop(StopReason::Stall);
        }
        // CDN 故障加速判死只对「已经写出过首片」的稳态生效。
        // 首片落盘前是启动就绪期：平台播放器转圈、分片尚未发布，此时的
        // CDN 拉取失败是正常延迟，加速会把「起录慢」误判成「卡死」——
        // 正是「起录偶发卡死、录起来后没事」的根因。启动期一律走完整
        // stall_timeout_ms，不加速。
        if self.written_once && self.stall_err_divisor > 1 && self.consecutive_cdn_failures > 0 {
            let fast_ms = (self.stall_timeout_ms / u64::from(self.stall_err_divisor)).max(8_000);
            if idle_ms >= fast_ms {
                return StopVerdict::Stop(StopReason::Stall);
            }
        }
        StopVerdict::Continue
    }

    /// 距上次真写盘过了多久。
    pub fn idle_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.last_progress_ms)
    }

    /// 空轮计数。
    pub fn empty_rounds(&self) -> u32 {
        self.empty_rounds
    }

    /// 连续 pending 计数。
    pub fn pending_retries(&self) -> u32 {
        self.pending_retries
    }

    /// 连续清单失败计数。
    pub fn playlist_refresh_failures(&self) -> u32 {
        self.playlist_refresh_failures
    }

    /// 连续 CDN 失败计数。
    pub fn consecutive_cdn_failures(&self) -> u32 {
        self.consecutive_cdn_failures
    }
}

/// 单轮等待时长（对齐 §7.3「按 `calc_wait_time(target_duration)` 等待」）。
///
/// 短分片（≤2s）等 1s：比 TARGETDURATION 的一半还短，保证重叠；
/// 中等（≤6s）等半个分片；长分片等 3s 封顶，避免一拍等太久把窗口错过。
pub fn poll_wait(target_duration_ms: u64) -> u64 {
    poll_wait_with_base(target_duration_ms, POLL_INTERVAL_MS)
}

/// 同 [`poll_wait`]，但把「清单无目标时长」时的兜底间隔换成配置值
/// （`record.poll_interval_ms`）。
pub fn poll_wait_with_base(target_duration_ms: u64, base_ms: u64) -> u64 {
    if target_duration_ms == 0 {
        return base_ms.max(1);
    }
    if target_duration_ms <= 2000 {
        1000
    } else if target_duration_ms <= 6000 {
        target_duration_ms / 2
    } else {
        3000
    }
}

/// 分片终判（对齐 §7.3「三类终判」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentVerdict {
    /// 写盘成功，附带时长。
    Written {
        /// 该分片时长（毫秒）。
        duration_ms: u64,
    },
    /// CDN 边缘已逐出：终判缺失，**计入失败统计但不喂连续失败阈值**。
    Evicted,
    /// 下载/init/转码重试耗尽：计入失败统计**且喂连续失败阈值**。
    DownloadFailed {
        /// 原因。
        reason: String,
    },
}

impl SegmentVerdict {
    /// 是否算真写盘（喂 `last_progress`）。
    pub fn is_written(&self) -> bool {
        matches!(self, Self::Written { .. })
    }

    /// 是否应喂「连续 CDN 失败」线。
    ///
    /// `Evicted` 不喂：清单本身健康，只是这一片被边缘删了，刷新 URL 没用。
    pub fn feeds_cdn_failure(&self) -> bool {
        matches!(self, Self::DownloadFailed { .. })
    }
}

/// 跨轮分片失败账本（§7.3.1）。
///
/// 与 [`crate::segment::SegmentDownloader`] 的单次重试是两层：单次重试管
/// 「这一轮内再试 3 次」，本账本管「跨轮累计 5 次就永久放弃，该位置留缺口」。
/// 没有这一层，一个永远 404 的分片会每轮重试、每轮失败，把整场录制的轮次全拖慢。
#[derive(Debug, Clone, Default)]
pub struct SegmentFailures {
    counts: HashMap<u64, u32>,
    permanent: HashSet<u64>,
    max_failures: u32,
}

impl SegmentFailures {
    /// 默认阈值 `MAX_SEGMENT_FAILURES=5`。
    pub fn new() -> Self {
        Self {
            counts: HashMap::new(),
            permanent: HashSet::new(),
            max_failures: MAX_SEGMENT_FAILURES,
        }
    }

    /// 覆盖阈值。
    pub fn with_max(mut self, max: u32) -> Self {
        self.max_failures = max.max(1);
        self
    }

    /// 记一次失败，返回 `true` 表示已达阈值、**永久放弃**。
    pub fn record_failure(&mut self, seq: u64) -> bool {
        if self.permanent.contains(&seq) {
            return true;
        }
        let n = self.counts.entry(seq).or_insert(0);
        *n = n.saturating_add(1);
        if *n >= self.max_failures {
            self.permanent.insert(seq);
            return true;
        }
        false
    }

    /// 记一次成功：清掉该片失败计数（下轮若再失败重新计）。
    pub fn record_success(&mut self, seq: u64) {
        self.counts.remove(&seq);
    }

    /// 是否已永久放弃。
    pub fn is_permanent(&self, seq: u64) -> bool {
        self.permanent.contains(&seq)
    }

    /// 该片已失败次数。
    pub fn count(&self, seq: u64) -> u32 {
        self.counts.get(&seq).copied().unwrap_or(0)
    }

    /// 永久放弃的片数。
    pub fn permanent_count(&self) -> usize {
        self.permanent.len()
    }

    /// 永久放弃的序号（升序，供缺口账本对账）。
    pub fn permanent_seqs(&self) -> Vec<u64> {
        let mut v: Vec<u64> = self.permanent.iter().copied().collect();
        v.sort_unstable();
        v
    }

    /// 已不再跟踪的片数（成功过的）。
    pub fn clear(&mut self) {
        self.counts.clear();
        self.permanent.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_doc() {
        assert_eq!(POLL_INTERVAL_MS, 1200);
        assert_eq!(SEG_JOB_PERMITS, 8);
        assert_eq!(STALL_TIMEOUT_MS, 45_000);
        assert_eq!(STALL_ERR_DIVISOR, 3);
        assert_eq!(RETRY_DELAYS_MS, [500, 1000, 2000]);
        assert_eq!(INIT_CACHE_CAP, 16);
        assert_eq!(MAX_EMPTY_PLAYLISTS, 10);
        assert_eq!(MAX_SEGMENT_FAILURES, 5);
        assert_eq!(MIN_SEGMENT_SIZE, 128);
        assert_eq!(MAX_CONSECUTIVE_PENDING_RETRIES, 20);
        assert_eq!(MAX_PLAYLIST_REFRESH_FAILURES, 5);
        assert_eq!(CDN_FAILURE_REFRESH_THRESHOLD, 3);
        // 重叠 40%：一拍必须短于 TARGETDURATION
        const { assert!(POLL_INTERVAL_MS < 2000) };
        // 小分片残体阈值必须比 MIN_SEGMENT_SIZE 更保守（防残页）
        const { assert!(TINY_SEGMENT_BYTES > MIN_SEGMENT_SIZE) };
    }

    #[test]
    fn cdn_errors_shorten_stall_window() {
        // 无 CDN 失败：15s 未到 45s 兜底线，继续。
        let mut warm = StopLines::new(0)
            .with_stall_timeout(45_000)
            .with_stall_err_divisor(3);
        assert_eq!(
            warm.observe(RoundKind::NoNewSegments, 15_000),
            StopVerdict::Continue
        );
        // 有连续 CDN 失败、且**已写过首片**（稳态）：45/3 = 15s 即判 Stall。
        let mut bad = StopLines::new(0)
            .with_stall_timeout(45_000)
            .with_stall_err_divisor(3);
        bad.on_written(0); // 模拟已写出首片，进入稳态
        bad.observe_cdn_failure();
        assert_eq!(
            bad.observe(RoundKind::NoNewSegments, 15_000),
            StopVerdict::Stop(StopReason::Stall)
        );
        // 0/1 关闭加速：仍按 45s 兜底。
        let mut off = StopLines::new(0)
            .with_stall_timeout(45_000)
            .with_stall_err_divisor(1);
        off.observe_cdn_failure();
        assert_eq!(
            off.observe(RoundKind::NoNewSegments, 15_000),
            StopVerdict::Continue
        );
    }

    /// 起录就绪期（首片写出前）不套用 CDN 加速判死。
    ///
    /// 回归背景：FC2 播放器起播要转圈十几~几十秒才吐首个可下载分片，这段
    /// CDN 拉取失败属正常延迟；旧逻辑在 `consecutive_cdn_failures>0` 时用
    /// 45/3=15s 加速判死，导致「起录偶发卡死（15s 自杀）、录起来后没事」。
    /// 修复：首片写出前只走完整 45s、不加速。
    #[test]
    fn startup_grace_ignores_cdn_acceleration_until_first_write() {
        let mut s = StopLines::new(0)
            .with_stall_timeout(45_000)
            .with_stall_err_divisor(3);
        // 起录期连续 CDN 失败但还没写出首片。
        s.observe_cdn_failure();
        s.observe_cdn_failure();
        s.observe_cdn_failure();
        // 15s（旧加速线）不该停——仍处启动宽限。
        assert_eq!(
            s.observe(RoundKind::NoNewSegments, 15_000),
            StopVerdict::Continue,
            "首片写出前不应被 CDN 加速线 15s 判死"
        );
        // 30s 仍未到完整 45s 兜底，继续。
        assert_eq!(
            s.observe(RoundKind::NoNewSegments, 30_000),
            StopVerdict::Continue
        );
        // 到 45s 完整兜底才判 Stall。
        assert_eq!(
            s.observe(RoundKind::NoNewSegments, 45_000),
            StopVerdict::Stop(StopReason::Stall)
        );
        // 一旦写出首片，恢复正常加速：此后 CDN 失败 15s 即判死。
        let mut t = StopLines::new(0)
            .with_stall_timeout(45_000)
            .with_stall_err_divisor(3);
        t.on_written(0);
        t.observe_cdn_failure();
        assert_eq!(
            t.observe(RoundKind::NoNewSegments, 15_000),
            StopVerdict::Stop(StopReason::Stall),
            "写出首片后 CDN 失败应恢复 15s 快速判死"
        );
    }

    #[test]
    fn empty_rounds_stop_at_threshold() {
        let mut s = StopLines::new(0);
        for i in 1..MAX_EMPTY_PLAYLISTS {
            let v = s.observe(RoundKind::NoNewSegments, i as u64 * 1000);
            assert_eq!(v, StopVerdict::Continue, "第 {i} 轮不该停");
        }
        let v = s.observe(RoundKind::NoNewSegments, 10_000);
        assert_eq!(v, StopVerdict::Stop(StopReason::EmptyPlaylists));
    }

    #[test]
    fn downloaded_resets_empty_and_pending() {
        let mut s = StopLines::new(0);
        s.observe(RoundKind::NoNewSegments, 1000);
        s.observe(RoundKind::PendingRetry, 2000);
        assert_eq!(s.empty_rounds(), 1);
        assert_eq!(s.pending_retries(), 1);
        s.observe(RoundKind::Downloaded, 3000);
        assert_eq!(s.empty_rounds(), 0);
        assert_eq!(s.pending_retries(), 0);
        assert_eq!(s.idle_ms(3000), 0);
    }

    #[test]
    fn pending_retry_does_not_touch_empty() {
        // 网络抖动 15 轮不该被判成「没内容」
        let mut s = StopLines::new(0);
        for i in 0..15 {
            let v = s.observe(RoundKind::PendingRetry, i * 1000);
            assert_eq!(v, StopVerdict::Continue);
        }
        assert_eq!(s.empty_rounds(), 0);
        assert_eq!(s.pending_retries(), 15);
    }

    #[test]
    fn pending_retries_stop_at_20() {
        let mut s = StopLines::new(0);
        for i in 0..MAX_CONSECUTIVE_PENDING_RETRIES - 1 {
            assert_eq!(
                s.observe(RoundKind::PendingRetry, i as u64),
                StopVerdict::Continue
            );
        }
        assert_eq!(
            s.observe(RoundKind::PendingRetry, 100),
            StopVerdict::Stop(StopReason::PendingRetries)
        );
    }

    #[test]
    fn stall_fires_when_nothing_is_written() {
        // 清单一直健康（NoNewSegments 不刷新 last_progress 之外的信号）
        let mut s = StopLines::new(0).with_stall_timeout(5_000);
        assert_eq!(
            s.observe(RoundKind::NoNewSegments, 4_000),
            StopVerdict::Continue
        );
        assert_eq!(
            s.observe(RoundKind::NoNewSegments, 5_000),
            StopVerdict::Stop(StopReason::Stall)
        );
    }

    #[test]
    fn writing_resets_stall_clock() {
        let mut s = StopLines::new(0).with_stall_timeout(5_000);
        assert_eq!(
            s.observe(RoundKind::Downloaded, 4_000),
            StopVerdict::Continue
        );
        // 从 4000 重新计时
        assert_eq!(
            s.observe(RoundKind::NoNewSegments, 8_000),
            StopVerdict::Continue
        );
        assert_eq!(
            s.observe(RoundKind::NoNewSegments, 9_000),
            StopVerdict::Stop(StopReason::Stall)
        );
    }

    #[test]
    fn swapped_url_is_not_progress() {
        // 换到新 URL 不算进展：URL 换了还是不通，正是要抓的情况
        let mut s = StopLines::new(0).with_stall_timeout(3_000);
        let v = s.observe(RoundKind::PlaylistSwapped, 2_900);
        assert_eq!(v, StopVerdict::Continue);
        assert_eq!(s.idle_ms(2_900), 2_900, "last_progress 不该被刷新");
        assert_eq!(
            s.observe(RoundKind::NoNewSegments, 3_000),
            StopVerdict::Stop(StopReason::Stall)
        );
    }

    #[test]
    fn same_url_counts_as_playlist_failure() {
        let mut s = StopLines::new(0);
        for _ in 0..MAX_PLAYLIST_REFRESH_FAILURES - 1 {
            assert_eq!(
                s.observe(RoundKind::PlaylistSameUrl, 0),
                StopVerdict::Continue
            );
        }
        assert_eq!(
            s.observe(RoundKind::PlaylistSameUrl, 0),
            StopVerdict::Stop(StopReason::PlaylistErrors)
        );
    }

    #[test]
    fn swapped_url_keeps_playlist_failures_until_fetch_ok() {
        // CDN 对同一路流反复下发仅签名不同的地址：换 URL 不能把失败线清零，
        // 否则「失败→换签名→清零→再失败」会无限空转（baoyu 0 字节卡死）。
        let mut s = StopLines::new(0);
        s.observe(RoundKind::PlaylistSameUrl, 0);
        s.observe(RoundKind::PlaylistSameUrl, 0);
        assert_eq!(s.playlist_refresh_failures(), 2);
        s.observe(RoundKind::PlaylistSwapped, 0);
        assert_eq!(
            s.playlist_refresh_failures(),
            2,
            "换到新 URL 不是恢复，失败线必须保留"
        );
        // 只有清单真正拉取成功才清零。
        s.on_playlist_fetched();
        assert_eq!(s.playlist_refresh_failures(), 0);
    }

    #[test]
    fn cdn_failures_trigger_refresh_not_stop() {
        let mut s = StopLines::new(0);
        assert!(!s.on_cdn_failure());
        assert!(!s.on_cdn_failure());
        assert!(s.on_cdn_failure(), "第 3 次达刷新阈值");
        // 写盘成功清零
        s.on_written(10);
        assert_eq!(s.consecutive_cdn_failures(), 0);
    }

    #[test]
    fn observe_cdn_failure_yields_refresh_verdict_and_rearms() {
        let mut s = StopLines::new(0);
        assert_eq!(s.observe_cdn_failure(), StopVerdict::Continue);
        assert_eq!(s.observe_cdn_failure(), StopVerdict::Continue);
        assert_eq!(s.observe_cdn_failure(), StopVerdict::RefreshPlaylist);
        // 触发后清零，下一轮重新累计 3 次才再触发（避免刷新风暴）
        assert_eq!(s.consecutive_cdn_failures(), 0);
        assert_eq!(s.observe_cdn_failure(), StopVerdict::Continue);
        assert_eq!(s.observe_cdn_failure(), StopVerdict::Continue);
        assert_eq!(s.observe_cdn_failure(), StopVerdict::RefreshPlaylist);
        // 写盘成功同样清零
        s.on_written(10);
        assert_eq!(s.consecutive_cdn_failures(), 0);
        assert_eq!(s.observe_cdn_failure(), StopVerdict::Continue);
    }

    #[test]
    fn evicted_does_not_feed_cdn_line() {
        assert!(!SegmentVerdict::Evicted.feeds_cdn_failure());
        assert!(!SegmentVerdict::Evicted.is_written());
        assert!(SegmentVerdict::DownloadFailed { reason: "x".into() }.feeds_cdn_failure());
        assert!(SegmentVerdict::Written { duration_ms: 2000 }.is_written());
    }

    #[test]
    fn poll_wait_adapts_to_target_duration() {
        assert_eq!(poll_wait(0), POLL_INTERVAL_MS);
        assert_eq!(poll_wait(2000), 1000);
        assert_eq!(poll_wait(4000), 2000);
        assert_eq!(poll_wait(6000), 3000);
        assert_eq!(poll_wait(10_000), 3000, "长分片 3s 封顶");
        // 配置了 `record.poll_interval_ms` 时，无目标时长的兜底间隔跟着配置走。
        assert_eq!(poll_wait_with_base(0, 2500), 2500);
        assert_eq!(poll_wait_with_base(0, 0), 1, "0 会退化成忙等，最小钳到 1ms");
    }

    #[test]
    fn segment_failures_give_up_after_threshold() {
        let mut f = SegmentFailures::new();
        for i in 1..MAX_SEGMENT_FAILURES {
            assert!(!f.record_failure(7), "第 {i} 次不该放弃");
        }
        assert!(f.record_failure(7), "第 5 次永久放弃");
        assert!(f.is_permanent(7));
        assert_eq!(f.permanent_count(), 1);
        assert_eq!(f.permanent_seqs(), vec![7]);
        // 已放弃的再记仍然 true
        assert!(f.record_failure(7));
    }

    #[test]
    fn success_clears_failure_count() {
        let mut f = SegmentFailures::new();
        f.record_failure(3);
        f.record_failure(3);
        assert_eq!(f.count(3), 2);
        f.record_success(3);
        assert_eq!(f.count(3), 0);
        assert!(!f.is_permanent(3));
        // 重新计数
        assert!(!f.record_failure(3));
    }

    #[test]
    fn failures_are_per_segment() {
        let mut f = SegmentFailures::new().with_max(2);
        assert!(!f.record_failure(1));
        assert!(f.record_failure(1));
        // 另一片不受影响
        assert!(!f.record_failure(2));
        assert!(!f.is_permanent(2));
    }

    #[test]
    fn round_kind_progress_only_for_downloaded() {
        assert!(RoundKind::Downloaded.is_progress());
        assert!(!RoundKind::NoNewSegments.is_progress());
        assert!(!RoundKind::PendingRetry.is_progress());
        assert!(!RoundKind::PlaylistSwapped.is_progress());
    }

    #[test]
    fn round_kind_into_outcome_maps_l1_tristate() {
        let progress = RoundKind::Downloaded.into_outcome(3, 4096);
        assert!(progress.is_progress());
        assert!(!progress.is_retry());
        match progress {
            RoundOutcome::Progress { segments, bytes } => {
                assert_eq!(segments, 3);
                assert_eq!(bytes, 4096);
            }
            other => panic!("Downloaded 必须归约为 Progress，得到 {other:?}"),
        }

        for kind in [RoundKind::NoNewSegments, RoundKind::PlaylistSwapped] {
            let outcome = kind.into_outcome(0, 0);
            assert_eq!(outcome, RoundOutcome::Idle, "{kind:?} 应归约为 Idle");
            assert!(!outcome.is_progress());
            assert!(!outcome.is_retry());
        }

        for kind in [
            RoundKind::PendingRetry,
            RoundKind::PlaylistFailed,
            RoundKind::PlaylistSameUrl,
        ] {
            let outcome = kind.into_outcome(0, 0);
            assert!(outcome.is_retry(), "{kind:?} 应归约为 Retry");
            assert!(!outcome.is_progress());
            match outcome {
                RoundOutcome::Retry { reason, after } => {
                    assert!(!reason.is_empty());
                    assert!(after > Duration::ZERO);
                }
                other => panic!("{kind:?} 必须归约为 Retry，得到 {other:?}"),
            }
        }
    }

    #[test]
    fn observe_outcome_progress_refreshes_clock_and_clears_failures() {
        let mut s = StopLines::new(0).with_stall_timeout(5_000);
        // 先攒两条失败线：pending 与 empty 都应被 Progress 清掉
        s.observe_outcome(
            &RoundKind::PendingRetry.into_outcome(0, 0),
            RoundKind::PendingRetry,
            1_000,
        );
        s.observe_outcome(
            &RoundKind::NoNewSegments.into_outcome(0, 0),
            RoundKind::NoNewSegments,
            2_000,
        );
        assert_eq!(s.pending_retries(), 0, "NoNewSegments 会清 pending");
        assert_eq!(s.empty_rounds(), 1);

        let progress = RoundKind::Downloaded.into_outcome(2, 2048);
        assert_eq!(
            s.observe_outcome(&progress, RoundKind::Downloaded, 4_000),
            StopVerdict::Continue
        );
        assert_eq!(s.idle_ms(4_000), 0, "Progress 必须刷 last_progress");
        assert_eq!(s.empty_rounds(), 0);
        assert_eq!(s.pending_retries(), 0);
        // 从 4000 重新计时，到 8000 才判 Stall
        assert_eq!(
            s.observe_outcome(&RoundOutcome::Idle, RoundKind::NoNewSegments, 7_999),
            StopVerdict::Continue
        );
        assert_eq!(
            s.observe_outcome(&RoundOutcome::Idle, RoundKind::NoNewSegments, 9_000),
            StopVerdict::Stop(StopReason::Stall)
        );
    }

    #[test]
    fn observe_outcome_retry_feeds_only_selected_counter() {
        let mut via_outcome = StopLines::new(0).with_limits(10, 3, 5);
        let mut via_observe = StopLines::new(0).with_limits(10, 3, 5);
        for i in 0..2 {
            let outcome = RoundKind::PendingRetry.into_outcome(0, 0);
            assert_eq!(
                via_outcome.observe_outcome(&outcome, RoundKind::PendingRetry, i),
                via_observe.observe(RoundKind::PendingRetry, i),
                "三态路径必须与原六类路径等价"
            );
        }
        assert_eq!(via_outcome.pending_retries(), 2);
        assert_eq!(via_outcome.empty_rounds(), 0, "Retry 不该喂 empty 线");
        assert_eq!(via_outcome.playlist_refresh_failures(), 0);
        let outcome = RoundKind::PendingRetry.into_outcome(0, 0);
        assert_eq!(
            via_outcome.observe_outcome(&outcome, RoundKind::PendingRetry, 9),
            StopVerdict::Stop(StopReason::PendingRetries)
        );

        // PlaylistFailed 的 Retry 同时喂清单失败线与空轮线（max_empty=2 → 第二次到线）
        let mut s = StopLines::new(0).with_limits(2, 20, 5);
        let outcome = RoundKind::PlaylistFailed.into_outcome(0, 0);
        assert_eq!(
            s.observe_outcome(&outcome, RoundKind::PlaylistFailed, 0),
            StopVerdict::Continue
        );
        assert_eq!(
            s.observe_outcome(&outcome, RoundKind::PlaylistFailed, 1),
            StopVerdict::Stop(StopReason::EmptyPlaylists)
        );
        assert_eq!(s.playlist_refresh_failures(), 2);
        assert_eq!(s.pending_retries(), 0, "清单失败不该喂 pending 线");
    }
}
