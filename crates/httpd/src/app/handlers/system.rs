//! 系统探针、指标与磁盘/负载处理器。

use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use vigilrec_config::obs::{global_process_sampler, global_sampler, now_wall_ms};
use vigilrec_config::status::DEFAULT_MAX_IDLE_SECS;

use super::super::state::AppState;

/// `/healthz`：只回「进程还活着」，不碰磁盘/网络/redb。
///
/// 刻意不看 `readyz` 的那些条件：依赖挂了应该由 `readyz` 表达并由调度器
/// 停止派活，而不是让编排层把进程重启一遍——重启救不了满盘。
pub(crate) async fn healthz(State(st): State<Arc<AppState>>) -> Response {
    let alive = st
        .liveness
        .is_alive(std::time::Duration::from_secs(DEFAULT_MAX_IDLE_SECS));
    if alive {
        (
            StatusCode::OK,
            Json(json!({
                "status": "ok",
                "uptime_ms": uptime_ms(st.started_ms),
                "idle_ms": st.liveness.idle().as_millis() as u64,
            })),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "stalled",
                "uptime_ms": uptime_ms(st.started_ms),
                "idle_ms": st.liveness.idle().as_millis() as u64,
            })),
        )
            .into_response()
    }
}

/// `/readyz`：跑全部就绪探针，任一失败回 503。
///
/// **回 503 而不是 500**：503 的语义是「暂时别派活」，前端/调度器据此暂停
/// 而不是弹「后端崩了」的重试框。
pub(crate) async fn readyz(State(st): State<Arc<AppState>>) -> Response {
    let report = st.readiness.check();
    let status = if report.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(json!(report))).into_response()
}

/// 渲染 Prometheus 文本（`/metrics`，`21-可观测性与Grafana` §2）。
///
/// 默认**关闭**：`observe.prometheus=false` 时返 404，与「路径不存在」同形
/// （`21§6`）。刻意不用 403——403 会让 Prometheus 把目标标成 `up{job}=0`
/// 并触发 `ProcessDown` 告警，而这里只是没开这个功能。
pub(crate) fn metrics_response(st: &AppState) -> Response {
    let cfg = st.config.store().load_full();
    if !cfg.observe.prometheus {
        return StatusCode::NOT_FOUND.into_response();
    }
    let sn = crate::observe_bridge::build_snapshot(st);
    let mut text = vigilrec_observe::prometheus::render(&sn);
    // 进程分账指标：与 `/api/stats` 读同一个 sampler 的 last()，同源。
    // `observe` crate 刻意不依赖 config，所以在这层把进程指标追加到渲染结果后。
    if let Some(p) = global_process_sampler().last() {
        text.push_str(&format!(
            "# HELP vigilrec_process_main_cpu 本进程 CPU 百分比（单核 100% 口径）\n\
             # TYPE vigilrec_process_main_cpu gauge\n\
             vigilrec_process_main_cpu {}\n\
             # HELP vigilrec_process_main_memory_bytes 本进程常驻内存字节\n\
             # TYPE vigilrec_process_main_memory_bytes gauge\n\
             vigilrec_process_main_memory_bytes {}\n\
             # HELP vigilrec_process_child_cpu 子进程 CPU 合计（模块 + ffmpeg + 其它）\n\
             # TYPE vigilrec_process_child_cpu gauge\n\
             vigilrec_process_child_cpu {}\n\
             # HELP vigilrec_process_ffmpeg_count ffmpeg 子进程数（>0 表示走了兜底路径）\n\
             # TYPE vigilrec_process_ffmpeg_count gauge\n\
             vigilrec_process_ffmpeg_count {}\n",
            p.main_cpu,
            p.main_memory,
            p.child_cpu(),
            p.ffmpeg_count,
        ));
    }
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
        .into_response()
}

/// `/api/system`：房间/磁盘/告警的总览（`20-执行与运维` §2.1）。
pub(crate) async fn system_overview(
    State(st): State<Arc<AppState>>,
) -> Json<vigilrec_observe::api::SystemView> {
    Json(crate::observe_bridge::system_view(&st))
}

