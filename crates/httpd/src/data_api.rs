//! 数据面 API：会话 / 成品 / 任务 / 文件系统（契约 §3）。
//!
//! 分三块理由：这三类端点都直接打状态库或磁盘，鉴权后的处理逻辑与房间配置
//! 完全不同（房间是读改写配置，这里是只读查询 + 少量命令），混在一个文件里
//! 会让「哪些端点会改配置」变得看不出来。

use std::collections::HashSet;
use std::io::SeekFrom;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::app::AppState;
use crate::error::{codes, ApiError, ApiResult};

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
        .route("/api/artifacts/{id}/stream", get(stream_artifact))
        .route("/api/artifacts/{id}/thumb", get(thumb_artifact))
        .route("/api/artifacts/{id}/post", post(run_artifact_post))
        .route("/api/artifacts/{id}/probe", get(probe_artifact))
        .route("/api/artifacts/delete", post(delete_artifacts))
        .route("/api/artifacts/clear", post(clear_artifacts))
        .route("/api/tasks", get(list_tasks))
        .route("/api/tasks/{id}", get(get_task))
        .route("/api/tasks/{id}/cancel", post(cancel_task))
        .route("/api/fs/list", get(fs_list))
        .route("/api/fs/stat", get(fs_stat))
        .route("/api/fs/cleanup", post(fs_cleanup))
        .route("/api/fs/purge-dir", post(fs_purge_dir))
        .route("/api/fs/delete", post(fs_delete_file))
        .route("/api/fs/purge-archive", post(fs_purge_archive))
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
    /// 按磁盘路径精确匹配（绝对/相对均可，按路径后缀兜底），用于文件详情页反查。
    path: Option<String>,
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
    if let Some(wanted) = q.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let rel = wanted.trim_start_matches("./").trim_start_matches('/');
        let abs = wanted.starts_with('/');
        list.retain(|a| {
            let ap = a.path.trim_start_matches("./").trim_start_matches('/');
            if ap.is_empty() {
                return false;
            }
            if abs {
                rel == ap || rel.ends_with(&format!("/{ap}"))
            } else {
                ap == rel || ap.ends_with(&format!("/{rel}"))
            }
        });
    }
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
    use vigilrec_media_ffmpeg::probe_display_with_timeout;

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
    // 同 fs_probe：ffprobe 阻塞调用不能占 async worker。
    let probe_path = path.clone();
    let probe = tokio::task::spawn_blocking(move || {
        probe_display_with_timeout(&ffprobe, &probe_path, timeout)
    })
    .await;
    match probe {
        Ok(Ok(p)) => {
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
        _ => Ok(Json(json!({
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
    delete_one_artifact(&st, &id).await?;
    Ok(Json(json!({ "deleted": id })))
}

/// 把记录里的路径落到真实文件上。
///
/// 索引里存的是写入时进程相对的 `./media/archive/…`；daemon 换个工作目录
/// （launchd / 其他 cwd 启动）后相对路径就指不到原文件，删除会把「找不到」
/// 误当「已删」只删记录。这里在相对路径不存在时，按归档根 / staging 根的
/// 目录名把后半段接回去。
fn resolve_artifact_path(st: &Arc<AppState>, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() || p.exists() {
        return p;
    }
    let cfg = st.config.store().load_full();
    let rel = raw.trim_start_matches("./");
    for root in [cfg.output.archive.as_str(), cfg.output.staging.as_str()] {
        let root = root.trim().trim_start_matches("./");
        if root.is_empty() {
            continue;
        }
        if let Some(pos) = rel.find(&format!("{root}/")) {
            let tail = &rel[pos + root.len() + 1..];
            let candidate = PathBuf::from(root).join(tail);
            if candidate.exists() {
                return candidate;
            }
        }
    }
    p
}

/// 单条成品删除的内核（四权守卫 + 侧车清理 + 记录删除 + 目录收尾）。
///
/// 单删、批量删除、按条件清空共用这一条路径；批量时逐条调用，任一条守卫
/// 失败即整批在那一刻中止、返回已删计数与出错 id——不静默吞错（四权守卫
/// 返回 503/cancel 必须让调用者看见）。
async fn delete_one_artifact(st: &Arc<AppState>, id: &str) -> ApiResult<()> {
    let repo = st.repo()?;
    let a = repo
        .get_artifact(id)?
        .ok_or_else(|| ApiError::not_found(format!("成品不存在：{id}")))?;
    let path = resolve_artifact_path(st, &a.path);
    st.post.delete_artifact(&path).await?;
    // 记录里的路径是相对路径（`./media/archive/…`），历史上有过「进程 cwd 变了 →
    // 路径不存在 → 判已删 → 只删记录、文件留盘」的孤儿来源。这里加一道硬闸：
    // 文件还在就不许删记录，否则用户会看到一条永远删不掉的幽灵文件。
    if path.exists() {
        return Err(ApiError::internal(format!(
            "文件仍在磁盘上，拒绝删除记录：{}",
            path.display()
        )));
    }
    let _ = vigilrec_state::suspect::clear(&path);
    repo.delete_artifact(id)?;
    // 文件删掉后由后端统一收尾：先清同级 `.DS_Store` 等垃圾，再把变空的日期/房间/
    // 平台目录自底向上删到归档根为止。失败不影响已完成的删除。
    prune_after_artifact_delete(st, &path).await;
    Ok(())
}

/// 成品删除后的目录收尾，边界是 `output.archive` 根（根本身不删）。
async fn prune_after_artifact_delete(st: &Arc<AppState>, path: &std::path::Path) {
    let Some(parent) = path.parent().map(std::path::Path::to_path_buf) else {
        return;
    };
    let archive = st.config.store().load_full().output.archive.clone();
    if archive.trim().is_empty() {
        return;
    }
    let join = tokio::task::spawn_blocking(move || {
        vigilrec_capture::janitor::prune_empty_ancestors(&parent, std::path::Path::new(&archive))
    })
    .await;
    if let Ok(report) = join {
        tracing::debug!(
            junk_files = report.junk_files,
            removed_dirs = report.removed_dirs,
            kept_files = report.kept_files,
            "成品删除后目录收尾完成"
        );
    }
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
    vigilrec_config::media_ext::mime_for_ext(container)
}

/// 缩略图生成并发上限：列表页一屏可能触发多张，不能无限拉 ffmpeg。
static THUMB_SEM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
/// 缩略图临时文件序号：同一成品被并发请求时 tmp 名必须唯一，避免
/// rename 互相踩踏导致一方返回 500、前端缩略图永久空白。
static THUMB_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// `GET /api/artifacts/{id}/stream`
///
/// 与 `/download` 的区别：`inline` + 支持单段 `Range`，浏览器 `<video>` 可拖动进度条；
/// `/download` 保持 `attachment` 全量下载语义不变。
async fn stream_artifact(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let repo = st.repo()?;
    let a = repo
        .get_artifact(&id)?
        .ok_or_else(|| ApiError::not_found(format!("成品不存在：{id}")))?;
    let path = PathBuf::from(&a.path);
    let mut file = tokio::fs::File::open(&path)
        .await
        .map_err(|_| ApiError::not_found(format!("文件已不在磁盘上：{}", a.path)))?;
    let meta = file
        .metadata()
        .await
        .map_err(|e| ApiError::internal(format!("读文件属性失败：{e}")))?;
    let total = meta.len();

    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|raw| parse_byte_range(raw, total));
    let (status, start, len) = match range {
        None => (StatusCode::OK, 0, total),
        Some(Some((s, e))) => (StatusCode::PARTIAL_CONTENT, s, e - s + 1),
        Some(None) => {
            let mut resp = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total}")) {
                resp.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            return Ok(resp);
        }
    };
    if start > 0 {
        file.seek(SeekFrom::Start(start))
            .await
            .map_err(|e| ApiError::internal(format!("定位失败：{e}")))?;
    }
    let stream = tokio_util::io::ReaderStream::new(file.take(len));
    let mut resp = Body::from_stream(stream).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type_for(&a.container)),
    );
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
        h.insert(header::CONTENT_LENGTH, v);
    }
    if status == StatusCode::PARTIAL_CONTENT {
        if let Ok(v) =
            HeaderValue::from_str(&format!("bytes {start}-{}/{}", start + len - 1, total))
        {
            h.insert(header::CONTENT_RANGE, v);
        }
    }
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| format!("{id}.{}", a.container));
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
        "inline; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"
    )) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    *resp.status_mut() = status;
    Ok(resp)
}

