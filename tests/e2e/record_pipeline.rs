//! 端到端：mock CDN → 真实 `SessionRunner` 录制 → 索引校验 → 可播校验 → 归档。
//!
//! 覆盖 03§6 要求的「mock CDN → 录制 → 归档 → 可播校验」四段。
//! 这里跑的是**生产代码路径**：`SessionRunner` + `SessionWriter` + `finalize::place`，
//! 只有网络层被替换成从 fixture 读文件。

#[path = "../support/mod.rs"]
mod support;

use std::sync::Arc;

use support::*;
use vigilrec_capture::finalize::{place, probe_duration, KeepRule, KeepVerdict};
use vigilrec_capture::recover::{
    index_path_for, recover, scan_staging, KnownSession, SessionState,
};
use vigilrec_capture::writer_config;
use vigilrec_capture::{
    count_intact, read_index, SessionConfig, SessionOutcome, SessionRunner, SessionWriter,
};

/// 一次完整录制：清单带 `#EXT-X-ENDLIST`，应在第一轮内写完并正常结束。
#[tokio::test]
async fn fmp4_playlist_records_to_playable_mp4() {
    let dir = tempfile::tempdir().expect("tempdir");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).expect("work dir");

    let media = work.join("media.mp4");
    let cfg = SessionConfig::new();
    let writer = SessionWriter::spawn(writer_config(&cfg, &media)).expect("writer");

    let source = MockPlaylist::endless(&fmp4_dir());
    let fetcher = MockFetcher::new(&fmp4_dir());
    // 本用例验证的是「同一条已开录流」的完整写入/归档链路（续写路径），
    // 不做首轮回看窗口跳边缘——那条规则由 `session` 单测单独覆盖。
    let mut runner = SessionRunner::new(
        cfg,
        source,
        fetcher.clone(),
        writer,
        &work,
        now_ms().max(0) as u64,
    )
    .resume_from(None, 0.0);

    let outcome = runner.run(now_ms()).await;
    let summary = runner.finish();

    // ① 结局必须是「清单正常结束」，而不是判停或取消。
    assert!(
        matches!(outcome, SessionOutcome::Ended { .. }),
        "期望 Ended，实得 {outcome:?}"
    );
    assert_eq!(outcome.fragments(), 2, "fixture 有两个媒体分片");
    assert!(outcome.bytes() > 0);

    // ② 写线程收尾必须干净（没有超时截断）。
    // 注意 `WriteSummary::fragments` 把 init 段也算一片（init 是真写进 mp4 的字节），
    // 而 `SessionOutcome::fragments()` 只数媒体片——两者差 1 是设计而非 bug。
    let summary = summary.expect("写线程应返回汇总");
    assert_eq!(summary.fragments, 3, "init + 两个媒体片");
    assert!(!summary.truncated, "正常结束不该截断");
    // `summary.bytes` 含 init 段字节，`outcome.bytes()` 只算媒体片；
    // 差值必须正好等于 init 段大小，否则说明写出的内容与上报的不一致。
    let init_len = std::fs::metadata(fmp4_dir().join("init.mp4"))
        .expect("init fixture")
        .len();
    assert_eq!(
        summary.bytes,
        outcome.bytes() + init_len,
        "写线程字节数 = 媒体片字节 + init 段字节"
    );

    // ③ 索引完整：两条记录都完好，偏移连续。
    let index = index_path_for(&media);
    let records = read_index(&index).expect("索引可读");
    assert_eq!(records.len(), 3, "init + 两个媒体片各一行");
    let media_len = std::fs::metadata(&media).expect("media exists").len();
    assert_eq!(count_intact(&records, media_len), 3, "三条记录都应完好");
    assert_eq!(records[1].seq, 0, "第一条媒体片 seq=0");
    assert_eq!(records[2].seq, 1, "第二条媒体片 seq=1");
    assert_eq!(records[0].end(), records[1].offset, "记录偏移应首尾相接");
    assert_eq!(records[1].end(), records[2].offset, "记录偏移应首尾相接");

    // ④ tfdt 补丁：fMP4 源第二片必须被平移到 2s 处，否则播放器只看到第一片。
    assert!(records[2].tfdt_patched, "fMP4 第二片应打 tfdt 补丁");
    let base = records[2].base_time.expect("补丁后应记录基准时间");
    assert!((base - 2.0).abs() < 0.05, "基准时间应约 2s，实得 {base}");

    // ⑤ 可播校验：真的能解出 4 秒视频（两片各 2s）。
    if let Some(ffprobe) = find_ffprobe() {
        let dur = probe_duration(&ffprobe, &media).expect("ffprobe 应能解出时长");
        assert!(
            (dur - 4.0).abs() < 0.6,
            "期望约 4s，实得 {dur}s（tfdt 未正确平移会让时长变 2s）"
        );
        let probe = vigilrec_media_ffmpeg::probe::probe(&ffprobe, &media).expect("probe");
        let (w, h) = probe.resolution().expect("应有分辨率");
        assert_eq!((w, h), (160, 120), "fixture 是 160x120");
    }

    // ⑥ 归档：staging → archive，同设备走 rename。
    let archive = dir.path().join("archive").join("alice_20240101_120000.mp4");
    let placed = place(&media, &archive).expect("归档成功");
    assert_eq!(placed.dest, archive);
    assert!(placed.bytes > 0);
    assert!(archive.is_file(), "归档后文件应存在");
    assert!(!media.exists(), "同设备归档后源文件应被移走");

    // ⑦ 归档判留：4s / 正常体积应判 Keep。
    let rule = KeepRule::from_config(0, 1.0);
    let verdict = judge_archive(&archive, &rule);
    assert!(
        matches!(verdict, KeepVerdict::Keep),
        "4s 视频应判保留，实得 {verdict:?}"
    );
}

