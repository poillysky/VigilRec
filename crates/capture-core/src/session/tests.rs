//! `session` 的单测：重排缓冲、片首闸门、判停结算、续录与换源等。

#![cfg(test)]
#![allow(clippy::unwrap_used)]

fn hash_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

use super::*;
use async_trait::async_trait;
use vigilrec_media::m3u8::MediaPlaylist;

use std::path::Path;
use std::time::Duration;

use vigilrec_media::ingest::IngestError;

use super::run::sleep_or_cancel;
use super::seal::part_head_playable;
use crate::limiter::{CancelFlag, DownloadRateLimiter};
use crate::segment::SegmentOutcome;
use crate::stopline::{
    StopReason, MAX_CONSECUTIVE_PENDING_RETRIES, MAX_EMPTY_PLAYLISTS, MAX_SEGMENT_FAILURES,
    SEG_JOB_PERMITS, STALL_ERR_DIVISOR,
};
use crate::writer::{SessionWriter, WriterConfig, WRITE_QUEUE_CAP};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use vigilrec_media::m3u8::parse_media_playlist;

const BASE: &str = "https://cdn.example.com/hls/";

fn playlist(text: &str) -> MediaPlaylist {
    parse_media_playlist(text, BASE, None).unwrap()
}

/// 合法最小 TS 片首：0/188/376 三处 `0x47`，尾部补零到指定长度。
///
/// 片首闸门会拒掉非 TS/MP4 或只有容器头的假数据，测试分片必须结构合法，
/// 否则一片也写不出来。长度下限 377 由第三个同步字节决定。
fn ts_payload(len: usize) -> Vec<u8> {
    let mut v = vec![0u8; len.max(377)];
    v[0] = 0x47;
    v[188] = 0x47;
    v[376] = 0x47;
    v
}

#[test]
fn part_head_gate_blocks_garbage_but_keeps_real_heads() {
    fn ts() -> Vec<u8> {
        let mut v = vec![0u8; 576];
        v[0] = 0x47;
        v[188] = 0x47;
        v[376] = 0x47;
        v
    }
    fn mp4(boxes: &[(&[u8; 4], usize)]) -> Vec<u8> {
        let mut v = Vec::new();
        for (ty, payload) in boxes {
            v.extend_from_slice(&((8 + payload) as u32).to_be_bytes());
            v.extend_from_slice(*ty);
            v.extend(std::iter::repeat_n(0u8, *payload));
        }
        v
    }

    // 无 init 的经典 TS 合法；带 ID3 前导也不能误杀。
    let ts_bytes = ts();
    assert!(part_head_playable(&ts_bytes, false));
    let mut id3_ts = b"\x49\x44\x33\x04\x00\x00\x00\x00\x00\x00\x0a".to_vec();
    id3_ts.extend_from_slice(&ts_bytes);
    assert!(part_head_playable(&id3_ts, false));
    // 有 init 时 TS 不属于本 part 的容器。
    assert!(!part_head_playable(&ts_bytes, true));
    // sidx/emsg 打头的 fMP4 媒体片仍应放行。
    assert!(part_head_playable(
        &mp4(&[(b"styp", 4), (b"sidx", 4), (b"moof", 8)]),
        true
    ));
    // 只有 init/moov 的「空媒体片」不能当片首。
    assert!(!part_head_playable(
        &mp4(&[(b"ftyp", 4), (b"moov", 8)]),
        true
    ));
    // 错误页 / 未知容器 / HLS 里混进 FLV 一律拒绝。
    assert!(!part_head_playable(b"<html>502 bad gateway</html>", false));
    assert!(!part_head_playable(b"FLV\x01\x05\x00\x00\x00\x09", false));
}

#[test]
fn part_head_gate_rejects_bad_first_fragments() {
    fn ts() -> Vec<u8> {
        let mut v = vec![0u8; 576];
        v[0] = 0x47;
        v[188] = 0x47;
        v[376] = 0x47;
        v
    }
    assert!(part_head_playable(&ts(), false));
    assert!(!part_head_playable(&ts(), true));
}

const THREE: &str = "#EXTM3U\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:100\n\
#EXTINF:2.0,\n\
seg_100.ts\n\
#EXTINF:2.0,\n\
seg_101.ts\n\
#EXTINF:2.0,\n\
seg_102.ts\n";

#[test]
fn session_config_round_limits_default_to_stopline_constants() {
    let c = SessionConfig::default();
    assert_eq!(c.empty_round_limit, MAX_EMPTY_PLAYLISTS);
    assert_eq!(c.pending_limit, MAX_CONSECUTIVE_PENDING_RETRIES);
    assert_eq!(c.segment_fail_limit, MAX_SEGMENT_FAILURES);
    assert_eq!(c.stall_err_divisor, STALL_ERR_DIVISOR);
}

#[test]
fn reorder_releases_in_sequence() {
    let mut buf = ReorderBuffer::new();
    buf.start_at(100);
    buf.expect_all(&[100, 101, 102]);
    buf.push(102, b"c".to_vec());
    buf.push(101, b"b".to_vec());
    assert!(buf.drain_ready().is_empty(), "前一片没到，不该写出任何东西");
    buf.push(100, b"a".to_vec());
    let out = buf.drain_ready();
    assert_eq!(out.len(), 3);
    assert_eq!(out[0], (100, b"a".to_vec()));
    assert_eq!(out[2], (102, b"c".to_vec()));
    assert_eq!(buf.next_seq(), Some(103));
}

#[test]
fn reorder_drops_old_segments() {
    let mut buf = ReorderBuffer::new();
    buf.push(10, b"x".to_vec());
    let _ = buf.drain_ready();
    buf.push(9, b"old".to_vec());
    assert!(buf.drain_ready().is_empty(), "回退的旧片必须丢弃");
    assert_eq!(buf.waiting(), 0);
    assert_eq!(buf.dropped_old(), 1);
}

#[test]
fn reorder_skip_unblocks_watermark() {
    let mut buf = ReorderBuffer::new();
    buf.expect_all(&[5, 6, 7]);
    buf.push(5, b"a".to_vec());
    buf.push(7, b"c".to_vec());
    buf.skip(6);
    let out = buf.drain_ready();
    assert_eq!(out.len(), 2, "跳过 6 后 7 应该能写出");
    assert_eq!(out[1].0, 7);
}

#[test]
fn reorder_skip_jump_advances() {
    let mut buf = ReorderBuffer::new();
    buf.push(20, b"a".to_vec());
    let _ = buf.drain_ready();
    assert_eq!(buf.next_seq(), Some(21));
    // 21..25 源上都不存在：不声明就不会被等，drain 直接推过 25
    buf.skip(25);
    assert!(buf.drain_ready().is_empty());
    assert_eq!(buf.next_seq(), Some(26));
}