/// 解析单段 `Range`（`bytes=a-b` / `bytes=a-` / `bytes=-n`）。
///
/// 返回 `None` 表示不满足（越界/多段/语法错误）——调用方回 416。
fn parse_byte_range(raw: &str, total: u64) -> Option<(u64, u64)> {
    let spec = raw.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    if total == 0 {
        return None;
    }
    if a.is_empty() {
        // 后缀范围：最后 n 字节。
        let n: u64 = b.trim().parse().ok()?;
        if n == 0 {
            return None;
        }
        let start = total.saturating_sub(n);
        return Some((start, total - 1));
    }
    let start: u64 = a.trim().parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if b.trim().is_empty() {
        total - 1
    } else {
        b.trim().parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

/// `GET /api/artifacts/{id}/thumb`
///
/// 首帧缩略图：按 `id + mtime` 缓存到 `data/state/thumbs/`，只读已有文件，失败回 404。
async fn thumb_artifact(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let repo = st.repo()?;
    let a = repo
        .get_artifact(&id)?
        .ok_or_else(|| ApiError::not_found(format!("成品不存在：{id}")))?;
    let path = PathBuf::from(&a.path);
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|_| ApiError::not_found(format!("文件已不在磁盘上：{}", a.path)))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let cache_path = st
        .state_dir
        .join("thumbs")
        .join(format!("{id}-{mtime}.jpg"));
    let bytes = match tokio::fs::read(&cache_path).await {
        Ok(b) => b,
        Err(_) => {
            let _permit = THUMB_SEM
                .acquire()
                .await
                .map_err(|e| ApiError::internal(format!("缩略图队列不可用：{e}")))?;
            // 等许可期间可能有并发请求已经把缩略图生成好；拿到许可后再读一次缓存。
            if let Ok(b) = tokio::fs::read(&cache_path).await {
                b
            } else {
                let ffmpeg = st.config.store().load_full().recorder.ffmpeg_path.clone();
                let src = path.clone();
                let dst = cache_path.clone();
                tokio::task::spawn_blocking(move || make_thumb(&ffmpeg, &src, &dst))
                    .await
                    .map_err(|e| ApiError::internal(format!("缩略图任务失败：{e}")))?
                    .map_err(ApiError::internal)?
            }
        }
    };
    let mut resp = Body::from(bytes).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    Ok(resp)
}

/// 同步生成首帧缩略图（阻塞调用，放在 `spawn_blocking` 里）。
fn make_thumb(
    ffmpeg: &str,
    src: &std::path::Path,
    dst: &std::path::Path,
) -> Result<Vec<u8>, String> {
    use vigilrec_media_ffmpeg::proc::{run_with_timeout, NoWindowExt};

    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建缩略图目录失败：{e}"))?;
    }
    let tmp = dst.with_extension(format!(
        "jpg.tmp-{}",
        THUMB_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-ss")
        .arg("0")
        .arg("-i")
        .arg(src)
        .arg("-frames:v")
        .arg("1")
        .arg("-vf")
        .arg("scale=480:-2")
        .arg("-q:v")
        .arg("5")
        .arg("-f")
        .arg("mjpeg")
        .arg("-y")
        .arg(&tmp);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .no_window();
    run_with_timeout(cmd, std::time::Duration::from_secs(15))
        .map_err(|e| format!("ffmpeg 抽帧失败：{e}"))?;
    if let Err(e) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        // 另一个并发请求可能已经先落位成功：只要目标存在就直接复用它。
        if !dst.is_file() {
            return Err(format!("缩略图落位失败：{e}"));
        }
    }
    std::fs::read(dst).map_err(|e| format!("读取缩略图失败：{e}"))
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
    let cfg = st.config.store().load_full();
    let canon = |raw: &str| {
        let raw = raw.trim();
        std::fs::canonicalize(raw)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| raw.to_string())
    };
    let archive_root = if cfg.output.archive.trim().is_empty() {
        String::new()
    } else {
        canon(&cfg.output.archive)
    };
    let mut staging_roots: Vec<String> = Vec::new();
    for raw in std::iter::once(&cfg.output.staging).chain(cfg.output.staging_roots.iter()) {
        if raw.trim().is_empty() {
            continue;
        }
        let p = canon(raw);
        if !staging_roots.contains(&p) {
            staging_roots.push(p);
        }
    }
    Ok(Json(json!({
        "path": listing.path,
        "parent": listing.parent,
        "entries": listing.entries,
        "roots": st.fs.absolute_roots(),
        "archive_root": archive_root,
        "staging_roots": staging_roots,
    })))
}

