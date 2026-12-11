//! 自更新 API（`04-数据模型与API契约` §3.1、`16-L7接入层` §12.6、`17-横切基础设施` §13.3）。
//!
//! 两个端点：
//!
//! - `GET  /api/system/self_update`：查最新版本（`{current, latest, has_update, notes}`）。
//! - `POST /api/system/self_update`：下载 → 校验 → 事务替换 → 重启，进度走
//!   SSE `update-progress`。
//!
//! # 为什么更新清单要独立成一份 JSON
//!
//! GitHub release 的 tag 只是版本号，**不带各平台产物的 sha256**。而自更新最
//! 不能省的一步就是校验——一次被中间人替换的二进制会让整机变成别人的。所以
//! 清单必须自己维护（`update.manifest_url` 指向它），每个平台一条
//! `{url, sha256, size}`。
//!
//! # 为什么 `allow_self_replace` 默认关
//!
//! 单机部署通常没开鉴权（`auth` 段默认空），而 `POST` 这个端点等于「让调用方
//! 替换我的可执行文件」。默认关掉后，即便有人把 `rpc.bind` 暴露到公网，也只能
//! 查到版本号，不能改文件。开启后仍然要求请求体带 `confirm` 回显当前版本，
//! 避免前端一个误触就把正在录 20 路的进程重启掉。
//!
//! # 为什么替换要交给独立脚本
//!
//! Windows 与 Linux 都不允许覆盖正在运行的二进制（`ETXTBSY` / 文件占用）。
//! [`crate::fs_watch::ReplacePlan`] 生成的脚本会先等父进程退出、再 `mv`，
//! 失败回滚 `.old`，最后重新拉起新二进制。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::app::AppState;
use crate::error::{codes, ApiError, ApiResult};
use crate::fs_watch::{verify_package, ProgressThrottle, SelfUpdater, UpdateError, UpdateProgress};
use vigilrec_net::HttpClient as _;

/// 清单格式版本（不匹配直接拒绝解析：字段语义变了就换号）。
pub const MANIFEST_VERSION: u32 = 1;

/// 清单拉取超时。
pub const MANIFEST_TIMEOUT_SECS: u64 = 10;

/// 单个二进制的大小上限（超过直接拒，避免被清单指到一个几 GB 的文件）。
pub const MAX_BINARY_BYTES: u64 = 512 * 1024 * 1024;

/// 下载总超时。
pub const DOWNLOAD_TIMEOUT_SECS: u64 = 600;

/// 重启前留给响应刷出的时间。
pub const RESTART_GRACE_MS: u64 = 400;

/// 更新清单里的单个平台产物。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestAsset {
    /// 下载地址（必须 http/https）。
    pub url: String,
    /// 小写十六进制 sha256（64 字符）。
    pub sha256: String,
    /// 字节数（可选；有则校验，缺则只按 sha256 校验）。
    #[serde(default)]
    pub size: Option<u64>,
}

/// 更新清单。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    /// 格式版本。
    pub manifest_version: u32,
    /// 最新版本号（`0.2.0` 这种）。
    pub version: String,
    /// 更新说明。
    #[serde(default)]
    pub notes: String,
    /// 发布时间（RFC 3339，仅展示）。
    #[serde(default)]
    pub published_at: String,
    /// 平台轨 → 产物。
    pub assets: BTreeMap<String, ManifestAsset>,
}

/// 检查更新的响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResponse {
    /// 当前版本。
    pub current: String,
    /// 最新版本（未配置清单时与 `current` 相同）。
    pub latest: String,
    /// 是否有更新。
    pub has_update: bool,
    /// 更新说明。
    pub notes: String,
    /// 本机平台轨。
    pub platform: String,
    /// 产物大小。
    pub size: Option<u64>,
    /// 是否允许触发替换。
    pub can_replace: bool,
    /// 说明（为什么不能更新 / 为什么没检查）。
    pub reason: Option<String>,
}

/// 触发更新的请求体。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReplaceRequest {
    /// 必须回显当前版本（防误触）。
    pub confirm: Option<String>,
    /// 版本不比当前新时也强制替换。
    #[serde(default)]
    pub force: bool,
}

