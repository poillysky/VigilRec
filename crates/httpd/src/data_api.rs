//! 数据面 API：会话 / 成品 / 任务 / 文件系统（契约 §3）。
//!
//! 分三块理由：这三类端点都直接打状态库或磁盘，鉴权后的处理逻辑与房间配置
//! 完全不同（房间是读改写配置，这里是只读查询 + 少量命令），混在一个文件里
//! 会让「哪些端点会改配置」变得看不出来。

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::app::AppState;
use crate::error::{ApiError, ApiResult};

/// 组装路由。
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/sessions/{id}", get(get_session))
        .route("/api/sessions/{id}/segments", get(session_segments))
        .route("/api/artifacts", get(list_artifacts))
        .route(
            "/api/artifacts/{id}",
            get(get_artifact).delete(delete_artifact),
        )
        .route("/api/artifacts/{id}/download", get(download_artifact))
        .route("/api/artifacts/{id}/post", post(run_artifact_post))
        .route("/api/artifacts/{id}/probe", get(probe_artifact))
        .route("/api/artifacts/delete", post(delete_artifacts))
        .route("/api/artifacts/clear", post(clear_artifacts))
        .route("/api/tasks", get(list_tasks))
        .route("/api/tasks/{id}", get(get_task))
        .route("/api/tasks/{id}/cancel", post(cancel_task))
        .route("/api/fs/list", get(fs_list))
        .route("/api/fs/stat", get(fs_stat))
        .route("/api/fs/mkdir", post(fs_mkdir))
        .route("/api/fs/rename", post(fs_rename))
        .route("/api/fs/drives", get(fs_drives))
        .route("/api/fs/probe", get(fs_probe))
        .route("/api/events/history", get(event_history))
}

// -------------------------------------------------------------- sessions

/// `GET /api/sessions/{id}`
async fn get_session(
    State(st): State<Arc<AppState>>,
    Path(id): Path<u64>,
) -> ApiResult<Json<Value>> {
    let repo = st.repo()?;
    let s = repo
        .get_session(id)?
        .ok_or_else(|| ApiError::not_found(format!("会话不存在：{id}")))?;
    Ok(Json(json!({ "session": s })))
}

/// `GET /api/sessions/{id}/segments`
async fn session_segments(
    State(st): State<Arc<AppState>>,
    Path(id): Path<u64>,
) -> ApiResult<Json<Value>> {
    let repo = st.repo()?;
    let segs = repo.segments_of(id)?;
    Ok(Json(json!({ "segments": segs, "count": segs.len() })))
}

// -------------------------------------------------------------- artifacts

/// `GET /api/artifacts` 查询参数。
#[derive(Debug, Deserialize)]
struct ArtifactQuery {
    /// 只取某个房间。
    room: Option<String>,
    /// 返回条数上限（默认 200，上限 2000）。
    limit: Option<usize>,
}

/// `GET /api/artifacts`
async fn list_artifacts(
    State(st): State<Arc<AppState>>,
    Query(q): Query<ArtifactQuery>,
) -> ApiResult<Json<Value>> {
    let repo = st.repo()?;
    let mut list = match q.room.as_deref() {
        Some(room) => repo.artifacts_of_room(room)?,
        None => repo.list_artifacts()?,
    };
    // 最新在前：用户打开列表关心的是刚录完的那几个。
    list.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let limit = q.limit.unwrap_or(200).min(2000);
    list.truncate(limit);
    Ok(Json(json!({ "artifacts": list })))
}

/// `GET /api/artifacts/{id}`
async fn get_artifact(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let repo = st.repo()?;
    let a = repo
        .get_artifact(&id)?
        .ok_or_else(|| ApiError::not_found(format!("成品不存在：{id}")))?;
    let exists = std::path::Path::new(&a.path).is_file();
    Ok(Json(json!({ "artifact": a, "exists": exists })))
}