/// `POST /api/fs/cleanup` 请求体。
#[derive(Debug, Deserialize)]
struct CleanupBody {
    /// 要清理的 staging 根（空 = `output.staging`）。
    #[serde(default)]
    root: String,
}

/// `POST /api/fs/cleanup`
///
/// 手动一键清理 staging：删无引用的临时文件、0 字节残骸、孤儿 `.idx`、
/// 小于 `recorder.min_file_size_mb` 的碎片，最后自底向上删空目录。
///
/// **只接受配置里的 staging 根**：删的是无引用残骸，误对 archive 执行代价太大。
/// 引用集合取**全部会话**（不限 Recording）——「不在录」不等于「可以删」：
/// 待收尾、待合并的片同样必须保留。
async fn fs_cleanup(
    State(st): State<Arc<AppState>>,
    Json(body): Json<CleanupBody>,
) -> ApiResult<Json<Value>> {
    let cfg = st.config.store().load_full();
    let primary = cfg.output.staging.trim().to_string();
    let mut allowed: Vec<PathBuf> = Vec::new();
    if !primary.is_empty() {
        allowed.push(PathBuf::from(&primary));
    }
    for r in &cfg.output.staging_roots {
        if !r.trim().is_empty() {
            allowed.push(PathBuf::from(r.trim()));
        }
    }
    let wanted = if body.root.trim().is_empty() {
        primary
    } else {
        body.root.clone()
    };
    let root = st.fs.resolve_existing(&wanted)?;
    let canon = std::fs::canonicalize(&root).map_err(|e| {
        ApiError::bad_request(
            codes::FS_CLEANUP,
            format!("无法解析目录 {}: {e}", root.display()),
        )
    })?;
    let is_staging = allowed.iter().any(|p| {
        std::fs::canonicalize(p)
            .map(|c| c == canon)
            .unwrap_or(false)
    });
    if !is_staging {
        return Err(ApiError::bad_request(
            codes::FS_CLEANUP_ROOT,
            "只能清理 staging 根（archive 不在手动清理范围内）",
        ));
    }

    let repo = st.repo()?.clone();
    let jcfg = vigilrec_capture::janitor::JanitorConfig {
        grace_sec: vigilrec_capture::janitor::DEFAULT_GRACE_SEC,
        min_archive_bytes: vigilrec_config::units::mb_to_bytes_i64(cfg.recorder.min_file_size_mb),
        ..vigilrec_capture::janitor::JanitorConfig::default()
    };
    let scan_root = canon.clone();
    let report = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let sessions = repo.list_sessions().map_err(|e| e.to_string())?;
        let mut referenced = HashSet::new();
        for s in &sessions {
            for p in [&s.media_path, &s.index_path] {
                if !p.trim().is_empty() {
                    referenced.insert(vigilrec_capture::normalize(std::path::Path::new(p)));
                }
            }
        }
        Ok(vigilrec_capture::janitor::sweep_staging_junk(
            &scan_root,
            &referenced,
            &jcfg,
            vigilrec_capture::janitor::now_ms(),
        ))
    })
    .await
    .map_err(|e| ApiError::internal(format!("清理任务失败：{e}")))?
    .map_err(ApiError::internal)?;

    Ok(Json(json!({
        "root": canon,
        "files": report.fragments,
        "bytes": report.fragment_bytes,
        "empty_dirs": report.empty_dirs,
        "errors": report.errors,
    })))
}

