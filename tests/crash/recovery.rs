//! 故障注入：进程被杀 / 断电导致 staging 里留下半截文件，重启后的恢复路径。
//!
//! 覆盖 03§6 的 `crash/` 三类：①尾部截断 ②孤儿文件 ③空文件残骸。
//! 这些都是「正常流程永远造不出来、只有 kill -9 才会出现」的状态，
//! 所以必须手工构造文件字节而不是靠跑一遍录制。

#[path = "../support/mod.rs"]
mod support;

use std::path::Path;

use support::*;
use vigilrec_capture::recover::{
    index_path_for, inspect_file, recover, scan_staging, KnownSession, RecoveryAction,
    SessionState, STAGING_DEPTH,
};
use vigilrec_capture::writer_config;
use vigilrec_capture::{read_index, SessionConfig, SessionWriter};
use vigilrec_media::boxed::trim_incomplete_tail;

/// 造一个「写到一半被杀」的 mp4：把完整文件的最后一个 box 砍掉一半。
///
/// 真实崩溃现场就是这样：`File::write` 写了一半，进程没了，
/// 文件末尾留着一个声明长度大于实际长度的 box。
fn write_truncated_mp4(path: &Path) {
    let mut buf = Vec::new();
    for f in ["init.mp4", "seg0.m4s"] {
        buf.extend(std::fs::read(fmp4_dir().join(f)).expect("fixture"));
    }
    // 砍掉最后 40% 的字节，保证末尾 box 不完整。
    let cut = buf.len() * 6 / 10;
    std::fs::write(path, &buf[..cut]).expect("write truncated");
}

/// 为媒体文件写一份索引（模拟写线程已 flush 过几行）。
fn write_index(path: &Path, entries: &[(u64, u64, u64)]) {
    let mut text = String::new();
    for (seq, offset, len) in entries {
        text.push_str(&format!(
            "{{\"seq\":{seq},\"offset\":{offset},\"len\":{len},\"base_time\":null,\"tfdt_patched\":false}}\n"
        ));
    }
    std::fs::write(path, text).expect("write index");
}

/// 尾部截断：`trim_incomplete_tail` 必须把不完整 box 切掉，且切完还能解析。
#[test]
fn truncated_tail_is_trimmed_to_last_complete_box() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("trunc.mp4");
    write_truncated_mp4(&media);

    let mut buf = std::fs::read(&media).expect("read");
    let before = buf.len();
    let check = trim_incomplete_tail(&mut buf);
    assert!(check.needs_trim(), "半截 box 应被识别：{check:?}");
    assert!(buf.len() < before, "应切掉尾部残片");
    assert!(!buf.is_empty(), "不该切空");

    // 切完的缓冲区必须是「完整 box 序列」——再扫一遍不应再需要裁剪。
    let again = trim_incomplete_tail(&mut buf.clone());
    assert!(!again.needs_trim(), "裁过一次后应已完整：{again:?}");
}

/// 尾部截断 + 索引 → `recover` 报 Updated 并标 interrupted。
#[test]
fn recover_marks_truncated_session_interrupted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("staging");
    let damaged = dir.path().join("damaged");
    let work = staging.join("twitch").join("alice").join("20240101");
    std::fs::create_dir_all(&work).expect("mkdir");
    std::fs::create_dir_all(&damaged).expect("mkdir");

    let media = work.join("alice_20240101_120000.mp4");
    write_truncated_mp4(&media);
    let index = index_path_for(&media);
    let full_len = std::fs::read(fmp4_dir().join("seg0.m4s"))
        .expect("fixture")
        .len() as u64;
    // 两条记录都指向 0 偏移，只有第一条可能完好（这里只关心「有记录且被数过」）。
    write_index(&index, &[(0, 0, full_len), (1, full_len, full_len)]);

    let known = vec![KnownSession {
        session_id: 11,
        media_path: media.clone(),
        index_path: index.clone(),
        room: "alice".to_string(),
        state: SessionState::Recording,
    }];

    let (actions, report) = recover(&staging, &damaged, &known).expect("恢复扫描");
    assert_eq!(report.scanned, 1, "应扫到一份文件");
    assert!(report.truncated >= 1, "应识别尾部截断（report={report:?}）");
    assert!(report.trimmed_bytes > 0, "应记录裁掉的字节数");
    assert_eq!(report.interrupted, 1, "Recording 状态应被标中断");
    assert!(actions.iter().any(|a| matches!(
        a,
        RecoveryAction::Updated {
            session_id: 11,
            mark_interrupted: true,
            ..
        }
    )));
    // 文件必须被就地裁到合法长度。
    let after = std::fs::metadata(&media).expect("stat").len();
    let buf = std::fs::read(&media).expect("read");
    assert_eq!(after, buf.len() as u64);
    assert!(!trim_incomplete_tail(&mut buf.clone()).needs_trim());
}

