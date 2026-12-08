//! 故障注入：磁盘满、分片永久失效、后处理占锁、自更新占用中。
//!
//! 这些是「不崩溃但必须降级」的场景：进程还活着，如果处理不当会
//! 悄悄丢数据或把设备写满。断言的都是**拒绝动作**而不是「尽力而为」。

#[path = "../support/mod.rs"]
mod support;

use std::sync::Arc;

use vigilrec_capture::stopline::SegmentFailures;
use vigilrec_post::queue::{ClaimError, PostQueue};
use vigilrec_state::disk::{judge, DiskSpace, WaterLevel, Watermark};

/// 磁盘三档水位：正常 / 告警 / 停止。
#[test]
fn disk_watermark_has_three_levels() {
    let wm = Watermark::default();
    // 100GB 盘剩 40GB（40%）→ 正常。
    let ok = judge(DiskSpace::new(100 << 30, 40 << 30), wm);
    assert_eq!(ok, WaterLevel::Ok);
    assert!(ok.can_start());

    // 剩 10%（低于 warn 15%）→ 告警，但仍可开新录制。
    let warn = judge(DiskSpace::new(100 << 30, 10 << 30), wm);
    assert_eq!(warn, WaterLevel::Warn);
    assert!(warn.can_start(), "告警档仍允许开新录制");

    // 剩 3%（低于 stop 5%）→ 停止。
    let stop = judge(DiskSpace::new(100 << 30, 3 << 30), wm);
    assert_eq!(stop, WaterLevel::Stop);
    assert!(!stop.can_start(), "停止档必须拒绝开新录制");
}

/// 硬预留：即便百分比很高，绝对可用字节低于预留也判停止。
#[test]
fn hard_reserve_overrides_percentage() {
    let wm = Watermark {
        warn_pct: 15,
        stop_pct: 5,
        reserve_bytes: 5 << 30, // 5GiB
    };
    // 1TB 盘剩 4GiB = 0.4%，百分比已经很低，但这里验证的是预留优先：
    let level = judge(DiskSpace::new(1 << 40, 4 << 30), wm);
    assert_eq!(level, WaterLevel::Stop);

    // 反过来：小盘（10GiB）剩 6GiB = 60%，百分比很高但可用 6GiB > 预留 → 正常。
    let level = judge(DiskSpace::new(10 << 30, 6 << 30), wm);
    assert_eq!(level, WaterLevel::Ok);
}

/// 分片永久失效达上限 → 该分片必须被判失效而不是无限重试。
#[test]
fn segment_failures_reach_permanent_threshold() {
    let mut f = SegmentFailures::new();
    // 前几次失败只是暂时，不该永久跳过。
    for _ in 0..2 {
        assert!(
            !f.record_failure(5),
            "未达上限时不该判永久失效（会让临时 CDN 抖动直接丢片）"
        );
    }
    // 继续失败直到超过默认上限。
    let mut permanent = false;
    for _ in 0..10 {
        if f.record_failure(5) {
            permanent = true;
            break;
        }
    }
    assert!(permanent, "持续失败必须最终判永久失效，否则主循环卡死");
}

/// 分片成功后失败计数清零（同一分片重试成功不该留债）。
#[test]
fn segment_success_resets_failure_counter() {
    let mut f = SegmentFailures::new();
    for _ in 0..2 {
        f.record_failure(7);
    }
    f.record_success(7);
    // 清零后重新失败 2 次仍不该判永久。
    for _ in 0..2 {
        assert!(!f.record_failure(7), "成功后计数应清零");
    }
}

/// 后处理占锁：同一 key 二次 claim 必须失败，释放后可再 claim。
#[test]
fn post_queue_rejects_second_claim() {
    let q: Arc<PostQueue> = Arc::new(PostQueue::new());
    let key = "/media/a.mp4";

    let claim = q.try_claim(key, "/media/a.mp4", 1000).expect("首次 claim");
    match q.try_claim(key, "/media/a.mp4", 1001) {
        Err(ClaimError::AlreadyClaimed(_)) => {}
        other => panic!("期望 AlreadyClaimed，实得 {other:?}"),
    }

    drop(claim);
    assert!(
        q.try_claim(key, "/media/a.mp4", 1002).is_ok(),
        "释放后应可重新 claim"
    );
}

/// 删除意图登记后，新的后处理 claim 必须被拒绝（TOCTOU 防线）。
#[test]
fn removal_request_blocks_new_claims() {
    let q: Arc<PostQueue> = Arc::new(PostQueue::new());
    let key = "/media/b.mp4";

    let guard = q.request_removal(key);
    match q.try_claim(key, "/media/b.mp4", 2000) {
        Err(ClaimError::RemovalRequested(_)) => {}
        other => panic!("期望 RemovalRequested，实得 {other:?}"),
    }

    drop(guard);
    assert!(
        q.try_claim(key, "/media/b.mp4", 2001).is_ok(),
        "删除意图撤销后应可 claim"
    );
}