/// `POST /api/fs/purge-dir` 请求体。
#[derive(Debug, Deserialize)]
struct PurgeDirBody {
    /// 归档根下的目标目录（绝对路径）。
    path: String,
}

/// `POST /api/fs/purge-dir`
///
/// 前端「删除文件夹」删完索引内成品后的收尾：删掉目录里的 OS 元数据垃圾
/// （`.DS_Store` 等）与空目录（含目标目录自身）。**不删非索引文件**——有未知
/// 文件时保留目录并把数量回传给 UI。
///
/// 只接受 `output.archive` 下的**子目录**：归档根本身不可删，也杜绝借这个
/// 接口清到 staging 或任意路径。目标已被删除接口顺手清掉时返回空报告（幂等），
/// 方便删除后补刀。
async fn fs_purge_dir(
    State(st): State<Arc<AppState>>,
    Json(body): Json<PurgeDirBody>,
) -> ApiResult<Json<Value>> {
    let cfg = st.config.store().load_full();
    let archive = cfg.output.archive.trim();
    if archive.is_empty() {
        return Err(ApiError::bad_request(codes::FS_PURGE_DIR, "未配置归档根"));
    }
    let arch = std::fs::canonicalize(archive).map_err(|e| {
        ApiError::bad_request(
            codes::FS_PURGE_DIR,
            format!("无法解析归档根 {archive}: {e}"),
        )
    })?;
    let target = match st.fs.resolve_existing(&body.path) {
        Ok(p) => p,
        // 删除接口现在会在删完成品后顺手清空目录；目录已被清掉时，
        // 前端再补一刀「清理目录」应当幂等成功，而不是报 404。
        Err(crate::fsguard::FsError::NotFound { .. }) => {
            return Ok(Json(json!({
                "path": body.path,
                "junk_files": 0,
                "removed_dirs": 0,
                "kept_files": 0,
                "errors": Vec::<String>::new(),
            })));
        }
        Err(e) => return Err(e.into()),
    };
    let canon = std::fs::canonicalize(&target).map_err(|e| {
        ApiError::bad_request(
            codes::FS_PURGE_DIR,
            format!("无法解析目录 {}: {e}", target.display()),
        )
    })?;
    if canon == arch || !canon.starts_with(&arch) {
        return Err(ApiError::bad_request(
            codes::FS_PURGE_DIR_SCOPE,
            "只能清理归档根下的子目录",
        ));
    }
    if !canon.is_dir() {
        return Err(ApiError::bad_request(codes::FS_PURGE_DIR, "目标不是目录"));
    }
    let scan = canon.clone();
    let report = tokio::task::spawn_blocking(move || vigilrec_capture::janitor::purge_dir(&scan))
        .await
        .map_err(|e| ApiError::internal(format!("清理任务失败：{e}")))?;

    Ok(Json(json!({
        "path": canon,
        "junk_files": report.junk_files,
        "removed_dirs": report.removed_dirs,
        "kept_files": report.kept_files,
        "errors": report.errors,
    })))
}

