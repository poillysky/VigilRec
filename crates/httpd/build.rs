//! 构建脚本：保证 `web/dist` 存在（16§12、L7-12）。
//!
//! `rust-embed` 在编译期要求 `#[folder]` 目录必须存在，否则直接编译失败。
//! 而 `web/dist` 是前端构建产物、不入库，于是「先 `cargo build` 后 `npm run build`」
//! 的新克隆会卡在一条与 Rust 毫无关系的错误上。
//!
//! 这里在缺失时补一个占位 `index.html` 并打 `cargo:warning`，让编译能过；
//! 真正的发版流程仍然是先构建前端（见 `docs/1-架构/03-目录结构.md` §4）。

use std::path::{Path, PathBuf};

/// 占位页：明确告诉打开浏览器的人「前端没构建」，而不是白屏。
const PLACEHOLDER: &str = r#"<!doctype html><meta charset="utf-8">
<title>前端未构建</title>
<body style="font-family:system-ui;padding:40px;line-height:1.7;background:#14161a;color:#e6e9ef">
<h2>前端产物缺失</h2>
<p>这是一个占位页，说明 <code>web/dist</code> 在编译时不存在。</p>
<p>构建前端：</p>
<pre style="background:#22262e;padding:12px;border-radius:8px">cd web &amp;&amp; npm run build</pre>
<p>然后重新编译本 crate。</p>
</body>
"#;

fn main() {
    // 只在 dist 目录本身变化时重跑：内嵌的是它的全部内容，
    // 但逐个文件 watch 会在 `npm run build` 期间触发上百次重编译。
    println!("cargo:rerun-if-changed=build.rs");

    let manifest =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into()));
    // `crates/httpd` → 仓库根 → `web/dist`
    let dist = manifest.join("../../web/dist");

    if dist.join("index.html").is_file() {
        println!("cargo:rerun-if-changed={}", dist.display());
        return;
    }

    if let Err(e) = std::fs::create_dir_all(&dist) {
        println!("cargo:warning=无法创建 {}: {e}", dist.display());
        return;
    }
    match write_placeholder(&dist) {
        Ok(()) => println!(
            "cargo:warning=web/dist 缺失，已写入占位页。发布前请先 `cd web && npm run build`。"
        ),
        Err(e) => println!("cargo:warning=写入占位页失败: {e}"),
    }
    println!("cargo:rerun-if-changed={}", dist.display());
}

fn write_placeholder(dist: &Path) -> std::io::Result<()> {
    std::fs::write(dist.join("index.html"), PLACEHOLDER)
}