/// 孤儿文件：staging 里有文件但 known 里没有对应会话。
#[test]
fn orphan_file_is_reported_and_moved_to_damaged() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("staging");
    let damaged = dir.path().join("damaged");
    let work = staging.join("stripchat").join("bob").join("20240102");
    std::fs::create_dir_all(&work).expect("mkdir");
    std::fs::create_dir_all(&damaged).expect("mkdir");

    let orphan = work.join("bob_20240102_090000.mp4");
    let mut buf = Vec::new();
    for f in ["init.mp4", "seg0.m4s", "seg1.m4s"] {
        buf.extend(std::fs::read(fmp4_dir().join(f)).expect("fixture"));
    }
    std::fs::write(&orphan, &buf).expect("write orphan");

    let (actions, report) = recover(&staging, &damaged, &[]).expect("恢复扫描");
    assert_eq!(report.orphans, 1, "应报 1 个孤儿（report={report:?}）");
    assert!(report.has_problems());
    let moved = match &actions[0] {
        RecoveryAction::Orphaned { to, .. } => to.clone(),
        other => panic!("期望 Orphaned，实得 {other:?}"),
    };
    assert!(!orphan.exists(), "孤儿应被移出 staging");
    // damaged 下文件名是 `{room}-{原名}`，保留房间信息便于人工辨认。
    assert!(
        moved.starts_with(&damaged),
        "孤儿应移入 damaged：{}",
        moved.display()
    );
    assert!(
        moved
            .file_name()
            .map(|n| n.to_string_lossy().contains("bob_20240102_090000.mp4"))
            .unwrap_or(false),
        "damaged 文件名应保留原名：{}",
        moved.display()
    );
    assert!(moved.is_file(), "孤儿应移入 damaged 保留证据");
}

/// 空文件残骸：0 字节的 mp4（进程在 create 之后、write 之前就被杀）。
#[test]
fn empty_file_is_moved_to_damaged_and_counted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("staging");
    let damaged = dir.path().join("damaged");
    let work = staging.join("chaturbate").join("carol").join("20240103");
    std::fs::create_dir_all(&work).expect("mkdir");
    std::fs::create_dir_all(&damaged).expect("mkdir");

    let empty = work.join("carol_20240103_100000.mp4");
    std::fs::write(&empty, b"").expect("write empty");
    let index = index_path_for(&empty);
    std::fs::write(&index, b"").expect("write empty index");

    let known = vec![KnownSession {
        session_id: 12,
        media_path: empty.clone(),
        index_path: index.clone(),
        room: "carol".to_string(),
        state: SessionState::Recording,
    }];

    let (actions, report) = recover(&staging, &damaged, &known).expect("恢复扫描");
    assert_eq!(report.empty, 1, "应报 1 个空文件（report={report:?}）");
    assert!(actions
        .iter()
        .any(|a| matches!(a, RecoveryAction::Empty { .. })));
    assert!(!empty.exists(), "空文件应被移出 staging");
}

/// 索引缺失但媒体完整：可恢复，`index_missing` 为真。
#[test]
fn complete_media_without_index_is_still_recoverable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("staging");
    let damaged = dir.path().join("damaged");
    let work = staging.join("twitch").join("dave").join("20240104");
    std::fs::create_dir_all(&work).expect("mkdir");
    std::fs::create_dir_all(&damaged).expect("mkdir");

    let media = work.join("dave_20240104_110000.mp4");
    let mut buf = Vec::new();
    for f in ["init.mp4", "seg0.m4s", "seg1.m4s"] {
        buf.extend(std::fs::read(fmp4_dir().join(f)).expect("fixture"));
    }
    std::fs::write(&media, &buf).expect("write media");
    // 故意不写索引。

    let staged = inspect_file(&media).expect("检查");
    assert!(staged.index_missing, "应报索引缺失");
    assert_eq!(staged.fragments, 0, "没索引时碎片数只能是 0");
    assert!(!staged.truncated, "完整文件不该判截断");

    let (_, report) = recover(&staging, &damaged, &[]).expect("恢复扫描");
    assert_eq!(report.orphans, 1, "无 known 时应算孤儿");
}