/// `POST /api/fs/delete`
///
/// 删单个媒体文件（含侧车），只允许归档根 / staging 根下的普通文件。
/// 存在的理由：成品索引缺失（历史删除只删了记录、文件留在盘上）时，
/// 文件在 UI 里可见但走 `/api/artifacts/{id}` 必然 404（「成品不存在」），
/// 用户没有任何办法把它删掉。这条路径按路径删，不依赖索引。
#[derive(Debug, Deserialize)]
struct FsDeleteBody {
    /// 目标文件（绝对路径，或相对某个受控根的路径）。
    path: String,
}

/// 文件操作（删除 / 重命名）允许的根：归档根 + staging 根 + 各 staging 的
/// damaged 同级目录。比 `PathGuard` 的根窄（那里还放行了 media 根与 data_dir，
/// 那是给文件浏览用的，不该允许改）。
fn fs_allowed_roots(cfg: &vigilrec_config::Config) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut raw_roots: Vec<String> = vec![
        cfg.output.archive.trim().to_string(),
        cfg.output.staging.trim().to_string(),
    ];
    raw_roots.extend(
        cfg.output
            .staging_roots
            .iter()
            .map(|r| r.trim().to_string()),
    );
    // damaged 是 staging 的同级目录，文件页可见；不放行会「看得到删不掉」。
    for staging in std::iter::once(&cfg.output.staging).chain(cfg.output.staging_roots.iter()) {
        let s = staging.trim();
        if !s.is_empty() {
            if let Some(parent) = std::path::Path::new(s).parent() {
                raw_roots.push(parent.join("damaged").to_string_lossy().to_string());
            }
        }
    }
    for r in raw_roots {
        if r.trim().is_empty() {
            continue;
        }
        if let Ok(c) = std::fs::canonicalize(&r) {
            if !roots.contains(&c) {
                roots.push(c);
            }
        }
    }
    roots
}

