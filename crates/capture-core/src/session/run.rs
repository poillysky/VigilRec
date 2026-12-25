//! 写入协调：轮询节拍、非阻塞收割、判停线结算与派发（`run` 主循环）。

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinSet;
use vigilrec_media::ingest::IngestError;
use vigilrec_media::m3u8::HlsSegment;
use vigilrec_media::sniff::is_init_segment;

use crate::limiter::{CancelFlag, DownloadRateLimiter};
use crate::ordered::{judge_tail_404, TailVerdict, WriteDecision};
use crate::segment::{ByteRange, SegmentOutcome};
use crate::stopline::{
    RoundKind, StopReason, StopVerdict, MAX_STALL_REFRESHES, STALL_REFRESH_AFTER_MS,
    STALL_REFRESH_INTERVAL_MS, WARM_REFRESH_INTERVAL_MS,
};

use super::{
    now_ms, DownloadJob, FetchedPlaylist, PlaylistRefresh, SegmentFetcher, SessionOutcome,
    SessionRunner, ACTIVE_DOWNLOAD_POLL_MS,
};

/// 清单 `#EXT-X-MEDIA-SEQUENCE` 一次前进超过该值，就先怀疑拿到的是「另一份/
/// 被缓存的清单」，复核一次再当真。
const PLAYLIST_JUMP_TOLERANCE: u64 = 120;

/// 复核的最小间隔（墙钟毫秒）：异常源不该把清单请求数翻倍。
const PLAYLIST_VERIFY_MIN_INTERVAL_MS: u64 = 30_000;

/// stall 原地等待的退避上限（毫秒）；默认次数由 `SessionConfig::default()` 给 8 次。
const STALL_HOLD_BACKOFF_MAX_MS: u64 = 15_000;

/// 取 URL 的 host（小写，含端口）；解析不出返回 `None`。
///
/// 只用来判断「是否换了边缘节点」，为此引 `url` 依赖不值得。
fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r)?;
    let host = rest.split(['/', '?', '#']).next()?;
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// 一个分片任务的回报（含 init 世代快照）。
#[derive(Debug)]
struct JobReport {
    seq: u64,
    duration_ms: u64,
    is_tail: bool,
    generation: u64,
    job: DownloadJob,
    /// `(init URL, 取回的字节；`None` = 取回失败)`。
    init: Option<(String, Option<Vec<u8>>)>,
    outcome: SegmentOutcome,
}

/// 单拍收割统计。
#[derive(Debug, Default)]
struct HarvestStats {
    /// 写盘成功片数。
    progressed: u32,
    /// 写盘字节数。
    bytes: u64,
    /// 普通下载失败片数（喂连续 CDN 失败线）。
    cdn_failures: u32,
    /// 尾片 404 等待发布（不喂 CDN 失败线）。
    tail_waiting: u32,
    /// 被取消。
    cancelled: bool,
}

/// 可被取消打断的等待；返回 `true` 表示等待期间收到取消。
///
/// 对齐 `refs/screc` 的 `interruptible_sleep`：停止录制时不必等满一个轮询
/// 节拍，关闭延迟从「最多 1.2s」降到「立即」。
pub(super) async fn sleep_or_cancel(cancel: &CancelFlag, ms: u64) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(ms)) => false,
        _ = cancel.cancelled() => true,
    }
}

/// 一个下载任务的完整生命周期：媒体 → init → 回报。
///
/// init 取回放在任务内（而不是轮询线程）正是参考实现的做法：轮询节拍不受
/// init 网络耗时影响；同一 URL 的 init 由取回器内部缓存去重，实际只下一次。
/// init 取不回时该片按普通下载失败处理（没有 moov 的媒体片写不进去）。
async fn run_job(
    fetcher: Arc<dyn SegmentFetcher>,
    job: DownloadJob,
    limiter: Arc<DownloadRateLimiter>,
    cancel: CancelFlag,
) -> JobReport {
    let seq = job.seq;
    let duration_ms = job.duration_ms;
    let is_tail = job.is_tail;
    let generation = job.generation;
    let init_url = job.init_url.clone();
    let outcome = fetcher.fetch(&job, &limiter, &cancel).await;
    let init = match (&outcome, init_url) {
        (SegmentOutcome::Downloaded { .. }, Some(url)) => {
            let got = fetcher.fetch_init(&url, &limiter, &cancel).await;
            let bytes = match got {
                SegmentOutcome::Downloaded { data, .. } if !data.is_empty() => Some(data),
                SegmentOutcome::Cancelled => {
                    return JobReport {
                        seq,
                        duration_ms,
                        is_tail,
                        generation,
                        job,
                        init: None,
                        outcome: SegmentOutcome::Cancelled,
                    };
                }
                _ => None,
            };
            Some((url, bytes))
        }
        _ => None,
    };
    JobReport {
        seq,
        duration_ms,
        is_tail,
        generation,
        job,
        init,
        outcome,
    }
}

/// 按清单顺序为每个分片计算当时生效的 init URL（纯函数，便于单测）。
fn playlist_init_map(
    playlist: &vigilrec_media::m3u8::MediaPlaylist,
    previous_init: Option<String>,
) -> (
    std::collections::BTreeMap<u64, Option<String>>,
    Option<String>,
) {
    let mut cur = previous_init;
    let mut map = std::collections::BTreeMap::new();
    for seg in &playlist.segments {
        if let Some(init) = &seg.init {
            cur = Some(init.clone());
        }
        map.insert(seg.seq, cur.clone());
    }
    (map, cur)
}

/// 判定清单序号是否可疑且已过复核限频（纯函数，便于单测）。
fn playlist_verify_due(prev: Option<u64>, cur: u64, last_verify_ms: u64, now_ms: u64) -> bool {
    let Some(prev) = prev else {
        return false;
    };
    let suspicious = cur < prev || cur.saturating_sub(prev) > PLAYLIST_JUMP_TOLERANCE;
    suspicious && now_ms.saturating_sub(last_verify_ms) >= PLAYLIST_VERIFY_MIN_INTERVAL_MS
}

/// 换边缘后新清单末尾 seq 落后已写水位不超过该片数，视为同一序号体系的
/// 滑动窗口略滞后：保留水位线等边缘追平；超过才视为源侧重编号并重新定基。
///
/// 实测 stripchat 在 `doppiocdn.com` / `.org` 两侧切换时，新边缘窗口末尾
/// 正好等于已写水位（如 last=858 / watermark=858），原逻辑按 `last < next`
/// 立即 rebaseline 会把 856~858、963~965、978~980 重新下载写一遍（idx 出现
/// 重复分片、时长被拉长）。
const RENUMBER_REBASE_MIN_LAG: u64 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenumberAction {
    /// 保留现有去重水位与序号缓冲，让追平后的新片自然通过。
    KeepWatermark,
    /// 源侧编号体系真的变了：按新清单首片重新定基。
    Rebaseline,
}