/// `update-progress` 的广播槽。
///
/// 自更新进度不属于事件总线（它不是「发生了一件事」，而是一个会持续变化的
/// 状态），所以单独放一个「最新值 + 序号」的槽：SSE 每次轮询比较序号，变了
/// 就推一帧。用「只保留最新值」而不是队列——进度帧过时就没有意义了，补发
/// 十条中间态只会让进度条来回跳。
#[derive(Debug)]
pub struct UpdateSlot {
    inner: Mutex<SlotInner>,
    seq: AtomicU64,
}

#[derive(Debug, Default)]
struct SlotInner {
    progress: Option<UpdateProgress>,
    seq: u64,
}

impl UpdateSlot {
    /// 新建。
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(SlotInner::default()),
            seq: AtomicU64::new(0),
        })
    }

    /// 发布一帧。
    pub fn publish(&self, p: UpdateProgress) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let mut g = self.inner.lock();
        g.progress = Some(p);
        g.seq = seq;
    }

    /// 当前序号（SSE 首连时用来对齐水位，避免把上一次的旧进度推给新连接）。
    pub fn latest_seq(&self) -> u64 {
        self.seq.load(Ordering::SeqCst)
    }

    /// 取比 `after` 新的进度。
    pub fn take_after(&self, after: u64) -> Option<(u64, UpdateProgress)> {
        let g = self.inner.lock();
        if g.seq > after {
            g.progress.clone().map(|p| (g.seq, p))
        } else {
            None
        }
    }

    /// 当前值（诊断用）。
    pub fn current(&self) -> Option<UpdateProgress> {
        self.inner.lock().progress.clone()
    }

    /// 清空（替换失败后让前端不再显示残留进度）。
    pub fn clear(&self) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let mut g = self.inner.lock();
        g.progress = None;
        g.seq = seq;
    }
}

/// 装配路由。
pub fn router() -> Router<Arc<AppState>> {
    Router::new().route(
        "/api/system/self_update",
        get(check_update).post(replace_update),
    )
}

/// `GET /api/system/self_update`。
async fn check_update(State(st): State<Arc<AppState>>) -> Json<CheckResponse> {
    let cfg = st.config.store().load_full();
    let current = current_version();
    let platform = vigilrec_media_ffmpeg::build_platform()
        .map(|(p, _)| p.to_string())
        .unwrap_or_else(|| "unsupported".into());

    if cfg.update.manifest_url.trim().is_empty() {
        return Json(CheckResponse {
            current: current.clone(),
            latest: current,
            has_update: false,
            notes: String::new(),
            platform,
            size: None,
            can_replace: false,
            reason: Some("未配置 update.manifest_url，跳过更新检查".into()),
        });
    }

    let manifest = match fetch_manifest(&st, &cfg.update.manifest_url).await {
        Ok(m) => m,
        Err(e) => {
            return Json(CheckResponse {
                current: current.clone(),
                latest: current,
                has_update: false,
                notes: String::new(),
                platform,
                size: None,
                can_replace: false,
                reason: Some(e),
            })
        }
    };
    let asset = manifest.assets.get(&platform);
    let newer = compare_versions(&manifest.version, &current) == std::cmp::Ordering::Greater;
    Json(CheckResponse {
        current,
        latest: manifest.version.clone(),
        has_update: newer && asset.is_some(),
        notes: manifest.notes,
        platform: platform.clone(),
        size: asset.and_then(|a| a.size),
        can_replace: cfg.update.allow_self_replace,
        reason: if asset.is_none() {
            Some(format!("清单里没有平台轨 `{platform}` 的产物"))
        } else if !cfg.update.allow_self_replace {
            Some("update.allow_self_replace 为 false，只能查不能替换".into())
        } else {
            None
        },
    })
}

