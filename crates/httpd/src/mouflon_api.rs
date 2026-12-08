//! MOUFLON 密钥表 API（`docs/2-分层设计/06-L1适配器扩展规范.md` §6.3）。
//!
//! 四个端点：
//!
//! - `GET    /api/mouflon`：Worker 配置（`worker_url` / `auth_token` / `sync_interval`）
//!   + 密钥表概况（条数 / 内置条数 / 有无 keystream）。
//! - `GET    /api/mouflon/keys`：完整密钥表（`pkey` / `pdkey` / `has_keystream` / `builtin`）。
//! - `POST   /api/mouflon/keys`：手动新增或覆盖一条 `pkey → pdkey`。
//! - `DELETE /api/mouflon/keys/{pkey}`：删一条。
//! - `POST   /api/mouflon/sync`：立刻拉一次 Worker，回本次新增条数。
//!
//! # 为什么必须走 API 而不是只改 `config.yml`
//!
//! `config.yml` 里只有 `mouflon.{worker_url, auth_token, sync_interval}` 三个键，
//! **没有密钥表本体**——密钥表在进程内存里（`Engine::mouflon`），启动时由
//! `initial_keys()` 灌 4 条内置兜底，之后靠 Worker 同步补缺。这意味着：
//!
//! 1. 用户从浏览器控制台抠到一条新 `pkey/pdkey` 时，没有地方能写进去；
//! 2. Worker 配好了也看不到「现在到底有几条密钥、哪些是内置的」；
//! 3. 换 pkey 后旧条目会一直「匹配成功但解不开」，用户无法手动清掉。
//!
//! 参考实现（`refs/girlcams/app/internal/live/mouflon.go:138-209` 对应的旧前端
//! `PlatformConfigModal.vue:181-235`）就是靠一组 `/api/mouflon/*` 端点解决这三件事。
//!
//! # 为什么 `pdkey` 不脱敏
//!
//! 脱敏是接入层的职责，而这里的判据是「这条密钥是不是内置的」「有没有 keystream」。
//! 把 `pdkey` 遮成 `***` 之后，用户复制回去做交叉验证就没法用了；且 `pdkey` 本身
//! 是**解密密钥**而不是登录凭据——泄漏它的危害是「别人也能解 Stripchat 的分片」，
//! 而那个 pkey 本来就是公开在 m3u8 里的。真正需要遮的是 `mouflon.auth_token`
//! （Worker 的 Bearer），那条由 `crates/config/src/mask.rs:61` 负责。

use axum::extract::{Path, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use std::sync::Arc;

use crate::app::AppState;
use crate::error::{ApiError, ApiResult};

/// 一条密钥的对外视图。
#[derive(Debug, Clone, Serialize)]
pub struct KeyView {
    /// 分片 URL 里的 `pkey`。
    pub pkey: String,
    /// `pdkey` 原文；只有 keystream 时为 `null`。
    pub pdkey: Option<String>,
    /// 是否已有恢复出的 keystream（优先于 `sha256(pdkey)`）。
    pub has_keystream: bool,
    /// 是否出厂内置条目。
    pub builtin: bool,
}

/// `GET /api/mouflon` 的响应。
#[derive(Debug, Clone, Serialize)]
pub struct MouflonView {
    /// Worker 地址；空串表示只用内置表。
    pub worker_url: String,
    /// 是否配了 Worker 鉴权 token（**不回显原文**）。
    pub has_auth_token: bool,
    /// 周期同步间隔（秒，`<= 0` 表示只在启动时同步一次）。
    pub sync_interval: i64,
    /// 密钥表总条数。
    pub keys: usize,
    /// 其中出厂内置的条数。
    pub builtin: usize,
    /// 其中带 keystream 的条数。
    pub with_keystream: usize,
}

/// `POST /api/mouflon/keys` 的请求体。
#[derive(Debug, Clone, Deserialize)]
pub struct KeyInput {
    /// `pkey`。
    pub pkey: String,
    /// `pdkey`；与 `keystream` 至少给一个。
    #[serde(default)]
    pub pdkey: Option<String>,
    /// 已恢复的 keystream（十六进制）；给了就优先于 `pdkey`。
    #[serde(default)]
    pub keystream: Option<String>,
}

/// `POST /api/mouflon/sync` 的响应。
#[derive(Debug, Clone, Serialize)]
pub struct SyncReply {
    /// 本次新增条数（0 表示本地已是最全）。
    pub added: usize,
    /// 合并后总条数。
    pub total: usize,
}

/// 挂载路由。
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/mouflon", get(get_mouflon))
        .route("/api/mouflon/keys", get(list_keys).post(add_key))
        .route("/api/mouflon/keys/{pkey}", delete(remove_key))
        .route("/api/mouflon/sync", post(sync_now))
}