fn renumber_action(last: u64, last_written: Option<u64>, next: Option<u64>) -> RenumberAction {
    let watermark = last_written.or_else(|| next.map(|n| n.saturating_sub(1)));
    let Some(w) = watermark else {
        return RenumberAction::KeepWatermark;
    };
    if last >= w {
        return RenumberAction::KeepWatermark;
    }
    if w.saturating_sub(last) > RENUMBER_REBASE_MIN_LAG {
        RenumberAction::Rebaseline
    } else {
        RenumberAction::KeepWatermark
    }
}

impl SessionRunner {
    /// 过程抖动内层等待：保持同一 part 继续写，**不封口、不切分、不结束 run**。
    ///
    /// `stall` / `playlist_errors` / `pending_retries` 都先在这里吸收；返回 `true`
    /// 表示已等待、调用方应继续本轮轮询；预算耗尽返回 `false`，交回判停。
    async fn hold_unhealthy(&mut self, reason: StopReason) -> bool {
        if self.stall_waits >= self.cfg.stall_hold_max_waits {
            return false;
        }
        // 「手动停止再开始就能录一会」说明完整重新解析会给出新的清单地址：
        // 第 1/3/5 次等待走完整 `probe → resolve`（等价人工重启），其余只走
        // 平台轻量换址，避免所有 HLS 平台抖动时反复打完整接口。
        self.stall_waits = self.stall_waits.saturating_add(1);
        let refresh = if matches!(self.stall_waits, 1 | 3 | 5) {
            self.source.re_resolve_fresh().await
        } else {
            self.source.re_resolve().await
        };
        if let PlaylistRefresh::Swapped(url) = refresh {
            let changed = self.last_playlist_url.as_deref() != Some(url.as_str());
            if changed {
                tracing::info!(
                    host = %url_host(&url).unwrap_or_default(),
                    "抖动等待期间换到新清单地址，继续本 part"
                );
                self.apply_playlist_swap(&url);
            }
        }
        let base_ms = self.cfg.stall_hold_backoff_base_ms.max(1);
        let backoff_ms = (base_ms << self.stall_waits.min(4)).min(STALL_HOLD_BACKOFF_MAX_MS);
        tracing::warn!(
            reason = reason.as_str(),
            attempts = self.stall_waits,
            backoff_ms,
            "过程抖动：同一 part 继续等待，不切分"
        );
        if sleep_or_cancel(&self.cancel, backoff_ms).await {
            return false;
        }
        // 等待本身不是数据进展，但必须重置停滞时钟，否则下一轮立刻再次判停。
        self.stops.on_written(now_ms().max(0) as u64);
        true
    }

    /// 抖动原因先尝试内层原地续录；预算耗尽或非抖动原因才返回终局。
    async fn stop_or_hold(&mut self, reason: StopReason) -> Option<SessionOutcome> {
        if matches!(reason, StopReason::Stall) && self.hold_unhealthy(reason).await {
            return None;
        }
        Some(self.outcome_stopped(reason))
    }

    /// 本轮清单序号是否可疑（回退 / 大跳号），且已过复核限频。
    ///
    /// 只做判定，不改状态；调用方负责记账 `last_verify_ms` 并用复核结果覆盖。
    fn playlist_needs_verify(&self, cur: u64, now_ms: u64) -> bool {
        playlist_verify_due(self.last_media_sequence, cur, self.last_verify_ms, now_ms)
    }

    /// 真实录制轮次结算：L2 六类语义 → L1 三态 → 判停线。
    ///
    /// `into_outcome` 把本轮分片数/字节数带进 `Progress`，把三类失败带进
    /// `Retry{reason,after}`；随后由三态的 `is_progress` / `is_retry` 裁定
    /// 该刷写盘时钟还是该喂失败线。`RoundKind` 只在三态内部细分计数落点，
    /// 不再各自维护一套「算不算进展」的判定——那是 L1/L2 语义分叉的根源。
    fn settle_round(
        &mut self,
        kind: RoundKind,
        segments: u32,
        bytes: u64,
        now_ms: u64,
    ) -> StopVerdict {
        let outcome = kind.into_outcome(segments, bytes);
        let mut verdict = self.stops.observe_outcome(&outcome, kind, now_ms);
        if outcome.is_progress() {
            tracing::debug!(segments, bytes, "轮次结算：Progress（已刷写盘时钟）");
        } else if outcome.is_retry() {
            tracing::debug!(?kind, "轮次结算：Retry（失败计数已更新）");
        }

        // CDN 失败线：`PendingRetry` 是「有新片但一个都没下下来」的 DownloadFailed
        // 终判，才喂这条线。`Evicted`（尾片被逐出）走 skip_permanent 不经过
        // settle_round，天然不喂；`PlaylistSwapped`/`PlaylistSameUrl` 走清单线，也不喂。
        if kind == RoundKind::PendingRetry {
            match self.stops.observe_cdn_failure() {
                StopVerdict::RefreshPlaylist if !verdict.is_stop() => {
                    verdict = StopVerdict::RefreshPlaylist;
                }
                _ => {}
            }
        }
        verdict
    }

    /// 把 `settle_round` 的动作翻成「停录原因 / 待重拉」。
    ///
    /// `Stop` 直接停；`RefreshPlaylist` 记入 `need_refresh`，由主循环顶部
    /// **真的调用 `source.refresh()`** 重拉一次清单（不是打日志）。
    fn take_verdict(verdict: StopVerdict, need_refresh: &mut bool) -> Option<StopReason> {
        match verdict {
            StopVerdict::Stop(reason) => Some(reason),
            StopVerdict::RefreshPlaylist => {
                *need_refresh = true;
                None
            }
            StopVerdict::Continue => None,
        }
    }