/// `POST /api/system/self_update`。
async fn replace_update(
    State(st): State<Arc<AppState>>,
    body: Option<Json<ReplaceRequest>>,
) -> ApiResult<Json<Value>> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let cfg = st.config.store().load_full();
    if !cfg.update.allow_self_replace {
        return Err(ApiError::forbidden(
            codes::UPDATE_REPLACE_DISABLED,
            "update.allow_self_replace 为 false，拒绝替换自身二进制",
        ));
    }
    if cfg.update.manifest_url.trim().is_empty() {
        return Err(ApiError::bad_request(
            codes::UPDATE_NO_MANIFEST,
            "未配置 update.manifest_url，无法检查更新",
        ));
    }
    let current = current_version();
    if let Some(c) = req.confirm.as_deref() {
        if c.trim() != current {
            return Err(ApiError::conflict(
                codes::UPDATE_CONFIRM_MISMATCH,
                format!("确认版本 `{}` 与当前 `{current}` 不符", c.trim()),
            ));
        }
    } else {
        return Err(ApiError::bad_request(
            codes::UPDATE_CONFIRM_REQUIRED,
            "请求体必须带 confirm 回显当前版本（防止误触重启）",
        ));
    }

    let manifest = fetch_manifest(&st, &cfg.update.manifest_url)
        .await
        .map_err(|e| {
            ApiError::new(
                axum::http::StatusCode::BAD_GATEWAY,
                codes::UPDATE_MANIFEST,
                e,
            )
        })?;
    let platform = vigilrec_media_ffmpeg::build_platform()
        .map(|(p, _)| p.to_string())
        .ok_or_else(|| {
            ApiError::bad_request(
                codes::UPDATE_UNSUPPORTED_PLATFORM,
                "当前平台没有官方产物，请手工替换二进制",
            )
        })?;
    let asset = manifest.assets.get(&platform).cloned().ok_or_else(|| {
        ApiError::bad_request(
            codes::UPDATE_NO_ASSET,
            format!("清单里没有平台轨 `{platform}` 的产物"),
        )
    })?;
    if !req.force && compare_versions(&manifest.version, &current) != std::cmp::Ordering::Greater {
        return Ok(Json(json!({
            "ok": false,
            "reason": "already_latest",
            "current": current,
            "latest": manifest.version,
        })));
    }

    let exe = std::env::current_exe()
        .map_err(|e| ApiError::internal(format!("取当前可执行文件路径失败：{e}")))?;
    let staging = exe
        .parent()
        .map(|p| p.join(".update"))
        .unwrap_or_else(|| std::env::temp_dir().join("vigilrec-update"));
    let updater = SelfUpdater::new(exe.clone(), staging.clone());
    let file_name = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "vigilrecd".into());
    let staged = updater.staged_path(&file_name);

    st.update
        .publish(UpdateProgress::downloading(0, asset.size));
    let downloaded = download_to(&st, &asset, &staged).await.map_err(|e| {
        st.update.publish(UpdateProgress {
            downloaded: 0,
            total: asset.size,
            phase: "done".into(),
            error: Some(e.clone()),
        });
        ApiError::new(
            axum::http::StatusCode::BAD_GATEWAY,
            codes::UPDATE_DOWNLOAD,
            e,
        )
    })?;

    st.update.publish(UpdateProgress {
        downloaded,
        total: asset.size.or(Some(downloaded)),
        phase: "verifying".into(),
        error: None,
    });
    verify_package(&staged, Some(&asset.sha256)).map_err(|e| {
        let msg = e.to_string();
        st.update.publish(UpdateProgress {
            downloaded,
            total: asset.size,
            phase: "done".into(),
            error: Some(msg.clone()),
        });
        ApiError::bad_request(e.code(), format!("校验失败：{msg}"))
    })?;

    st.update.publish(UpdateProgress {
        downloaded,
        total: asset.size,
        phase: "replacing".into(),
        error: None,
    });
    let plan = updater.plan(&file_name);
    let script = updater
        .write_script(&plan, std::process::id(), &[])
        .map_err(|e| ApiError::internal(format!("生成替换脚本失败：{e}")))?;
    spawn_replacer(&script).map_err(|e| {
        ApiError::internal(format!("启动替换脚本失败：{}", describe_update_error(&e)))
    })?;

    st.update.publish(UpdateProgress {
        downloaded,
        total: asset.size,
        phase: "done".into(),
        error: None,
    });

    // 响应必须先写出去再退出：否则前端拿到的是「连接被重置」，用户以为更新失败，
    // 而实际上替换脚本已经在跑了。
    vigilrec_task::TaskSet::process_global().spawn("self-update-exit", async move {
        tokio::time::sleep(Duration::from_millis(RESTART_GRACE_MS)).await;
        tracing::warn!("自更新：替换脚本已启动，进程即将退出");
        std::process::exit(0);
    });

    Ok(Json(json!({
        "ok": true,
        "current": current,
        "latest": manifest.version,
        "platform": platform,
        "bytes": downloaded,
        "staged": staged.display().to_string(),
        "script": script.display().to_string(),
        "restarting": true,
    })))
}

