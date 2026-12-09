//! vigilrec-app — 装配与生命周期。
//!
//! 依赖方向（`docs/1-架构/03-目录结构.md`）：`app → httpd/capture/agora/sources
//! → post → media/media-ffmpeg/net/state → config`。本 crate 是唯一同时看见
//! 全部下游的地方，也是唯一允许「决定它们怎么拼」的地方。
//!
//! 模块分工：
//!
//! - [`wiring`]：配置 → 依赖树（`ConfigStore` / `Repo` / `PathGuard` / `AppState` / `Engine`）。
//! - [`engine`]：`RoomControl` / `PostControl` 的真实实现（probe → resolve → 取流 → 收尾 → 归档 → 后处理）。
//! - [`pipeline`]：`pipeline.stages` → `post::Pipeline` 的翻译。
//! - [`serve`]：监听、信号、优雅关闭三段。
//! - [`lifecycle`] / [`concurrency`]：关闭阶段编排与并发预算（W0 期落地，未变）。

pub mod concurrency;
pub mod disk_guard;
pub mod engine;
pub mod lifecycle;
pub mod notify_bridge;
pub mod orchestrator;
pub mod pipeline;
pub mod relay;
/// 探测节奏算法（活跃度 → 间隔）。从 `capture-core` 上移：它是编排策略，不是录制实现。
pub mod schedule;
pub mod serve;
pub mod tiering;
pub mod wiring;

use std::sync::Arc;

use vigilrec_config::Config;

pub use concurrency::{
    worker_count, worker_count_for, RoomFootprint, ShutdownPhase, GLOBAL_QUOTA, PLATFORM_QUOTA,
    ROOM_MAILBOX_CAP, SEGMENT_CONCURRENCY, WORKER_CAP, WRITE_BUF_BYTES, WRITE_CHANNEL_CAP,
};
pub use engine::{Engine, EngineParts};
pub use lifecycle::{PhaseOutcome, ShutdownCoordinator, ShutdownReason, ShutdownReport};
pub use notify_bridge::ArtifactNotifier;
pub use serve::{normalize_bind, serve as serve_http, ServeError, DRAIN_TIMEOUT, FLUSH_TIMEOUT};
pub use wiring::{build as build_wiring, build_with as build_wiring_in, WireError, Wired};

/// 进程入口：装配 → 起服务 → 优雅关闭。
///
/// 返回进程退出码。`0` 正常，`1` 装配或监听失败，`2` 关闭过程有阶段超时/失败
/// （此时录制文件可能不完整，用非零码让 systemd / 脚本能看出来）。
pub fn run(cfg: Config) -> u8 {
    init_observability(&cfg);
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_count())
        .enable_all()
        .thread_name("vigilrecd")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("tokio 运行时创建失败：{e}");
            return 1;
        }
    };
    rt.block_on(async move {
        let path = config_path_from_env();
        let wired = match build_wiring(path, cfg) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                eprintln!("装配失败：{e}");
                return 1;
            }
        };
        match serve_http(wired).await {
            Ok(report) if report.is_clean() => 0,
            Ok(report) => {
                eprintln!("关闭不干净：{}", report.summary());
                2
            }
            Err(e) => {
                eprintln!("服务异常：{e}");
                1
            }
        }
    })
}

/// 日志与旧日志清理。
///
/// 必须在任何 `tracing` 调用之前执行——全局 subscriber 只能装一次，晚装等于
/// 整段启动过程无日志，而启动失败恰恰是最需要日志的时候。
///
/// `init_logging` 返回 `false` 表示已经被装过（重复调用或测试并发），不是错误。
/// 清理放在装完之后：清理要打日志，先装再清才能看见清了几个文件。
fn init_observability(cfg: &Config) {
    let log = cfg.log.to_obs();
    if !vigilrec_config::obs::init_logging(&log) {
        // 已经有 subscriber（重复调用）。不打断启动。
        return;
    }
    if log.dir.is_empty() {
        return;
    }
    let dir = std::path::Path::new(&log.dir);
    if let Err(e) = std::fs::create_dir_all(dir) {
        eprintln!("日志目录创建失败（{}）：{e}", dir.display());
        return;
    }
    let (removed, bytes) = vigilrec_state::cleanup_old_logs(dir, log.keep_files);
    if removed > 0 {
        tracing::info!(
            removed,
            bytes,
            keep = log.keep_files,
            "清理旧日志：删除 {removed} 个文件，释放 {bytes} 字节"
        );
    }
    tracing::info!(
        dir = %dir.display(),
        keep = log.keep_files,
        "日志已初始化"
    );
}

/// 配置文件路径。
///
/// `main` 已经把配置内容读好传进来了，这里只需要知道**写回哪个文件**
/// （`PUT /api/config` 要落盘）。用环境变量传，避免为一个字符串再改一次
/// `run` 的签名——`main` 是唯一的调用方，它一定会设。
fn config_path_from_env() -> std::path::PathBuf {
    std::env::var_os("VIGILREC_CONFIG")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("config.yml"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn run_returns_nonzero_when_assembly_fails() {
        // 用配置校验失败制造确定性装配错误：`rpc.bind` 为空会被 `validate` 直接拒，
        // 在 `build_wiring` 里就返回 1，不会真的起监听、也不碰数据目录。
        //
        // 不能靠「把 staging 指到不可写目录」：`build_with` 的数据目录固定是
        // `DEFAULT_DATA_DIR`（`./data`），与 `output.staging` 无关，装配照样成功，
        // 然后 `run` 会真的起一个监听 18080 的服务并永久阻塞——测试进程挂死。
        //
        // 清空必须在 `normalize()` 之后：normalize 会把空串补回 `:18080`。
        let mut cfg = Config::default();
        cfg.normalize();
        cfg.log.dir.clear(); // 别在仓库里建 ./logs
        cfg.rpc.bind.clear();
        assert_eq!(run(cfg), 1, "装配失败必须返回非零码");
    }
}