#[test]
fn reorder_waits_for_expected_segment() {
    let mut buf = ReorderBuffer::new();
    buf.expect_all(&[1, 2]);
    buf.push(1, b"a".to_vec());
    assert_eq!(buf.drain_ready().len(), 1);
    // 2 已声明会到 → 必须等，不能跳
    assert_eq!(buf.next_seq(), Some(2));
    assert!(buf.drain_ready().is_empty());
    buf.push(2, b"b".to_vec());
    assert_eq!(buf.drain_ready().len(), 1);
}

#[test]
fn reorder_empty_does_not_spin() {
    let mut buf = ReorderBuffer::new();
    buf.start_at(0);
    // 没有任何 ready/expected/skipped：必须立刻返回，不能一路推到 u64::MAX
    assert!(buf.drain_ready().is_empty());
    assert_eq!(buf.next_seq(), Some(0));
}

#[test]
fn reorder_skip_below_watermark_is_noop() {
    let mut buf = ReorderBuffer::new();
    buf.start_at(100);
    buf.skip(50);
    assert_eq!(buf.next_seq(), Some(100));
}

#[test]
fn reorder_requeue_rewinds_watermark() {
    let mut buf = ReorderBuffer::new();
    buf.push(1, b"a".to_vec());
    let out = buf.drain_ready();
    assert_eq!(out.len(), 1);
    let (seq, data) = out.into_iter().next().unwrap();
    buf.requeue(seq, data);
    assert_eq!(buf.next_seq(), Some(1));
    assert_eq!(buf.drain_ready().len(), 1);
}

#[test]
fn reorder_start_at_resumes() {
    let mut buf = ReorderBuffer::new();
    buf.start_at(500);
    buf.push(499, b"old".to_vec());
    assert!(buf.drain_ready().is_empty());
    buf.push(500, b"new".to_vec());
    assert_eq!(buf.drain_ready().len(), 1);
}

#[test]
fn plan_jobs_marks_tail_and_filters_written() {
    let p = playlist(THREE);
    let jobs = plan_jobs(&p, Some(100));
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].seq, 101);
    assert!(!jobs[0].is_tail);
    assert!(jobs[1].is_tail, "最后一片必须标尾片");
}

#[test]
fn plan_jobs_carries_byte_range() {
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n\
#EXT-X-BYTERANGE:1024@0\nseg.ts\n";
    let p = playlist(text);
    let jobs = plan_jobs(&p, None);
    let r = jobs[0].byte_range.as_ref().unwrap();
    assert_eq!(r.offset, 0);
    assert_eq!(r.length, 1024);
}

#[test]
fn job_duration_and_request() {
    let job = DownloadJob::new(7, "https://x/y.ts", 1500);
    assert!((job.duration_secs() - 1.5).abs() < 1e-9);
    let req = job.to_request(&[("Referer".into(), "r".into())]);
    assert_eq!(req.seq, 7);
    assert_eq!(req.headers.len(), 1);
}

#[test]
fn session_config_defaults_match_doc() {
    let c = SessionConfig::default();
    assert_eq!(c.seg_job_permits, SEG_JOB_PERMITS);
    assert_eq!(c.write_queue, WRITE_QUEUE_CAP);
    assert_eq!(c.clone().with_permits(0).seg_job_permits, 1, "并发下限是 1");
    assert!(!c.without_tfdt_patch().patch_tfdt);
}

#[test]
fn writer_config_honours_session_settings() {
    let c = SessionConfig::new().without_tfdt_patch();
    let wc = writer_config(&c, "/tmp/x.mp4");
    assert!(!wc.patch_tfdt);
    assert_eq!(wc.queue_cap, WRITE_QUEUE_CAP);
    assert!(SessionConfig::new().patch_tfdt);
}

#[test]
fn outcome_accessors() {
    let o = SessionOutcome::Ended {
        fragments: 3,
        bytes: 99,
    };
    assert_eq!(o.bytes(), 99);
    assert_eq!(o.fragments(), 3);
    assert!(o.is_ended());
    let s = SessionOutcome::Stopped {
        reason: StopReason::Stall,
        fragments: 0,
        bytes: 0,
    };
    assert!(!s.is_ended());
    assert!(!s.is_cancelled());
    let c = SessionOutcome::Cancelled {
        fragments: 1,
        bytes: 2,
    };
    assert!(c.is_cancelled());
}

#[test]
fn gap_ledger_reads_media_sequence() {
    let p = playlist(THREE);
    assert_eq!(p.media_sequence, 100);
}

// ---- 端到端：假源 + 假取回器 ----

struct FakeSource {
    rounds: Mutex<Vec<Result<FetchedPlaylist, IngestError>>>,
}

#[async_trait]
impl PlaylistSource for FakeSource {
    async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
        let mut g = self.rounds.lock().unwrap();
        if g.is_empty() {
            return Err(IngestError::Ended);
        }
        g.remove(0)
    }
}

struct FakeFetcher {
    payload: Vec<u8>,
}

#[async_trait]
impl SegmentFetcher for FakeFetcher {
    async fn fetch(
        &self,
        _job: &DownloadJob,
        _limiter: &DownloadRateLimiter,
        _cancel: &CancelFlag,
    ) -> SegmentOutcome {
        SegmentOutcome::Downloaded {
            bytes: self.payload.len() as u64,
            attempts: 1,
            data: self.payload.clone(),
        }
    }
}

fn runner(
    dir: &Path,
    rounds: Vec<Result<FetchedPlaylist, IngestError>>,
    payload: &[u8],
) -> SessionRunner {
    let media = dir.join("out.mp4");
    let writer = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    SessionRunner::new(
        SessionConfig::default().with_permits(2),
        Arc::new(FakeSource {
            rounds: Mutex::new(rounds),
        }),
        Arc::new(FakeFetcher {
            payload: payload.to_vec(),
        }),
        writer,
        work,
        0,
    )
}

/// 尾片 404 滑出窗口后，期望集合必须能顶掉它，后续分片才能继续写出。
///
/// 复现：seq 0 声明会到但实际没来（404 且已滑出清单），seq 1 已到内存；
/// 不校准的话 `drain_ready` 会在 0 处 break，1 永远写不出去，45s 后 Stall。
#[test]
fn retain_expected_drops_vanished_seq_and_unblocks_later_segments() {
    let mut r = ReorderBuffer::new();
    r.start_at(0);
    r.expect_all(&[0, 1, 2]);
    r.push(1, vec![0xA1]);
    // 本拍清单只剩 1、2，0 已滑出且不在飞/待派
    let dropped = r.retain_expected(|seq| seq == 1 || seq == 2);
    assert_eq!(dropped, 1, "只顶掉不会再到的 0");
    assert_eq!(
        r.drain_ready(),
        vec![(1, vec![0xA1])],
        "顶掉 0 后，1 必须立刻可写"
    );
}