/// `GET /api/mouflon`
async fn get_mouflon(State(st): State<Arc<AppState>>) -> ApiResult<Json<MouflonView>> {
    let keys = st.mouflon_keys()?;
    let cfg = st.config.store().load_full();
    Ok(Json(MouflonView {
        worker_url: cfg.mouflon.worker_url.clone(),
        has_auth_token: !cfg.mouflon.auth_token.trim().is_empty(),
        sync_interval: cfg.mouflon.sync_interval,
        keys: keys.len(),
        builtin: keys.iter().filter(|e| e.builtin).count(),
        with_keystream: keys.iter().filter(|e| e.has_keystream).count(),
    }))
}

/// `GET /api/mouflon/keys`
async fn list_keys(State(st): State<Arc<AppState>>) -> ApiResult<Json<Vec<KeyView>>> {
    let keys = st.mouflon_keys()?;
    Ok(Json(
        keys.into_iter()
            .map(|e| KeyView {
                pkey: e.pkey,
                pdkey: e.pdkey,
                has_keystream: e.has_keystream,
                builtin: e.builtin,
            })
            .collect(),
    ))
}

/// `POST /api/mouflon/keys`
///
/// 语义是**覆盖写**而不是「只在缺失时补」：用户手动贴一条同 pkey 的新 pdkey，
/// 意图就是「用我这条」，走 `merge_missing` 会被静默忽略（本地已有就不覆盖），
/// 表现为「点了添加但表没变」。
async fn add_key(
    State(st): State<Arc<AppState>>,
    Json(input): Json<KeyInput>,
) -> ApiResult<Json<KeyView>> {
    let pkey = input.pkey.trim().to_string();
    if pkey.is_empty() {
        return Err(ApiError::bad_request("bad_request", "pkey 不能为空"));
    }
    let pdkey = input
        .pdkey
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let keystream = input
        .keystream
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if pdkey.is_none() && keystream.is_none() {
        return Err(ApiError::bad_request(
            "bad_request",
            "pdkey 与 keystream 至少要给一个",
        ));
    }
    st.mouflon_insert(&pkey, pdkey.as_deref(), keystream.as_deref())?;
    Ok(Json(KeyView {
        pkey: pkey.clone(),
        pdkey,
        has_keystream: st
            .mouflon_keys()?
            .iter()
            .any(|e| e.pkey == pkey && e.has_keystream),
        builtin: vigilrec_media::BUILTIN_PKEYS.contains(&pkey.as_str()),
    }))
}

/// `DELETE /api/mouflon/keys/{pkey}`
async fn remove_key(
    State(st): State<Arc<AppState>>,
    Path(pkey): Path<String>,
) -> ApiResult<Json<Value>> {
    let removed = st.mouflon_remove(&pkey)?;
    if !removed {
        return Err(ApiError::not_found(format!("密钥表中没有 pkey `{pkey}`")));
    }
    Ok(Json(Value::String(pkey)))
}

/// `POST /api/mouflon/sync`
async fn sync_now(State(st): State<Arc<AppState>>) -> ApiResult<Json<SyncReply>> {
    let added = st.mouflon_sync().await?;
    Ok(Json(SyncReply {
        added,
        total: st.mouflon_keys()?.len(),
    }))
}
