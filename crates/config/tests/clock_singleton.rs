//! 守住「全项目唯一时钟入口」。
//!
//! 允许调 `SystemTime::now()` 的地方只有 `crates/config/src/clock.rs`。
//! 其余模块（含测试模块之外的所有生产代码）必须走 `vigilrec_config::clock`，
//! 否则回拨语义、单位（ms/u64/负偏差）会再次漂移。
//!
//! 扫描时剥掉行注释并跳过 `#[cfg(test)]` 模块——测试里造时间戳是合理的。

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

/// 返回该文件中生产代码里直接调用 `SystemTime::now()` 的行号。
fn inline_clock_lines(text: &str) -> Vec<usize> {
    let mut hits = Vec::new();
    let mut depth: i32 = 0;
    let mut in_test = false;
    let mut test_base_depth: i32 = 0;
    let mut pending_test = false;

    for (idx, line) in text.lines().enumerate() {
        // 剥掉行注释：文档/注释里提到 `SystemTime::now()` 不算违规。
        let code = line.split("//").next().unwrap_or("");
        if code.trim().starts_with("#[cfg(test)]") {
            pending_test = true;
        }
        if pending_test && code.contains('{') {
            in_test = true;
            test_base_depth = depth;
            pending_test = false;
        }

        if !in_test && code.contains("SystemTime::now") {
            hits.push(idx + 1);
        }

        depth += code.matches('{').count() as i32;
        depth -= code.matches('}').count() as i32;
        if in_test && depth <= test_base_depth {
            in_test = false;
        }
    }
    hits
}

#[test]
fn system_time_now_only_in_clock_module() {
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
        for line in inline_clock_lines(&text) {
            violations.push(format!("{}:{line}", rel.display()));
        }
    }

    assert!(
        violations.is_empty(),
        "生产代码不得直接调用 SystemTime::now()，请改用 vigilrec_config::clock：\n{}",
        violations.join("\n")
    );
}