/// 已下载入缓冲的分片，即使已滑出清单窗口也不能被期望校准顶掉。
///
/// 复现（弱网慢单连接）：分片下载完成时它的序号早已滑出当前清单窗口；
/// 收割后 `queued` 已移除、`live` 也没有它，若 `retain_expected` 把它判失效，
/// 排水时会被跳过，数据永远留在 `ready` 里不写盘（文件零增长、内存上涨）。
#[test]
fn retain_expected_never_skips_already_downloaded_segment() {
    let mut r = ReorderBuffer::new();
    r.start_at(10);
    r.expect_all(&[10, 11]);
    r.push(10, vec![0xA0]);
    // 本拍清单已滑到 20..，10 不在 live、也不在 queued；但它的数据已到。
    let dropped = r.retain_expected(|seq| seq >= 20);
    assert_eq!(dropped, 1, "只顶掉真正没到的 11");
    assert_eq!(
        r.drain_ready(),
        vec![(10, vec![0xA0])],
        "已下载的 10 必须写出，不能被跳过"
    );
    assert_eq!(r.next_seq(), Some(12));
}

/// `skipped` 标记不得吞掉已经到达缓冲的数据。
#[test]
fn drain_ready_prefers_downloaded_over_skipped() {
    let mut r = ReorderBuffer::new();
    r.start_at(0);
    r.expect_all(&[0]);
    r.push(0, vec![0x77]);
    r.skip(0);
    assert_eq!(r.drain_ready(), vec![(0, vec![0x77])]);
    assert_eq!(r.waiting(), 0);
}

#[test]
fn reorder_rebaseline_drops_old_numbering() {
    let mut r = ReorderBuffer::new();
    r.start_at(500);
    r.expect_all(&[500, 501]);
    r.push(499, vec![0x01]);
    // 源重编号回退到 0：旧期望/旧片全部作废，从 0 起重新排空。
    r.rebaseline(0);
    assert_eq!(r.next_seq(), Some(0));
    r.expect(0);
    r.push(0, vec![0xAA]);
    assert_eq!(r.drain_ready(), vec![(0, vec![0xAA])]);
}

#[tokio::test]
async fn sleep_is_interrupted_by_cancel() {
    use std::time::Instant;
    let cancel = CancelFlag::new();
    let hit = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        hit.cancel();
    });
    let started = Instant::now();
    assert!(sleep_or_cancel(&cancel, 10_000).await, "应被取消唤醒");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "关闭不应等满轮询节拍"
    );
}

#[test]
fn plan_jobs_carries_init_snapshot() {
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\nseg_0.m4s\n#EXTINF:2.0,\nseg_1.m4s\n";
    let p = playlist(text);
    let jobs = plan_jobs(&p, None);
    assert_eq!(
        jobs[0].init_url.as_deref(),
        Some("https://cdn.example.com/hls/init.mp4")
    );
    assert_eq!(
        jobs[1].init_url.as_deref(),
        Some("https://cdn.example.com/hls/init.mp4"),
        "后续分片沿用最近一次 EXT-X-MAP"
    );
    assert!(jobs[1].is_tail);
    assert!(!jobs[0].is_tail);
}

#[tokio::test]
async fn session_writes_segments_in_order_then_ends() {
    let dir = tempfile::tempdir().unwrap();
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXT-X-ENDLIST\n";
    // 首轮只有一片（直播边缘即起点），第二轮再追加一片，验证跨轮顺序写。
    let first = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n";
    let payload = ts_payload(400);
    let mut r = runner(
        dir.path(),
        vec![
            Ok(FetchedPlaylist::new(
                "https://cdn.example.com/hls/index.m3u8",
                playlist(first),
            )),
            Ok(FetchedPlaylist::new(
                "https://cdn.example.com/hls/index.m3u8",
                playlist(text),
            )),
        ],
        &payload,
    );
    let outcome = r.run(0).await;
    assert!(outcome.is_ended(), "应正常结束：{outcome:?}");
    assert_eq!(outcome.fragments(), 2);
    assert_eq!(outcome.bytes(), 800);
    let summary = r.finish().unwrap();
    assert_eq!(summary.bytes, 800);
    assert_eq!(summary.fragments, 2);
}

#[tokio::test]
async fn session_seals_part_when_size_threshold_reached() {
    // 每片 400 字节；阈值 700 字节 → 写出第 2 片后（累计 800）即封口。
    // 清单给 3 片但阈值在第 2 片后触发，故 outcome 应为 SplitSealed，
    // 且 last_seq 指向第 2 片（seq=1），fragments=2、bytes=800。
    let dir = tempfile::tempdir().unwrap();
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXTINF:2.0,\nseg_2.ts\n";
    let first = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n";
    let media = dir.path().join("out.mp4");
    let writer = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let tracker = crate::run::RunTracker::new(
        1,
        0,
        crate::run::SplitLimits {
            max_duration_sec: 0.0,
            max_size_bytes: 700,
        },
    );
    let mut r = SessionRunner::new(
        SessionConfig::default().with_permits(2),
        Arc::new(FakeSource {
            rounds: Mutex::new(vec![
                Ok(FetchedPlaylist::new(
                    "https://cdn.example.com/hls/index.m3u8",
                    playlist(first),
                )),
                Ok(FetchedPlaylist::new(
                    "https://cdn.example.com/hls/index.m3u8",
                    playlist(text),
                )),
            ]),
        }),
        Arc::new(FakeFetcher {
            payload: ts_payload(400),
        }),
        writer,
        work,
        0,
    )
    .with_tracker(tracker);
    let outcome = r.run(0).await;
    match &outcome {
        crate::SessionOutcome::SplitSealed {
            fragments,
            bytes,
            last_seq,
            reason,
        } => {
            assert_eq!(*reason, "threshold", "默认阈值切分动因为 threshold");
            assert_eq!(*fragments, 2, "应在第 2 片后封口");
            assert_eq!(*bytes, 800);
            assert_eq!(*last_seq, 1, "last_seq 应为第 2 片的序号");
        }
        other => panic!("应因达阈值封口：{other:?}"),
    }
    // 封口后 finish 应把已写分片落盘。
    let summary = r.finish().unwrap();
    assert_eq!(summary.fragments, 2);
}

