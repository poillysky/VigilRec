//! 守卫：新增有界通道必须登记（B-03）。
//!
//! 有容量的跨任务队列（`mpsc` / `broadcast` / `watch`）一旦悄悄长出新的，
//! 容量与满时策略就会散落在各处、没人说得清哪条会阻塞 runtime。登记表在
//! `docs/01-架构分层与跨层契约.md` §7.1，本测试把「新增创建点必须进白名单」钉住。
//!
//! 扫描范围：`crates/*/src`、`bins/*/src`。`tests/` 与 `examples/` 不在此列。
//! 白名单按**文件**粒度：一个文件里有多条通道（如 Agora 会话）只登记一次，
//! 容量/策略以 §7.1 的表为准。`oneshot::channel` 没有容量语义，不在规则内。

#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};

/// 已登记「会创建有界通道」的生产文件（相对仓库根）。
///
/// 新增一条就同时更新 `docs/01` §7.1 的表；删掉通道的条目也会被下面的
/// 「登记过期」检查逼着一起删。
const REGISTERED: &[&str] = &[
    "crates/media/src/writer.rs",         // 分片写队列 WRITE_QUEUE_CAP
    "crates/post/src/runner.rs",          // ffmpeg 行事件（无界，仅 ()/行）
    "crates/agora/src/session/signal.rs", // 轨道事件 / RTP / 结束信号
    "crates/agora/src/session/run.rs",    // 信令响应（refresh / warm / token）
    "crates/app/src/relay.rs",            // 中继广播 + 停止信号
    "crates/app/src/lifecycle.rs",        // 关闭阶段结果（单发）
    "crates/bigo/src/native.rs",          // 启动帧 / 失败上报 / 取消信号
    "crates/bigo/src/guest_room.rs",      // 多嘉宾分轨帧分发（按 uid 入轨）
    "crates/net/src/ech/clients.rs",      // ECH 单飞解析广播占位
    "crates/config/src/watch.rs",         // 配置变更通知（无界，仅 ()）
];

/// 判为「有界通道创建」的调用形态（`oneshot` 刻意不在列）。
const CREATION_PATTERNS: &[&str] = &["mpsc::channel", "broadcast::channel", "watch::channel"];

#[test]
fn channels_are_registered_in_docs_01_section_7_1() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let mut files = Vec::new();
    for group in ["crates", "bins"] {
        let base = root.join(group);
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            collect_rs(&entry.path().join("src"), &mut files);
        }
    }
    assert!(
        files.len() > 100,
        "扫描到的源文件太少（{}），路径推导可能失效",
        files.len()
    );

    let mut unregistered = Vec::new();
    let mut seen_registered = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let Ok(src) = fs::read_to_string(&path) else {
            continue;
        };
        let hits: Vec<usize> = src
            .lines()
            .enumerate()
            .filter(|(_, line)| {
                let code = strip_line_comment(line);
                CREATION_PATTERNS.iter().any(|p| code.contains(p))
            })
            .map(|(no, _)| no + 1)
            .collect();
        if hits.is_empty() {
            continue;
        }
        if REGISTERED.contains(&rel.as_str()) {
            seen_registered.push(rel);
        } else {
            unregistered.push(format!("{rel}:{}（channel 创建点）", hits[0]));
        }
    }

    assert!(
        unregistered.is_empty(),
        "发现未登记的有界通道创建。请先在 docs/01 §7.1 登记（生产者/消费者/容量/满时策略），\
         再把文件加入 REGISTERED：\n{}",
        unregistered.join("\n")
    );

    // 反向检查：登记项必须真的还在创建通道，避免白名单烂成「永久豁免」。
    let stale: Vec<&str> = REGISTERED
        .iter()
        .copied()
        .filter(|rel| !seen_registered.iter().any(|s| s == rel))
        .collect();
    assert!(
        stale.is_empty(),
        "登记已过期（文件里已无通道创建或路径写错），请同步清理 docs/01 §7.1 与 REGISTERED：\n{}",
        stale.join("\n")
    );
}

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// 去掉行注释，避免文档里举例的 `mpsc::channel` 被当成真实创建点。
fn strip_line_comment(line: &str) -> &str {
    match line.find("//") {
        Some(pos) => &line[..pos],
        None => line,
    }
}