/// `GET /api/artifacts/{id}/probe`
///
/// 对指定成品跑 `ffprobe` 返回规格（对齐参考 `girlscam/crates/httpd/src/records.rs:264
/// probe_record`）：按 id 直查 artifact → 文件存在性校验 → probe。返回结构与本文件
/// `fs_probe` 一致（`path/format/duration/bitrate/video/audio`），供列表页对成片
/// 一键出规格，免去前端先拼 root/rel 再调 `/api/fs/probe`。成品不存在→404；
/// 文件不在磁盘→404；探测失败/非媒体→`video:null`（同 fs_probe 语义，不报错）。
async fn probe_artifact(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    use vigilrec_media_ffmpeg::probe_with_timeout;

    let repo = st.repo()?;
    let a = repo
        .get_artifact(&id)?
        .ok_or_else(|| ApiError::not_found(format!("成品不存在：{id}")))?;
    let path = PathBuf::from(&a.path);
    if !path.is_file() {
        return Err(ApiError::not_found(format!("文件不存在：{}", a.path)));
    }
    let ffprobe = st.config.store().load_full().recorder.ffprobe_path.clone();
    let timeout = std::time::Duration::from_secs(FS_PROBE_TIMEOUT_SECS);
    match probe_with_timeout(&ffprobe, &path, timeout) {
        Ok(p) => {
            let video = p.video().map(|v| {
                json!({
                    "width": v.width,
                    "height": v.height,
                    "fps": v.frame_rate(),
                    "codec": v.codec_name,
                })
            });
            Ok(Json(json!({
                "path": path,
                "format": p.format_name,
                "duration": p.playable_duration(),
                "bitrate": p.bit_rate,
                "video": video,
                "audio": p.audio().map(|a| a.codec_name.clone()),
            })))
        }
        Err(_) => Ok(Json(json!({
            "path": path,
            "video": Value::Null,
            "bitrate": Value::Null,
        }))),
    }
}

/// `DELETE /api/artifacts/{id}`
///
/// 先删文件再删记录：反过来的话文件删失败就成了「谁也查不到的垃圾」，
/// 而记录删失败只是列表里多一条 `exists=false` 的项，用户能再点一次删。
///
/// 文件删除必须经 [`crate::app::PostControl::delete_artifact`] 走 PostQueue
/// 四权守卫——handler 自己 `remove_file` 会在后处理写盘时删文件，留下半截产物。
/// 侧车图 / meta 由守卫内的 `listing::delete_recording` 一并清理。
async fn delete_artifact(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let repo = st.repo()?;
    let a = repo
        .get_artifact(&id)?
        .ok_or_else(|| ApiError::not_found(format!("成品不存在：{id}")))?;
    let path = PathBuf::from(&a.path);
    // 四权守卫：登记删除意图 → cancel 在跑的后处理 → 抢执行权 → 删载体/侧车/meta。
    // 没接引擎时 trait 默认实现返 503，绝不退回本地直删。
    st.post.delete_artifact(&path).await?;
    let _ = vigilrec_state::suspect::clear(&path);
    repo.delete_artifact(&id)?;
    Ok(Json(json!({ "deleted": id })))
}

/// 单条成品删除的内核（四权守卫 + 侧车清理 + 记录删除），供批量/清空复用。
///
/// 与单删 handler 逐字一致；批量时逐条调用，任一条守卫失败即整批在那一刻中止、
/// 返回已删计数与出错 id——不静默吞错（四权守卫返回 503/cancel 必须让调用者看见）。
async fn delete_one_artifact(st: &Arc<AppState>, id: &str) -> ApiResult<()> {
    let repo = st.repo()?;
    let a = repo
        .get_artifact(id)?
        .ok_or_else(|| ApiError::not_found(format!("成品不存在：{id}")))?;
    let path = PathBuf::from(&a.path);
    st.post.delete_artifact(&path).await?;
    let _ = vigilrec_state::suspect::clear(&path);
    repo.delete_artifact(id)?;
    Ok(())
}

/// `POST /api/artifacts/delete`（对齐参考 `/records/delete`）
///
/// body `{"ids":["...","..."]}` 批量删除成品。逐条走四权守卫；返回删除计数。
#[derive(Debug, Deserialize)]
struct DeleteIdsReq {
    #[serde(default)]
    ids: Vec<String>,
}

async fn delete_artifacts(
    State(st): State<Arc<AppState>>,
    Json(req): Json<DeleteIdsReq>,
) -> ApiResult<Json<Value>> {
    let mut deleted = 0usize;
    for id in req.ids.iter().filter(|s| !s.trim().is_empty()) {
        delete_one_artifact(&st, id.trim()).await?;
        deleted += 1;
    }
    Ok(Json(json!({ "status": "ok", "deleted": deleted })))
}

/// `POST /api/artifacts/clear`（对齐参考 `/records/clear`）
///
/// 按条件清理历史成品；body 为空即全清。当前支持按 `container`（mp4/flv…）过滤，
/// 留空表示全部。逐条走四权守卫；返回删除计数。
#[derive(Debug, Default, Deserialize)]
struct ClearArtifactsReq {
    #[serde(default)]
    container: String,
}