/// 取当前版本（编译期注入，缺省 `0.1.0`）。
pub fn current_version() -> String {
    option_env!("CARGO_PKG_VERSION")
        .unwrap_or("0.1.0")
        .to_string()
}

/// 拉清单并解析。
async fn fetch_manifest(st: &AppState, url: &str) -> Result<UpdateManifest, String> {
    vigilrec_config::security::validate_outbound_url(url)
        .map_err(|e| format!("清单地址非法：{}", e.message()))?;
    let client = st.legs.client(vigilrec_net::ProxyLeg::Api);
    let headers: vigilrec_net::Headers = vec![("accept".into(), "application/json".into())];
    let resp = tokio::time::timeout(
        Duration::from_secs(MANIFEST_TIMEOUT_SECS),
        client.get(url, &headers),
    )
    .await
    .map_err(|_| format!("清单请求超时（{MANIFEST_TIMEOUT_SECS}s）"))?
    .map_err(|e| format!("清单请求失败：{e}"))?;
    if !resp.is_success() {
        return Err(format!("清单返回 HTTP {}", resp.status));
    }
    let text = resp.text().map_err(|e| format!("清单读取失败：{e}"))?;
    parse_manifest(&text)
}

/// 解析并校验清单。
///
/// 三条校验各自对应一类真实事故：
/// 1. `manifest_version` 不匹配 → 字段语义已变，硬解析会得到「版本号是 url」这种鬼东西；
/// 2. `assets` 为空 → 后续必然 `no_asset`，早报比晚报清楚；
/// 3. 任一产物的 `url`/`sha256` 非法 → **整个清单作废**，而不是跳过那一条：
///    清单是发布方签给自己看的，出现坏条目说明发布流程本身坏了。
pub fn parse_manifest(text: &str) -> Result<UpdateManifest, String> {
    let m: UpdateManifest =
        serde_json::from_str(text).map_err(|e| format!("清单不是合法 JSON：{e}"))?;
    if m.manifest_version != MANIFEST_VERSION {
        return Err(format!(
            "清单格式版本 {} 与支持的 {MANIFEST_VERSION} 不符",
            m.manifest_version
        ));
    }
    if m.version.trim().is_empty() {
        return Err("清单缺少 version".into());
    }
    if m.assets.is_empty() {
        return Err("清单 assets 为空".into());
    }
    for (platform, a) in &m.assets {
        vigilrec_config::security::validate_outbound_url(&a.url)
            .map_err(|e| format!("平台 {platform} 的下载地址非法：{}", e.message()))?;
        if !is_sha256_hex(&a.sha256) {
            return Err(format!("平台 {platform} 的 sha256 不是 64 位十六进制"));
        }
        if let Some(size) = a.size {
            if size == 0 || size > MAX_BINARY_BYTES {
                return Err(format!("平台 {platform} 的 size 越界：{size}"));
            }
        }
    }
    Ok(m)
}

