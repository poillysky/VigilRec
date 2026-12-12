//! `/api/diagnose`：聚合诊断（对齐 girlscam `httpd/src/metrics.rs::diagnose`）。
//!
//! 给人排查用的结构化汇总：磁盘水位 + 失败房间 + 录制中房间写盘进度 + 建议。
//! 一次请求把「为什么没在录 / 盘快满了 / 哪个房间卡住」的关键信息拍在一屏，
//! 省得运维在 `/api/system/disk`、`/api/rooms`、`/api/stats` 之间来回翻。
//!
//! 与参考实现的差异：参考按 `last_poll` 推断 `stale_poll`（启用但长时间未探测）。
//! VigilRec 的调度器把 `next_due` 状态收在 orchestrator 内部、未对外暴露
//! `last_poll` 时间戳，因此本条目不伪造该字段——只输出 VigilRec 确有权威
//! 数据的部分（磁盘/系统/录制中/失败）+ 对应 hints。「启用但异常」由 `failed`
//! 覆盖（`last_error` 存在即计入）。

use std::sync::Arc;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::app::{uptime_ms, AppState};
use vigilrec_config::obs::{global_process_sampler, global_sampler, now_wall_ms};
use vigilrec_contract::RoomPhase;

/// 装配 `/api/diagnose` 路由（挂在受鉴权路由组内）。
pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/diagnose", get(diagnose))
}

/// 磁盘水位聚合：任一域为低水位即视为 `low`，同时带上逐域明细。
fn disk_view(st: &AppState) -> (bool, Value) {
    let mut domains = Vec::new();
    let mut any_low = false;
    let guard = st.lifecycle.lock();
    for d in guard.domains() {
        let watermark = d.watermark();
        let disk_paths = d
            .staging_roots()
            .iter()
            .map(|p| ("staging", p.as_path()))
            .chain(std::iter::once(("archive", d.archive())));
        for (role, path) in disk_paths {
            if path.display().to_string().trim().is_empty() {
                continue;
            }
            match vigilrec_state::disk::probe_disk(path) {
                Ok(space) => {
                    let level = vigilrec_state::disk::judge(space, watermark);
                    let low = level.should_warn();
                    any_low |= low;
                    domains.push(json!({
                        "domain": d.domain(),
                        "role": role,
                        "free": space.available,
                        "used_pct": 100u8.saturating_sub(space.available_pct()),
                        "low": low,
                        "level": level.as_str(),
                    }));
                }
                Err(e) => {
                    domains.push(json!({
                        "domain": d.domain(),
                        "role": role,
                        "error": e.to_string(),
                    }));
                }
            }
        }
    }
    (any_low, Value::Array(domains))
}

/// 系统快照：CPU/内存 + 进程分账（与 `/api/system/load` 同源，不触发新采样）。
fn system_view() -> Value {
    let s = global_sampler().snapshot();
    json!({
        "cpu_pct": s.cpu,
        "mem_used": s.mem_used,
        "mem_total": s.mem_total,
        "process": match global_process_sampler().last() {
            Some(p) => json!({
                "main_cpu": p.main_cpu,
                "main_memory": p.main_memory,
                "module_cpu": p.module_cpu,
            }),
            None => Value::Null,
        },
    })
}

/// 根据诊断信号生成人读建议（对齐参考 `diagnose_hints`）。
fn diagnose_hints(disk_low: bool, has_failed: bool) -> Vec<&'static str> {
    let mut hints = Vec::new();
    if disk_low {
        hints.push("磁盘低于水位线，新会话不会启动、进行中会话会收尾，请清理归档盘。");
    }
    if has_failed {
        hints.push("存在 failed 房间（不可逆错误或最近报错），需人工检查凭据/解密/房间有效性。");
    }
    hints
}

/// `GET /api/diagnose`：聚合诊断。
async fn diagnose(State(st): State<Arc<AppState>>) -> Json<Value> {
    let now = i64::try_from(now_wall_ms()).unwrap_or(0);
    let (disk_low, disk) = disk_view(&st);
    let system = system_view();

    let snapshot = st.runtime.snapshot();
    let mut recording = Vec::new();
    let mut failed = Vec::new();
    for (id, rt) in &snapshot {
        let is_recording = rt.recorder.is_some() || rt.state == RoomPhase::Recording;
        if is_recording {
            recording.push(json!({
                "key": id,
                "name": rt.room_name,
                "host": rt.host_name,
                "recorder": rt.recorder,
            }));
        }
        if let Some(err) = &rt.last_error {
            failed.push(json!({
                "key": id,
                "name": rt.room_name,
                "code": err.code,
                "message": err.message,
                "at": err.at,
            }));
        }
    }

    Json(json!({
        "generated_ms": now,
        "uptime_secs": uptime_ms(st.started_ms) / 1000,
        "disk": { "low": disk_low, "domains": disk },
        "system": system,
        "rooms": {
            "total": snapshot.len(),
            "recording": recording,
            "failed": failed,
        },
        "hints": diagnose_hints(disk_low, !failed.is_empty()),
    }))
}