async fn clear_artifacts(
    State(st): State<Arc<AppState>>,
    body: Option<Json<ClearArtifactsReq>>,
) -> ApiResult<Json<Value>> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let container = req.container.trim().to_ascii_lowercase();
    let repo = st.repo()?;
    let ids: Vec<String> = repo
        .list_artifacts()?
        .into_iter()
        .filter(|a| container.is_empty() || a.container.eq_ignore_ascii_case(&container))
        .map(|a| a.id)
        .collect();
    let mut deleted = 0usize;
    for id in &ids {
        delete_one_artifact(&st, id).await?;
        deleted += 1;
    }
    Ok(Json(json!({ "status": "ok", "deleted": deleted })))
}

/// `GET /api/artifacts/{id}/download`
async fn download_artifact(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let repo = st.repo()?;
    let a = repo
        .get_artifact(&id)?
        .ok_or_else(|| ApiError::not_found(format!("成品不存在：{id}")))?;
    let path = PathBuf::from(&a.path);
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|_| ApiError::not_found(format!("文件已不在磁盘上：{}", a.path)))?;
    let meta = file
        .metadata()
        .await
        .map_err(|e| ApiError::internal(format!("读文件属性失败：{e}")))?;
    let stream = tokio_util::io::ReaderStream::new(file);
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| format!("{id}.{}", a.container));
    let mut resp = Body::from_stream(stream).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type_for(&a.container)),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&meta.len().to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );
    // 文件名可能含中文/引号：用 RFC 5987 的 `filename*` 并保留 ASCII 兜底。
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = crate::fsguard::encode_path_param(&name);
    if let Ok(v) = HeaderValue::from_str(&format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"
    )) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    *resp.status_mut() = StatusCode::OK;
    Ok(resp)
}

fn content_type_for(container: &str) -> &'static str {
    match container {
        "mp4" => "video/mp4",
        "flv" => "video/x-flv",
        "ts" => "video/mp2t",
        "mkv" => "video/x-matroska",
        "srt" => "application/x-subrip",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

/// `POST /api/artifacts/{id}/post`：重跑后处理。
async fn run_artifact_post(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    st.post.run_artifact(&id).await?;
    Ok(Json(json!({ "ok": true, "artifact": id })))
}

// ------------------------------------------------------------------ tasks

/// `GET /api/tasks`
async fn list_tasks(State(st): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let repo = st.repo()?;
    let list = repo.list_tasks()?;
    Ok(Json(json!({ "tasks": list })))
}

/// `GET /api/tasks/{id}`
async fn get_task(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let repo = st.repo()?;
    let t = repo
        .get_task(&id)?
        .ok_or_else(|| ApiError::not_found(format!("任务不存在：{id}")))?;
    Ok(Json(json!({ "task": t })))
}

/// `POST /api/tasks/{id}/cancel`
///
/// 只把状态改到 `Cancelled`，**不打断正在跑的模块进程**：外部模块的取消由
/// 后处理服务自己的取消标志负责（`PostQueue::cancel`），接入层直接杀进程会
/// 让模块来不及清理临时文件。
async fn cancel_task(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let repo = st.repo()?;
    let mut changed = false;
    repo.update_task(&id, |t| {
        if !t.status.is_terminal() {
            t.status = vigilrec_state::TaskStatus::Cancelled;
            t.updated_at = i64::try_from(vigilrec_config::obs::now_wall_ms()).unwrap_or(0);
            changed = true;
        }
    })?;
    if !changed {
        // 任务不存在与已终结都返 false：对调用方来说都是「没有可取消的活」。
        let exists = repo.get_task(&id)?.is_some();
        if !exists {
            return Err(ApiError::not_found(format!("任务不存在：{id}")));
        }
    }
    Ok(Json(json!({ "cancelled": changed, "task": id })))
}

// --------------------------------------------------------------------- fs

/// `GET /api/fs/list` 查询参数。
#[derive(Debug, Deserialize)]
struct FsListQuery {
    /// 目标目录（空 = 默认根）。
    path: Option<String>,
    /// 是否显示隐藏项。
    hidden: Option<bool>,
    /// 只列可执行文件（用于选 ffmpeg 路径）。
    exec_only: Option<bool>,
}

/// `GET /api/fs/list`
async fn fs_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<FsListQuery>,
) -> ApiResult<Json<Value>> {
    let listing = st.fs.list_dir(
        q.path.as_deref().unwrap_or(""),
        q.hidden.unwrap_or(false),
        q.exec_only.unwrap_or(false),
    )?;
    Ok(Json(json!({
        "path": listing.path,
        "parent": listing.parent,
        "entries": listing.entries,
        "roots": st.fs.absolute_roots(),
    })))
}

