//! 封口与收尾：片首闸门、写队列退回、outcome、临时文件清理。
//!
//! 写队列满时必须把片**退回重排缓冲并立刻停手**（§7.5「调用方本轮停」）——
//! 继续 `try_send` 只会全部失败，把分片静默丢掉。

use std::path::{Path, PathBuf};

use vigilrec_media::sniff::{check_head, sniff_head, HeadContext, HeadVerdict};

use crate::stopline::StopReason;
use crate::writer::{Fragment, WriterConfig};

use super::{SessionConfig, SessionOutcome, SessionRunner};

/// 退出收尾补刷重排缓冲的总时间预算（ms）。
///
/// 写队列正常时几毫秒就排空；写线程已死或磁盘卡死时最多等这么久，
/// 避免会话退出被写盘拖死。
const EXIT_FLUSH_BUDGET_MS: u64 = 2_000;

/// 「清单跳号 / 分片序号回退」告警的最小间隔（秒）。
///
/// CDN 抖动时这两条 WARN 会成串出现（实测 25 分钟 180 条），限频后既能看到
/// 现象又不至于把日志刷成噪声；被限频的那几次仍以 debug 留痕。
const TIMELINE_WARN_INTERVAL_SECS: u64 = 60;

/// 限频闸门：到了间隔就记账并返回 `true`（允许 WARN），否则 `false`（降 debug）。
fn warn_due(last: &mut Option<std::time::Instant>) -> bool {
    let now = vigilrec_config::clock::mono();
    let due = last.is_none_or(|t| now.duration_since(t).as_secs() >= TIMELINE_WARN_INTERVAL_SECS);
    if due {
        *last = Some(now);
    }
    due
}

/// part 的第一份媒体是否可以当作「片首」落盘。
///
/// `has_init == true` 表示本 part 已经写过 `EXT-X-MAP` init，媒体必须是 ISO
/// BMFF；无 init 的 HLS 只可能是经典 TS 或自初始化 MP4。两个分支都要排除
/// 「只有容器头」的残片——否则整片从第一帧就不可播，还会把整组合并拖死。
pub(super) fn part_head_playable(data: &[u8], has_init: bool) -> bool {
    // 统一判定口径在 `vigilrec_media::sniff::check_head`：已写过 init 只能是
    // ISO BMFF；无 init 放行 TS（含 ID3 前导）或自初始化 MP4。两者都排除
    // 「只有容器头/元数据」的残片。
    let ctx = if has_init {
        HeadContext::Fmp4
    } else {
        HeadContext::Auto
    };
    check_head(data, ctx) == HeadVerdict::Playable
}

/// 单分片写出结果。
///
/// `Retry` 携带原片，调用方决定退回重排缓冲（正常轮询）还是放弃（退出收尾）。
enum SendResult {
    /// 已交给写线程。
    Sent,
    /// 按闸门规则丢弃（坏片首 / 缺音轨）。
    Dropped,
    /// 达切分阈值。
    Split,
    /// 写队列满或 init 未缓存，本轮停手。
    Retry(u64, Vec<u8>),
}

impl SessionRunner {
    /// 把重排缓冲里的连续前缀交给写线程。
    ///
    /// 写队列满时**把片退回缓冲并立刻停手**（§7.5「调用方本轮停」）——继续
    /// `try_send` 只会全部失败，把分片静默丢掉。
    ///
    /// 返回 `true` 表示挂着的 tracker 判定已达切分阈值，调用方应立刻封口
    /// 收尾（返回 [`SessionOutcome::SplitSealed`]）。
    pub(super) fn flush_ready(&mut self, durations: &[(u64, u64)]) -> bool {
        // 先整体取出再逐片写：任一片卡住时要把**剩余所有片**原样退回，
        // 否则 `drain_ready` 已经推进水位线，队尾的片会被静默丢掉。
        let mut ready: std::collections::VecDeque<(u64, Vec<u8>)> =
            self.reorder.drain_ready().into();
        while let Some((seq, data)) = ready.pop_front() {
            // EXT-X-DISCONTINUITY 不再切 part：统一 TS staging 的逐片归零 / tfdt 平移
            // 能吸收源端时间戳重置（清单的时长与 timeline_start_ms 仍连续），照常写
            // 当前 part 到阈值再切；只留一条观测日志。
            if self.written > 0 && self.seg_discontinuities.contains(&seq) {
                tracing::info!(
                    seq,
                    "遇到 EXT-X-DISCONTINUITY 断点：统一 TS staging 可承接，继续同 part 不切分"
                );
            }
            match self.send_fragment(seq, data, durations, None) {
                SendResult::Sent | SendResult::Dropped => {}
                SendResult::Split => return true,
                SendResult::Retry(seq, data) => {
                    ready.push_front((seq, data));
                    self.reorder.requeue_batch(ready);
                    return false;
                }
            }
        }
        false
    }