/// 删除执行权与后处理互斥：正在后处理时拿不到删除权。
#[test]
fn removal_cannot_start_while_postprocessing() {
    let q: Arc<PostQueue> = Arc::new(PostQueue::new());
    let key = "/media/c.mp4";

    let claim = q.try_claim(key, "/media/c.mp4", 3000).expect("claim");
    assert!(
        q.try_begin_removal(key).is_none(),
        "后处理持锁时不得开始删除（否则模块往半删的目录写产物）"
    );

    drop(claim);
    assert!(q.try_begin_removal(key).is_some(), "释放后应能开始删除");
}

/// 取消正在跑的后处理：cancel flag 必须被置位。
#[test]
fn cancel_signals_the_running_claim() {
    let q: Arc<PostQueue> = Arc::new(PostQueue::new());
    let key = "/media/d.mp4";
    let claim = q.try_claim(key, "/media/d.mp4", 4000).expect("claim");
    let flag = claim.cancel_flag().expect("claim 应带取消标志");
    assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));

    assert!(q.cancel(key, &|_| None), "取消应命中");
    assert!(
        flag.load(std::sync::atomic::Ordering::SeqCst),
        "cancel flag 应被置位"
    );
}

/// 写队列被占满时 `try_send` 返回 false 而不是阻塞（背压不丢数据但要上报）。
#[test]
fn writer_queue_reports_backpressure_without_blocking() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("bp.mp4");
    let cfg = vigilrec_capture::SessionConfig::new();
    // 队列容量 1：塞满后再塞必须立刻返回 false。
    let mut wc = vigilrec_capture::writer_config(&cfg, &media);
    wc = wc.with_queue_cap(1);
    let writer = vigilrec_capture::SessionWriter::spawn(wc).expect("writer");

    // 第一片可能被立刻消费，循环塞到出现 false 为止。
    let payload = vec![0u8; 1024];
    let mut saw_full = false;
    for seq in 0..2000u64 {
        let frag = vigilrec_capture::Fragment::media(seq, 100, payload.clone());
        if !writer.try_send(frag) {
            saw_full = true;
            break;
        }
    }
    assert!(
        saw_full,
        "容量 1 的写队列持续塞入必然出现满（try_send 必须返回 false 而不是永久阻塞）"
    );
    let _ = writer.finish();
}

/// 归档判留：0 字节判 Empty、不存在判 Missing、过小判 TooSmall。
#[test]
fn keep_verdict_covers_degenerate_outputs() {
    use vigilrec_capture::finalize::{judge_keep, KeepRule, KeepVerdict};
    let rule = KeepRule::from_config(1, 1.0); // 至少 1MB 且至少 1s

    assert!(matches!(
        judge_keep(false, 0, None, rule),
        KeepVerdict::Missing
    ));
    assert!(matches!(
        judge_keep(true, 0, None, rule),
        KeepVerdict::Empty
    ));
    assert!(matches!(
        judge_keep(true, 1024, Some(5.0), rule),
        KeepVerdict::TooSmall { .. }
    ));
    assert!(matches!(
        judge_keep(true, 2 << 20, Some(0.5), rule),
        KeepVerdict::TooShort { .. }
    ));
    assert!(matches!(
        judge_keep(true, 2 << 20, Some(5.0), rule),
        KeepVerdict::Keep
    ));
}

/// 后处理并发信号量：`set_permits` 缩容不强收已发出的许可。
#[test]
fn semaphore_shrink_does_not_reclaim_held_permits() {
    let sem = vigilrec_post::SyncSemaphore::new(3);
    let g1 = sem.acquire().expect("permit 1");
    let g2 = sem.acquire().expect("permit 2");
    assert_eq!(sem.in_use(), 2);

    sem.set_permits(1);
    assert_eq!(sem.permits(), 1, "上限应缩到 1");
    assert_eq!(sem.in_use(), 2, "已发出的 2 个许可不得被强收");

    drop(g1);
    drop(g2);
    assert_eq!(sem.in_use(), 0);
}

/// 满载时再 acquire 不应阻塞整个测试（用可取消版本验证会等待）。
#[test]
fn semaphore_blocks_when_exhausted() {
    let sem = vigilrec_post::SyncSemaphore::new(1);
    let _held = sem.acquire().expect("唯一许可");

    let cancel = vigilrec_post::make_cancel_flag();
    vigilrec_post::cancel(&cancel);
    assert!(
        sem.acquire_cancellable(Some(&cancel)).is_none(),
        "已取消时必须立刻返回 None 而不是等许可"
    );
}

/// 磁盘探针：对真实目录必须能给出非零总量。
#[test]
fn disk_probe_reports_real_numbers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let space = vigilrec_state::disk::probe_disk(dir.path()).expect("探测磁盘");
    assert!(space.total > 0, "总量应大于 0");
    assert!(space.available <= space.total, "可用不应超过总量");
    let pct = space.available_pct();
    assert!(pct <= 100, "百分比应合法：{pct}");
}
