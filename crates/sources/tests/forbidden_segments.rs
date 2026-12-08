//! 平台适配器不得读取录制参数段（`04-L0基础层` §12.4 硬规则 1）。
//!
//! 为什么用「扫源码」而不是「运行时断言」：越界读取本身在运行时不报错——
//! 适配器读 `cfg.record.poll_interval_ms` 完全合法地编译、合法地跑，只是
//! 平台层从此长出节拍逻辑，`StreamPlan` 抽象被绕过。等到能观察到问题时，
//! 已经是「每个平台各有一套轮询参数」的既成事实，改回去要动所有适配器。
//! 所以这条规则只能在写代码时就挡住。
//!
//! 覆盖范围是 `crates/sources/src/adapters/` 下所有 `.rs`。注释里提到段名
//! 不算违规（`// record.* 由 capture 负责` 这种说明是应该写的），所以匹配
//! 前先剥掉行注释。

use std::path::{Path, PathBuf};

/// 禁止适配器读取的段前缀（与 `vigilrec_config::layering::PLATFORM_FORBIDDEN_SEGMENTS`
/// 一一对应；这里复制一份而不是引用，因为配置 crate 的常量是给前端/迁移脚本
/// 用的字符串 glob，这里的匹配形态是 Rust 字段访问路径，两者不是同一件事）。
const FORBIDDEN: &[&str] = &["cfg.record.", "cfg.recorder.flv.", "cfg.agora."];

fn adapter_sources() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/adapters");
    let mut out = Vec::new();
    let entries = std::fs::read_dir(&dir).expect("adapters 目录应存在");
    for e in entries {
        let p = e.expect("目录项可读").path();
        if p.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(p);
        }
    }
    out.sort();
    assert!(
        !out.is_empty(),
        "没找到适配器源码，路径不对？{}",
        dir.display()
    );
    out
}

/// 剥掉行注释，避免「注释里说明为什么不能读」被误判成违规。
fn strip_line_comment(line: &str) -> &str {
    match line.find("//") {
        Some(i) => &line[..i],
        None => line,
    }
}

#[test]
fn adapters_do_not_read_recording_segments() {
    let mut violations = Vec::new();
    for path in adapter_sources() {
        let text = std::fs::read_to_string(&path).expect("适配器源码可读");
        for (idx, raw) in text.lines().enumerate() {
            let code = strip_line_comment(raw);
            for bad in FORBIDDEN {
                if code.contains(bad) {
                    violations.push(format!(
                        "{}:{} 读取了 {}（应改走 StreamPlan 或 profile）",
                        path.display(),
                        idx + 1,
                        bad.trim_end_matches('.')
                    ));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "平台适配器越界读取录制参数（§12.4 硬规则 1）：\n{}",
        violations.join("\n")
    );
}

/// 反向自检：确认剥注释的逻辑真的能剥，否则上面那条测试可能是「永远通过」。
#[test]
fn comment_stripping_works() {
    assert_eq!(
        strip_line_comment("let x = 1; // cfg.record.x"),
        "let x = 1; "
    );
    assert_eq!(strip_line_comment("// cfg.record.x"), "");
    assert_eq!(strip_line_comment("cfg.record.x"), "cfg.record.x");
}