/// 是否是 64 位小写十六进制。
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 比较两个版本号（点分十进制，缺失段按 0）。
///
/// 刻意不做完整 semver：本项目的版本号只有 `x.y.z`，而完整 semver 的
/// 预发布比较规则（`1.0.0-alpha < 1.0.0`）会让「本地 dev 构建」永远收不到更新。
pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let pa = version_parts(a);
    let pb = version_parts(b);
    let n = pa.len().max(pb.len());
    for i in 0..n {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            std::cmp::Ordering::Equal => continue,
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

fn version_parts(v: &str) -> Vec<u64> {
    v.trim()
        .trim_start_matches('v')
        .split(['.', '-', '+'])
        .map(|seg| {
            let digits: String = seg.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u64>().unwrap_or(0)
        })
        .collect()
}

/// 带进度的流式下载。
async fn download_to(st: &AppState, asset: &ManifestAsset, dest: &Path) -> Result<u64, String> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("创建暂存目录失败：{e}"))?;
    }
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| format!("创建暂存文件失败：{e}"))?;
    let client = st.legs.client(vigilrec_net::ProxyLeg::Api);
    let throttle = ProgressThrottle::new();
    let mut sink = FileSink {
        file: &mut file,
        slot: st.update.clone(),
        throttle: &throttle,
        written: 0,
        total: asset.size,
    };
    let head = tokio::time::timeout(
        Duration::from_secs(DOWNLOAD_TIMEOUT_SECS),
        client.get_stream(&asset.url, &vigilrec_net::Headers::new(), &mut sink),
    )
    .await
    .map_err(|_| format!("下载超时（{DOWNLOAD_TIMEOUT_SECS}s）"))?
    .map_err(|e| format!("下载失败：{e}"))?;
    if !(200..300).contains(&head.status) {
        return Err(format!("下载返回 HTTP {}", head.status));
    }
    let written = sink.written;
    if let Some(size) = asset.size {
        if written != size {
            return Err(format!("下载字节数 {written} 与清单 {size} 不符"));
        }
    }
    if written == 0 {
        return Err("下载到 0 字节".into());
    }
    if written > MAX_BINARY_BYTES {
        return Err(format!("产物 {written} 字节，超过上限 {MAX_BINARY_BYTES}"));
    }
    {
        use tokio::io::AsyncWriteExt;
        file.flush().await.map_err(|e| format!("落盘失败：{e}"))?;
    }
    file.sync_all()
        .await
        .map_err(|e| format!("fsync 失败：{e}"))?;
    Ok(written)
}

struct FileSink<'a> {
    file: &'a mut tokio::fs::File,
    slot: Arc<UpdateSlot>,
    throttle: &'a ProgressThrottle,
    written: u64,
    total: Option<u64>,
}

#[async_trait::async_trait]
impl vigilrec_net::ChunkSink for FileSink<'_> {
    async fn chunk(&mut self, data: &[u8]) -> Result<(), vigilrec_net::NetError> {
        use tokio::io::AsyncWriteExt;
        self.file
            .write_all(data)
            .await
            .map_err(|e| vigilrec_net::NetError::Decode(format!("写暂存文件失败：{e}")))?;
        self.written += data.len() as u64;
        let p = UpdateProgress::downloading(self.written, self.total);
        let now = i64::try_from(vigilrec_config::obs::now_wall_ms()).unwrap_or(0);
        if self.throttle.should_emit(now, &p) {
            self.slot.publish(p);
        }
        Ok(())
    }
}

/// 起替换脚本（脱离父进程）。
fn spawn_replacer(script: &Path) -> Result<(), UpdateError> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.arg("/C").arg(script);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = std::process::Command::new("sh");
        c.arg(script);
        c
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| UpdateError::Spawn(e.to_string()))
}

fn describe_update_error(e: &UpdateError) -> String {
    e.to_string()
}

