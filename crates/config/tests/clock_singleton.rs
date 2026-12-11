//! 守住「全项目唯一时钟入口」。
//!
//! 允许调 `SystemTime::now()` / `std::time::Instant::now()` 的地方只有
//! `crates/config/src/clock.rs`。其余模块（含测试模块之外的所有生产代码）
//! 必须走 `vigilrec_config::clock`，否则回拨语义、单位（ms/u64/负偏差）会再次漂移。
//!
//! # 为什么豁免 `tokio::time::Instant::now()`
//!
//! 它不是同一个时钟问题域：tokio timer 的 `Instant` 受 `tokio::time::pause/advance`
//! 控制，是异步定时器单测能确定性推进的前提；强行收敛到 `config::clock` 会让
//! 最底层配置 crate 反向依赖 tokio，且丢掉 test-util 能力。因此守卫只钉
//! 「std 时钟」——`std::time::Instant::now()` 与裸 `Instant::now()` 都算违规。
//!
//! 扫描时剥掉注释与字符串字面量，并跳过 `#[cfg(test)]` 模块——测试里造时间戳是合理的。
//! 整份文件以 `#![cfg(test)]` 开头（如 `httpd/src/app/tests.rs`，拆出去的测试模块）
//! 也跳过：文件级 cfg 与被内联的 `#[cfg(test)] mod` 是同一种语义。

use std::path::{Path, PathBuf};

fn crates_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("crates")
}

