//! 守卫：生产代码禁止裸 `tokio::spawn`。
//!
//! B-01 的验收条件之一。裸 spawn 的任务不登记、不可枚举、退出时数不清，
//! 统一走 `vigilrec_task::TaskSet`（见 `docs/01-架构分层与跨层契约.md` §8）。
//!
//! 扫描范围：`crates/*/src`、`bins/*/src`。`tests/`、`examples/` 与
//! `#[cfg(test)]` 模块不在此列——测试里起个一次性任务不需要生命周期管理。
//!
//! 唯一允许出现 `tokio::spawn` 的生产文件是实现本身 `crates/task/src/lib.rs`。

#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};

/// 实现 `TaskSet` 本身的文件，必须能裸调 `tokio::spawn`。
const IMPL_FILE: &str = "crates/task/src/lib.rs";

#[test]
fn no_bare_spawn_in_production_code() {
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

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if rel == IMPL_FILE {
            continue;
        }
        let Ok(src) = fs::read_to_string(&path) else {
            continue;
        };
        // 拆出去的测试模块（`mod tests;` 指向独立 `.rs`）没有内联
        // `#[cfg(test)]` 可剥离，只能靠文件级 `#![cfg(test)]` 判定。
        if is_test_only_file(&src) {
            continue;
        }
        let prod = strip_cfg_test(&src);
        for (no, line) in prod.lines().enumerate() {
            if strip_strings_and_comments(line).contains("tokio::spawn") {
                violations.push(format!("{rel}:{}：{}", no + 1, line.trim()));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "生产代码出现裸 tokio::spawn，请改用 vigilrec_task::TaskSet::process_global().spawn(name, fut)：\n{}",
        violations.join("\n")
    );
}

/// 整份文件是否只作为测试编译（首部含 `#![cfg(test)]`）。
///
/// 与 `crates/config/tests/clock_singleton.rs` 同一判据：只看文件头部的
/// 注释/属性块，正文出现同名文本不会误判。
fn is_test_only_file(src: &str) -> bool {
    for line in src.lines() {
        let t = line.trim();
        if t == "#![cfg(test)]" {
            return true;
        }
        if t.is_empty() || t.starts_with("//") || t.starts_with("#!") {
            continue;
        }
        return false;
    }
    false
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

/// 去掉 `#[cfg(test)]` 修饰的 item，用空行占位以保持行号。
///
/// 依赖 rustfmt 的缩进：item 的闭合 `}` 与 `#[cfg(test)]` 同缩进。比大括号
/// 配平稳——测试里的字符串、宏都无需解析，也不会被 `'`（生命周期/字符字面量）
/// 干扰。
fn strip_cfg_test(src: &str) -> String {
    let lines: Vec<&str> = src.lines().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim() != "#[cfg(test)]" {
            out.push_str(line);
            out.push('\n');
            i += 1;
            continue;
        }

        let indent = line.len() - line.trim_start().len();
        out.push('\n');
        i += 1;
        // 同一 item 上的其它属性（`#[allow(...)]`）一并跳过。
        while i < lines.len() && lines[i].trim_start().starts_with("#[") {
            out.push('\n');
            i += 1;
        }
        let Some(item) = lines.get(i).copied() else {
            break;
        };
        let opened = item.contains('{');
        out.push('\n');
        i += 1;
        if opened {
            while i < lines.len() {
                let l = lines[i];
                out.push('\n');
                i += 1;
                let ind = l.len() - l.trim_start().len();
                if ind == indent && l.trim() == "}" {
                    break;
                }
            }
        }
    }
    out
}

/// 去掉行注释与字符串字面量内容，只留代码骨架（用于括号配平与关键字查找）。
fn strip_strings_and_comments(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_str: Option<char> = None;
    let mut escaped = false;
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = in_str {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                in_str = None;
                out.push(c);
            }
            i += 1;
            continue;
        }
        if c == '"' || c == '\'' {
            in_str = Some(c);
            out.push(c);
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            break;
        }
        out.push(c);
        i += 1;
    }
    out
}
