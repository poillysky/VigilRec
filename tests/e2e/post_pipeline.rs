//! 端到端：录制成品 → 后处理流水线（内建节点）→ meta 落盘 → 列表可见。
//!
//! 后处理层有两条路线（14§10.6）：外部二进制 DAG 与进程内 `Processor`。
//! 这里走 DAG + 内建节点（`gen_srt` / `extract_cover`），因为它们是
//! 默认流水线里真正会跑的两个，且不依赖任何外部模块二进制。

#[path = "../support/mod.rs"]
mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use support::*;
use vigilrec_post::dag::{NodeInputRef, Pipeline, PipelineNode, ROOT_NODE_ID};
use vigilrec_post::module::ModuleInfo;
use vigilrec_post::nodes::{NODE_EXTRACT_COVER, NODE_GEN_SRT};
use vigilrec_post::service::{PostService, RunOutcome, RunRequest, ServiceEnv};
use vigilrec_post::{list_recordings, ActiveSession, ListingSources};
use vigilrec_state::meta::{read_meta, MetaStatus};

/// 一条只含 `gen_srt` 的流水线。
fn srt_pipeline() -> Pipeline {
    let mut p = Pipeline::new();
    p.push(
        PipelineNode::new("srt", NODE_GEN_SRT).with_input(0, NodeInputRef::new(ROOT_NODE_ID, 0)),
    );
    p
}

/// 内建节点的 `ModuleInfo`（模拟模块发现结果，不需要真实二进制）。
fn builtin_lookup() -> impl Fn(&str) -> Option<ModuleInfo> {
    |id: &str| {
        vigilrec_post::nodes::node_infos()
            .into_iter()
            .find(|i| i.id == id)
    }
}

/// 造一个「已录好」的 mp4（从 fixture 拼出来，保证真能探测出时长）。
fn make_recording(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    // 直接用 fixture 里的分片拼一个可播 mp4：cat init+seg0+seg1 就是合法 fMP4。
    let mut buf = Vec::new();
    for f in ["init.mp4", "seg0.m4s", "seg1.m4s"] {
        buf.extend(std::fs::read(fmp4_dir().join(f)).expect("fixture"));
    }
    std::fs::write(&path, &buf).expect("write mp4");
    path
}

/// 后处理跑通：生成 .srt、meta 置 finish、列表能看到产物。
#[test]
fn builtin_postprocess_produces_srt_and_finishes_meta() {
    let dir = tempfile::tempdir().expect("tempdir");
    let meta_root = dir.path().join("meta");
    let modules = dir.path().join("modules");
    std::fs::create_dir_all(&meta_root).expect("meta");
    std::fs::create_dir_all(&modules).expect("modules");

    let video = make_recording(dir.path(), "alice_20240101_120000.mp4");

    let env = ServiceEnv::new(&meta_root, &modules).with_max_permits(2);
    let service = PostService::new(env);

    let req = RunRequest::new(&video)
        .with_room_name("测试房间")
        .with_duration(4.0);
    let outcome = service.run(&req, &|| srt_pipeline(), &builtin_lookup());

    assert!(
        matches!(outcome, RunOutcome::Completed { .. }),
        "后处理应完成，实得 {outcome:?}"
    );

    // ① .srt 落在视频旁边，且内容含房间标题。
    let srt = video.with_extension("srt");
    assert!(srt.is_file(), "应生成字幕侧车：{}", srt.display());
    let text = std::fs::read_to_string(&srt).expect("读字幕");
    assert!(text.contains("测试房间"), "字幕应含房间标题：{text}");

    // ② meta 状态为 finish，且记录了成功的执行条目。
    let meta = read_meta(&meta_root, &video).expect("meta 应存在");
    assert_eq!(meta.status, MetaStatus::Finish);
    assert!(!meta.pp_execution.is_empty(), "应记录执行条目");
    let srt_entry = meta
        .pp_execution
        .iter()
        .find(|e| e.module_id == NODE_GEN_SRT)
        .expect("应有 gen_srt 条目");
    assert!(srt_entry.is_success(), "gen_srt 应成功：{srt_entry:?}");
    assert!(
        srt_entry
            .outputs
            .iter()
            .flatten()
            .any(|p| p.ends_with(".srt")),
        "条目应记录 .srt 产物"
    );

    // ③ 列表可见，且 module_outputs 只含磁盘确实存在的产物。
    let entries = list_recordings(&ListingSources {
        meta_root: &meta_root,
        active: &[],
        queue: service.queue(),
        locked: &|_| false,
    });
    assert_eq!(entries.len(), 1);
    let e = &entries[0];
    assert_eq!(e.status, MetaStatus::Finish);
    assert!(!e.recording);
    assert!(!e.post_processing);
    assert!(
        e.module_outputs.contains_key(NODE_GEN_SRT),
        "列表应报出 gen_srt 产物：{:?}",
        e.module_outputs
    );
}