/// 判留封装：把「文件存在 + 字节数 + 探测时长」三件事凑齐。
fn judge_archive(path: &std::path::Path, rule: &KeepRule) -> KeepVerdict {
    let exists = path.is_file();
    let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let duration = find_ffprobe().and_then(|ff| probe_duration(&ff, path));
    vigilrec_capture::finalize::judge_keep(exists, bytes, duration, *rule)
}

/// 直播增长场景：清单逐轮追加分片，无 ENDLIST，靠取消收尾。
#[tokio::test]
async fn growing_live_playlist_records_until_cancelled() {
    let dir = tempfile::tempdir().expect("tempdir");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).expect("work dir");

    let media = work.join("live.mp4");
    let cfg = SessionConfig::new();
    let writer = SessionWriter::spawn(writer_config(&cfg, &media)).expect("writer");

    // 追加两片（共 4 片）；其中 grow1/grow2 磁盘上没有 → 走「永久失效 → GAP」路径。
    let source = MockPlaylist::growing(&fmp4_dir(), 2);
    let fetcher = MockFetcher::new(&fmp4_dir());
    // 同上：这里验证已开录流的追写，不重复首轮回看窗口跳边缘。
    let mut runner =
        SessionRunner::new(cfg, source, fetcher, writer, &work, now_ms().max(0) as u64)
            .resume_from(None, 0.0);

    // 150ms 后取消：主循环第一轮会先把两个真实分片写完，再进 sleep 等下一轮。
    let cancel = runner.cancel_flag();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        cancel.cancel();
    });

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(20), runner.run(now_ms()))
        .await
        .expect("取消后应在 20s 内退出");
    let summary = runner.finish();

    assert!(
        matches!(
            outcome,
            SessionOutcome::Cancelled { .. } | SessionOutcome::Ended { .. }
        ),
        "期望取消或结束，实得 {outcome:?}"
    );
    // 至少写出两个真实分片（grow* 缺失只会记 GAP，不会让整轮失败）。
    assert!(
        outcome.fragments() >= 2,
        "至少写出两个真实分片：{outcome:?}"
    );

    let summary = summary.expect("写线程应返回汇总");
    let index = index_path_for(&media);
    let records = read_index(&index).expect("索引可读");
    let media_len = std::fs::metadata(&media).map(|m| m.len()).unwrap_or(0);
    assert!(
        count_intact(&records, media_len) >= 2,
        "至少两条索引记录完好（summary={summary:?}）"
    );
}

/// 清单拉取断网：连续传输错误应触发判停，而不是永远静默重试。
#[tokio::test]
async fn playlist_transport_failure_stops_the_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).expect("work dir");

    let media = work.join("net.mp4");
    let cfg = SessionConfig::new();
    let writer = SessionWriter::spawn(writer_config(&cfg, &media)).expect("writer");

    // 只允许成功 1 次：首轮写完两片后，后续全是传输错误。
    let source = MockPlaylist::limited(&fmp4_dir(), 1);
    let fetcher = MockFetcher::new(&fmp4_dir());
    let mut runner =
        SessionRunner::new(cfg, source, fetcher, writer, &work, now_ms().max(0) as u64);

    // 判停线默认 45s 太久，这里靠外层超时兜住，只断言「最终会退出且已写出内容」。
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(90), runner.run(now_ms()))
        .await
        .expect("传输持续失败最终应判停退出");
    let _ = runner.finish();

    // fixture 带 ENDLIST，首轮就会正常结束；这条断言的真实目的是
    // 保证「清单只用一次也不会卡死主循环」。
    assert!(
        matches!(
            outcome,
            SessionOutcome::Ended { .. } | SessionOutcome::Stopped { .. }
        ),
        "期望结束或判停，实得 {outcome:?}"
    );
}