/// `GET /api/fs/stat`
async fn fs_stat(
    State(st): State<Arc<AppState>>,
    Query(q): Query<FsListQuery>,
) -> ApiResult<Json<Value>> {
    let path = st.fs.resolve_existing(q.path.as_deref().unwrap_or(""))?;
    let md = std::fs::metadata(&path).map_err(|e| {
        ApiError::from(crate::fsguard::FsError::Io {
            path: path.clone(),
            detail: e.to_string(),
        })
    })?;
    let mtime_ms = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok());
    Ok(Json(json!({
        "path": path,
        "is_dir": md.is_dir(),
        "size": if md.is_file() { Some(md.len()) } else { None },
        "mtime_ms": mtime_ms,
    })))
}

/// `POST /api/fs/mkdir`
#[derive(Debug, serde::Deserialize)]
struct MkdirBody {
    /// 新目录路径。
    path: String,
}

async fn fs_mkdir(
    State(st): State<Arc<AppState>>,
    Json(body): Json<MkdirBody>,
) -> ApiResult<Json<Value>> {
    let created = st.fs.create_dir(&body.path)?;
    Ok(Json(json!({ "created": created })))
}

/// `POST /api/fs/rename`
#[derive(Debug, serde::Deserialize)]
struct RenameBody {
    /// 源路径。
    from: String,
    /// 目标路径。
    to: String,
}

async fn fs_rename(
    State(st): State<Arc<AppState>>,
    Json(body): Json<RenameBody>,
) -> ApiResult<Json<Value>> {
    let moved = st.fs.rename(&body.from, &body.to)?;
    Ok(Json(json!({ "path": moved })))
}

/// `GET /api/fs/drives`
async fn fs_drives() -> Json<Value> {
    Json(json!({ "drives": crate::fsguard::list_drives() }))
}

/// `GET /api/fs/probe?root=&rel=` 查询参数。
#[derive(Debug, Deserialize)]
struct FsProbeQuery {
    /// 根（如存储根）。
    root: Option<String>,
    /// 相对根的文件路径。
    rel: Option<String>,
}

/// 规格探测的超时（秒）。够长但有限，避免 ffprobe 卡死拖动请求。
const FS_PROBE_TIMEOUT_SECS: u64 = 15;

/// `GET /api/fs/probe`
///
/// 对一个媒体文件跑 `ffprobe`，返回分辨率/帧率/码率等规格，供前端 FilesView 的
/// 「规格」列并行探测。读不到/不是媒体文件时返回 `video:null`（前端显示 —）。
async fn fs_probe(
    State(st): State<Arc<AppState>>,
    Query(q): Query<FsProbeQuery>,
) -> ApiResult<Json<Value>> {
    use vigilrec_media_ffmpeg::probe_with_timeout;

    // root/rel 拼成绝对路径后交给守卫解析（越根会被 FsError 拦下）。
    let requested = match (q.root.as_deref(), q.rel.as_deref()) {
        (Some(root), Some(rel)) if !rel.is_empty() => {
            if rel.starts_with('/') || rel.contains("..") {
                return Err(ApiError::bad_request("fs.invalid_rel", "非法相对路径"));
            }
            if root.is_empty() {
                rel.to_string()
            } else {
                format!("{}/{}", root.trim_end_matches('/'), rel)
            }
        }
        (_, Some(rel)) if !rel.is_empty() => rel.to_string(),
        _ => return Err(ApiError::bad_request("fs.missing_rel", "缺少文件路径")),
    };

    let path = st.fs.resolve_existing(&requested)?;
    let ffprobe = st.config.store().load_full().recorder.ffprobe_path.clone();
    let timeout = std::time::Duration::from_secs(FS_PROBE_TIMEOUT_SECS);

    match probe_with_timeout(&ffprobe, &path, timeout) {
        Ok(p) => {
            let video = p.video();
            let video_json = video.map(|v| {
                json!({
                    "width": v.width,
                    "height": v.height,
                    "fps": v.frame_rate(),
                    "codec": v.codec_name,
                })
            });
            Ok(Json(json!({
                "path": path,
                "format": p.format_name,
                "duration": p.playable_duration(),
                "bitrate": p.bit_rate,
                "video": video_json,
                "audio": p.audio().map(|a| a.codec_name.clone()),
            })))
        }
        // 非媒体文件、探测失败都属于「无规格」，不当作接口错误——前端显示「—」。
        Err(_) => Ok(Json(json!({
            "path": path,
            "video": Value::Null,
            "bitrate": Value::Null,
        }))),
    }
}