/// 增量续跑：第二次跑同样的流水线不重复执行任何节点。
#[test]
fn second_run_skips_unchanged_nodes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let meta_root = dir.path().join("meta");
    let modules = dir.path().join("modules");
    std::fs::create_dir_all(&meta_root).expect("meta");
    std::fs::create_dir_all(&modules).expect("modules");
    let video = make_recording(dir.path(), "bob_20240101_130000.mp4");

    let service = PostService::new(ServiceEnv::new(&meta_root, &modules).with_max_permits(1));
    let req = RunRequest::new(&video)
        .with_room_name("房间B")
        .with_duration(4.0);

    let first = service.run(&req, &|| srt_pipeline(), &builtin_lookup());
    assert!(matches!(first, RunOutcome::Completed { .. }), "{first:?}");

    let second = service.run(&req, &|| srt_pipeline(), &builtin_lookup());
    match second {
        RunOutcome::Completed { ran, skipped, .. } => {
            assert_eq!(ran, 0, "第二次不应重跑节点");
            assert_eq!(skipped, 1, "应跳过 1 个未变节点");
        }
        other => panic!("期望 Completed，实得 {other:?}"),
    }
}

/// 产物被删 → 节点重新变脏，下次必须重跑。
#[test]
fn deleted_output_makes_node_dirty_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let meta_root = dir.path().join("meta");
    let modules = dir.path().join("modules");
    std::fs::create_dir_all(&meta_root).expect("meta");
    std::fs::create_dir_all(&modules).expect("modules");
    let video = make_recording(dir.path(), "carol_20240101_140000.mp4");

    let service = PostService::new(ServiceEnv::new(&meta_root, &modules).with_max_permits(1));
    let req = RunRequest::new(&video)
        .with_room_name("房间C")
        .with_duration(4.0);

    assert!(matches!(
        service.run(&req, &|| srt_pipeline(), &builtin_lookup()),
        RunOutcome::Completed { .. }
    ));

    std::fs::remove_file(video.with_extension("srt")).expect("删字幕");

    match service.run(&req, &|| srt_pipeline(), &builtin_lookup()) {
        RunOutcome::Completed { ran, .. } => assert_eq!(ran, 1, "产物没了应重跑"),
        other => panic!("期望 Completed，实得 {other:?}"),
    }
}

/// 载体被删 → 后处理收尾时清理 meta，不留下指向不存在文件的记录。
#[test]
fn vanished_source_removes_meta() {
    let dir = tempfile::tempdir().expect("tempdir");
    let meta_root = dir.path().join("meta");
    let modules = dir.path().join("modules");
    std::fs::create_dir_all(&meta_root).expect("meta");
    std::fs::create_dir_all(&modules).expect("modules");
    let video = make_recording(dir.path(), "dave_20240101_150000.mp4");

    let service = PostService::new(ServiceEnv::new(&meta_root, &modules).with_max_permits(1));
    let req = RunRequest::new(&video)
        .with_room_name("房间D")
        .with_duration(4.0);
    assert!(matches!(
        service.run(&req, &|| srt_pipeline(), &builtin_lookup()),
        RunOutcome::Completed { .. }
    ));

    std::fs::remove_file(&video).expect("删视频");
    let outcome = service.run(&req, &|| srt_pipeline(), &builtin_lookup());
    assert!(
        matches!(outcome, RunOutcome::Removed { .. }),
        "载体消失应报 Removed，实得 {outcome:?}"
    );
    assert!(
        read_meta(&meta_root, &video).is_none(),
        "meta 应被清理，避免列表显示幽灵记录"
    );
}