fn collect_rust(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("目录项可读").path();
        if path.is_dir() {
            if path.file_name().and_then(|s| s.to_str()) == Some("tests") {
                continue;
            }
            collect_rust(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// 跨行扫描状态：块注释与原始字符串都可能跨行。
#[derive(Default)]
struct ScanState {
    block: bool,
    /// `Some(n)` 表示正处于 `r###"..."###` 原始字符串中，`n` 是 `#` 个数。
    raw: Option<usize>,
}

/// 把一行剥成「只有代码」的形态：去掉行注释、块注释、字符串/字符字面量与原始字符串。
///
/// 必须做字面量剥离：`"http://..."` 里的 `//` 不是注释，`r#"{...}"#` 里的花括号
/// 也不是代码，漏处理会让后续括号计数与模式匹配失真。
fn strip_noise(line: &str, st: &mut ScanState) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut in_str: Option<u8> = None;
    let mut escaped = false;
    while i < bytes.len() {
        let c = bytes[i];
        if st.block {
            if c == b'*' && bytes.get(i + 1) == Some(&b'/') {
                st.block = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(hashes) = st.raw {
            if c == b'"' && (1..=hashes).all(|k| bytes.get(i + k) == Some(&b'#')) {
                st.raw = None;
                i += 1 + hashes;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(q) = in_str {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == q {
                in_str = None;
                out.push(' ')
            }
            i += 1;
            continue;
        }
        // 原始字符串开始：`r"` / `r#"` / `br#"`（前一个字符是标识符时不算前缀）。
        if c == b'r' {
            let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let prev_b = i > 0 && bytes[i - 1] == b'b';
            if prev_ok || prev_b {
                let mut j = i + 1;
                let mut hashes = 0usize;
                while bytes.get(j) == Some(&b'#') {
                    hashes += 1;
                    j += 1;
                }
                if bytes.get(j) == Some(&b'"') {
                    st.raw = Some(hashes);
                    i = j + 1;
                    continue;
                }
            }
        }
        match c {
            b'/' if bytes.get(i + 1) == Some(&b'/') => break,
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                st.block = true;
                i += 2;
                continue;
            }
            b'"' => {
                in_str = Some(c);
                i += 1;
                continue;
            }
            b'\'' => {
                // 区分生命周期（'a / 'static）与字符字面量（'x' / '\n'）：
                // 生命周期不是字面量，若当成字面量会吞掉后续代码导致括号计数错乱。
                let next = bytes.get(i + 1).copied();
                let next2 = bytes.get(i + 2).copied();
                let is_char = matches!((next, next2), (Some(b'\\'), _) | (Some(_), Some(b'\'')));
                if is_char {
                    in_str = Some(b'\'');
                } else {
                    out.push('\'');
                }
                i += 1;
                continue;
            }
            _ => {}
        }
        out.push(c as char);
        i += 1;
    }
    out
}

/// 返回该文件生产代码里直接调用 std 时钟的行号。
fn clock_violations(text: &str) -> Vec<usize> {
    let mut hits = Vec::new();
    let mut depth: i32 = 0;
    let mut in_test = false;
    let mut test_base_depth: i32 = 0;
    let mut pending_test = false;
    let mut state = ScanState::default();

    for (idx, raw) in text.lines().enumerate() {
        let code = strip_noise(raw, &mut state);
        if code.trim_start().starts_with("#[cfg(test)]") {
            pending_test = true;
        }
        if pending_test && code.contains('{') {
            in_test = true;
            test_base_depth = depth;
            pending_test = false;
        }

        if !in_test {
            // `tokio::time::Instant::now()` 豁免：它是 timer 时钟，受 test-util 控制。
            let mut rest = code.as_str();
            let mut std_hit = false;
            while let Some(pos) = rest.find("Instant::now") {
                let before = &rest[..pos];
                let tokio_prefixed = before.ends_with("tokio::time::");
                if !tokio_prefixed {
                    std_hit = true;
                    break;
                }
                rest = &rest[pos + "Instant::now".len()..];
            }
            if std_hit || code.contains("SystemTime::now") {
                hits.push(idx + 1);
            }
        }

        depth += code.matches('{').count() as i32;
        depth -= code.matches('}').count() as i32;
        if in_test && depth <= test_base_depth {
            in_test = false;
        }
    }
    hits
}

/// 整份文件是否只作为测试编译（首部含 `#![cfg(test)]`）。
///
/// 拆出去的测试模块（`mod tests;` 指向独立 `.rs`）没有内联 `#[cfg(test)] mod {`
/// 可供扫描器识别，只能靠文件级 cfg 属性判定。只检查文件头部的注释/属性块，
/// 正文里出现同名文本不会误判。
fn is_test_only_file(text: &str) -> bool {
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with("#!") {
            if t == "#![cfg(test)]" {
                return true;
            }
            continue;
        }
        return false;
    }
    false
}

#[test]
fn std_clock_only_in_clock_module() {
    let root = crates_root();
    let mut files = Vec::new();
    collect_rust(&root, &mut files);
    assert!(!files.is_empty(), "没找到 crates 源码：{}", root.display());

    let mut violations = Vec::new();
    for path in files {
        let rel = path.strip_prefix(&root).unwrap_or(&path);
        if rel.to_string_lossy().ends_with("config/src/clock.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("源码可读");
        if is_test_only_file(&text) {
            continue;
        }
        for line in clock_violations(&text) {
            violations.push(format!("{}:{line}", rel.display()));
        }
    }

    assert!(
        violations.is_empty(),
        "生产代码不得直接调用 std 时钟，请改用 vigilrec_config::clock（tokio timer 时钟除外）：\n{}",
        violations.join("\n")
    );
}

#[test]
fn scanner_ignores_comments_and_strings() {
    let text = r#"
// 注释里的 Instant::now() / SystemTime::now() 不算
let url = "http://example.com/Instant::now";
/* 块注释
   Instant::now() */
let t = vigilrec_config::clock::mono();
"#;
    assert!(clock_violations(text).is_empty());
}

#[test]
fn scanner_flags_std_but_allows_tokio() {
    let text = r#"
let a = std::time::Instant::now();
let b = Instant::now();
let c = tokio::time::Instant::now();
let d = SystemTime::now();
"#;
    assert_eq!(clock_violations(text), vec![2, 3, 5]);
}

#[test]
fn file_level_cfg_test_is_recognised() {
    assert!(is_test_only_file(
        "//! 测试模块\n#![cfg(test)]\n#![allow(clippy::unwrap_used)]\nuse super::*;\n"
    ));
    // 生产文件里出现同名文本（且在正文之后）不算。
    assert!(!is_test_only_file(
        "use std::time::SystemTime;\nconst S: &str = \"#![cfg(test)]\";\n"
    ));
}