    /// 退出收尾：把重排缓冲里**所有**已到分片（含被缺口卡住的）尽量交给写线程。
    ///
    /// 正常写出只排空连续前缀，退出时不会再有缺失序号补进来；不刷出的话
    /// 这些分片会随 runner 一起丢弃。写队列满时用 `send_wait` 施加背压，
    /// 总预算 [`EXIT_FLUSH_BUDGET_MS`] 毫秒，超时则告警并放弃剩余分片。
    ///
    /// 切分封口（`SplitSealed`）不调用本方法：切分点之后的分片属于下一 part，
    /// 由下一 part 按 `last_seq` 续录重新拉取。
    pub(super) fn flush_exit(&mut self) {
        if self.audio_missing.is_some() {
            // 缺音轨已判本会话失败，写进去只会留下无音频文件。
            return;
        }
        let mut ready: std::collections::VecDeque<(u64, Vec<u8>)> = self.reorder.drain_all().into();
        if ready.is_empty() {
            return;
        }
        let deadline =
            vigilrec_config::clock::mono() + std::time::Duration::from_millis(EXIT_FLUSH_BUDGET_MS);
        while let Some((seq, data)) = ready.pop_front() {
            let now = vigilrec_config::clock::mono();
            let wait_ms = if now >= deadline {
                0
            } else {
                let left = deadline.saturating_duration_since(now).as_millis() as u64;
                left.clamp(1, 100)
            };
            match self.send_fragment(seq, data, &[], Some(wait_ms)) {
                SendResult::Sent | SendResult::Dropped => {}
                SendResult::Split => {
                    tracing::warn!(
                        remaining = ready.len() + 1,
                        "退出收尾途中达切分阈值，剩余分片留待续录重拉"
                    );
                    break;
                }
                SendResult::Retry(seq, _) => {
                    tracing::warn!(
                        seq,
                        remaining = ready.len() + 1,
                        "退出收尾写队列未接受分片，剩余分片未落盘"
                    );
                    break;
                }
            }
        }
    }