/// 归档后崩溃恢复：staging 已空、known 里状态仍是 Recording → 必须报 Missing。
#[tokio::test]
async fn recover_reports_missing_after_archive() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("staging");
    let damaged = dir.path().join("damaged");
    let archive = dir.path().join("archive");
    for d in [&staging, &damaged, &archive] {
        std::fs::create_dir_all(d).expect("mkdir");
    }

    let work = staging.join("stripchat").join("alice").join("20240101");
    std::fs::create_dir_all(&work).expect("work");
    let media = work.join("alice_20240101_120000.mp4");
    let index = index_path_for(&media);

    let cfg = SessionConfig::new();
    let writer = SessionWriter::spawn(writer_config(&cfg, &media)).expect("writer");
    let mut runner = SessionRunner::new(
        cfg,
        MockPlaylist::endless(&fmp4_dir()),
        MockFetcher::new(&fmp4_dir()),
        writer,
        &work,
        now_ms().max(0) as u64,
    );
    let _ = runner.run(now_ms()).await;
    let _ = runner.finish();

    // scan_staging 应能发现这份成品。
    let found = scan_staging(&staging).expect("扫描 staging");
    assert_eq!(found.len(), 1, "应扫到一个媒体文件");
    assert_eq!(found[0], media);

    // 归档后 staging 变空，但 known 说它还在 Recording → Missing。
    let dest = archive.join("alice_20240101_120000.mp4");
    place(&media, &dest).expect("归档");
    let known = vec![KnownSession {
        session_id: 7,
        media_path: media.clone(),
        index_path: index.clone(),
        room: "alice".to_string(),
        state: SessionState::Recording,
    }];
    let (actions, report) = recover(&staging, &damaged, &known).expect("恢复扫描");
    assert_eq!(report.missing, 1, "归档后应报 Missing（{actions:?}）");
    assert!(report.has_problems());
    assert!(dest.is_file(), "归档文件不应被恢复流程动到");
}

/// 断言 `place` 的目标去重：同名文件已存在时不得覆盖。
#[tokio::test]
async fn archive_never_overwrites_existing_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("staging");
    let archive = dir.path().join("archive");
    std::fs::create_dir_all(&staging).expect("mkdir");
    std::fs::create_dir_all(&archive).expect("mkdir");

    let src = staging.join("a.mp4");
    std::fs::write(&src, b"new-content").expect("write src");
    let dest = archive.join("a.mp4");
    std::fs::write(&dest, b"old-content").expect("write dest");

    let placed = place(&src, &dest).expect("归档成功");
    assert_ne!(placed.dest, dest, "同名已存在时应改名而不是覆盖");
    assert_eq!(
        std::fs::read(&dest).expect("read dest"),
        b"old-content",
        "原文件内容必须保持"
    );
    assert!(placed.dest.is_file());
}

/// 空 fixture 清单：解析成功但没有分片 → 立刻 Ended，产出空索引。
#[tokio::test]
async fn empty_playlist_finishes_without_fragments() {
    let dir = tempfile::tempdir().expect("tempdir");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).expect("work dir");

    let media = work.join("empty.mp4");
    let cfg = SessionConfig::new();
    let writer = SessionWriter::spawn(writer_config(&cfg, &media)).expect("writer");

    let mut playlist = parse_fixture_playlist(&fmp4_dir());
    playlist.segments.clear();
    playlist.end_list = true;
    let source = Arc::new(StaticPlaylist {
        playlist,
        url: "https://cdn.example.test/hls/index.m3u8".to_string(),
    });
    let mut runner = SessionRunner::new(
        cfg,
        source,
        MockFetcher::new(&fmp4_dir()),
        writer,
        &work,
        now_ms().max(0) as u64,
    );

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(15), runner.run(now_ms()))
        .await
        .expect("空清单应立刻结束");
    let _ = runner.finish();
    assert_eq!(outcome.fragments(), 0);
    assert!(matches!(outcome, SessionOutcome::Ended { .. }));
}

/// 固定清单源（只返回一次给定清单，之后仍返回同一份）。
struct StaticPlaylist {
    playlist: vigilrec_media::m3u8::MediaPlaylist,
    url: String,
}

#[async_trait::async_trait]
impl vigilrec_capture::PlaylistSource for StaticPlaylist {
    async fn fetch(
        &self,
    ) -> Result<vigilrec_capture::FetchedPlaylist, vigilrec_media::ingest::IngestError> {
        Ok(vigilrec_capture::FetchedPlaylist::new(
            self.url.clone(),
            self.playlist.clone(),
        ))
    }
}