/// 会话台账里的媒体/索引路径可能是相对路径（默认 `./media/staging/...`），
/// 与前端传入的 canonical 绝对路径比较前统一转成规范绝对路径。
fn canonical_session_path(raw: &str) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(raw.trim());
    if p.as_os_str().is_empty() {
        return None;
    }
    std::fs::canonicalize(p).ok()
}

async fn fs_delete_file(
    State(st): State<Arc<AppState>>,
    Json(body): Json<FsDeleteBody>,
) -> ApiResult<Json<Value>> {
    let cfg = st.config.store().load_full();
    let roots = fs_allowed_roots(&cfg);
    if roots.is_empty() {
        return Err(ApiError::bad_request(codes::FS_DELETE_FILE, "未配置归档根"));
    }
    let target = st.fs.resolve_existing(&body.path).map_err(|e| match e {
        crate::fsguard::FsError::NotFound { .. } => {
            // 文件已经不在了：幂等成功，前端刷新后自然消失。
            ApiError::not_found(format!("文件不存在：{}", body.path))
        }
        other => other.into(),
    })?;
    let canon = std::fs::canonicalize(&target).map_err(|e| {
        ApiError::bad_request(
            codes::FS_DELETE_FILE,
            format!("无法解析 {}: {e}", target.display()),
        )
    })?;
    let Some(root) = roots.iter().find(|r| canon.starts_with(r)) else {
        return Err(ApiError::bad_request(
            codes::FS_DELETE_FILE,
            "只能删除归档根 / staging 根下的文件",
        ));
    };
    if !canon.is_file() {
        return Err(ApiError::bad_request(
            codes::FS_DELETE_FILE,
            "目标不是普通文件",
        ));
    }
    // 正在录制的 staging 文件（status=Recording）不能删：录制器还在往里写，
    // 删了收尾会把一个空路径当成品 → 静默产废片。
    {
        let repo = st.repo()?;
        let sessions = repo
            .list_sessions()
            .map_err(|e| ApiError::internal(format!("读取会话台账失败：{e}")))?;
        let hit = sessions.iter().filter(|s| s.is_active()).any(|s| {
            [s.media_path.as_str(), s.index_path.as_str()]
                .iter()
                .any(|raw| canonical_session_path(raw).is_some_and(|p| p == canon))
        });
        if hit {
            return Err(ApiError::bad_request(
                codes::FS_DELETE_FILE,
                "目标正在录制中，不能删除",
            ));
        }
    }
    let root = root.clone();
    let file = canon.clone();
    let removed = tokio::task::spawn_blocking(move || {
        // 侧车（预览图 / nfo / meta）一起删，避免留孤儿小文件。
        let mut n = 0usize;
        for p in vigilrec_post::sidecar_images(&file) {
            if std::fs::remove_file(&p).is_ok() {
                n += 1;
            }
        }
        match std::fs::remove_file(&file) {
            Ok(()) => Ok(n + 1),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(n),
            Err(e) => Err(e.to_string()),
        }
    })
    .await
    .map_err(|e| ApiError::internal(format!("删除任务失败：{e}")))?
    .map_err(|e| ApiError::internal(format!("删除失败：{e}")))?;

    if let Some(parent) = canon.parent().map(std::path::Path::to_path_buf) {
        let root2 = root.clone();
        let _ = tokio::task::spawn_blocking(move || {
            vigilrec_capture::janitor::prune_empty_ancestors(&parent, &root2)
        })
        .await;
    }
    Ok(Json(json!({ "deleted": removed, "path": canon })))
}