    /// 写出单个分片（init 闸门 + 片首闸门 + 音轨闸门 + 写队列）。
    ///
    /// `wait_ms = None` 用非阻塞 `try_send`（正常轮询）；`Some` 用 `send_wait`
    /// 施加背压（退出收尾，最多等 `wait_ms`）。返回 `Retry` 时调用方决定退回
    /// 缓冲（正常路径）还是放弃（退出路径）。
    fn send_fragment(
        &mut self,
        seq: u64,
        data: Vec<u8>,
        durations: &[(u64, u64)],
        wait_ms: Option<u64>,
    ) -> SendResult {
        // 清单累计位置先只算不提交：写队列满会把片退回重排缓冲、下一拍原样
        // 再来一次，游标必须跟着「真的写出去」走，否则重试会被当成序号回退。
        let timeline_start_ms = self.next_timeline_start(seq);
        // 分片自带的 init 世代：mid-stream `EXT-X-MAP` 变更时在正确位置
        // 重写一次 init（参考实现同样逐片 prepend 各自的 init）。
        //
        // init 段自身没有媒体时间，取**紧随其后媒体片的同一位置**：这样
        // `.idx` 首行（fMP4 会话的第一条记录就是 init）也能直接读到 part
        // 起点，合并侧不必为了跳过 init 去扫整份台账。
        let init_url = self.seg_init.get(&seq).cloned().flatten();
        // init 先只取出字节、不落盘：必须等媒体片通过片首/音轨闸门后，init 与
        // 首媒体片一起写出，避免 staging 先出现只有 init 的文件。
        let mut init_bytes: Option<Vec<u8>> = None;
        let mut init_to_send: Option<String> = None;
        if let Some(url) = init_url {
            if self.sent_init.as_deref() != Some(url.as_str()) {
                let Some(bytes) = self.init_cache.get(&url).map(<[u8]>::to_vec) else {
                    // init 还没落地：把片和后续片一起退回，等下一拍（不丢数据）。
                    tracing::warn!(seq, url = %url, "init 段尚未缓存，分片暂不能写出");
                    return SendResult::Retry(seq, data);
                };
                init_bytes = Some(bytes);
                init_to_send = Some(url);
            }
        }
        let has_init = self.sent_init.is_some() || init_bytes.is_some();
        // 片首闸门：part 的第一份媒体决定整片可播性。坏片首（错误页、
        // 只有容器头、init 段误当媒体）不落盘，推水位线占住时长后等下一片
        // 作为新片首；不中断会话，也不给整组合并留下坏开头。
        if self.written == 0 && !part_head_playable(&data, has_init) {
            tracing::warn!(
                seq,
                bytes = data.len(),
                kind = ?sniff_head(&data),
                has_init,
                "片首容器不可播，丢弃等待下一片作为新片首"
            );
            self.ordered.commit(seq);
            self.seg_durations.remove(&seq);
            self.gaps.note_loss(1);
            // 不喂 CDN 失败线：单片坏片首不该触发换源。若源持续给垃圾，
            // 「45s 没有分片写盘」的 idle 停录线会兜住，不会静默空转。
            return SendResult::Dropped;
        }
        // 全平台音轨闸门（提前拦截）：首个媒体片写盘前确认音频轨存在。
        // 明确无音轨（不是「暂无法判定」）就拒写并取消本会话，避免录出
        // 无音频文件。
        if self.written == 0 {
            let audio_state = {
                let init = init_bytes.as_deref().or_else(|| {
                    self.sent_init
                        .as_deref()
                        .and_then(|u| self.init_cache.get(u))
                });
                vigilrec_media::audio::audio_track_in_session(init, &data)
            };
            if audio_state == Some(false) {
                let detail = format!(
                    "首个媒体片缺少音轨（seq={seq}，{} 字节），拒绝录制无音频文件",
                    data.len()
                );
                tracing::error!(seq, bytes = data.len(), "{detail}");
                self.audio_missing = Some(detail);
                // 复用取消通道让 run 循环退出；上层据 audio_missing_error 定性。
                self.cancel.cancel();
                return SendResult::Dropped;
            }
        }
        // 闸门全过：先写 init（如有变化），紧接着写首个媒体片，文件出现时已有音视频。
        if let Some(bytes) = init_bytes.take() {
            let frag = Fragment::init(0, bytes).with_timeline_start_ms(Some(timeline_start_ms));
            let sent = match wait_ms {
                Some(ms) => self.writer.send_wait(frag, ms),
                None => self.writer.try_send(frag),
            };
            if !sent {
                return SendResult::Retry(seq, data);
            }
            if let Some(url) = init_to_send.take() {
                self.sent_init = Some(url);
            }
        }
        // 优先用分片下载时记下的 EXTINF；清单兜底只覆盖「当拍就写完」的快路径。
        let duration_ms = self
            .seg_durations
            .get(&seq)
            .copied()
            .or_else(|| durations.iter().find(|(s, _)| *s == seq).map(|(_, d)| *d))
            .unwrap_or(0);
        let data_len = data.len() as u64;
        let frag = Fragment::media(seq, duration_ms, data.clone())
            .with_timeline_start_ms(Some(timeline_start_ms));
        let sent = match wait_ms {
            Some(ms) => self.writer.send_wait(frag, ms),
            None => self.writer.try_send(frag),
        };
        if !sent {
            if wait_ms.is_none() {
                tracing::warn!(seq, "写队列已满，本轮停止写出");
            }
            return SendResult::Retry(seq, data);
        }
        self.commit_timeline(seq, timeline_start_ms, duration_ms);
        self.ordered.commit(seq);
        self.seg_durations.remove(&seq);
        self.seg_discontinuities.remove(&seq);
        self.written += 1;
        self.written_bytes += data_len;
        // 计入切分追踪：达阈值即请求封口（片上界不会超，因为一片写满后才判）。
        // 退出收尾（`wait_ms = Some`）不再触发切分：那时 outcome 已定性，
        // 不能再让上层开新 part 续录。
        if wait_ms.is_none() {
            if let Some(t) = self.tracker.as_mut() {
                t.add_fragment(duration_ms as f64 / 1000.0, data_len);
                if t.should_split() {
                    tracing::info!(
                        part_no = t.part_no(),
                        duration = t.part_duration_sec(),
                        bytes = t.part_bytes(),
                        "达单文件切分阈值，封口当前 part"
                    );
                    self.split_sealed_reason = vigilrec_contract::SplitReason::Threshold.as_str();
                    return SendResult::Split;
                }
            }
        }
        SendResult::Sent
    }