    /// 跑完整条会话直到结束/判停/取消。
    ///
    /// `now_ms` 是开录墙钟。判停线全程用墙钟毫秒（不是 `Instant`）——「暂停两
    /// 小时再恢复」这种场景必须能判出超时。
    pub async fn run(&mut self, start_ms: i64) -> SessionOutcome {
        // `start_ms <= 0` 视为「现在」——判停线用墙钟，用 0 会立刻判 Stall
        let mut clock = if start_ms > 0 {
            start_ms as u64
        } else {
            now_ms().max(0) as u64
        };
        // 预取下一轮清单：本轮派发完立刻开始拉，省一个 RTT
        let mut prefetch: Option<tokio::task::JoinHandle<Result<FetchedPlaylist, IngestError>>> =
            None;
        // 上一轮 settle 给出 `RefreshPlaylist` 时置位：下一轮顶部真的重拉一次清单。
        let mut need_refresh = false;
        // 预热刷新按墙钟 30s 一次；基线取会话开始时刻，避免一启动就重解析。
        self.last_warm_refresh_ms = clock;
        // 跨拍存活的在飞下载任务：轮询**不再等它们**，每拍只非阻塞收割已完成的。
        //
        // 这是「清单节拍不被下载耗时拖住」的关键（对齐参考
        // `refs/StripchatRecorder` `fetch_loop`：1.2s 固定节拍拉清单 + report
        // 通道异步收结果）。旧实现 `join_next().await` 要等本轮 8 片全下完，
        // 实测一拍 8–19s，而 live 清单窗口只有 ~3 片（6s）——下载期间整段
        // 窗口滑过，每轮稳定丢 1–2 片，日志就是 `清单出现缺口`。
        let mut in_flight: JoinSet<JobReport> = JoinSet::new();
        // 已建任务但尚未收尾的 seq（在飞 + 等并发许可），防同一片跨拍重复派发。
        let mut queued: std::collections::HashSet<u64> = std::collections::HashSet::new();
        // 已建任务但没抢到并发许可，留到下一拍继续派发。
        let mut pending_jobs: std::collections::VecDeque<DownloadJob> =
            std::collections::VecDeque::new();

        let mut last_stall_written = self.written;
        loop {
            if self.cancel.is_cancelled() {
                return self.outcome_cancelled();
            }
            // 每拍以当前墙钟为准：清单/init 等 await 可能耗时，沿用上一拍时钟
            // 会把停滞窗口判短（参考实现同样每轮取一次 now）。
            clock = now_ms().max(0) as u64;
            if let Some(err) = self.writer.take_error() {
                tracing::error!(error = %err, "写线程报错，录制中止");
                return self.outcome_stopped(StopReason::Stall);
            }
            // 本拍有入队/缺口/换 URL 时跳过轮间 sleep，立刻追下一拍。
            let mut skip_sleep = false;

            // ---- 段 0：预热刷新（每 30s 后台重取清单 URL） ----
            // 对齐参考 `fetch_loop`：周期重取让在用 URL 的年龄有上界；只有拿到
            // **不同的** URL 才换。失败静默（debug），旧 URL 继续服役。
            if self.warm_task.as_ref().is_some_and(|h| h.is_finished()) {
                if let Some(handle) = self.warm_task.take() {
                    match handle.await {
                        Ok(PlaylistRefresh::Swapped(url))
                            if (self.is_new_source_url(&url)
                                || self.last_playlist_url.as_deref() != Some(url.as_str()))
                                && self.stops.idle_ms(clock) >= STALL_REFRESH_AFTER_MS =>
                        {
                            // 换到不同 URL（含只换 aid / 签名）**且当前已停更**才切：
                            // SOOP 这类源重新 assign 会给出新的滚动清单，等价于「手动
                            // 停止再开始」。健康时一律不切：pandatv 等源每次预热刷新都
                            // 返回新签名 URL，无条件切会每 30s 重选 CDN 边缘，换边缘清空
                            // 待派发队列 + 序号重排，导致分片丢失、清单跳号补洞。
                            // 旧签名真过期时 fetch 失败分支会重新解析并无条件换址兜底。
                            tracing::info!(
                                host = %url_host(&url).unwrap_or_default(),
                                "预热刷新：清单地址换新"
                            );
                            if let Some(handle) = prefetch.take() {
                                handle.abort();
                            }
                            self.apply_playlist_swap(&url);
                        }
                        Ok(PlaylistRefresh::NotRecordable(status)) => {
                            tracing::warn!(%status, "预热刷新：流已不可录制，结束会话");
                            if let Some(out) = self
                                .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                                .await
                            {
                                return out;
                            }
                            return self.outcome_ended();
                        }
                        Ok(PlaylistRefresh::RoomChanged) => {
                            tracing::info!("预热刷新：主播已换场次，结束当前会话");
                            if let Some(out) = self
                                .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                                .await
                            {
                                return out;
                            }
                            return self.outcome_ended();
                        }
                        Ok(PlaylistRefresh::NoUrl(status)) => {
                            tracing::debug!(%status, "预热刷新：暂无可录制 URL");
                        }
                        Ok(PlaylistRefresh::Failed(e)) => {
                            tracing::debug!(%e, "预热刷新失败（旧 URL 继续服役）");
                        }
                        Ok(PlaylistRefresh::Swapped(_)) | Ok(PlaylistRefresh::Unsupported) => {}
                        Err(e) => tracing::debug!(%e, "预热刷新任务异常"),
                    }
                }
            }
            if self.warm_task.is_none()
                && clock.saturating_sub(self.last_warm_refresh_ms) >= WARM_REFRESH_INTERVAL_MS
            {
                self.last_warm_refresh_ms = clock;
                let src = self.source.clone();
                self.warm_task = Some(vigilrec_task::TaskSet::process_global().spawn(
                    "capture-warm-re-resolve",
                    async move { src.re_resolve().await },
                ));
            }

            // ---- 段 0：非阻塞收割已完成分片 ----
            // 只取「已经回来的」，没回来的继续飞——轮询节拍因此恒定，
            // 不会随下载耗时漂移，清单窗口不再整段滑过。
            let mut stats = HarvestStats::default();
            while let Some(joined) = in_flight.try_join_next() {
                let Ok(report) = joined else { continue };
                let one = self.handle_report(report, &mut queued, &mut pending_jobs, true);
                stats.progressed = stats.progressed.saturating_add(one.progressed);
                stats.bytes = stats.bytes.saturating_add(one.bytes);
                stats.cdn_failures = stats.cdn_failures.saturating_add(one.cdn_failures);
                stats.tail_waiting = stats.tail_waiting.saturating_add(one.tail_waiting);
                stats.cancelled |= one.cancelled;
            }
            if stats.cancelled {
                return self.outcome_cancelled();
            }
            // 只有「真的交给写线程落盘了分片」才算进展：下载进了重排但写队列满
            // 一直 Retry 的片不能刷停滞时钟，否则写线程卡死/满盘时永远判不了 stall。
            let wrote_delta = self.written.saturating_sub(last_stall_written);
            last_stall_written = self.written;
            if wrote_delta > 0 {
                self.stall_waits = 0;
                let seg_n = u32::try_from(wrote_delta).unwrap_or(u32::MAX);
                if let Some(reason) = Self::take_verdict(
                    self.settle_round(RoundKind::Downloaded, seg_n, stats.bytes, clock),
                    &mut need_refresh,
                ) {
                    if let Some(out) = self.stop_or_hold(reason).await {
                        return out;
                    }
                    continue;
                }
            } else {
                // 对齐参考：没有「连续空轮 / 连续 pending」提前判死，只有
                // 「45s 没有任何分片写盘」这一条兜底线。
                if let StopVerdict::Stop(reason) = self.stops.check_idle(clock) {
                    // 长时间无写盘：挂起的下载任务（连接半开/慢）会占满并发许可，
                    // 把整条会话饿死到 `segment_timeout`（默认 60s），窗口滑过
                    // 后恢复只能大跳号补洞。这里先中止在飞任务、清空待派发队列
                    // 释放许可；下一轮按最新清单窗口重派，把最坏停滞压到一个
                    // stall 周期（45s）而不是 5 分钟。
                    in_flight.abort_all();
                    queued.clear();
                    pending_jobs.clear();
                    if let Some(out) = self.stop_or_hold(reason).await {
                        return out;
                    }
                    continue;
                }
                // 每个普通失败喂一次连续 CDN 失败线；达阈值即响应式重解析。
                for _ in 0..stats.cdn_failures {
                    if self.stops.on_cdn_failure() {
                        need_refresh = true;
                    }
                }
                if stats.tail_waiting > 0 {
                    tracing::debug!(
                        count = stats.tail_waiting,
                        "尾片尚未发布，下轮重试（不喂 CDN 失败线）"
                    );
                }
            }

            // ---- 段 0：响应式重解析 ----
            // 参考实现：CDN 连续失败时重新解析播放地址；拿到**不同** URL 才算命中，
            // 同 URL 按刷新失败计数，不回退到「拿死 URL 做热循环」。
            if need_refresh {
                need_refresh = false;
                if let Some(handle) = prefetch.take() {
                    handle.abort();
                }
                self.stops.reset_cdn_failures();
                match self.source.re_resolve().await {
                    PlaylistRefresh::Swapped(url) => {
                        if self.last_playlist_url.as_deref() == Some(url.as_str()) {
                            tracing::warn!("重解析仍返回同一清单 URL，按刷新失败计数");
                            if self.stops.on_playlist_refresh_failure() {
                                if let Some(out) =
                                    self.stop_or_hold(StopReason::PlaylistErrors).await
                                {
                                    return out;
                                }
                            }
                        } else {
                            // 只要地址不同（哪怕只换 aid / 签名）就启用：新地址
                            // 可能指向另一节点、清单会重新滚动。**不当作恢复**：
                            // 清单是否能拉到由下一轮 `fetch` 决定，成功才清零失败线。
                            tracing::info!(
                                host = %url_host(&url).unwrap_or_default(),
                                "重新解析到新清单地址"
                            );
                            self.apply_playlist_swap(&url);
                            continue;
                        }
                    }
                    PlaylistRefresh::RoomChanged => {
                        tracing::info!("主播已换到新直播，结束当前场次");
                        if let Some(out) = self
                            .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                            .await
                        {
                            return out;
                        }
                        return self.outcome_ended();
                    }
                    PlaylistRefresh::NotRecordable(status) => {
                        tracing::warn!(%status, "流当前不可录制，结束会话");
                        if let Some(out) = self
                            .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                            .await
                        {
                            return out;
                        }
                        return self.outcome_ended();
                    }
                    PlaylistRefresh::NoUrl(status) => {
                        tracing::warn!(%status, "可录制但未返回播放地址");
                        if self.stops.on_playlist_refresh_failure() {
                            if let Some(out) = self.stop_or_hold(StopReason::PlaylistErrors).await {
                                return out;
                            }
                        }
                    }
                    PlaylistRefresh::Failed(e) => {
                        tracing::warn!(%e, "重新解析清单 URL 失败");
                        if self.stops.on_playlist_refresh_failure() {
                            if let Some(out) = self.stop_or_hold(StopReason::PlaylistErrors).await {
                                return out;
                            }
                        }
                    }
                    PlaylistRefresh::Unsupported => {}
                }
            }

            // ---- 段 1：轮询 ----
            let fetched = match prefetch.take() {
                Some(handle) => match handle.await {
                    Ok(r) => r,
                    Err(_) => self.source.fetch().await,
                },
                None => self.source.fetch().await,
            };

            let fetched = match fetched {
                Ok(mut f) => {
                    // 清单真的拉到了：这才算恢复，清清单失败线。
                    self.stops.on_playlist_fetched();
                    // 序号回退 / 大跳号先怀疑「CDN 缓存了旧窗口」：带 no-cache 立即
                    // 重取同一地址一次，以第二次为准（限频，异常源不翻倍请求）。
                    if self.playlist_needs_verify(f.playlist.media_sequence, clock) {
                        self.last_verify_ms = clock;
                        if let Ok(again) = self.source.fetch().await {
                            if again.url == f.url {
                                tracing::debug!(
                                    first = f.playlist.media_sequence,
                                    again = again.playlist.media_sequence,
                                    "清单序号异常，已复核一次"
                                );
                                f = again;
                            }
                        }
                    }
                    // 换 host = 换了边缘节点：不同边缘的 live 窗口序号并不同步，
                    // 必须重置序号水位线（不判回退、不补洞），否则正常换节点会被
                    // 记成「分片序号回退 / 清单跳号」。
                    let host = url_host(&f.url);
                    if let (Some(now_host), Some(prev_host)) =
                        (host.as_deref(), self.last_source_host.as_deref())
                    {
                        if now_host != prev_host {
                            tracing::info!(
                                from = prev_host,
                                to = now_host,
                                "清单 host 变化（换边缘），检查序号基线"
                            );
                            self.generation = self.generation.wrapping_add(1);
                            queued.clear();
                            pending_jobs.clear();
                            // 不在此处按窗口首 seq 盲目降低水位：多数 CDN 换边缘序号并不回退，
                            // 降水位会把已写分片重下重写进当前 part。交给下面的 last < next 复核。
                            self.renumber_pending = true;
                        }
                    }
                    self.last_source_host = host;
                    self.last_media_sequence = Some(f.playlist.media_sequence);
                    // 常规轮询才更新基线；重拉的比较在上面单独做。
                    self.last_playlist_url = Some(f.url.clone());
                    // 目标时长是「缺失序号按多少补」的唯一依据，每轮跟着清单走
                    // （`docs/02` §4.3：清单累计位置 = `#EXTINF` 累加 + 缺片 × 目标时长）。
                    self.target_duration_ms = f.playlist.target_duration_ms;
                    f
                }
                Err(e) if e.is_normal_end() => {
                    // 源已下播：把待派发/在飞分片全部收完、剩余连续前缀写完再收工。
                    // 直接返回会把拆解后仍在下载的最后几片整段丢掉。
                    tracing::info!(error = %e, "清单返回正常结束，等待在飞分片收尾");
                    if let Some(out) = self
                        .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                        .await
                    {
                        return out;
                    }
                    return self.outcome_ended();
                }
                Err(e) => {
                    tracing::warn!(error = %e, "清单拉取失败");
                    // 对齐参考：拉取失败先清零分片失败线，再走响应式重解析。
                    self.stops.reset_cdn_failures();
                    // 清单失败线必须在本轮就累计一次：重解析即使返回仅签名不同
                    // 的新 URL，只要清单还拉不到就**不是恢复**。否则会形成
                    // 「失败 → 换签名 → 判为新 URL → 清零 → 再失败」的无限空转，
                    // 既不判停也不产出（实测 baoyu 房间 0 字节卡死）。
                    let exhausted = self.stops.on_playlist_refresh_failure();
                    match self.source.re_resolve().await {
                        PlaylistRefresh::Swapped(url) => {
                            // 拉不到清单时，只要地址不同（含只换 aid / 签名）就启用，
                            // 别死守一个已经失效的地址。
                            if self.last_playlist_url.as_deref() != Some(url.as_str()) {
                                tracing::info!(
                                    host = %url_host(&url).unwrap_or_default(),
                                    "清单拉取失败后重新解析到新地址"
                                );
                                self.apply_playlist_swap(&url);
                            }
                            if exhausted {
                                if let Some(out) =
                                    self.stop_or_hold(StopReason::PlaylistErrors).await
                                {
                                    return out;
                                }
                            }
                            continue;
                        }
                        PlaylistRefresh::NoUrl(_)
                        | PlaylistRefresh::Failed(_)
                        | PlaylistRefresh::Unsupported => {
                            if exhausted {
                                if let Some(out) =
                                    self.stop_or_hold(StopReason::PlaylistErrors).await
                                {
                                    return out;
                                }
                            }
                        }
                        PlaylistRefresh::RoomChanged => {
                            tracing::info!("主播已换到新直播，结束当前场次");
                            if let Some(out) = self
                                .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                                .await
                            {
                                return out;
                            }
                            return self.outcome_ended();
                        }
                        PlaylistRefresh::NotRecordable(status) => {
                            tracing::warn!(%status, "流已不可录制，结束会话");
                            if let Some(out) = self
                                .drain_in_flight(&mut in_flight, &mut queued, &mut pending_jobs)
                                .await
                            {
                                return out;
                            }
                            return self.outcome_ended();
                        }
                    }
                    if sleep_or_cancel(&self.cancel, self.cfg.poll_interval_ms).await {
                        return self.outcome_cancelled();
                    }
                    continue;
                }
            };

            // 换 URL 后若清单编号真的回退（源侧重基线），重置序号水位线；
            // 这里只在新清单最大 seq 小于当前水位线时动手，正常换 URL 不触发。
            if self.renumber_pending {
                self.renumber_pending = false;
                let first = fetched.playlist.segments.first().map(|s| s.seq);
                let last = fetched.playlist.segments.last().map(|s| s.seq);
                if let (Some(first), Some(last)) = (first, last) {
                    let last_written = self.ordered.last_written();
                    match renumber_action(last, last_written, self.reorder.next_seq()) {
                        RenumberAction::Rebaseline => {
                            tracing::info!(
                                first,
                                last,
                                watermark = last_written,
                                "清单编号明显回退，重置序号水位线"
                            );
                            self.generation = self.generation.wrapping_add(1);
                            self.reorder.rebaseline(first);
                            self.ordered.rebaseline(first);
                            // 时间轴接着当前累计端点走：新编号首片不应被当成回退告警/补洞。
                            self.timeline_prev_seq = if first > 0 { Some(first - 1) } else { None };
                            queued.clear();
                            pending_jobs.clear();
                        }
                        RenumberAction::KeepWatermark => {
                            if last_written.is_some_and(|w| last < w) {
                                tracing::info!(
                                    first,
                                    last,
                                    watermark = last_written,
                                    "新边缘窗口略滞后于已写水位，保留水位线等待追平"
                                );
                            }
                        }
                    }
                }
            }

            // 解析清单 → 缺口账本
            let all: Vec<u64> = fetched.playlist.segments.iter().map(|s| s.seq).collect();
            let report = self
                .gaps
                .observe(Some(fetched.playlist.media_sequence), &all);
            if report.has_gap() {
                tracing::warn!(gap = %report.render(), missing = report.missing, "清单出现缺口");
            }

            // 期望校准：清单里已消失、且不在飞/待派的序号永远不会再来。不顶掉
            // 的话水位线会死等它（尾片 404 滑出窗口是典型），后面所有片只进内存
            // 不写盘，最后 45s 判 Stall。
            let live: std::collections::HashSet<u64> = all.iter().copied().collect();
            let dropped = self
                .reorder
                .retain_expected(|seq| live.contains(&seq) || queued.contains(&seq));
            if dropped > 0 {
                tracing::debug!(dropped, "清单滑窗：顶掉已不会再到的期望序号");
            }

            // init 变更点按**整份清单**推进（含已处理过的条目），并立即后台预热。
            // 参考实现同样在扫描时更新 `cur_init_url` 并 spawn 预取，等任务真正
            // 写盘时缓存基本已就绪，不占轮询节拍。
            let (init_by_seq, next_init) =
                playlist_init_map(&fetched.playlist, self.cur_init_url.clone());
            for seg in &fetched.playlist.segments {
                if seg.discontinuity {
                    self.seg_discontinuities.insert(seg.seq);
                }
                if let Some(init) = &seg.init {
                    self.fetcher.prefetch_init(init);
                }
            }
            self.cur_init_url = next_init;

            // 首份非空清单只从直播边缘（最后一片）开始：窗口里的前几片是
            // **开录之前**就已经播完的内容。全量下载会让「正在录制」在头两秒
            // 跳到整窗大小、首个分片时长被拉长，也白白多写几 MB 回看。
            // 缺口账本仍用**整份清单**做首轮基线（见上面的 `gaps.observe`），
            // 所以跳过的前缀不会被误报成录制缺口；重排缓冲也会从首个真正
            // 入队的序号起步，不会死等前面那些片。
            // 静态 VOD（DASH 静态 MPD 标 playlist_type=VOD）要完整下载；
            // HLS 首份清单即便带 ENDLIST 仍按既有约定从直播边缘起录（参考 fetch_loop）。
            let edge_skip = if self.first_playlist
                && fetched.playlist.playlist_type.as_deref() != Some("VOD")
                && !fetched.playlist.segments.is_empty()
            {
                self.first_playlist = false;
                let last = fetched.playlist.segments.last().map(|s| s.seq);
                if let Some(seq) = last {
                    tracing::info!(
                        skipped = fetched.playlist.segments.len().saturating_sub(1),
                        from_seq = seq,
                        "首轮清单：跳过已播回看窗口，从直播边缘开始"
                    );
                }
                last
            } else {
                None
            };

            let new_segments: Vec<HlsSegment> = fetched
                .playlist
                .segments
                .iter()
                .filter(|s| {
                    // 已在飞/等许可的片不能再建一次任务：它们还没写进 dedupe
                    // 水位线，下一拍清单里仍在窗口内，只靠 `should_write` 会重复派发。
                    edge_skip.is_none_or(|edge| s.seq >= edge)
                        && self.ordered.dedupe().should_write(s.seq)
                        && !queued.contains(&s.seq)
                })
                .cloned()
                .collect();

            // 只有「清单没新片 + 没有在飞/待派发」才算空闲拍。空闲不判死：
            // 每拍只查 45s 无写盘兜底线（对齐参考 fetch_loop）。
            if new_segments.is_empty() && pending_jobs.is_empty() && in_flight.is_empty() {
                if let StopVerdict::Stop(reason) = self.stops.check_idle(clock) {
                    return self.outcome_stopped(reason);
                }
                if self.written != self.last_progress_written {
                    self.last_progress_written = self.written;
                    self.stall_refreshes = 0;
                }
                // ENDLIST 或长静默（>=20s）都先自救一次：重解析播放地址，
                // 确认是换 CDN / 换场次 / 真下播。参考 `hls_recovery.go`：
                // ENDLIST ≠ 立刻收工；每段最多 3 次刷新，失败后退回收尾。
                let end_list = fetched.playlist.end_list;
                if end_list && self.stall_refreshes >= MAX_STALL_REFRESHES {
                    tracing::info!("ENDLIST 后刷新次数用尽，确认直播结束");
                    return self.outcome_ended();
                }
                let idle_ms = self.stops.idle_ms(clock);
                let want_refresh = end_list || idle_ms >= STALL_REFRESH_AFTER_MS;
                let throttle_ok =
                    clock.saturating_sub(self.last_stall_refresh_ms) >= STALL_REFRESH_INTERVAL_MS;
                if want_refresh && throttle_ok && self.stall_refreshes < MAX_STALL_REFRESHES {
                    self.last_stall_refresh_ms = clock;
                    self.stall_refreshes = self.stall_refreshes.saturating_add(1);
                    tracing::info!(
                        attempt = self.stall_refreshes,
                        idle_ms,
                        end_list,
                        "清单空闲/ENDLIST：重解析播放地址确认是否换源或换场"
                    );
                    match self.source.re_resolve().await {
                        PlaylistRefresh::Swapped(url)
                            if self.last_playlist_url.as_deref() != Some(url.as_str()) =>
                        {
                            // 只要地址不同（含只换 aid / 签名）就切：停更时重新
                            // assign 往往能换到会滚动的节点，等价于「手动停止再开始」。
                            tracing::info!(
                                host = %url_host(&url).unwrap_or_default(),
                                "重新解析到新清单地址，继续录制"
                            );
                            self.apply_playlist_swap(&url);
                            continue;
                        }
                        PlaylistRefresh::RoomChanged => {
                            tracing::info!("确认主播已换场，结束当前场次");
                            return self.outcome_ended();
                        }
                        PlaylistRefresh::NotRecordable(status) => {
                            tracing::info!(%status, "确认直播已结束");
                            return self.outcome_ended();
                        }
                        PlaylistRefresh::Swapped(_)
                        | PlaylistRefresh::NoUrl(_)
                        | PlaylistRefresh::Failed(_)
                        | PlaylistRefresh::Unsupported => {}
                    }
                    // 刷不到新源：ENDLIST 已经是终态，没有等待意义，直接收尾；
                    // 普通静默则继续等下一拍/判死线，给 CDN 抖动留恢复窗口。
                    if end_list {
                        tracing::info!("ENDLIST 后无可用新源，收尾当前录制");
                        return self.outcome_ended();
                    }
                }
                self.spawn_prefetch(&mut prefetch);
                if !skip_sleep && sleep_or_cancel(&self.cancel, self.cfg.poll_interval_ms).await {
                    return self.outcome_cancelled();
                }
                continue;
            }

            // ---- 段 2：下载 ----
            let playlist_last = fetched.playlist.segments.last().map(|s| s.seq);
            let mut jobs: Vec<DownloadJob> = Vec::new();
            for seg in &new_segments {
                let duration_secs = seg.duration_ms as f64 / 1000.0;
                if self.ordered.admit(seg.seq, duration_secs) == WriteDecision::Skip {
                    continue;
                }
                let mut job = DownloadJob::new(seg.seq, seg.url.clone(), seg.duration_ms);
                job.byte_range = seg
                    .byte_range
                    .map(|r| ByteRange::new(r.offset.unwrap_or(0), r.length));
                // 加密清单的密钥地址必须一路带到 fetcher，否则分片会以密文落盘
                // （解密后的时长、tfdt 全对不上，播放器直接黑屏）。
                job.key_spec = seg.key.clone();
                // BIGO 保护头是分片级属性，必须随任务带给 fetcher 还原。
                job.bigo_web_protection = seg.bigo_web_protection;
                // init / 尾片 / 世代都在入队时快照；跨拍收割后仍然准确。
                job.init_url = init_by_seq.get(&seg.seq).cloned().flatten();
                job.generation = self.generation;
                // 对齐参考：尾片是**整份清单的最后一条**，不是本拍最后一条新任务。
                job.is_tail = playlist_last == Some(seg.seq);
                jobs.push(job);
            }

            // 先声明本轮会到的序号，重排缓冲才能分清「还没到」和「不会来」
            let admitted: Vec<u64> = jobs.iter().map(|j| j.seq).collect();
            if self.reorder.next_seq().is_none() {
                if let Some(first) = admitted.first() {
                    self.reorder.start_at(*first);
                }
            }
            self.reorder.expect_all(&admitted);
            for seq in &admitted {
                queued.insert(*seq);
            }
            pending_jobs.extend(jobs);
            // 有入队或有缺口：不睡，立刻追下一拍（对齐参考 skip_sleep）。
            if !admitted.is_empty() || report.has_gap() {
                skip_sleep = true;
            }

            // ---- 段 2：非阻塞派发 ----
            // 抢到并发许可就飞，抢不到留到下一拍继续——**绝不能在这里 await
            // 许可**，否则又把轮询节拍拖死在下载上，回到 8–19s 一拍的老路。
            let mut still_pending: std::collections::VecDeque<DownloadJob> =
                std::collections::VecDeque::new();
            while let Some(job) = pending_jobs.pop_front() {
                let Some(permit) = self.gate.try_acquire() else {
                    still_pending.push_back(job);
                    // 许可已满：后面的也派不出去，整体留到下一拍
                    still_pending.append(&mut pending_jobs);
                    break;
                };
                let fetcher = self.fetcher.clone();
                let limiter = self.limiter.clone();
                let cancel = self.cancel.clone();
                in_flight.spawn(async move {
                    let report = run_job(fetcher, job, limiter, cancel).await;
                    drop(permit);
                    report
                });
            }
            pending_jobs = still_pending;

            // ---- 段 3：保序写出 ----
            // 排空可写的连续前缀
            let durations: Vec<(u64, u64)> = fetched
                .playlist
                .segments
                .iter()
                .map(|s| (s.seq, s.duration_ms))
                .collect();
            if self.flush_ready(&durations) {
                // 达切分阈值：封口当前 part，交上层开新 part 续录。
                return self.outcome_split_sealed();
            }

            // ENDLIST 表示源不再发布新片，但**不等于立刻收工**（参考实现
            // `hls_recovery.go`：先确认是换 CDN、换场次还是真下播）。本拍已
            // 派发的片继续收；不预取死清单，下一拍空闲时走 ENDLIST 分支做一次
            // 真实 `re_resolve` 再决定换源继续还是收尾。
            //
            // 这里不能 `skip_sleep`：清单已是 ENDLIST 且分片仍在飞时，立即重进
            // 循环会在 current-thread runtime 上忙等，下载任务拿不到调度，
            // 表现就是永远收不齐（Stall）。
            if !fetched.playlist.end_list {
                self.spawn_prefetch(&mut prefetch);
            }
            // 有分片在飞时用短轮询：既不让当前线程空转（下载任务拿不到调度），
            // 也不能按 `poll_interval` 睡满——否则下载早就完成了，主循环还没
            // 收割/落盘，取消时就只能丢在飞片的成果。
            let sleep_ms = if in_flight.is_empty() {
                self.cfg.poll_interval_ms
            } else {
                ACTIVE_DOWNLOAD_POLL_MS
            };
            if !skip_sleep && sleep_or_cancel(&self.cancel, sleep_ms).await {
                return self.outcome_cancelled();
            }
        }
    }