/// 暂存目录（诊断用，与 [`replace_update`] 里算的一致）。
pub fn staging_dir_for(exe: &Path) -> PathBuf {
    exe.parent()
        .map(|p| p.join(".update"))
        .unwrap_or_else(|| std::env::temp_dir().join("vigilrec-update"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn manifest_json() -> String {
        json!({
            "manifest_version": MANIFEST_VERSION,
            "version": "0.2.0",
            "notes": "修复若干问题",
            "published_at": "2026-01-01T00:00:00Z",
            "assets": {
                "linux-x86_64": {
                    "url": "https://example.com/vigilrecd-linux-x86_64",
                    "sha256": "a".repeat(64),
                    "size": 12345
                }
            }
        })
        .to_string()
    }

    #[test]
    fn manifest_parses_and_validates() {
        let m = parse_manifest(&manifest_json()).unwrap();
        assert_eq!(m.version, "0.2.0");
        assert_eq!(m.assets.len(), 1);
        assert!(m.assets.contains_key("linux-x86_64"));
    }

    #[test]
    fn manifest_version_mismatch_is_rejected() {
        let bad = manifest_json().replace(
            &format!("\"manifest_version\":{MANIFEST_VERSION}"),
            "\"manifest_version\":99",
        );
        let e = parse_manifest(&bad).unwrap_err();
        assert!(e.contains("格式版本"), "{e}");
    }

    #[test]
    fn manifest_rejects_bad_url_and_hash() {
        let bad_url = manifest_json().replace("https://example.com/", "file:///");
        assert!(parse_manifest(&bad_url).is_err());
        let bad_hash = manifest_json().replace(&"a".repeat(64), "nothex");
        assert!(parse_manifest(&bad_hash).is_err());
        let short_hash = manifest_json().replace(&"a".repeat(64), &"a".repeat(63));
        assert!(parse_manifest(&short_hash).is_err());
    }

    #[test]
    fn manifest_rejects_empty_assets_and_zero_size() {
        let empty = json!({
            "manifest_version": MANIFEST_VERSION,
            "version": "0.2.0",
            "assets": {}
        })
        .to_string();
        assert!(parse_manifest(&empty).is_err());
        let zero = manifest_json().replace("\"size\":12345", "\"size\":0");
        assert!(parse_manifest(&zero).is_err());
        let huge = manifest_json().replace("\"size\":12345", "\"size\":999999999999");
        assert!(parse_manifest(&huge).is_err());
    }

    #[test]
    fn version_compare_handles_missing_segments() {
        use std::cmp::Ordering::*;
        assert_eq!(compare_versions("0.2.0", "0.1.9"), Greater);
        assert_eq!(compare_versions("0.1", "0.1.0"), Equal);
        assert_eq!(compare_versions("v0.1.0", "0.1.0"), Equal);
        // 按段比而不是按字典序：`0.9.0` 必须小于 `0.10.0`。
        assert_eq!(compare_versions("0.9.0", "0.10.0"), Less);
        assert_eq!(compare_versions("1.0.0", "0.10.0"), Greater);
        // 预发布后缀不参与比较：dev 构建不该永远收不到更新。
        assert_eq!(compare_versions("0.1.0-dev", "0.1.0"), Equal);
    }

    #[test]
    fn sha256_shape_is_strict() {
        assert!(is_sha256_hex(&"0".repeat(64)));
        assert!(!is_sha256_hex(&"0".repeat(63)));
        assert!(!is_sha256_hex(&"g".repeat(64)));
        assert!(!is_sha256_hex(""));
    }

    #[test]
    fn update_slot_keeps_latest_only() {
        let slot = UpdateSlot::new();
        let base = slot.latest_seq();
        assert!(slot.take_after(base).is_none());
        slot.publish(UpdateProgress::downloading(10, Some(100)));
        slot.publish(UpdateProgress::downloading(20, Some(100)));
        let (seq, p) = slot.take_after(base).unwrap();
        assert_eq!(p.downloaded, 20, "只保留最新值");
        assert!(seq > base);
        // 同一序号不重复取。
        assert!(slot.take_after(seq).is_none());
        slot.clear();
        assert!(slot.take_after(seq).is_none(), "清空后不再有进度");
        assert!(slot.current().is_none());
    }

    #[test]
    fn staging_dir_sits_next_to_the_binary() {
        // 必须与目标同目录：跨文件系统的 `mv` 会退化成「复制 + 删源」，
        // 中途断电就留下半个二进制。
        let d = staging_dir_for(Path::new("/opt/vigilrec/vigilrecd"));
        assert_eq!(d, Path::new("/opt/vigilrec/.update"));
    }

    #[test]
    fn current_version_is_not_empty() {
        assert!(!current_version().is_empty());
        assert!(compare_versions(&current_version(), "0.0.0") == std::cmp::Ordering::Greater);
    }
}
