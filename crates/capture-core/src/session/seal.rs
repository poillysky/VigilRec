//! 封口与收尾：片首闸门、写队列退回、outcome、临时文件清理。
//!
//! 写队列满时必须把片**退回重排缓冲并立刻停手**（§7.5「调用方本轮停」）——
//! 继续 `try_send` 只会全部失败，把分片静默丢掉。

use std::path::{Path, PathBuf};

use vigilrec_media::sniff::{check_head, sniff_head, HeadContext, HeadVerdict};

use crate::stopline::StopReason;
use crate::writer::{Fragment, WriterConfig};

use super::{SessionConfig, SessionOutcome, SessionRunner};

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
            if let Some(url) = init_url {
                if self.sent_init.as_deref() != Some(url.as_str()) {
                    let Some(bytes) = self.init_cache.get(&url) else {
                        // init 还没落地：把片和后续片一起退回，等下一拍（不丢数据）。
                        ready.push_front((seq, data));
                        self.reorder.requeue_batch(ready);
                        return false;
                    };
                    if !self.writer.try_send(
                        Fragment::init(0, bytes.to_vec())
                            .with_timeline_start_ms(Some(timeline_start_ms)),
                    ) {
                        ready.push_front((seq, data));
                        self.reorder.requeue_batch(ready);
                        return false;
                    }
                    self.sent_init = Some(url);
                }
            }
            // 片首闸门：part 的第一份媒体决定整片可播性。坏片首（错误页、
            // 只有容器头、init 段误当媒体）不落盘，推水位线占住时长后等下一片
            // 作为新片首；不中断会话，也不给整组合并留下坏开头。
            if self.written == 0 && !part_head_playable(&data, self.sent_init.is_some()) {
                tracing::warn!(
                    seq,
                    bytes = data.len(),
                    kind = ?sniff_head(&data),
                    has_init = self.sent_init.is_some(),
                    "片首容器不可播，丢弃等待下一片作为新片首"
                );
                self.ordered.commit(seq);
                self.seg_durations.remove(&seq);
                self.gaps.note_loss(1);
                // 不喂 CDN 失败线：单片坏片首不该触发换源。若源持续给垃圾，
                // 「45s 没有分片写盘」的 idle 停录线会兜住，不会静默空转。
                continue;
            }
            // 全平台音轨闸门（提前拦截）：首个媒体片写盘前确认音频轨存在。
            // 明确无音轨（不是「暂无法判定」）就拒写并取消本会话，避免录出
            // 无音频文件。
            if self.written == 0 {
                let audio_state = {
                    let init = self
                        .sent_init
                        .as_deref()
                        .and_then(|u| self.init_cache.get(u));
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
                    return false;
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
            if !self.writer.try_send(
                Fragment::media(seq, duration_ms, data.clone())
                    .with_timeline_start_ms(Some(timeline_start_ms)),
            ) {
                ready.push_front((seq, data));
                self.reorder.requeue_batch(ready);
                tracing::warn!(seq, "写队列已满，本轮停止写出");
                return false;
            }
            self.commit_timeline(seq, timeline_start_ms, duration_ms);
            self.ordered.commit(seq);
            self.seg_durations.remove(&seq);
            self.written += 1;
            self.written_bytes += data_len;
            // 计入切分追踪：达阈值即请求封口（片上界不会超，因为一片写满后才判）。
            if let Some(t) = self.tracker.as_mut() {
                t.add_fragment(duration_ms as f64 / 1000.0, data_len);
                if t.should_split() {
                    tracing::info!(
                        part_no = t.part_no(),
                        duration = t.part_duration_sec(),
                        bytes = t.part_bytes(),
                        "达单文件切分阈值，封口当前 part"
                    );
                    return true;
                }
            }
        }
        false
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
                tracing::warn!(
                    seq,
                    prev,
                    missing = seq.saturating_sub(prev).saturating_sub(1),
                    pad_ms = start_ms.saturating_sub(self.timeline_ms),
                    "清单跳号：按 #EXT-X-TARGETDURATION 在清单时间轴上补出空洞"
                );
            } else if seq <= prev {
                tracing::warn!(seq, prev, "分片序号回退：清单时间轴按 0 增长处理（不倒退）");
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

    pub(super) fn outcome_ended(&self) -> SessionOutcome {
        self.cleanup_work_files();
        SessionOutcome::Ended {
            fragments: self.written,
            bytes: self.written_bytes,
        }
    }

    pub(super) fn outcome_cancelled(&self) -> SessionOutcome {
        self.cleanup_work_files();
        SessionOutcome::Cancelled {
            fragments: self.written,
            bytes: self.written_bytes,
        }
    }

    pub(super) fn outcome_stopped(&self, reason: StopReason) -> SessionOutcome {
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