    /// 收割一个任务回报，更新账本并给出本拍统计。
    fn handle_init_failure(
        &mut self,
        seq: u64,
        duration_ms: u64,
        allow_retry: bool,
        queued: &mut std::collections::HashSet<u64>,
        pending_jobs: &mut std::collections::VecDeque<DownloadJob>,
        retry_job: DownloadJob,
    ) {
        if self.failures.record_failure(seq) {
            if self
                .ordered
                .skip_permanent(seq, duration_ms as f64 / 1000.0)
            {
                self.gaps.note_loss(1);
            }
            self.reorder.skip(seq);
        } else if allow_retry {
            queued.insert(seq);
            pending_jobs.push_front(retry_job);
        }
    }

    fn handle_report(
        &mut self,
        report: JobReport,
        queued: &mut std::collections::HashSet<u64>,
        pending_jobs: &mut std::collections::VecDeque<DownloadJob>,
        allow_retry: bool,
    ) -> HarvestStats {
        let mut stats = HarvestStats::default();
        if report.generation != self.generation {
            tracing::debug!(
                seq = report.seq,
                report_gen = report.generation,
                current_gen = self.generation,
                "丢弃旧编号世代的分片回报"
            );
            return stats;
        }
        let seq = report.seq;
        let duration_ms = report.duration_ms;
        let retry_job = report.job;
        queued.remove(&seq);
        match report.outcome {
            SegmentOutcome::Downloaded { data, .. } => {
                if let Some((url, bytes)) = report.init {
                    match bytes {
                        Some(bytes) if is_init_segment(&bytes) => {
                            self.init_cache.put(url.clone(), bytes);
                            self.seg_init.insert(seq, Some(url));
                        }
                        Some(bytes) => {
                            // init 字节必须是 ISO BMFF；错误页/媒体片被当 init
                            // 写进片首会直接产出不可播的 part，比丢一片更糟。
                            tracing::warn!(
                                seq,
                                url = %url,
                                len = bytes.len(),
                                "init 段不是合法 ISO BMFF，按获取失败处理"
                            );
                            self.handle_init_failure(
                                seq,
                                duration_ms,
                                allow_retry,
                                queued,
                                pending_jobs,
                                retry_job,
                            );
                            stats.cdn_failures = stats.cdn_failures.saturating_add(1);
                            return stats;
                        }
                        None => {
                            // 没有 moov 的媒体片写不进去：按普通下载失败处理（共享重试预算）。
                            tracing::warn!(seq, url = %url, "init 段获取失败，分片按下载失败处理");
                            self.handle_init_failure(
                                seq,
                                duration_ms,
                                allow_retry,
                                queued,
                                pending_jobs,
                                retry_job,
                            );
                            stats.cdn_failures = stats.cdn_failures.saturating_add(1);
                            return stats;
                        }
                    }
                } else {
                    self.seg_init.insert(seq, None);
                }
                self.failures.record_success(seq);
                let bytes = data.len() as u64;
                // 记下分片自己的 EXTINF：写盘时按它累计切分时长。
                self.seg_durations.insert(seq, duration_ms);
                self.reorder.push(seq, data);
                stats.progressed = stats.progressed.saturating_add(1);
                stats.bytes = stats.bytes.saturating_add(bytes);
            }
            SegmentOutcome::Skipped {
                reason, evicted, ..
            } => {
                if evicted {
                    let attempt = self.failures.count(seq) + 1;
                    if report.is_tail && judge_tail_404(true, attempt) == TailVerdict::NotReadyYet {
                        // 尾片 404 只等发布，不喂 CDN 失败线（清单健康）。
                        self.failures.record_failure(seq);
                        tracing::debug!(seq, attempt, "尾片尚未发布，下轮重试");
                        stats.tail_waiting = stats.tail_waiting.saturating_add(1);
                        return stats;
                    }
                    // 终判逐出：立即记缺口，不喂 CDN 失败线（刷 URL 也没用）。
                    tracing::warn!(
                        seq,
                        reason = %reason,
                        tail = report.is_tail,
                        "分片被 CDN 逐出，记缺口继续"
                    );
                    self.failures.record_failure(seq);
                    if self
                        .ordered
                        .skip_permanent(seq, duration_ms as f64 / 1000.0)
                    {
                        self.gaps.note_loss(1);
                    }
                    self.reorder.skip(seq);
                    return stats;
                }
                if self.failures.record_failure(seq) {
                    // 永久失效：不写数据但占住时长，缺口记一笔，后续片才能继续
                    tracing::warn!(seq, reason = %reason, "分片永久失效，记缺口继续");
                    if self
                        .ordered
                        .skip_permanent(seq, duration_ms as f64 / 1000.0)
                    {
                        self.gaps.note_loss(1);
                    }
                    self.reorder.skip(seq);
                } else {
                    // 非永久失败退回本地待派发队列：不赌下一轮清单还带它（DASH 增量清单
                    // 或滑窗后的 HLS 里原片可能已经不在清单里，只在清单找就永远重试不到）。
                    if allow_retry {
                        queued.insert(seq);
                        pending_jobs.push_front(retry_job);
                    }
                    tracing::debug!(seq, reason = %reason, tail = report.is_tail, "分片下载失败(可重试)");
                }
                stats.cdn_failures = stats.cdn_failures.saturating_add(1);
            }
            SegmentOutcome::Cancelled => stats.cancelled = true,
        }
        stats
    }

