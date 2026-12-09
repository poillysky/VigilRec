//! 通用录制层不得认识任何具体平台（`06-L1适配器扩展规范` §3 分层红线）。
//!
//! # 为什么要有这条测试
//!
//! 平台差异本应**全部**收敛进 `StreamPlan`：适配器产出 plan，`capture` 只消费
//! plan。一旦 `capture` 里出现 `"baoyu"` / `KeyMode::Baoyu` 这类字样，抽象就
//! 破了——每加一个加密方式不同的平台，都得回通用引擎加一条分支，加十个平台
//! 引擎里就有十张平台清单，这正是「平台加多了会乱」的成因。
//!
//! 这条测试和 `crates/sources/tests/forbidden_segments.rs` 是一对：
//! 那条管「平台层不许往下读录制参数」，这条管「录制层不许往上认平台名」。
//! 两条合起来才是双向解耦。
//!
//! 已知的合法例外写在 `ALLOWED` 里并注明理由；新增例外必须在 PR 里说明为什么
//! 它不是泄漏。
//!
//! **2026-12-08（06§5.1 B1）：`ALLOWED` 已清空。** 最后一条例外是
//! `schedule.rs` 的域谱系清单，已下沉到 `vigilrec_sources::lineage`——谱系
//! 描述的是平台固有属性，本就属于 L1。现在 `capture/src` 里出现平台名一律
//! 视为抽象破裂，不再有豁免。

use std::path::{Path, PathBuf};

/// 平台标识：出现即说明通用层在按平台名分支。
///
/// **不含 `mouflon` / `agora`**：前者是加密协议名（谁用谁的，但协议本身与平台
/// 无关，`MouflonKeys` 是通用密钥表），后者是通道实现本体（transport）。把协议
/// 名当平台名判会逼出一堆「因为叫 mouflon 所以放行」的例外，反而失去判据。
const PLATFORM_NAMES: &[&str] = &["baoyu", "stripchat", "douyin"];

/// 允许出现平台名/平台专用模块的 (文件, 理由)。
///
/// **必须保持为空。** 判据是「这行代码是不是在按平台名做决策」；如果确实需要
/// 平台知识，正确做法是把它放进 `sources`（适配器 / 能力矩阵 / 谱系），而不是
/// 在这里开例外。
const ALLOWED: &[(&str, &str)] = &[];

fn rust_sources(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().and_then(|s| s.to_str()) == Some("rs") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// 剥掉行注释与文档注释，避免「注释里解释为什么这么写」被误判。
fn strip_comment(line: &str) -> &str {
    match line.find("//") {
        Some(i) => &line[..i],
        None => line,
    }
}

/// 测试模块从 `#[cfg(test)]` 开始，到文件末尾（本项目测试都写在文件尾部）。
///
/// 测试夹具里出现 `"stripchat"` 只是造了个目录名，不代表生产代码按平台分支。
fn production_part(text: &str) -> &str {
    match text.find("#[cfg(test)]") {
        Some(i) => &text[..i],
        None => text,
    }
}

/// 录制侧源码根（L3a + L3b，两侧都不得认识平台）。
fn capture_roots() -> Vec<PathBuf> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    vec![
        base.join("../capture-core/src"),
        base.join("../capture-archive/src"),
    ]
}

#[test]
fn capture_layer_does_not_name_platforms() {
    let allowed: Vec<&str> = ALLOWED.iter().map(|(f, _)| *f).collect();
    let mut violations = Vec::new();

    for root in capture_roots() {
        let crate_name = root
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        for path in rust_sources(&root) {
            let rel = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if allowed.iter().any(|a| rel == *a) {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("源码可读");
            for (idx, raw) in production_part(&text).lines().enumerate() {
                let code = strip_comment(raw).to_ascii_lowercase();
                for name in PLATFORM_NAMES {
                    if code.contains(name) {
                        violations.push(format!(
                            "{crate_name}/{rel}:{} 出现了平台名 `{}`：{}",
                            idx + 1,
                            name,
                            raw.trim()
                        ));
                    }
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "通用录制层认识平台名了（06§3 分层红线）：\n{}\n\n\
         正确做法：把差异收进 StreamPlan（例如密钥还原用 `HlsPlan::key_decoder` \
         函数指针，由适配器提供），capture 只做「有就调、没有就跳过」。",
        violations.join("\n")
    );
}

#[test]
fn capture_layer_does_not_import_adapter_internals() {
    // `vigilrec_sources::adapters::*` 是平台实现细节。通用层直接引用它，等于
    // 绕过 StreamPlan 拿平台私有函数——比按名字分支更隐蔽，因为 grep 平台名
    // 抓不到。
    let mut violations = Vec::new();

    for root in capture_roots() {
        let crate_name = root
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        for path in rust_sources(&root) {
            let rel = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path).expect("源码可读");
            for (idx, raw) in production_part(&text).lines().enumerate() {
                if strip_comment(raw).contains("vigilrec_sources::adapters") {
                    violations.push(format!("{crate_name}/{rel}:{} {}", idx + 1, raw.trim()));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "通用录制层引用了平台适配器内部实现（应改走 StreamPlan 字段）：\n{}",
        violations.join("\n")
    );
}

#[test]
fn comment_stripping_works() {
    // 反向自检：剥注释逻辑失效会让上面两条测试永远通过。
    assert_eq!(strip_comment("let x = 1; // baoyu"), "let x = 1; ");
    assert_eq!(strip_comment("// baoyu"), "");
    assert_eq!(strip_comment("baoyu"), "baoyu");
    assert_eq!(production_part("a\n#[cfg(test)]\nb"), "a\n");
    assert_eq!(production_part("a\n"), "a\n");
}