#[tokio::test]
async fn session_no_split_when_threshold_not_reached() {
    // 阈值远超实际数据 → 不封口，正常按 ENDLIST 结束（行为与旧版一致）。
    let dir = tempfile::tempdir().unwrap();
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXT-X-ENDLIST\n";
    let first = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n";
    let media = dir.path().join("out.mp4");
    let writer = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let tracker = crate::run::RunTracker::new(
        1,
        0,
        crate::run::SplitLimits {
            max_duration_sec: 0.0,
            max_size_bytes: 1_000_000,
        },
    );
    let mut r = SessionRunner::new(
        SessionConfig::default().with_permits(2),
        Arc::new(FakeSource {
            rounds: Mutex::new(vec![
                Ok(FetchedPlaylist::new(
                    "https://cdn.example.com/hls/index.m3u8",
                    playlist(first),
                )),
                Ok(FetchedPlaylist::new(
                    "https://cdn.example.com/hls/index.m3u8",
                    playlist(text),
                )),
            ]),
        }),
        Arc::new(FakeFetcher {
            payload: ts_payload(400),
        }),
        writer,
        work,
        0,
    )
    .with_tracker(tracker);
    let outcome = r.run(0).await;
    assert!(outcome.is_ended(), "未达阈值应正常结束：{outcome:?}");
    assert_eq!(outcome.fragments(), 2);
}

/// 首份清单只从直播边缘起录：窗口里的前三片是开录前已播完的回看，
/// 不能一开录就先写出几十秒旧内容。
#[tokio::test]
async fn first_playlist_starts_at_live_edge() {
    let dir = tempfile::tempdir().unwrap();
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXTINF:2.0,\nseg_2.ts\n#EXT-X-ENDLIST\n";
    let mut r = runner(
        dir.path(),
        vec![Ok(FetchedPlaylist::new(
            "https://cdn.example.com/hls/index.m3u8",
            playlist(text),
        ))],
        &ts_payload(400),
    );
    let outcome = r.run(0).await;
    assert_eq!(
        outcome.fragments(),
        1,
        "首轮应只从最后一片（seq=2）开始：{outcome:?}"
    );
    let summary = r.finish().unwrap();
    assert_eq!(summary.fragments, 1, "落盘分片数必须与下载数一致");
}

/// 下载失败的分片即使下一拍已滑出清单窗口（如 DASH 增量清单），也必须靠本地重试队列
/// 重下成功，不能被 `retain_expected` 当成「不会再来的序号」顶掉。
#[tokio::test]
async fn failed_segment_retries_even_after_playlist_slide() {
    struct SlideSource {
        n: AtomicUsize,
    }
    #[async_trait]
    impl PlaylistSource for SlideSource {
        async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
            let n = self.n.fetch_add(1, Ordering::SeqCst);
            if n >= 6 {
                return Err(IngestError::Ended);
            }
            let text = if n == 0 {
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n"
            } else {
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2.0,\nseg_1.ts\n"
            };
            Ok(FetchedPlaylist::new(
                "https://cdn.example.com/hls/index.m3u8",
                playlist(text),
            ))
        }
    }
    struct FailOnceFetcher {
        seg0_attempts: AtomicUsize,
    }
    #[async_trait]
    impl SegmentFetcher for FailOnceFetcher {
        async fn fetch(
            &self,
            job: &DownloadJob,
            _limiter: &DownloadRateLimiter,
            _cancel: &CancelFlag,
        ) -> SegmentOutcome {
            if job.url.ends_with("seg_0.ts")
                && self.seg0_attempts.fetch_add(1, Ordering::SeqCst) == 0
            {
                return SegmentOutcome::Skipped {
                    reason: "simulated 500".into(),
                    attempts: 1,
                    evicted: false,
                };
            }
            SegmentOutcome::Downloaded {
                bytes: 400,
                attempts: 1,
                data: ts_payload(400),
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let writer =
        SessionWriter::spawn(WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch())
            .unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let fetcher = Arc::new(FailOnceFetcher {
        seg0_attempts: AtomicUsize::new(0),
    });
    let mut r = SessionRunner::new(
        SessionConfig {
            poll_interval_ms: 10,
            stall_timeout_ms: 5_000,
            ..SessionConfig::default()
        }
        .with_permits(2),
        Arc::new(SlideSource {
            n: AtomicUsize::new(0),
        }),
        fetcher.clone(),
        writer,
        work,
        0,
    );
    let outcome = r.run(0).await;
    assert_eq!(
        outcome.fragments(),
        2,
        "seg_0 首次失败但滑出后续清单后仍应重试写出，两片齐：{outcome:?} seg0_attempts={}",
        fetcher.seg0_attempts.load(Ordering::SeqCst)
    );
    assert!(
        fetcher.seg0_attempts.load(Ordering::SeqCst) >= 2,
        "seg_0 必须被真实重试过"
    );
}

/// 静态 VOD（playlist_type=VOD，如静态 DASH）首份清单必须完整下载，不能只留末片。
#[tokio::test]
async fn vod_playlist_downloads_full_window_on_first_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let text =
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXTINF:2.0,\nseg_2.ts\n#EXT-X-ENDLIST\n";
    let mut r = runner(
        dir.path(),
        vec![Ok(FetchedPlaylist::new(
            "https://cdn.example.com/hls/index.m3u8",
            playlist(text),
        ))],
        &ts_payload(400),
    );
    let outcome = r.run(0).await;
    assert_eq!(
        outcome.fragments(),
        3,
        "VOD 首份清单应下载全部 3 片：{outcome:?}"
    );
}

/// 续录不能套用「跳边缘」：那是同一场里接着 `last_seq` 往后写，
/// 跳边缘会漏掉中间尚未下载的片。
#[tokio::test]
async fn resumed_part_does_not_skip_to_live_edge() {
    let dir = tempfile::tempdir().unwrap();
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXTINF:2.0,\nseg_2.ts\n#EXT-X-ENDLIST\n";
    let mut r = runner(
        dir.path(),
        vec![Ok(FetchedPlaylist::new(
            "https://cdn.example.com/hls/index.m3u8",
            playlist(text),
        ))],
        &ts_payload(400),
    )
    .resume_from(Some(0), 0.0);
    let outcome = r.run(0).await;
    assert_eq!(
        outcome.fragments(),
        2,
        "续录应从 last_seq 之后继续（seq=1、2）：{outcome:?}"
    );
}

#[tokio::test]
async fn session_stops_when_nothing_written_for_stall_window() {
    let dir = tempfile::tempdir().unwrap();
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n";
    let first = Ok(FetchedPlaylist::new(
        "https://cdn.example.com/hls/index.m3u8",
        playlist(text),
    ));
    let more = Ok(FetchedPlaylist::new(
        "https://cdn.example.com/hls/index.m3u8",
        playlist(text),
    ));
    let mut rounds = vec![first];
    for _ in 0..12 {
        rounds.push(more.clone());
    }
    let writer =
        SessionWriter::spawn(WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch())
            .unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    // 对齐参考：没有「连续空轮」提前判死，只有 45s 无写盘；测试把窗口压小。
    let cfg = SessionConfig {
        stall_timeout_ms: 100,
        stall_hold_max_waits: 0,
        ..Default::default()
    }
    .with_permits(2);
    let mut r = SessionRunner::new(
        cfg,
        Arc::new(FakeSource {
            rounds: Mutex::new(rounds),
        }),
        Arc::new(FakeFetcher {
            payload: ts_payload(400),
        }),
        writer,
        work,
        0,
    );
    match r.run(0).await {
        SessionOutcome::Stopped { reason, .. } => {
            assert_eq!(reason, StopReason::Stall);
        }
        other => panic!("应判停而非 {other:?}"),
    }
}

#[tokio::test]
async fn session_ends_when_source_signals_end() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = runner(dir.path(), vec![Err(IngestError::Ended)], b"x");
    assert!(r.run(0).await.is_ended());
}