// ---------------------------------------------------------------- events

/// `GET /api/events/history?after=<seq>&limit=<n>`
#[derive(Debug, Deserialize)]
struct HistoryQuery {
    /// 只要 `seq > after` 的事件（SSE 断线补发）。
    after: Option<u64>,
    /// 条数上限（默认 200，上限 1024）。
    limit: Option<usize>,
}

async fn event_history(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HistoryQuery>,
) -> Json<Value> {
    let bus = st.bus.lock();
    let mut events = match q.after {
        Some(after) => bus.since(after),
        None => bus.recent(q.limit.unwrap_or(200).min(1024)),
    };
    if q.after.is_some() {
        events.truncate(q.limit.unwrap_or(200).min(1024));
    }
    Json(json!({
        "events": events,
        "last_seq": bus.last_seq(),
        "backlog": bus.backlog(),
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn content_types_cover_known_containers() {
        assert_eq!(content_type_for("mp4"), "video/mp4");
        assert_eq!(content_type_for("flv"), "video/x-flv");
        assert_eq!(content_type_for("webp"), "image/webp");
        assert_eq!(content_type_for("weird"), "application/octet-stream");
    }

    #[test]
    fn history_query_defaults_are_sane() {
        let q: HistoryQuery = serde_json::from_str("{}").expect("parse");
        assert!(q.after.is_none());
        assert!(q.limit.is_none());
    }

    /// 接真实内存状态库的 AppState（probe_artifact 要先 get_artifact）。
    fn state_with_repo(repo: Arc<vigilrec_state::Repo>) -> Arc<AppState> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        let mut cfg = vigilrec_config::Config::default();
        cfg.normalize();
        let store = vigilrec_config::store::ConfigStore::from_config(path, cfg);
        let fs = crate::fsguard::PathGuard::new(vec![dir.path().to_path_buf()]);
        std::mem::forget(dir);
        Arc::new(AppState::new(Arc::new(store), fs).with_repo(repo))
    }

    #[tokio::test]
    async fn probe_artifact_unknown_id_is_404() {
        let repo = Arc::new(vigilrec_state::Repo::in_memory().expect("repo"));
        let st = state_with_repo(repo);
        let err = match probe_artifact(State(st), Path("no-such-id".to_string())).await {
            Ok(_) => panic!("不存在的成品应返回 404"),
            Err(e) => e,
        };
        assert_eq!(err.status, axum::http::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_artifacts_empty_ids_is_zero() {
        let repo = Arc::new(vigilrec_state::Repo::in_memory().expect("repo"));
        let st = state_with_repo(repo);
        let body = Json(DeleteIdsReq { ids: vec![] });
        let Json(v) = delete_artifacts(State(st), body).await.expect("ok");
        assert_eq!(v["deleted"], 0);
    }

    #[tokio::test]
    async fn clear_artifacts_on_empty_store_is_zero() {
        let repo = Arc::new(vigilrec_state::Repo::in_memory().expect("repo"));
        let st = state_with_repo(repo);
        let Json(v) = clear_artifacts(State(st), None).await.expect("ok");
        assert_eq!(v["deleted"], 0);
    }

    #[test]
    fn artifact_query_parses_room_and_limit() {
        let q: ArtifactQuery = serde_json::from_str(r#"{"room":"abc","limit":10}"#).expect("parse");
        assert_eq!(q.room.as_deref(), Some("abc"));
        assert_eq!(q.limit, Some(10));
    }

    #[test]
    fn fs_probe_query_parses_root_and_rel() {
        let q: FsProbeQuery =
            serde_json::from_str(r#"{"root":"/a/b","rel":"douyin/x.mp4"}"#).expect("parse");
        assert_eq!(q.root.as_deref(), Some("/a/b"));
        assert_eq!(q.rel.as_deref(), Some("douyin/x.mp4"));
    }
}