    /// 该片首帧应落在清单时间轴的哪个位置（毫秒，纯计算、不推进游标）。
    ///
    /// 口径（`docs/02` §4.3）：
    /// - 基准 = 会话内清单第一条已消费分片 → 0（续录 part 由 run 层给基准）；
    /// - 连号：起点 = 上一片结束位置；
    /// - 跳号（`gap.rs` 缺口账本记的缺片）：每缺一片按 `#EXT-X-TARGETDURATION` 补，
    ///   缺了多久时间轴就留多久；
    /// - 序号回退/重复（源侧重编号、乱序）：**不倒退**，起点取当前游标。
    pub(super) fn next_timeline_start(&self, seq: u64) -> u64 {
        match self.timeline_prev_seq {
            Some(prev) if seq > prev.saturating_add(1) => {
                let missing = seq.saturating_sub(prev).saturating_sub(1);
                self.timeline_ms
                    .saturating_add(missing.saturating_mul(self.timeline_gap_step_ms()))
            }
            Some(prev) if seq <= prev => self.timeline_ms,
            _ => self.timeline_ms,
        }
    }

    /// 写出成功后推进清单时间轴游标（回退按 0 增长并 WARN，绝不 panic）。
    pub(super) fn commit_timeline(&mut self, seq: u64, start_ms: u64, duration_ms: u64) {
        if let Some(prev) = self.timeline_prev_seq {
            if seq > prev.saturating_add(1) {
                let missing = seq.saturating_sub(prev).saturating_sub(1);
                let pad_ms = start_ms.saturating_sub(self.timeline_ms);
                if warn_due(&mut self.last_gap_warn) {
                    tracing::warn!(
                        seq,
                        prev,
                        missing,
                        pad_ms,
                        "清单跳号：按 #EXT-X-TARGETDURATION 在清单时间轴上补出空洞"
                    );
                } else {
                    tracing::debug!(seq, prev, missing, pad_ms, "清单跳号（限频）");
                }
            } else if seq == prev {
                // 同一序号重复出现（边缘回退到同一窗口）：没有缺口、不需要补洞，
                // 也不是回退，降到 debug，避免每次边缘抖动都打一条 WARN。
                tracing::debug!(seq, prev, "清单重复序号（忽略）");
            } else if seq < prev {
                if warn_due(&mut self.last_regress_warn) {
                    tracing::warn!(seq, prev, "分片序号回退：清单时间轴按 0 增长处理（不倒退）");
                } else {
                    tracing::debug!(seq, prev, "分片序号回退（限频）");
                }
            }
        }
        self.timeline_ms = start_ms.saturating_add(duration_ms);
        self.timeline_prev_seq = Some(self.timeline_prev_seq.map_or(seq, |p| p.max(seq)));
    }

    /// 补缺口用的单步时长：`#EXT-X-TARGETDURATION`；清单没给时退 2s（HLS 最常见值）。
    ///
    /// 只是**预估**：真实缺多久已经无从得知（那些条目根本没被下发到窗口），
    /// 合并侧的一致性校验会拦住「预估与实际时长明显矛盾」的组（`docs/03` §4.0）。
    fn timeline_gap_step_ms(&self) -> u64 {
        if self.target_duration_ms > 0 {
            self.target_duration_ms
        } else {
            2_000
        }
    }

