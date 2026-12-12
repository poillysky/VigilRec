//! 模块边界守卫（F-02，`docs/01` §2 三条硬规则的自动化兜底）。
//!
//! `layer_boundary` 钉的是 crate 之间的依赖方向；本文件钉**更难自动发现的两类越界**：
//!
//! 1. **阶段不得反向依赖 `Engine`**：`engine/run/` 里的阶段只能吃不可变
//!    [`RunCtx`]，不能把 `Engine` 塞进上下文或就地构造——一旦允许，阶段就又能
//!    直接读控制面可变字段，A-01 的拆分会慢慢退化回「一个大对象」。
//! 2. **httpd handler 不得直接构造 `Engine`**：接入层只拿 `Arc<Engine>`，
//!    装配只能发生在 `crates/app`（进程装配壳）。handler 自己造 Engine 会绕过
//!    单实例约束，产生第二份运行态/调度器。
//!
//! 判据故意用「源码文本 + 结构化片段」，不用 rustdoc/AST：守卫要在最便宜的
//! `cargo test` 里跑，且失败信息能直接指到文件与行。

// 守卫自身读取源码：读不到就 panic 正是期望行为（与其它守卫测试同一约定）。
#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/app 必须位于仓库根下两层")
        .to_path_buf()
}

fn rs_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for e in entries.filter_map(Result::ok) {
        let p = e.path();
        if p.is_dir() {
            out.extend(rs_files(&p));
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
    out.sort();
    out
}

/// 取 `struct <name> … { ... }` 的字段区文本（按花括号配平）。
fn struct_body<'a>(src: &'a str, name: &str) -> &'a str {
    let needle = format!("struct {name}");
    let start = src
        .find(&needle)
        .unwrap_or_else(|| panic!("找不到 {needle}"));
    let body = &src[start..];
    let open = body
        .find('{')
        .unwrap_or_else(|| panic!("{name} 没有字段区"));
    let body = &body[open + 1..];
    let mut depth = 1usize;
    for (i, ch) in body.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &body[..i];
                }
            }
            _ => {}
        }
    }
    panic!("{name} 的花括号未闭合");
}

/// 阶段之间只传 [`RunCtx`]：它不得携带 `Engine`。
#[test]
fn run_ctx_does_not_carry_engine() {
    let root = repo_root();
    let src = fs::read_to_string(root.join("crates/app/src/engine/run/mod.rs")).unwrap();
    let body = struct_body(&src, "RunCtx");
    assert!(
        !body.contains("Engine"),
        "RunCtx 不得持有 Engine（阶段只接受不可变上下文）：\n{body}"
    );
}

/// 阶段文件不得构造 `Engine`，也不得反向依赖接入层。
#[test]
fn stage_files_are_free_of_engine_and_upper_layers() {
    let root = repo_root();
    let dir = root.join("crates/app/src/engine/run");
    let files = rs_files(&dir);
    assert!(!files.is_empty(), "阶段目录为空，路径失效？");
    for path in files {
        let src = fs::read_to_string(&path).unwrap();
        let name = path.strip_prefix(&root).unwrap().display().to_string();
        for (needle, why) in [
            ("Engine::new", "阶段不得自行构造 Engine"),
            ("vigilrec_httpd::", "阶段不得依赖接入层"),
            ("crate::serve", "阶段不得依赖进程装配/服务循环"),
            ("crate::schedule", "阶段不得依赖调度器"),
        ] {
            assert!(!src.contains(needle), "{name}: {why}（命中 `{needle}`）");
        }
    }
}

/// 接入层只消费 `Arc<Engine>`，不得构造。
#[test]
fn httpd_handlers_do_not_construct_engine() {
    let root = repo_root();
    let files = rs_files(&root.join("crates/httpd/src"));
    assert!(!files.is_empty());
    for path in files {
        let src = fs::read_to_string(&path).unwrap();
        let name = path.strip_prefix(&root).unwrap().display().to_string();
        for needle in ["Engine::new(", "Engine {", "EngineHandles::new"] {
            assert!(
                !src.contains(needle),
                "{name}: httpd 不得构造 Engine（命中 `{needle}`），装配只允许在 crates/app"
            );
        }
    }
}