/// C-3：CDN 连续失败给出的刷新动作必须驱动一次真实的**重新解析**，
/// 拿到新 URL 后下一拍拉新清单；而不是只打日志。
#[tokio::test]
async fn cdn_failures_trigger_real_re_resolve() {
    struct RefreshProbe {
        re_resolves: AtomicUsize,
        media: MediaPlaylist,
        swapped: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl PlaylistSource for RefreshProbe {
        async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
            if self.swapped.load(Ordering::SeqCst) {
                return Err(IngestError::Ended);
            }
            Ok(FetchedPlaylist::new(
                "https://cdn.example.com/hls/index.m3u8",
                self.media.clone(),
            ))
        }

        async fn re_resolve(&self) -> PlaylistRefresh {
            self.re_resolves.fetch_add(1, Ordering::SeqCst);
            self.swapped.store(true, Ordering::SeqCst);
            PlaylistRefresh::Swapped("https://cdn2.example.com/hls/index.m3u8".to_string())
        }
    }

    struct FailFetcher;

    #[async_trait]
    impl SegmentFetcher for FailFetcher {
        async fn fetch(
            &self,
            _job: &DownloadJob,
            _limiter: &DownloadRateLimiter,
            _cancel: &CancelFlag,
        ) -> SegmentOutcome {
            SegmentOutcome::Skipped {
                reason: "cdn 503".into(),
                attempts: 3,
                evicted: false,
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXTINF:2.0,\nseg_2.ts\n";
    let src = Arc::new(RefreshProbe {
        re_resolves: AtomicUsize::new(0),
        media: playlist(text),
        swapped: std::sync::atomic::AtomicBool::new(false),
    });
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let writer =
        SessionWriter::spawn(WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch())
            .unwrap();
    let mut r = SessionRunner::new(
        SessionConfig::default().with_permits(3),
        src.clone(),
        Arc::new(FailFetcher),
        writer,
        work,
        0,
    );

    let outcome = r.run(0).await;
    assert!(
        outcome.is_ended(),
        "换 URL 后清单结束应正常收尾：{outcome:?}"
    );
    assert!(
        src.re_resolves.load(Ordering::SeqCst) >= 1,
        "CDN 连续失败必须真的调用一次 source.re_resolve()"
    );
}

/// 重解析只换签名、清单仍 403：失败线必须继续累计，最终判 `PlaylistErrors`。
///
/// 反例就是 baoyu 房间：CDN 每轮下发一条只换了 `txSecret`/`txTime` 的同一路流，
/// 旧逻辑「拿到新 URL 就清零」导致无限空转——既不判停也不产出（0 字节卡死）。
#[tokio::test]
async fn signed_url_swap_still_counts_as_playlist_failure() {
    struct SignedUrlProbe {
        re_resolves: AtomicUsize,
    }

    #[async_trait]
    impl PlaylistSource for SignedUrlProbe {
        async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
            Err(IngestError::Transport("清单返回 403".to_string()))
        }

        async fn re_resolve(&self) -> PlaylistRefresh {
            let n = self.re_resolves.fetch_add(1, Ordering::SeqCst) + 1;
            PlaylistRefresh::Swapped(format!(
                "https://cdn.example.com/live/a.m3u8?txSecret=sig{n}"
            ))
        }

        fn current_url(&self) -> Option<String> {
            Some(format!(
                "https://cdn.example.com/live/a.m3u8?txSecret=sig{}",
                self.re_resolves.load(Ordering::SeqCst)
            ))
        }

        fn set_url(&self, _url: &str) -> bool {
            true
        }
    }

    struct FailFetcher;

    #[async_trait]
    impl SegmentFetcher for FailFetcher {
        async fn fetch(
            &self,
            _job: &DownloadJob,
            _limiter: &DownloadRateLimiter,
            _cancel: &CancelFlag,
        ) -> SegmentOutcome {
            SegmentOutcome::Skipped {
                reason: "cdn 503".into(),
                attempts: 3,
                evicted: false,
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let src = Arc::new(SignedUrlProbe {
        re_resolves: AtomicUsize::new(0),
    });
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let writer =
        SessionWriter::spawn(WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch())
            .unwrap();
    let mut cfg = SessionConfig::default().with_permits(2);
    cfg.poll_interval_ms = 1;
    let mut r = SessionRunner::new(cfg, src.clone(), Arc::new(FailFetcher), writer, work, 0);

    let outcome = r.run(0).await;
    match outcome {
        SessionOutcome::Stopped { reason, .. } => {
            assert_eq!(
                reason,
                StopReason::PlaylistErrors,
                "换签名不是恢复，连续失败必须判 PlaylistErrors"
            );
        }
        other => panic!("应判停而非 {other:?}"),
    }
    assert!(
        src.re_resolves.load(Ordering::SeqCst) <= 8,
        "重解析次数必须有界，不能无限空转：{}",
        src.re_resolves.load(Ordering::SeqCst)
    );
}

/// ENDLIST 不等于结束：同一场次换源后继续录，直到确认场次结束。
///
/// 对齐参考 `hls_recovery.go`：带 ENDLIST 的空闲拍先 `re_resolve`，
/// 拿到新 URL 就换源继续；只有 `RoomChanged`（主播换了一场）才收尾。
#[tokio::test]
async fn endlist_swap_continues_then_ends_on_room_changed() {
    struct EndlistProbe {
        swapped: std::sync::atomic::AtomicBool,
        post_swap: AtomicUsize,
        re_resolves: AtomicUsize,
    }

    #[async_trait]
    impl PlaylistSource for EndlistProbe {
        async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
            if !self.swapped.load(Ordering::SeqCst) {
                let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXT-X-ENDLIST\n";
                return Ok(FetchedPlaylist::new(
                    "https://cdn.example.com/hls/a.m3u8",
                    playlist(text),
                ));
            }
            let n = self.post_swap.fetch_add(1, Ordering::SeqCst);
            let text = if n == 0 {
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n"
            } else {
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXT-X-ENDLIST\n"
            };
            Ok(FetchedPlaylist::new(
                "https://cdn.example.com/hls/c.m3u8",
                playlist(text),
            ))
        }

        async fn re_resolve(&self) -> PlaylistRefresh {
            self.re_resolves.fetch_add(1, Ordering::SeqCst);
            if !self.swapped.swap(true, Ordering::SeqCst) {
                PlaylistRefresh::Swapped("https://cdn.example.com/hls/c.m3u8".to_string())
            } else {
                PlaylistRefresh::RoomChanged
            }
        }

        fn set_url(&self, _url: &str) -> bool {
            true
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let src = Arc::new(EndlistProbe {
        swapped: std::sync::atomic::AtomicBool::new(false),
        post_swap: AtomicUsize::new(0),
        re_resolves: AtomicUsize::new(0),
    });
    let writer =
        SessionWriter::spawn(WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch())
            .unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut r = SessionRunner::new(
        SessionConfig {
            poll_interval_ms: 20,
            ..SessionConfig::default()
        }
        .with_permits(2),
        src.clone(),
        Arc::new(FakeFetcher {
            payload: ts_payload(400),
        }),
        writer,
        work,
        0,
    );

    let outcome = r.run(0).await;
    let fragments = match outcome {
        SessionOutcome::Ended { fragments, .. } => fragments,
        other => panic!("换源续录后确认换场应正常收尾：{other:?}"),
    };
    assert!(
        fragments > 0,
        "换源后应继续写出媒体，而不是空手收尾（实际 {fragments} 片）"
    );
    assert!(
        src.re_resolves.load(Ordering::SeqCst) >= 2,
        "ENDLIST 后必须真实重解析一次，之后才确认换场（实际 {} 次）",
        src.re_resolves.load(Ordering::SeqCst),
    );
}

/// 回归：master→变体的源，`fetch()` 的 `url` 是变体（≠master），
/// `re_resolve` 反复返回**同一** master。旧逻辑拿 `last_playlist_url`（变体）
/// 与 master 比，恒判「换到新清单」，陷入 fetch→失败→re_resolve→再 fetch
/// 的无限空转（FC2 偶发 0 字节真因）。修好后靠 `current_url()`（master 基址）
/// 判定为**同源**，走刷新失败线，有限次后以 `PlaylistErrors` 收尾。
#[tokio::test]
async fn re_resolve_same_master_is_not_mistaken_for_new_url() {
    struct VariantProbe {
        re_resolves: AtomicUsize,
    }
    #[async_trait]
    impl PlaylistSource for VariantProbe {
        async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
            // 返回选档后的**变体**地址，故意与 master 基址不同。
            Ok(FetchedPlaylist::new(
                "https://cdn.example.com/hls/20/playlist.m3u8",
                playlist(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n",
                ),
            ))
        }
        async fn re_resolve(&self) -> PlaylistRefresh {
            self.re_resolves.fetch_add(1, Ordering::SeqCst);
            // 永远返回同一 master（模拟死 token：解析成功但分片全失败）。
            PlaylistRefresh::Swapped("https://cdn.example.com/hls/master.m3u8".to_string())
        }
        fn set_url(&self, _url: &str) -> bool {
            false
        }
        fn current_url(&self) -> Option<String> {
            Some("https://cdn.example.com/hls/master.m3u8".to_string())
        }
    }
    struct FailFetcher;
    #[async_trait]
    impl SegmentFetcher for FailFetcher {
        async fn fetch(
            &self,
            _job: &DownloadJob,
            _limiter: &DownloadRateLimiter,
            _cancel: &CancelFlag,
        ) -> SegmentOutcome {
            SegmentOutcome::Skipped {
                reason: "cdn 403".into(),
                attempts: 3,
                evicted: false,
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let src = Arc::new(VariantProbe {
        re_resolves: AtomicUsize::new(0),
    });
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let writer =
        SessionWriter::spawn(WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch())
            .unwrap();
    let mut r = SessionRunner::new(
        SessionConfig {
            stall_timeout_ms: 100,
            poll_interval_ms: 5,
            stall_hold_max_waits: 0,
            ..Default::default()
        }
        .with_permits(2),
        src.clone(),
        Arc::new(FailFetcher),
        writer,
        work,
        0,
    );

    let outcome = r.run(0).await;
    assert!(
        matches!(outcome, SessionOutcome::Stopped { .. }),
        "同 master 反复失败应有限次后判停，而非无限空转：{outcome:?}"
    );
    // 关键：re_resolve 次数必须有上界（判停线），不能无限增长。
    assert!(
        src.re_resolves.load(Ordering::SeqCst) < 200,
        "同 master 不应被反复当成新 URL 无限重解析（实际 {} 次）",
        src.re_resolves.load(Ordering::SeqCst)
    );
}

/// `re_resolve` 返回**不同** master（真换源，如 FC2 每次下发新 token 的
/// master）时，务必判为换源并继续录，不能被误判成「同一清单 URL」判停。
///
/// 回归背景：`HttpPlaylistSource::re_resolve` 曾先 `set_url(新址)` 再返回，
/// 导致 session 侧 `current_url()==新址` → `is_new_source_url` 恒假 → 每次
/// 重解析都按失败计数 → 连续 5 次 `PlaylistErrors` 停录（0 分片）。本测试用
/// 一个会随 `set_url` 改变 `current_url` 的源，锁死「解析前基址用于比较」的
/// 语义：只要 `re_resolve` 在比较前没改基址，换源就应被识别。
#[tokio::test]
async fn re_resolve_new_master_is_recognized_as_swap() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    struct SwapProbe {
        re_resolves: AtomicUsize,
        cur: Mutex<String>,
        fetches: AtomicUsize,
    }
    #[async_trait]
    impl PlaylistSource for SwapProbe {
        async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
            // 换源已落地（set_url 已把基址改成 master_v2）后直接结束，测试只验换源识别，
            // 不再空耗 45s×N 的 stall 判死时间。
            if self.re_resolves.load(Ordering::SeqCst) > 0 {
                return Err(IngestError::Ended);
            }
            let n = self.fetches.fetch_add(1, Ordering::SeqCst);
            // 前两次（首轮+首次失败轮）给含分片的正常清单，之后给空清单让测试自然收尾。
            let text = if n < 2 {
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n"
                    .to_string()
            } else {
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_1.ts\n"
                    .to_string()
            };
            Ok(FetchedPlaylist::new(
                self.cur.lock().unwrap().clone(),
                playlist(&text),
            ))
        }
        async fn re_resolve(&self) -> PlaylistRefresh {
            self.re_resolves.fetch_add(1, Ordering::SeqCst);
            // 模拟 FC2：每次下发的新 master 地址（token 不同）。
            // 注意本实现**不**改 self.cur —— 模拟修复后的 hls.rs（解析不落地）。
            PlaylistRefresh::Swapped("https://cdn.example.com/hls/master_v2.m3u8".to_string())
        }
        fn set_url(&self, url: &str) -> bool {
            *self.cur.lock().unwrap() = url.to_string();
            true
        }
        fn current_url(&self) -> Option<String> {
            Some(self.cur.lock().unwrap().clone())
        }
    }
    // 分片一律失败，逼出 need_refresh → re_resolve。
    struct FailFetcher;
    #[async_trait]
    impl SegmentFetcher for FailFetcher {
        async fn fetch(
            &self,
            _job: &DownloadJob,
            _limiter: &DownloadRateLimiter,
            _cancel: &CancelFlag,
        ) -> SegmentOutcome {
            SegmentOutcome::Skipped {
                reason: "cdn 403".into(),
                attempts: 3,
                evicted: false,
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let src = Arc::new(SwapProbe {
        re_resolves: AtomicUsize::new(0),
        cur: Mutex::new("https://cdn.example.com/hls/master_v1.m3u8".to_string()),
        fetches: AtomicUsize::new(0),
    });
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let writer =
        SessionWriter::spawn(WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch())
            .unwrap();
    let mut r = SessionRunner::new(
        SessionConfig::default().with_permits(2),
        src.clone(),
        Arc::new(FailFetcher),
        writer,
        work,
        0,
    );

    assert!(r.run(0).await.is_ended());
    // 换源被识别 → set_url 把基址改成新 master。若被误判同 URL（旧 bug），
    // 基址永远停留在旧 master_v1，re_resolve 也被判失败而非触发 swap 落地。
    assert_eq!(
        src.current_url().as_deref(),
        Some("https://cdn.example.com/hls/master_v2.m3u8"),
        "re_resolve 返回不同 master 必须被识别为换源并落地新址",
    );
}

/// ENDLIST 后确认主播换场（RoomChanged）应正常结束当前场次。
#[tokio::test]
async fn endlist_room_changed_ends_session() {
    struct RoomChange;
    #[async_trait]
    impl PlaylistSource for RoomChange {
        async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
            let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-ENDLIST\n";
            Ok(FetchedPlaylist::new(
                "https://cdn.example.com/hls/a.m3u8",
                playlist(text),
            ))
        }
        async fn re_resolve(&self) -> PlaylistRefresh {
            PlaylistRefresh::RoomChanged
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let writer =
        SessionWriter::spawn(WriterConfig::new(dir.path().join("out.mp4")).without_tfdt_patch())
            .unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut r = SessionRunner::new(
        SessionConfig::default().with_permits(2),
        Arc::new(RoomChange),
        Arc::new(FakeFetcher {
            payload: b"x".to_vec(),
        }),
        writer,
        work,
        0,
    );
    assert!(r.run(0).await.is_ended());
}

#[tokio::test]
async fn session_cancel_is_observed() {
    let dir = tempfile::tempdir().unwrap();
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n";
    let mut rounds = Vec::new();
    for _ in 0..20 {
        rounds.push(Ok(FetchedPlaylist::new(
            "https://cdn.example.com/hls/index.m3u8",
            playlist(text),
        )));
    }
    let mut r = runner(dir.path(), rounds, b"x");
    r.cancel_flag().cancel();
    assert!(r.run(0).await.is_cancelled());
}

#[test]
fn hash_is_stable() {
    assert_eq!(hash_str("abc"), hash_str("abc"));
    assert_ne!(hash_str("abc"), hash_str("abd"));
}

#[test]
fn cleanup_removes_only_segment_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::write(p.join("seg-00000000.bin"), b"a").unwrap();
    std::fs::write(p.join("seg-00000001.bin.part"), b"b").unwrap();
    std::fs::write(p.join("init-0123456789abcdef.bin"), b"c").unwrap();
    // 录制本体与索引必须留下：清错就等于把这一场录没了
    std::fs::write(p.join("stream_20261205_010101.mp4"), b"d").unwrap();
    std::fs::write(p.join("stream_20261205_010101.idx"), b"e").unwrap();

    assert_eq!(cleanup_work_dir(p), 3);
    assert!(p.join("stream_20261205_010101.mp4").exists());
    assert!(p.join("stream_20261205_010101.idx").exists());
    assert!(!p.join("seg-00000000.bin").exists());
    // 幂等：再清一次没有可删的
    assert_eq!(cleanup_work_dir(p), 0);
}

#[test]
fn cleanup_on_missing_dir_is_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("nope");
    assert_eq!(cleanup_work_dir(&gone), 0);
}

/// 清单时间轴游标（`docs/02` §4.3）：首片归零、连号接续、跳号按目标时长补、
/// 序号回退按 0 增长（不倒退、不 panic）。
#[test]
fn timeline_cursor_pads_gaps_and_never_goes_backwards() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = runner(dir.path(), vec![], &ts_payload(400));
    r.target_duration_ms = 2_000;

    let start = r.next_timeline_start(100);
    assert_eq!(start, 0, "会话首片 = 0");
    r.commit_timeline(100, start, 2_000);

    let start = r.next_timeline_start(101);
    assert_eq!(start, 2_000, "连号接上一片结束位置");
    r.commit_timeline(101, start, 2_000);

    // 跳号 3 片（102/103/104 缺）：按 `#EXT-X-TARGETDURATION` 补 3×2s。
    let start = r.next_timeline_start(105);
    assert_eq!(start, 10_000);
    r.commit_timeline(105, start, 2_000);

    // 序号回退：起点取当前游标，不倒退；游标按 0 增长。
    let start = r.next_timeline_start(104);
    assert_eq!(start, 12_000);
    r.commit_timeline(104, start, 2_000);
    assert_eq!(r.timeline_ms(), 14_000);
    // 回退片之后的下一片仍按最大已见序号接续（不会被 104 拉回去）。
    assert_eq!(r.next_timeline_start(106), 14_000);
}

/// 退出收尾必须把被缺口卡在重排缓冲里的分片补刷给写线程（2.1）。
#[test]
fn exit_flushes_buffered_segments_behind_gap() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = runner(dir.path(), vec![], &ts_payload(400));
    // seq 0 声明会到但永远没来，seq 1 已下载但被缺口卡住。
    r.reorder.start_at(0);
    r.reorder.expect_all(&[0, 1]);
    r.reorder.push(1, ts_payload(400));
    assert_eq!(r.reorder.waiting(), 1, "1 应卡在缓冲里");
    let outcome = r.outcome_ended();
    assert_eq!(outcome.fragments(), 1, "退出时应补刷出 1 片");
    let summary = r.finish().unwrap();
    assert_eq!(summary.fragments, 1, "补刷的分片必须真正落盘");
    assert_eq!(summary.bytes, 400);
}

#[test]
fn drain_all_returns_buffered_segments_in_order() {
    let mut r = ReorderBuffer::new();
    r.start_at(0);
    r.expect_all(&[0, 1, 2]);
    r.push(2, vec![2]);
    r.push(1, vec![1]);
    let all = r.drain_all();
    assert_eq!(all, vec![(1, vec![1]), (2, vec![2])]);
    assert_eq!(r.waiting(), 0);
    assert_eq!(r.next_seq(), Some(3));
}

/// 弱网单连接：分片下载耗时超过清单窗口寿命时，已完成的片仍必须按序落盘。
///
/// 复现 2026-12-20 NAS SOOP 两个房间：单连接（`seg_job_permits=1`）+ 慢链路，
/// 分片下载完成时它的序号早已滑出当前清单窗口；旧实现里 `retain_expected`
/// 把它判成「不会再到的序号」置入 `skipped`，`drain_ready` 又先查 `skipped`
/// 再查 `ready`，于是数据永远滞留在内存、文件零增长，直到退出才一次性乱序补写。
///
/// 这里中途超时截断 run（不走退出兜底补刷），直接检查真实落盘进度。
#[tokio::test]
async fn slow_download_sliding_out_of_window_still_writes() {
    struct RollingSource {
        next: Mutex<u64>,
    }
    #[async_trait]
    impl PlaylistSource for RollingSource {
        async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
            let base = {
                let mut g = self.next.lock().unwrap();
                let base = *g;
                *g += 1;
                base
            };
            // 每轮窗口向前滚一格（窗口 3 片），模拟清单持续滚动。
            let text = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{base}\n\
#EXTINF:2.0,\nseg_{base}.ts\n#EXTINF:2.0,\nseg_{}.ts\n#EXTINF:2.0,\nseg_{}.ts\n",
                base + 1,
                base + 2
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
            Ok(FetchedPlaylist::new(
                "https://cdn.example.com/hls/index.m3u8",
                playlist(&text),
            ))
        }
    }
    struct SlowFetcher {
        payload: Vec<u8>,
    }
    #[async_trait]
    impl SegmentFetcher for SlowFetcher {
        async fn fetch(
            &self,
            _job: &DownloadJob,
            _limiter: &DownloadRateLimiter,
            _cancel: &CancelFlag,
        ) -> SegmentOutcome {
            // 下载耗时远超窗口滚动速度：完成时该序号已滑出清单窗口。
            tokio::time::sleep(Duration::from_millis(80)).await;
            SegmentOutcome::Downloaded {
                bytes: self.payload.len() as u64,
                attempts: 1,
                data: self.payload.clone(),
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let payload = ts_payload(400);
    let media = dir.path().join("out.mp4");
    let writer = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let cfg = SessionConfig {
        seg_job_permits: 1,
        poll_interval_ms: 10,
        ..SessionConfig::default()
    };
    let mut r = SessionRunner::new(
        cfg,
        Arc::new(RollingSource {
            next: Mutex::new(0),
        }),
        Arc::new(SlowFetcher {
            payload: payload.clone(),
        }),
        writer,
        work,
        0,
    );
    // 跑 1.2s 后截断：不走 outcome_ended/Cancelled 的 flush_exit 兜底。
    // 旧实现全程 written=0（下载片均滞留内存），新实现应持续写出。
    let _ = tokio::time::timeout(Duration::from_millis(1200), r.run(0)).await;
    assert!(
        r.written >= 2,
        "慢下载滑出窗口后仍必须持续按序写出，实际只写了 {} 片（waiting={}）",
        r.written,
        r.reorder.waiting()
    );
    // timeout 是硬截断 future：若恰好截在「已收割进重排、未到本轮 flush」的
    // await 点会留 1 片在缓冲里，这里先冲刷再断言，消除截断相位带来的偶发。
    let _ = r.flush_ready(&[]);
    assert_eq!(
        r.reorder.waiting(),
        0,
        "冲刷后不应有已下载分片滞留在重排缓冲"
    );
    let summary = r.finish().unwrap();
    assert!(summary.fragments >= 2, "写线程应收到分片: {summary:?}");
    assert!(summary.bytes >= 800);
}

#[tokio::test]
async fn discontinuity_continues_same_part_without_split() {
    let dir = tempfile::tempdir().unwrap();
    let text =
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n\
#EXT-X-DISCONTINUITY\n#EXTINF:2.0,\nseg_2.ts\n#EXTINF:2.0,\nseg_3.ts\n#EXT-X-ENDLIST\n";
    let pl = playlist(text);
    let url = "https://cdn.example.com/hls/index.m3u8";
    let mut r = runner(
        dir.path(),
        vec![Ok(FetchedPlaylist::new(url, pl))],
        &ts_payload(400),
    );
    let o = r.run(0).await;
    assert!(
        o.is_ended(),
        "EXT-X-DISCONTINUITY 不再切 part，应连断点前后录完整场：{o:?}"
    );
    assert_eq!(o.fragments(), 4, "断点前后 4 片都在同一个 part 内");
    r.finish().unwrap();
}

#[tokio::test]
async fn discontinuity_on_part_first_segment_does_not_self_split() {
    let dir = tempfile::tempdir().unwrap();
    let text =
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-DISCONTINUITY\n#EXTINF:2.0,\nseg_0.ts\n#EXTINF:2.0,\nseg_1.ts\n#EXT-X-ENDLIST\n";
    let pl = playlist(text);
    let url = "https://cdn.example.com/hls/index.m3u8";
    let mut r = runner(
        dir.path(),
        vec![Ok(FetchedPlaylist::new(url, pl))],
        &ts_payload(400),
    );
    let o = r.run(0).await;
    assert!(o.is_ended(), "首片即带 discontinuity 不应空切：{o:?}");
    assert_eq!(o.fragments(), 2);
    r.finish().unwrap();
}