/// `POST /api/fs/purge-archive`
///
/// 「清理空壳」：整树清掉归档根下的 OS 元数据与空目录。只删垃圾和空目录，
/// 任何非索引媒体都保留。存在这个接口的原因：`/api/fs/list` 默认过滤隐藏项，
/// 只剩 `.DS_Store` 的目录在 UI 里看不见，用户点不到「删除文件夹」。
async fn fs_purge_archive(State(st): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let cfg = st.config.store().load_full();
    let archive = cfg.output.archive.trim();
    if archive.is_empty() {
        return Err(ApiError::bad_request(
            codes::FS_PURGE_ARCHIVE,
            "未配置归档根",
        ));
    }
    let arch = std::fs::canonicalize(archive).map_err(|e| {
        ApiError::bad_request(
            codes::FS_PURGE_ARCHIVE,
            format!("无法解析归档根 {archive}: {e}"),
        )
    })?;
    if !arch.is_dir() {
        return Err(ApiError::bad_request(
            codes::FS_PURGE_ARCHIVE,
            "归档根不是目录",
        ));
    }
    let scan = arch.clone();
    let report =
        tokio::task::spawn_blocking(move || vigilrec_capture::janitor::purge_archive(&scan))
            .await
            .map_err(|e| ApiError::internal(format!("清理任务失败：{e}")))?;
    Ok(Json(json!({
        "root": arch,
        "junk_files": report.junk_files,
        "removed_dirs": report.removed_dirs,
        "kept_files": report.kept_files,
        "errors": report.errors,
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
    // `PathGuard` 的根还含 media 根 / data_dir（给文件浏览用的），不能拿来做写操作
    // 白名单：这里收紧到与 `/api/fs/delete` 同一份（归档根 + staging 根）。
    let cfg = st.config.store().load_full();
    let roots = fs_allowed_roots(&cfg);
    if roots.is_empty() {
        return Err(ApiError::bad_request(codes::FS_INVALID, "未配置归档根"));
    }
    let src = st.fs.resolve_existing(&body.from)?;
    let dst = st.fs.resolve(&body.to)?;
    // 目标可能尚不存在：拿最深的已存在祖先 canonical 后再比根。
    let dst_real = {
        let mut cur = dst.as_path();
        loop {
            if let Ok(c) = cur.canonicalize() {
                break c;
            }
            match cur.parent() {
                Some(p) if p != cur => cur = p,
                _ => break dst.clone(),
            }
        }
    };
    if !roots.iter().any(|r| src.starts_with(r)) || !roots.iter().any(|r| dst_real.starts_with(r)) {
        return Err(ApiError::bad_request(
            codes::FS_INVALID,
            "只能重命名归档根 / staging 根下的文件",
        ));
    }
    // 与删除接口同口径：正在录制的文件（或含活跃录制文件的目录）不能改名——
    // 录制器仍写旧 fd，收尾按原路径找不到文件 → 成品丢失。
    {
        let repo = st.repo()?;
        let sessions = repo
            .list_sessions()
            .map_err(|e| ApiError::internal(format!("读取会话台账失败：{e}")))?;
        let hit = sessions.iter().filter(|s| s.is_active()).any(|s| {
            [s.media_path.as_str(), s.index_path.as_str()]
                .iter()
                .any(|raw| {
                    canonical_session_path(raw).is_some_and(|p| p == src || p.starts_with(&src))
                })
        });
        if hit {
            return Err(ApiError::bad_request(
                codes::FS_INVALID,
                "目标正在录制中，不能重命名",
            ));
        }
    }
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
    use vigilrec_media_ffmpeg::probe_display_with_timeout;

    // root/rel 拼成绝对路径后交给守卫解析（越根会被 FsError 拦下）。
    let requested = match (q.root.as_deref(), q.rel.as_deref()) {
        (Some(root), Some(rel)) if !rel.is_empty() => {
            if rel.starts_with('/') || rel.contains("..") {
                return Err(ApiError::bad_request(codes::FS_INVALID_REL, "非法相对路径"));
            }
            if root.is_empty() {
                rel.to_string()
            } else {
                format!("{}/{}", root.trim_end_matches('/'), rel)
            }
        }
        (_, Some(rel)) if !rel.is_empty() => rel.to_string(),
        _ => return Err(ApiError::bad_request(codes::FS_MISSING_REL, "缺少文件路径")),
    };

    let path = st.fs.resolve_existing(&requested)?;
    let ffprobe = st.config.store().load_full().recorder.ffprobe_path.clone();
    let timeout = std::time::Duration::from_secs(FS_PROBE_TIMEOUT_SECS);

    // ffprobe 是阻塞子进程调用（最长 15s）——不能在 async worker 里直接跑，
    // 否则会占住 tokio 线程、拖慢同 worker 的其它请求。丢给 blocking 池。
    let probe_path = path.clone();
    let probe = tokio::task::spawn_blocking(move || {
        probe_display_with_timeout(&ffprobe, &probe_path, timeout)
    })
    .await;
    match probe {
        Ok(Ok(p)) => {
            let video = p.video();
            // 裸流（`.h264`/`.h265`）没有时间戳，ffprobe 只能按 SPS 或默认 25fps
            // 猜一个标称帧率；它和成品 mp4 的实测平均帧率（如 12~15fps）差一半，
            // 用户会误以为合并丢帧。裸流不报帧率，规格列显示「—」，以成品为准。
            let raw_h26x = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                matches!(e.to_ascii_lowercase().as_str(), "h264" | "h265" | "hevc")
            });
            let video_json = video.map(|v| {
                json!({
                    "width": v.width,
                    "height": v.height,
                    "fps": if raw_h26x { Value::Null } else { json!(v.frame_rate()) },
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
        _ => Ok(Json(json!({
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
    fn byte_range_parses_standard_forms() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=900-", 1000), Some((900, 999)));
        assert_eq!(parse_byte_range("bytes=-100", 1000), Some((900, 999)));
        // 结束越界自动收敛到文件尾。
        assert_eq!(parse_byte_range("bytes=990-5000", 1000), Some((990, 999)));
    }

    #[test]
    fn byte_range_rejects_invalid() {
        assert_eq!(parse_byte_range("bytes=1000-", 1000), None, "起点越界");
        assert_eq!(parse_byte_range("bytes=5-1", 1000), None, "结束小于起点");
        assert_eq!(parse_byte_range("bytes=0-1,5-6", 1000), None, "多段不支持");
        assert_eq!(parse_byte_range("bytes=-0", 1000), None, "零后缀");
        assert_eq!(parse_byte_range("items=0-1", 1000), None, "单位错误");
        assert_eq!(parse_byte_range("bytes=0-", 0), None, "空文件无范围");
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