    /// 正常/异常退出收尾：先把重排缓冲里已到的分片尽量补刷给写线程，
    /// 再清理临时文件并生成 outcome。
    ///
    /// 正常写出只排空连续前缀，退出时缺口不会再补；不补刷的话这些分片
    /// 会随 runner 一起丢失（`flush_ready` 返回 `false` 时尤其明显）。
    pub(super) fn outcome_ended(&mut self) -> SessionOutcome {
        self.flush_exit();
        self.cleanup_work_files();
        SessionOutcome::Ended {
            fragments: self.written,
            bytes: self.written_bytes,
        }
    }

    pub(super) fn outcome_cancelled(&mut self) -> SessionOutcome {
        self.flush_exit();
        self.cleanup_work_files();
        SessionOutcome::Cancelled {
            fragments: self.written,
            bytes: self.written_bytes,
        }
    }

    pub(super) fn outcome_stopped(&mut self, reason: StopReason) -> SessionOutcome {
        self.flush_exit();
        self.cleanup_work_files();
        SessionOutcome::Stopped {
            reason,
            fragments: self.written,
            bytes: self.written_bytes,
        }
    }

    /// 达单文件切分阈值封口：交出本 part 的统计与最后写出的 seq。
    ///
    /// 与 `Ended/Stopped/Cancelled` 一样清掉 `work_dir` 临时分片——本 part 的媒体
    /// 已经全部交给写线程并在 `finish()` 时 flush 落盘，剩余 `seg-*.bin` 只是
    /// 尚未被帧内重排消费的中间态，可安全清掉。
    pub(super) fn outcome_split_sealed(&self) -> SessionOutcome {
        self.cleanup_work_files();
        SessionOutcome::SplitSealed {
            fragments: self.written,
            bytes: self.written_bytes,
            last_seq: self.ordered.last_written().unwrap_or(0),
            reason: self.split_sealed_reason,
        }
    }

    /// 清掉本轮会话在 `work_dir` 里留下的分片临时文件。
    ///
    /// 正常路径上每片下载完就 `remove_file` 了，但**取消与判停是从循环中间直接
    /// `return` 的**——那一刻 `JoinSet` 里可能还有没落地的下载任务，它们写下的
    /// `seg-*.bin` / `*.part` 再没人管。不清就会在 staging 里越积越多，直到
    /// 磁盘生命周期扫描把它们当成「未知残留」清掉为止（那可能是几小时后）。
    ///
    /// 只删本模块自己命名的两类前缀，绝不动同目录下的媒体与 `.idx`。
    fn cleanup_work_files(&self) {
        let removed = cleanup_work_dir(&self.work_dir);
        if removed > 0 {
            tracing::debug!(removed, dir = %self.work_dir.display(), "已清理分片临时文件");
        }
    }

    /// 收尾写线程，返回最终摘要。
    pub fn finish(self) -> Option<crate::writer::WriteSummary> {
        self.writer.finish()
    }
}

/// 由配置构造写盘配置。
pub fn writer_config(cfg: &SessionConfig, media_path: impl Into<PathBuf>) -> WriterConfig {
    let mut wc = WriterConfig::new(media_path).with_queue_cap(cfg.write_queue);
    if !cfg.patch_tfdt {
        wc = wc.without_tfdt_patch();
    }
    wc
}

/// 分片临时文件的两个前缀（`seg-` 普通分片、`init-` fMP4 初始化段）。
pub const SEGMENT_TMP_PREFIX: &str = "seg-";
/// init 段临时文件前缀。
pub const INIT_TMP_PREFIX: &str = "init-";

/// 清掉 `work_dir` 里本模块命名的临时分片文件，返回删除个数。
///
/// **只认这两个前缀**：`work_dir` 就是会话目录，同目录里还有 `<stem>.mp4` 与
/// `<stem>.idx` 正在被写线程持有，按扩展名或「整目录清空」都会把录制本身删掉。
pub fn cleanup_work_dir(work_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(work_dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(SEGMENT_TMP_PREFIX) && !name.starts_with(INIT_TMP_PREFIX) {
            continue;
        }
        if entry.path().is_file() && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}
