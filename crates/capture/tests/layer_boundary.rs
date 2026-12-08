//! 分层边界守卫：只检查**代码引用**，不扫字符串（测试数据里的平台名不算）。
//!
//! 目标（见 `docs/架构改造-分层解耦与故障隔离.md` §5）：
//! - L3 落盘/归档不得知道协议计划或平台适配器；
//! - L2 协议驱动不得直接调用 L3 的合并/归档实现；
//! - FLV/RTMP 驱动必须留在协议层，不得再回到编排层 `app`。

use std::path::Path;

fn read(dir: &str, file: &str) -> String {
    let path = format!("{dir}/{file}");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("读 {path} 失败: {e}"))
}

#[test]
fn storage_layer_does_not_reference_protocol_or_platform() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    // L3a 热落盘 + L3b 冷归档。
    let files = ["writer.rs", "run.rs", "merge.rs", "finalize.rs"];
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
        "crate::agora_session",
    ];
    for file in files {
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
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let files = [
        "hls.rs",
        "dash.rs",
        "flv_driver.rs",
        "rtmp_driver.rs",
        "agora_session.rs",
        "segment.rs",
    ];
    let forbidden = [
        "use crate::merge",
        "use crate::finalize",
        "crate::merge::",
        "crate::finalize::",
        "crate::layout",
    ];
    for file in files {
        let src = read(dir, file);
        for needle in forbidden {
            assert!(
                !src.contains(needle),
                "{file} 属于协议层，不得直接引用归档生命周期 {needle}"
            );
        }
    }
}

#[test]
fn flv_and_rtmp_drivers_live_in_capture_not_app() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    for driver in ["flv_driver.rs", "rtmp_driver.rs"] {
        assert!(
            Path::new(&format!("{root}/crates/capture/src/{driver}")).exists(),
            "{driver} 必须在协议层 crates/capture/src"
        );
        assert!(
            !Path::new(&format!("{root}/crates/app/src/{driver}")).exists(),
            "{driver} 不得回到编排层 crates/app/src"
        );
    }
}
