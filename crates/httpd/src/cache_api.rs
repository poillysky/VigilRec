//! 运行时缓存 API（`docs/4-运维/20-执行与运维.md` §2.1）。
//!
//! 两个端点：
//!
//! - `GET  /api/cache`：统计 `data/state/` 下可再生的运行时缓存占用。
//! - `POST /api/cache/clear`：清空这些缓存，回 `freed_bytes` / `removed`。
//!
//! # 「缓存」在这里指什么
//!
//! 只统计**可再生**的三类东西，绝不碰录制产物与状态库：
//!
//! 1. `data/state/ml/ml-cdn-samples.jsonl` —— CDN 选路样本；
//! 2. `data/state/ml/ml-schedule-samples.jsonl` —— 开播规律样本；
//! 3. `data/state/ml/ml-cdn-model.json` / `ml-schedule-model.json` —— 两个 GBDT 模型；
//! 4. `data/state/cdn_selector.json` —— CDN 选路的跨进程评分账。
//!
//! 删掉它们的代价只是「冷启动重学一遍」，不影响任何已录制的文件。反过来，
//! `data/state/VigilRec.redb`（会话/成品索引）与 `media/`（录像）**绝不能**进这个列表——
//! 一个「清理缓存」按钮删掉录像索引是不可接受的，所以这里用**白名单**枚举
//! 具体文件名，而不是「扫目录删所有」。
//!
//! # 为什么清完要 `reset_models`
//!
//! 只删文件不清内存模型的话，进程里还留着旧模型继续预测，而磁盘上已经没有
//! 对应样本了；下次训练会拿空样本去训，日志里会看到「样本不足跳过训练」但
//! 预测照旧，行为自相矛盾。所以清缓存必须同时清内存里的两个 `ModelSlot`。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;

use crate::app::AppState;

/// `data/state/` 下属于「可再生缓存」的文件（相对 `data/state/`）。
///
/// **白名单而非黑名单**：新增一个 `data/state/` 下的持久文件时，默认不会被清缓存
/// 误删；要把它算进缓存必须显式加到这里。
const CACHE_FILES: &[&str] = &[
    "ml/ml-cdn-samples.jsonl",
    "ml/ml-schedule-samples.jsonl",
    "ml/ml-cdn-model.json",
    "ml/ml-schedule-model.json",
    "cdn_selector.json",
];

/// 组装路由。
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/cache", get(cache_status))
        .route("/api/cache/clear", post(cache_clear))
}

/// 单个缓存文件的状态。
#[derive(Debug, Clone, Serialize)]
pub struct CacheFile {
    /// 相对 `data/` 的路径。
    pub path: String,
    /// 字节数（不存在为 0）。
    pub bytes: u64,
    /// 是否存在。
    pub exists: bool,
}

/// `GET /api/cache` 响应。
#[derive(Debug, Clone, Serialize)]
pub struct CacheStatus {
    /// 总字节数。
    pub bytes: u64,
    /// 存在的文件数。
    pub files: usize,
    /// 明细。
    pub items: Vec<CacheFile>,
    /// 样本条数（CDN）。
    pub cdn_samples: usize,
    /// 样本条数（开播）。
    pub schedule_samples: usize,
    /// CDN 模型是否就绪。
    pub cdn_model: bool,
    /// 开播模型是否就绪。
    pub schedule_model: bool,
    /// 数据目录绝对路径（给前端显示，不含敏感信息）。
    pub dir: String,
}

/// `POST /api/cache/clear` 响应。
#[derive(Debug, Clone, Serialize)]
pub struct CacheClear {
    /// 释放的字节数。
    pub freed_bytes: u64,
    /// 删除的文件数。
    pub removed: usize,
    /// 清空后的样本条数（应恒为 0）。
    pub cdn_samples: usize,
    /// 清空后的样本条数（应恒为 0）。
    pub schedule_samples: usize,
}

fn abs_state_dir(st: &AppState) -> PathBuf {
    std::fs::canonicalize(&st.state_dir).unwrap_or_else(|_| st.state_dir.clone())
}

fn stat_one(dir: &Path, rel: &str) -> CacheFile {
    let p = dir.join(rel);
    match std::fs::metadata(&p) {
        Ok(m) if m.is_file() => CacheFile {
            path: rel.to_string(),
            bytes: m.len(),
            exists: true,
        },
        _ => CacheFile {
            path: rel.to_string(),
            bytes: 0,
            exists: false,
        },
    }
}

/// `GET /api/cache`
async fn cache_status(State(st): State<Arc<AppState>>) -> Json<CacheStatus> {
    let dir = abs_state_dir(&st);
    let items: Vec<CacheFile> = CACHE_FILES.iter().map(|rel| stat_one(&dir, rel)).collect();
    let bytes = items.iter().map(|i| i.bytes).sum();
    let files = items.iter().filter(|i| i.exists).count();
    let (cdn_samples, schedule_samples, cdn_model, schedule_model) = match &st.predictor {
        Some(p) => (
            p.store().cdn_count(),
            p.store().schedule_count(),
            p.cdn_ready(),
            p.schedule_ready(),
        ),
        None => (0, 0, false, false),
    };
    Json(CacheStatus {
        bytes,
        files,
        items,
        cdn_samples,
        schedule_samples,
        cdn_model,
        schedule_model,
        dir: dir.display().to_string(),
    })
}

/// `POST /api/cache/clear`
async fn cache_clear(State(st): State<Arc<AppState>>) -> Json<CacheClear> {
    let dir = abs_state_dir(&st);
    let mut freed = 0u64;
    let mut removed = 0usize;
    for rel in CACHE_FILES {
        let p = dir.join(rel);
        if let Ok(m) = std::fs::metadata(&p) {
            if m.is_file() {
                freed += m.len();
                if std::fs::remove_file(&p).is_ok() {
                    removed += 1;
                }
            }
        }
    }
    // 内存侧同步清：只删文件不清模型会让「样本 0 条但预测照旧」。
    if let Some(p) = &st.predictor {
        p.store().clear(false);
        p.reset_models();
    }
    // CDN 选路账的内存副本也归零，否则退出时 `CdnStateGuard` 会把刚删的
    // `cdn_selector.json` 又写回去。
    if let Some(c) = &st.cdn {
        c.reset();
    }
    let (cdn_samples, schedule_samples) = match &st.predictor {
        Some(p) => (p.store().cdn_count(), p.store().schedule_count()),
        None => (0, 0),
    };
    tracing::info!(freed_bytes = freed, removed, "运行时缓存已清空");
    Json(CacheClear {
        freed_bytes: freed,
        removed,
        cdn_samples,
        schedule_samples,
    })
}