/// `scan_staging` 只扫三层、跳过隐藏目录、只收 mp4/flv。
#[test]
fn scan_staging_respects_depth_and_filters() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("staging");

    // 合法：platform/room/date/file.mp4
    let ok = staging.join("p").join("r").join("d");
    std::fs::create_dir_all(&ok).expect("mkdir");
    std::fs::write(ok.join("a.mp4"), b"x").expect("write");
    std::fs::write(ok.join("b.flv"), b"x").expect("write");
    std::fs::write(ok.join("c.srt"), b"x").expect("write");

    // 太深：platform/room/date/sub/file.mp4（第 4 层）
    let deep = ok.join("sub");
    std::fs::create_dir_all(&deep).expect("mkdir");
    std::fs::write(deep.join("d.mp4"), b"x").expect("write");

    // 隐藏目录：整个跳过
    let hidden = staging.join(".trash");
    std::fs::create_dir_all(&hidden).expect("mkdir");
    std::fs::write(hidden.join("e.mp4"), b"x").expect("write");

    let found = scan_staging(&staging).expect("扫描");
    let names: Vec<String> = found
        .iter()
        .map(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        })
        .collect();
    assert!(names.contains(&"a.mp4".to_string()));
    assert!(names.contains(&"b.flv".to_string()));
    assert!(!names.contains(&"c.srt".to_string()), ".srt 不是媒体");
    assert!(
        !names.contains(&"d.mp4".to_string()),
        "超过 {STAGING_DEPTH} 层不收"
    );
    assert!(!names.contains(&"e.mp4".to_string()), "隐藏目录不收");
}

/// 索引半行：崩溃时最后一行写了一半，读索引必须跳过它而不是整份失败。
#[test]
fn half_written_index_line_is_ignored() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("half.mp4");
    let cfg = SessionConfig::new();
    let writer = SessionWriter::spawn(writer_config(&cfg, &media)).expect("writer");
    drop(writer);

    let index = index_path_for(&media);
    std::fs::write(
        &index,
        "{\"seq\":0,\"offset\":0,\"len\":100,\"base_time\":null,\"tfdt_patched\":false}\n\
         {\"seq\":1,\"offset\":100,\"len\":2",
    )
    .expect("write partial");

    let records = read_index(&index).expect("半行不该让整份失败");
    assert_eq!(records.len(), 1, "只有第一行完整");
    assert_eq!(records[0].seq, 0);
}

/// `recover` 对不存在的 known 会话报 Missing。
#[test]
fn missing_known_session_is_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("staging");
    let damaged = dir.path().join("damaged");
    std::fs::create_dir_all(&staging).expect("mkdir");
    std::fs::create_dir_all(&damaged).expect("mkdir");

    let gone = staging.join("p").join("r").join("d").join("gone.mp4");
    let known = vec![KnownSession {
        session_id: 13,
        media_path: gone.clone(),
        index_path: index_path_for(&gone),
        room: "r".to_string(),
        state: SessionState::Recording,
    }];

    let (actions, report) = recover(&staging, &damaged, &known).expect("扫描");
    assert_eq!(report.missing, 1, "应报 Missing（report={report:?}）");
    assert!(matches!(
        actions[0],
        RecoveryAction::Missing { session_id: 13, .. }
    ));
}

/// 已 Finalized 的会话缺席不算问题（正常归档后文件本就不在 staging）。
#[test]
fn finalized_session_absence_is_not_a_problem() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("staging");
    let damaged = dir.path().join("damaged");
    std::fs::create_dir_all(&staging).expect("mkdir");
    std::fs::create_dir_all(&damaged).expect("mkdir");

    let gone = staging.join("p").join("r").join("d").join("done.mp4");
    let known = vec![KnownSession {
        session_id: 14,
        media_path: gone,
        index_path: dir.path().join("done.idx"),
        room: "r".to_string(),
        state: SessionState::Finalized,
    }];

    let (_, report) = recover(&staging, &damaged, &known).expect("扫描");
    assert_eq!(report.missing, 0, "Finalized 缺席是正常的");
    assert!(!report.has_problems());
}

/// 完整录制（非崩溃）走一遍恢复：不应产生任何破坏性动作。
#[test]
fn healthy_recording_survives_recovery_untouched() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("staging");
    let damaged = dir.path().join("damaged");
    let work = staging.join("twitch").join("erin").join("20240105");
    std::fs::create_dir_all(&work).expect("mkdir");
    std::fs::create_dir_all(&damaged).expect("mkdir");

    let media = work.join("erin_20240105_120000.mp4");
    let mut buf = Vec::new();
    for f in ["init.mp4", "seg0.m4s", "seg1.m4s"] {
        buf.extend(std::fs::read(fmp4_dir().join(f)).expect("fixture"));
    }
    std::fs::write(&media, &buf).expect("write");
    let index = index_path_for(&media);
    write_index(&index, &[(0, 0, buf.len() as u64)]);

    let known = vec![KnownSession {
        session_id: 15,
        media_path: media.clone(),
        index_path: index.clone(),
        room: "erin".to_string(),
        state: SessionState::Finalized,
    }];

    let before = std::fs::metadata(&media).expect("stat").len();
    let (_, report) = recover(&staging, &damaged, &known).expect("扫描");
    assert_eq!(report.truncated, 0, "完整文件不该被裁");
    assert_eq!(report.orphans, 0);
    assert_eq!(report.missing, 0);
    assert_eq!(report.empty, 0);
    let after = std::fs::metadata(&media).expect("stat").len();
    assert_eq!(before, after, "完整文件字节数不该变");
    assert!(media.is_file());
}
