//! 分层边界守卫：只检查**代码引用**，不扫字符串（测试数据里的平台名不算）。
//!
//! 目标（见 `docs/架构改造-分层解耦与故障隔离.md` §5、`docs/01` §9.1）：
//! - L3 落盘/归档不得知道协议计划或平台适配器；
//! - L2 协议驱动不得直接调用 L3 的合并/归档实现；
//! - L3a（`capture-core`）编译期不得依赖 L3b（`capture-archive`）；
//! - FLV/RTMP 驱动必须留在协议层，不得再回到编排层 `app`。

use std::path::Path;

fn read(dir: &str, file: &str) -> String {
    let path = format!("{dir}/{file}");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("读 {path} 失败: {e}"))
}

const CORE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../capture-core/src");
const ARCHIVE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../capture-archive/src");

#[test]
fn storage_layer_does_not_reference_protocol_or_platform() {
    // L3a 热落盘 + L3b 冷归档（`writer.rs` 已下沉到 `vigilrec_media::writer`）。
    let files = [
        (CORE, "run.rs"),
        (ARCHIVE, "merge.rs"),
        (ARCHIVE, "finalize.rs"),
    ];
    let forbidden = [
        "StreamPlan",
        "HlsPlan",
        "DashPlan",
        "FlvPlan",
        "RtmpPlan",
        "WebRtcPlan",
        "vigilrec_sources",
        "crate::hls",
        "crate::dash",
        "crate::flv_driver",
        "crate::rtmp_driver",
    ];
    for (dir, file) in files {
        let src = read(dir, file);
        for needle in forbidden {
            assert!(
                !src.contains(needle),
                "{file} 属于落盘/归档层，不得引用 {needle}"
            );
        }
    }
}

#[test]
fn protocol_layer_does_not_reference_archive_lifecycle() {
    let files = [
        "hls.rs",
        "dash.rs",
        "flv_driver.rs",
        "rtmp_driver.rs",
        "segment.rs",
    ];
    let forbidden = [
        "use crate::merge",
        "use crate::finalize",
        "crate::merge::",
        "crate::finalize::",
        "crate::layout",
        "vigilrec_capture_archive",
    ];
    for file in files {
        let src = read(CORE, file);
        for needle in forbidden {
            assert!(
                !src.contains(needle),
                "{file} 属于协议层，不得直接引用归档生命周期 {needle}"
            );
        }
    }
}

#[test]
fn l3a_core_does_not_depend_on_l3b_archive() {
    // 编译期已由依赖图强制；这里再钉住 Cargo.toml，防止有人「临时」加回来。
    let manifest = read(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../capture-core"),
        "Cargo.toml",
    );
    assert!(
        !manifest.contains("vigilrec-capture-archive"),
        "L3a 不得依赖 L3b（capture-core → capture-archive）"
    );
}

#[test]
fn l3a_core_does_not_depend_on_l1_sources_in_production() {
    // A4：共享形状在 `contract`；`sources` 只允许出现在 dev-dependencies（测试
    // 注入真实解密/候选函数）。
    let manifest = read(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../capture-core"),
        "Cargo.toml",
    );
    let deps = manifest
        .split("[dependencies]")
        .nth(1)
        .expect("capture-core Cargo.toml 缺少 [dependencies]")
        .split("\n[")
        .next()
        .expect("解析 [dependencies] 段失败");
    assert!(
        !deps.contains("vigilrec-sources"),
        "L3a 生产依赖不得包含 vigilrec-sources（共享形状应进 contract）"
    );
}

#[test]
fn flv_and_rtmp_drivers_live_in_protocol_core() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    for driver in ["flv_driver.rs", "rtmp_driver.rs"] {
        assert!(
            Path::new(&format!("{root}/crates/capture-core/src/{driver}")).exists(),
            "{driver} 必须在协议层 crates/capture-core/src"
        );
        assert!(
            !Path::new(&format!("{root}/crates/app/src/{driver}")).exists(),
            "{driver} 不得回到编排层 crates/app/src"
        );
    }
}