    /// 收尾：把还没派发的分片全部派出去、等它们落地，再写出剩余连续前缀。
    ///
    /// 正常结束（源下播/ENDLIST）时调用。**必须先派完 `pending_jobs`**——解耦后
    /// 下载不再阻塞轮询，并发许可紧张时会有分片停在待派发队列里，直接
    /// `return` 会把它们整段丢掉（旧实现靠 `acquire().await` 阻塞派完全部，
    /// 不存在这个队列）。
    ///
    /// 返回 `Some(outcome)` 表示封口（切分）或被取消；`None` 表示已正常收尾。
    async fn drain_in_flight(
        &mut self,
        in_flight: &mut JoinSet<JobReport>,
        queued: &mut std::collections::HashSet<u64>,
        pending_jobs: &mut std::collections::VecDeque<DownloadJob>,
    ) -> Option<SessionOutcome> {
        while let Some(job) = pending_jobs.pop_front() {
            let Some(permit) = self.gate.acquire().await else {
                break;
            };
            let fetcher = self.fetcher.clone();
            let limiter = self.limiter.clone();
            let cancel = self.cancel.clone();
            in_flight.spawn(async move {
                let report = run_job(fetcher, job, limiter, cancel).await;
                drop(permit);
                report
            });
        }
        while let Some(joined) = in_flight.join_next().await {
            let Ok(report) = joined else { continue };
            if self
                .handle_report(report, queued, pending_jobs, false)
                .cancelled
            {
                return Some(self.outcome_cancelled());
            }
        }
        if self.flush_ready(&[]) {
            return Some(self.outcome_split_sealed());
        }
        None
    }