/// 两个节点链式执行：`gen_srt` → `extract_cover`，两者都成功。
#[test]
fn chained_builtin_nodes_both_succeed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let meta_root = dir.path().join("meta");
    let modules = dir.path().join("modules");
    std::fs::create_dir_all(&meta_root).expect("meta");
    std::fs::create_dir_all(&modules).expect("modules");
    let video = make_recording(dir.path(), "erin_20240101_160000.mp4");

    let mut p = Pipeline::new();
    p.push(
        PipelineNode::new("srt", NODE_GEN_SRT).with_input(0, NodeInputRef::new(ROOT_NODE_ID, 0)),
    );
    p.push(
        PipelineNode::new("cover", NODE_EXTRACT_COVER)
            .with_input(0, NodeInputRef::new("srt", 0))
            .with_param("at_sec", serde_json::json!(0.5)),
    );

    let service = PostService::new(ServiceEnv::new(&meta_root, &modules).with_max_permits(1));
    let req = RunRequest::new(&video)
        .with_room_name("房间E")
        .with_duration(4.0);

    let ffmpeg = std::env::var("PP_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_string());
    if which(&ffmpeg).is_none() {
        // 没有 ffmpeg 时 extract_cover 必然失败，只断言 gen_srt 那一半。
        let outcome = service.run(&req, &|| srt_pipeline(), &builtin_lookup());
        assert!(matches!(outcome, RunOutcome::Completed { .. }));
        return;
    }

    let outcome = service.run(&req, &|| p.clone(), &builtin_lookup());
    assert!(
        matches!(outcome, RunOutcome::Completed { .. }),
        "两个内建节点都应成功，实得 {outcome:?}"
    );
    let meta = read_meta(&meta_root, &video).expect("meta");
    assert_eq!(meta.pp_execution.len(), 2, "应有两条执行记录");
    for e in &meta.pp_execution {
        assert!(e.is_success(), "{} 应成功：{e:?}", e.module_id);
    }
}

/// 缺模块时必须在执行前就失败，不能跑一半才报。
#[test]
fn missing_module_fails_before_any_node_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let meta_root = dir.path().join("meta");
    let modules = dir.path().join("modules");
    std::fs::create_dir_all(&meta_root).expect("meta");
    std::fs::create_dir_all(&modules).expect("modules");
    let video = make_recording(dir.path(), "frank_20240101_170000.mp4");

    let mut p = Pipeline::new();
    p.push(
        PipelineNode::new("ghost", "not-installed-module")
            .with_input(0, NodeInputRef::new(ROOT_NODE_ID, 0)),
    );

    let service = PostService::new(ServiceEnv::new(&meta_root, &modules).with_max_permits(1));
    let req = RunRequest::new(&video).with_duration(4.0);
    let outcome = service.run(&req, &|| p.clone(), &builtin_lookup());

    match outcome {
        RunOutcome::Failed { ran, .. } => assert_eq!(ran, 0, "预检失败不该跑任何节点"),
        other => panic!("期望 Failed，实得 {other:?}"),
    }
}

/// 活跃会话（正在录）即便没有 meta 也要出现在列表里。
#[test]
fn active_session_without_meta_is_listed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let meta_root = dir.path().join("meta");
    std::fs::create_dir_all(&meta_root).expect("meta");
    let queue = vigilrec_post::PostQueue::new();
    let queue = Arc::new(queue);

    let path = dir.path().join("live_20240101_180000.mp4");
    let active = vec![ActiveSession {
        path: path.clone(),
        username: "live".to_string(),
        room_name: "直播中".to_string(),
        started_at: 1_700_000_000_000,
    }];

    let entries = list_recordings(&ListingSources {
        meta_root: &meta_root,
        active: &active,
        queue: &queue,
        locked: &|p| p == path,
    });
    assert_eq!(entries.len(), 1);
    assert!(entries[0].recording, "文件被锁应判录制中");
    assert_eq!(entries[0].status, MetaStatus::Recording);
}

/// 找可执行文件（简易 which）。
fn which(name: &str) -> Option<std::path::PathBuf> {
    if name.contains('/') {
        let p = std::path::PathBuf::from(name);
        return p.is_file().then_some(p);
    }
    let path = std::env::var("PATH").ok()?;
    for dir in path.split(':') {
        let p = std::path::Path::new(dir).join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// 保留 `BTreeMap` 引用，避免未使用导入告警（模块级 helper 用到它）。
#[allow(dead_code)]
fn _params() -> BTreeMap<String, serde_json::Value> {
    BTreeMap::new()
}