/// `/api/stats`：按状态、协议、成品的细分统计（`20-执行与运维` §2.1）。
///
/// 额外挂 `process` 字段：进程级 CPU/内存分账（main / module / ffmpeg / other）。
/// 用 `Value` 而不是 `StatsView` 是为了不惊动 `observe` 的纯编码契约——那份
/// `StatsView` 由 `observe_bridge` 统一生成，这里的包装只加一个观测面字段。
pub(crate) async fn stats_overview(State(st): State<Arc<AppState>>) -> Json<Value> {
    let mut v = serde_json::to_value(crate::observe_bridge::stats_view(&st)).unwrap_or(Value::Null);
    if let Value::Object(ref mut map) = v {
        map.insert("process".into(), process_snapshot_json());
    }
    Json(v)
}

/// 运行时长（毫秒）。
pub(crate) fn uptime_ms(started_ms: i64) -> u64 {
    let now = i64::try_from(now_wall_ms()).unwrap_or(0);
    u64::try_from(now.saturating_sub(started_ms)).unwrap_or(0)
}

/// 进程采样快照（`/api/stats`、`/api/system/load` 与 `/metrics` 同源）。
///
/// 只读全局 sampler 写下的 `last()`，不触发新采样：HTTP 抓取不该推动采样节拍，
/// 否则并发请求会把 `sysinfo` 的 CPU 差值基准打乱，指标恒为 0 或乱跳。
fn process_snapshot_json() -> Value {
    match global_process_sampler().last() {
        Some(s) => json!({
            "main_cpu": s.main_cpu,
            "main_memory": s.main_memory,
            "module_cpu": s.module_cpu,
            "module_memory": s.module_memory,
            "ffmpeg_cpu": s.ffmpeg_cpu,
            "ffmpeg_memory": s.ffmpeg_memory,
            "other_cpu": s.other_cpu,
            "process_count": s.process_count,
            "ffmpeg_count": s.ffmpeg_count,
            "ffmpeg_active": s.ffmpeg_active(),
            "at_ms": s.at_ms,
        }),
        // 采样器尚未跑过第一轮（测试里直接 build_router 就会这样）。
        None => Value::Null,
    }
}

/// `GET /api/system/load`
///
/// `mem_total` / `mem_used` 直接用采样器给的字节数：采样器跑的是 `sysinfo`，
/// 各平台都能拿到真值。早先这里走 `total_memory_bytes()` 读 `/proc/meminfo`，
/// macOS 上恒返回 0，面板因此永远显示「内存 0%」。
pub(crate) async fn system_load() -> Json<Value> {
    let s = global_sampler().snapshot();
    Json(json!({
        "cpu": s.cpu,
        "mem_used": s.mem_used,
        "mem_total": s.mem_total,
        "at_ms": s.at_ms,
        "process": process_snapshot_json(),
    }))
}

/// `GET /api/system/disk`
///
/// 按域输出（12§9.1）：`domain` 字段区分是哪个 profile 的盘。同一路径被多个域
/// 共用时只出一次（`seen` 按路径去重），否则面板上会看到多行同样的数字。
pub(crate) async fn system_disk(State(st): State<Arc<AppState>>) -> Json<Value> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let guard = st.lifecycle.lock();
    for d in guard.domains() {
        let watermark = d.watermark();
        let disk_paths = d
            .staging_roots()
            .iter()
            .map(|p| ("staging", p.as_path()))
            .chain(std::iter::once(("archive", d.archive())));
        for (role, path) in disk_paths {
            let key = path.to_path_buf();
            if !seen.insert(key) {
                continue;
            }
            let raw = path.display().to_string();
            if raw.trim().is_empty() {
                continue;
            }
            match vigilrec_state::disk::probe_disk(path) {
                Ok(space) => {
                    let level = vigilrec_state::disk::judge(space, watermark);
                    out.push(json!({
                        "domain": d.domain(),
                        "path": raw,
                        "role": role,
                        "total": space.total,
                        "free": space.available,
                        "used_pct": 100u8.saturating_sub(space.available_pct()),
                        "low": level.should_warn(),
                        "level": level.as_str(),
                    }));
                }
                Err(e) => {
                    out.push(json!({
                        "domain": d.domain(),
                        "path": raw,
                        "role": role,
                        "error": e.to_string(),
                    }));
                }
            }
        }
    }
    Json(Value::Array(out))
}