    fn spawn_prefetch(
        &self,
        slot: &mut Option<tokio::task::JoinHandle<Result<FetchedPlaylist, IngestError>>>,
    ) {
        let src = self.source.clone();
        *slot = Some(
            vigilrec_task::TaskSet::process_global()
                .spawn("capture-fetch", async move { src.fetch().await }),
        );
    }
}

#[cfg(test)]
mod playlist_guard_tests {
    #![allow(clippy::unwrap_used)]

    use super::{
        playlist_init_map, playlist_verify_due, renumber_action, url_host, RenumberAction,
        PLAYLIST_JUMP_TOLERANCE, RENUMBER_REBASE_MIN_LAG,
    };

    #[test]
    fn init_map_snapshots_per_segment_position() {
        let p = vigilrec_media::m3u8::parse_media_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"a.mp4\"\n#EXTINF:2.0,\ns10.m4s\n#EXTINF:2.0,\ns11.m4s\n\
#EXT-X-MAP:URI=\"b.mp4\"\n#EXTINF:2.0,\ns12.m4s\n#EXTINF:2.0,\ns13.m4s\n",
            "https://cdn.example.com/",
            None,
        )
        .unwrap();
        let (map, cur) = playlist_init_map(&p, None);
        assert_eq!(
            map.get(&10).and_then(|v| v.as_deref()),
            Some("https://cdn.example.com/a.mp4")
        );
        assert_eq!(
            map.get(&11).and_then(|v| v.as_deref()),
            Some("https://cdn.example.com/a.mp4")
        );
        assert_eq!(
            map.get(&12).and_then(|v| v.as_deref()),
            Some("https://cdn.example.com/b.mp4")
        );
        assert_eq!(
            map.get(&13).and_then(|v| v.as_deref()),
            Some("https://cdn.example.com/b.mp4")
        );
        assert_eq!(cur.as_deref(), Some("https://cdn.example.com/b.mp4"));
    }

    #[test]
    fn url_host_strips_scheme_and_path() {
        assert_eq!(
            url_host("https://CDN.Example.com:8443/live/x.m3u8?token=a").as_deref(),
            Some("cdn.example.com:8443")
        );
        assert_eq!(url_host("rtmp://x/live").as_deref(), Some("x"));
        assert_eq!(url_host("not-a-url"), None);
    }

    /// 只有「回退 / 大跳号」且过了限频才复核；正常前进与非可疑前进都不复核。
    #[test]
    fn verify_only_on_backwards_or_huge_jump() {
        // 正常前进（窗口大小量级）不复核。
        assert!(!playlist_verify_due(Some(100), 102, 0, 60_000));
        // 回退 → 复核。
        assert!(playlist_verify_due(Some(100), 90, 0, 60_000));
        // 大跳号 → 复核。
        assert!(playlist_verify_due(
            Some(100),
            100 + PLAYLIST_JUMP_TOLERANCE + 1,
            0,
            60_000
        ));
        // 限频期内不重复复核。
        assert!(!playlist_verify_due(Some(100), 90, 60_000, 60_500));
        // 首轮没有基线，不复核。
        assert!(!playlist_verify_due(None, 1, 0, 60_000));
    }

    #[test]
    fn renumber_keeps_watermark_when_edge_window_only_lags() {
        // stripchat 实测：换边缘后新窗口末尾恰等于已写水位，不应重定基
        assert_eq!(
            renumber_action(858, Some(858), Some(859)),
            RenumberAction::KeepWatermark
        );
        assert_eq!(
            renumber_action(965, Some(965), Some(966)),
            RenumberAction::KeepWatermark
        );
        // 落后少量（窗口略旧）也保留水位等追平
        assert_eq!(
            renumber_action(850, Some(858), Some(859)),
            RenumberAction::KeepWatermark
        );
        // 新边缘已含未写的新序号，更不需要重置
        assert_eq!(
            renumber_action(870, Some(858), Some(859)),
            RenumberAction::KeepWatermark
        );
        // 编号体系真的大幅回退 → 重定基
        assert_eq!(
            renumber_action(100, Some(858), Some(859)),
            RenumberAction::Rebaseline
        );
        assert_eq!(
            renumber_action(858 - RENUMBER_REBASE_MIN_LAG - 1, Some(858), Some(859)),
            RenumberAction::Rebaseline
        );
        // 无 last_written 时退回 reorder.next_seq 推断水位
        assert_eq!(
            renumber_action(50, None, Some(100)),
            RenumberAction::Rebaseline
        );
        assert_eq!(
            renumber_action(99, None, Some(100)),
            RenumberAction::KeepWatermark
        );
    }
}
