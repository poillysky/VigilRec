//! 房间 API（`docs/1-架构/04-数据模型与API契约.md` §3 `/api/rooms*`）。
//!
//! # 为什么房间没有自增主键
//!
//! `room_id = blake3(归一化 live_url)[..32]`（`vigilrec_state::models::room_id_for`）。
//! 自增 id 会在「删掉再重新加同一个房间」时换号，导致历史 session/artifact 挂在
//! 一个已经没人认识的 id 上；URL 派生的 id 天然幂等，用户改回原 URL 就接回历史。
//!
//! # 为什么 POST 是幂等的
//!
//! 前端「添加房间」按钮在弱网下会被点两次。按 URL 去重后第二次只更新已有记录，
//! 不新建——否则列表里会出现两个一模一样的房间，各自被调度一次，同一场直播被录两遍。

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::app::{AgoraSignTestResult, AppState, RoomPrecheck, RoomRuntimeView, StreamPlanTag};
use crate::error::{codes, ApiError, ApiResult};
use crate::state::{FieldUpdate, PlatformView, RoomView, UpdateError};
use vigilrec_contract::RoomPhase;

/// 房间对外对象（契约 §3.2）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomObject {
    /// 稳定 id。
    pub id: String,
    /// 原始直播间 URL。
    pub live_url: String,
    /// 平台。
    pub platform: String,
    /// 域 Profile。
    pub profile: Option<String>,
    /// 是否参与定时探测。
    pub enabled: bool,
    /// 是否重点房间。
    pub important: bool,
    /// 展示名。
    pub name: String,
    /// 历史主播名（不含当前名，最近使用的在末尾）。
    pub host_aliases: Vec<String>,
    /// 运行态（只读派生）。
    pub runtime: RoomRuntimeView,
}

/// 新建/更新房间的请求体。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RoomInput {
    /// 直播间 URL。
    pub url: Option<String>,
    /// 平台（省略则按 URL 自动识别）。
    pub platform: Option<String>,
    /// 展示名。
    pub name: Option<String>,
    /// 是否启用。
    pub enabled: Option<bool>,
    /// 是否重点。
    pub important: Option<bool>,
    /// 域 Profile（空串 = 清除）。
    pub profile: Option<String>,
    /// 封面原图 URL（**仅创建时生效**）。
    ///
    /// 添加弹窗刚探测过该房间，封面地址现成；带过来可直接播种运行态，列表无需
    /// 等下一轮后台探测就能显示。图片本身由 `/api/cover` 按 URL 落盘缓存。
    /// 更新接口忽略该字段（运行态封面由探测回填，不走配置）。
    pub cover: Option<String>,
    /// 主播名（**仅创建时生效**）。
    ///
    /// 添加弹窗刚探测过或来自子平台房间列表，直接播种运行态；否则列表在首轮
    /// 后台探测前只能显示房间 id 前 8 位做占位（表现为「主播」是乱码串）。
    pub host_name: Option<String>,
    /// 房间标题（**仅创建时生效**），作用同上。
    pub room_name: Option<String>,
    /// 直播状态（**仅创建时生效**，取 `LiveStatus::as_str()` 口径）。
    pub live_status: Option<String>,
}

/// 房间列表响应。
#[derive(Debug, Clone, Serialize)]
pub struct RoomList {
    /// 房间。
    pub rooms: Vec<RoomObject>,
    /// 配置版本（前端据此做乐观锁）。
    pub version: u64,
}

/// 组装路由。
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/rooms", get(list_rooms).post(create_room))
        .route("/api/rooms/batch", post(create_room_batch))
        .route(
            "/api/rooms/{id}",
            get(get_room)
                .put(update_room)
                .patch(patch_room)
                .delete(delete_room),
        )
        .route("/api/rooms/{id}/start", post(start_room))
        .route("/api/rooms/{id}/arm", post(arm_room))
        .route("/api/rooms/{id}/stop", post(stop_room))
        .route("/api/rooms/{id}/probe", post(probe_room))
        .route("/api/rooms/{id}/sessions", get(room_sessions))
        .route("/api/rooms/{id}/artifacts", get(room_artifacts))
        .route("/api/platforms", get(list_platforms))
        .route("/api/platforms/{id}", get(get_platform))
        .route("/api/platforms/{id}/test", post(test_platform))
        .route("/api/agora/sign_test", post(agora_sign_test))
}

/// 半糖签名自检请求（`POST /api/agora/sign_test`）。
#[derive(Debug, Default, Deserialize)]
pub struct AgoraSignTestInput {
    /// 频道；省略/空串 = 取半糖在线列表第一个房间的真实频道。
    pub channel: Option<String>,
    /// uid；省略/空串表示由身份文件补全。
    pub uid: Option<String>,
}

/// `POST /api/agora/sign_test`：用多彩游客身份（`duocai_agora`）现场签发一次 token。
///
/// 不传频道时走真实房间（半糖在线列表第一个），这样自检覆盖的不仅是签名器，
/// 还有「列表 → 房间详情 → real_room_id」这段真实取频道链路。
/// 返回体刻意不含 token 本体（见 [`AgoraSignTestResult`] 的文档）。
async fn agora_sign_test(
    State(st): State<Arc<AppState>>,
    Json(body): Json<AgoraSignTestInput>,
) -> ApiResult<Json<AgoraSignTestResult>> {
    let channel = body.channel.unwrap_or_default();
    let uid = body.uid.unwrap_or_default();
    let out = st.control.agora_sign_test(channel.trim(), &uid).await?;
    Ok(Json(out))
}

/// 把配置里的一个房间投影成对外对象。
/// 把配置里的房间清单同步进 redb `rooms` 表。
///
/// 只更新配置派生字段；主播名/标题/封面/上次状态/统计保留（见 `Repo::sync_rooms`）。
fn sync_room_records(st: &AppState, cfg: &vigilrec_config::Config) {
    let Some(repo) = &st.repo else {
        return;
    };
    if let Err(e) = repo.sync_rooms(&cfg.rooms, vigilrec_config::clock::wall_ms()) {
        tracing::warn!(error = %e, "同步房间元数据表失败");
    }
}

pub fn room_object(st: &AppState, id: &str, r: &vigilrec_config::RoomConfig) -> RoomObject {
    RoomObject {
        id: id.to_string(),
        live_url: r.url.clone(),
        platform: r.platform.clone(),
        profile: r.profile.clone().filter(|p| !p.trim().is_empty()),
        enabled: r.is_enabled(),
        important: r.important,
        name: r.name.clone(),
        host_aliases: st.runtime.host_aliases(id),
        runtime: st.runtime.get(id),
    }
}

/// 找出配置里某个 id 的房间下标。
///
/// **必须全表扫**：`room_id` 是 URL 派生的 hash，配置里没有这一列，只能现算。
/// 房间量级是「几十到几百」，一次遍历微秒级；为此维护一张 id→下标的索引，
/// 会在每次房间增删/改 URL 时各加一处同步点，漏一处就是「点编辑改到了别的房间」。
pub fn find_room_index(cfg: &vigilrec_config::Config, id: &str) -> Option<usize> {
    cfg.rooms
        .iter()
        .position(|r| vigilrec_state::models::room_id_for(&r.url) == id)
}

/// 校验 URL 形状。
pub fn validate_url(raw: &str) -> Result<String, ApiError> {
    vigilrec_sources::room_url::validate_url(raw)
        .map_err(|msg| ApiError::bad_request(codes::ROOM_BAD_URL, msg))
}

fn is_known_live_status(s: &str) -> bool {
    matches!(
        s,
        "live"
            | "offline"
            | "private"
            | "virtual_private"
            | "p2p"
            | "group_show"
            | "ticket"
            | "point"
            | "per_minute"
            | "stalled"
            | "idle"
            | "long_offline"
            | "not_found"
            | "rate_limited"
            | "restricted"
            | "blocked"
            | "auth_required"
            | "unsupported"
            | "unknown"
    )
}

/// 把用户输入的「房间地址」规范成可落库的规范串。
///
/// 用户可能填的东西分三类：
/// 1. 完整 http/https 直播间链接 → 照旧 `validate_url`；
/// 2. 平台裸房间号 / 主播名（如抖音 `60829777`、stripchat `alice`）→ 保留原样，
///    由适配器自己的 `web_rid` / `sc_username` 解析（它们本就接受裸串）；
/// 3. 自定义 scheme（如鲍鱼 `449/12345` 或 `baoyu://449/12345`）→ 保留原样。
///
/// 唯一例外：`generic`（通用直链）没有适配器的裸串解析，必须是真 http/https URL，
/// 否则播放时会拿一个不是链接的串去打流。所以 generic 仍强制 `validate_url`。
pub fn normalize_room_url(platform: &str, raw: &str) -> Result<String, ApiError> {
    vigilrec_sources::room_url::normalize_room_url(platform, raw)
        .map_err(|msg| ApiError::bad_request(codes::ROOM_BAD_URL, msg))
}

/// 按 URL 推断平台（未识别返回 `generic`）。
pub fn detect_platform(url: &str) -> String {
    vigilrec_sources::room_url::detect_platform(url)
}

/// 新建房间的平台归属（Q2 统一规则）。
fn resolve_create_platform(explicit: Option<&str>, raw_url: &str) -> String {
    vigilrec_sources::room_url::resolve_create_platform(explicit, raw_url)
}

// ------------------------------------------------------------------ 列表

/// `GET /api/rooms`
async fn list_rooms(State(st): State<Arc<AppState>>) -> Json<RoomList> {
    let cfg = st.config.store().load_full();
    let rooms = cfg
        .rooms
        .iter()
        .map(|r| room_object(&st, &vigilrec_state::models::room_id_for(&r.url), r))
        .collect();
    Json(RoomList {
        rooms,
        version: st.config.version(),
    })
}

/// `GET /api/rooms/{id}`
async fn get_room(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<RoomObject>> {
    let cfg = st.config.store().load_full();
    let idx = find_room_index(&cfg, &id)
        .ok_or_else(|| ApiError::not_found(format!("房间不存在：{id}")))?;
    Ok(Json(room_object(&st, &id, &cfg.rooms[idx])))
}

// ------------------------------------------------------------ 新建/更新

/// 平台是否已知：能力矩阵（内置 14 个）+ 平台插件（内置清单或本地更新版本）。
fn platform_known(st: &AppState, id: &str) -> bool {
    vigilrec_sources::capability::find(id).is_some()
        || st.plugins.as_ref().is_some_and(|p| p.find(id).is_some())
        || vigilrec_sources::plugin::global_known(id)
}

/// `POST /api/rooms`
async fn create_room(
    State(st): State<Arc<AppState>>,
    Json(input): Json<RoomInput>,
) -> ApiResult<Json<RoomObject>> {
    let raw_url = input.url.as_deref().unwrap_or("");
    // 平台归属规则（Q2）：完整 URL 自动识别优先，显式平台只兜底裸 ID / 未识别链接。
    let platform = resolve_create_platform(input.platform.as_deref(), raw_url);
    let url = normalize_room_url(&platform, raw_url)?;
    let id = vigilrec_state::models::room_id_for(&url);
    let known = platform_known(&st, &platform);
    if !known {
        return Err(ApiError::bad_request(
            codes::ROOM_UNKNOWN_PLATFORM,
            format!("未知平台：{platform}"),
        ));
    }

    // 添加前的一次性预校验（当前只有 Stripchat 具备）：上游**精确**回答
    // 「该用户不存在」才拒绝添加；网络/限流/5xx 一律放行——挡在门外比加错更糟。
    let confirmed_source_id = match st.precheck_room(&platform, &url).await? {
        RoomPrecheck::Missing => {
            return Err(ApiError::bad_request(
                codes::STRIPCHAT_USER_NOT_FOUND,
                format!("Stripchat 上不存在这个主播：{url}"),
            ));
        }
        RoomPrecheck::Confirmed(id) => Some(id),
        RoomPrecheck::Skipped => None,
    };

    let mut created_id = String::new();
    let mut existed = false;
    st.config.mutate(|cfg| {
        if let Some(existing) = cfg.rooms.iter_mut().find(|r| r.url == url) {
            existed = true;
            // 幂等：已存在则只补用户显式给的非空字段。
            if let Some(n) = input.name.as_deref().filter(|s| !s.trim().is_empty()) {
                existing.name = n.trim().to_string();
            }
            if let Some(e) = input.enabled {
                existing.enabled = Some(e);
            }
            if let Some(i) = input.important {
                existing.important = i;
            }
            if let Some(p) = input.profile.as_deref() {
                existing.profile = non_empty(p);
            }
            created_id = vigilrec_state::models::room_id_for(&existing.url);
            return Ok(true);
        }
        cfg.rooms.push(vigilrec_config::RoomConfig {
            platform,
            url: url.clone(),
            name: input.name.as_deref().unwrap_or("").trim().to_string(),
            enabled: input.enabled,
            important: input.important.unwrap_or(false),
            profile: input.profile.as_deref().and_then(non_empty),
        });
        created_id = id.clone();
        Ok(true)
    })?;

    let cfg = st.config.store().load_full();
    sync_room_records(&st, &cfg);
    seed_room_after_create(&st, &created_id, existed, &input, confirmed_source_id).await;
    let idx = find_room_index(&cfg, &created_id)
        .ok_or_else(|| ApiError::internal("房间写入后找不到，配置可能被并发替换"))?;
    Ok(Json(room_object(&st, &created_id, &cfg.rooms[idx])))
}

/// 新建（或幂等命中）之后的运行态播种与善后，`create_room` 与 `create_room_batch` 共用。
async fn seed_room_after_create(
    st: &Arc<AppState>,
    id: &str,
    existed: bool,
    input: &RoomInput,
    confirmed_source_id: Option<String>,
) {
    // 预校验拿到的内部 ID 立刻进运行态：本轮之后的探测（含 `known_source_id`）
    // 都走 v2 按 ID 查询，主播改名也能跟随；落库由 `RuntimeRegistry::remember`
    // 在下一轮同步时写入 redb `rooms.source_model_id`。
    if let Some(mid) = confirmed_source_id {
        st.runtime.update(id, |v| {
            v.source_model_id = Some(mid);
        });
    }
    // 新加房间默认未武装（对齐参考实现）：显式解除一次武装，清掉同 URL 旧房间
    // 可能残留的武装状态——否则「删掉再添加」会带着旧武装立刻开录，表现为
    // 「刚添加就一瞬间变成录制中」。已存在的房间不动（幂等添加不应打断录制）。
    if !existed {
        let _ = st.control.stop(id).await;
    }
    // 播种封面：添加弹窗刚探测到的封面直接写进运行态，列表立刻能显示，不必
    // 等下一轮后台探测。接受 http(s) 外站封面，以及多彩私有封面伪 URL
    // （`duocai-img://`，由 `/api/cover` 直连 7955 取图解密），避免把奇怪 scheme 存进运行态。
    if let Some(cover) = input.cover.as_deref().map(str::trim).filter(|c| {
        c.starts_with("http://") || c.starts_with("https://") || c.starts_with("duocai-img://")
    }) {
        st.runtime.update(id, |v| {
            v.cover = Some(cover.to_string());
        });
        // 添加即预热：后台把封面取下来落盘，列表第一次渲染就走本地缓存，
        // 不依赖「先渲染再取图」那一拍（代理慢时那一拍可能几秒甚至空白）。
        crate::cover_cache::warm_cover(st.clone(), cover.to_string());
    }
    // 播种主播名/标题/在线状态：添加弹窗刚刚探测过（或来自子平台房间列表），
    // 直接写运行态，列表首次渲染就是真实信息，不必等下一轮后台探测。
    let host_seed = input
        .host_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let room_seed = input
        .room_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let status_seed = input
        .live_status
        .as_deref()
        .map(str::trim)
        .filter(|s| is_known_live_status(s));
    if host_seed.is_some() || room_seed.is_some() || status_seed.is_some() {
        st.runtime.update(id, |v| {
            if let Some(h) = host_seed {
                v.host_name = h.to_string();
            }
            if let Some(t) = room_seed {
                v.room_name = t.to_string();
            }
            if let Some(s) = status_seed {
                v.live_status = s.to_string();
            }
        });
    }
    // 非 UI 客户端（没带种子）新增房间：后台补一次探测，几秒内自动补齐信息。
    if !existed && host_seed.is_none() && room_seed.is_none() && status_seed.is_none() {
        let st2 = st.clone();
        let probe_id = id.to_string();
        vigilrec_task::TaskSet::process_global().spawn("room-probe", async move {
            let _ = st2.control.probe(&probe_id).await;
        });
    }
}

/// `POST /api/rooms/batch` 的请求体。
#[derive(Debug, Default, Deserialize)]
pub struct RoomBatchInput {
    /// 待添加的房间，逐条语义与 `POST /api/rooms` 相同。
    pub items: Vec<RoomInput>,
}

/// 批量添加里逐条失败的原因。
#[derive(Debug, Serialize)]
pub struct RoomBatchError {
    /// 对应 `items` 的下标。
    pub index: usize,
    /// 错误码（与 `ApiError::code` 同口径）。
    pub code: String,
    /// 可读原因。
    pub message: String,
}

/// 批量添加响应。
#[derive(Debug, Serialize)]
pub struct RoomBatchOutcome {
    /// 成功的房间（按 `items` 顺序）。
    pub rooms: Vec<RoomObject>,
    /// 逐条失败原因（按 `index` 升序）。
    pub errors: Vec<RoomBatchError>,
}

/// 批量添加内部：已通过归一化/平台校验、待写入的一条。
struct PreparedRoom {
    input: RoomInput,
    platform: String,
    url: String,
    id: String,
    confirmed_source_id: Option<String>,
}

/// `POST /api/rooms/batch`：一次请求添加多个房间。
///
/// 与逐条 `POST /api/rooms` 等价（同样的归一化 / 已知平台 / precheck / 幂等 upsert），
/// 区别在于**整批只做一次 `config.mutate`**：逐条调用每条都要克隆整份配置并整份
/// 落盘一次（候选列表全选 178 条 = 178 次保存，NAS 上还反复撞 rename EBUSY），
/// 批量接口只落盘一次。单条校验失败只记进 `errors`，不影响其余条目。
async fn create_room_batch(
    State(st): State<Arc<AppState>>,
    Json(body): Json<RoomBatchInput>,
) -> ApiResult<Json<RoomBatchOutcome>> {
    let mut errors: Vec<RoomBatchError> = Vec::new();
    let mut prepared: Vec<PreparedRoom> = Vec::new();

    for (index, input) in body.items.into_iter().enumerate() {
        let raw_url = input.url.clone().unwrap_or_default();
        // 与 create_room 同一套：完整 URL 自动识别优先，显式平台只兜底裸 ID。
        let platform = resolve_create_platform(input.platform.as_deref(), &raw_url);
        let url = match normalize_room_url(&platform, &raw_url) {
            Ok(u) => u,
            Err(e) => {
                errors.push(RoomBatchError {
                    index,
                    code: e.code,
                    message: e.message,
                });
                continue;
            }
        };
        let known = platform_known(&st, &platform);
        if !known {
            errors.push(RoomBatchError {
                index,
                code: codes::ROOM_UNKNOWN_PLATFORM.to_string(),
                message: format!("未知平台：{platform}"),
            });
            continue;
        }
        let confirmed_source_id = match st.precheck_room(&platform, &url).await {
            Ok(RoomPrecheck::Missing) => {
                errors.push(RoomBatchError {
                    index,
                    code: codes::STRIPCHAT_USER_NOT_FOUND.to_string(),
                    message: format!("Stripchat 上不存在这个主播：{url}"),
                });
                continue;
            }
            Ok(RoomPrecheck::Confirmed(id)) => Some(id),
            Ok(RoomPrecheck::Skipped) => None,
            Err(e) => {
                errors.push(RoomBatchError {
                    index,
                    code: e.code,
                    message: e.message,
                });
                continue;
            }
        };
        let id = vigilrec_state::models::room_id_for(&url);
        prepared.push(PreparedRoom {
            input,
            platform,
            url,
            id,
            confirmed_source_id,
        });
    }

    let mut upserted: Vec<(String, bool)> = Vec::with_capacity(prepared.len());
    if !prepared.is_empty() {
        st.config.mutate(|cfg| {
            for p in &prepared {
                if let Some(existing) = cfg.rooms.iter_mut().find(|r| r.url == p.url) {
                    // 幂等：已存在则只补用户显式给的非空字段（同 POST /api/rooms）。
                    if let Some(n) = p.input.name.as_deref().filter(|s| !s.trim().is_empty()) {
                        existing.name = n.trim().to_string();
                    }
                    if let Some(e) = p.input.enabled {
                        existing.enabled = Some(e);
                    }
                    if let Some(i) = p.input.important {
                        existing.important = i;
                    }
                    if let Some(pf) = p.input.profile.as_deref() {
                        existing.profile = non_empty(pf);
                    }
                    let eid = vigilrec_state::models::room_id_for(&existing.url);
                    upserted.push((eid, true));
                } else {
                    cfg.rooms.push(vigilrec_config::RoomConfig {
                        platform: p.platform.clone(),
                        url: p.url.clone(),
                        name: p.input.name.as_deref().unwrap_or("").trim().to_string(),
                        enabled: p.input.enabled,
                        important: p.input.important.unwrap_or(false),
                        profile: p.input.profile.as_deref().and_then(non_empty),
                    });
                    upserted.push((p.id.clone(), false));
                }
            }
            Ok(true)
        })?;
    }

    let cfg = st.config.store().load_full();
    sync_room_records(&st, &cfg);

    let mut rooms = Vec::with_capacity(upserted.len());
    for (p, (id, existed)) in prepared.iter().zip(upserted.iter()) {
        seed_room_after_create(&st, id, *existed, &p.input, p.confirmed_source_id.clone()).await;
        let idx = find_room_index(&cfg, id)
            .ok_or_else(|| ApiError::internal("房间写入后找不到，配置可能被并发替换"))?;
        rooms.push(room_object(&st, id, &cfg.rooms[idx]));
    }
    errors.sort_by_key(|e| e.index);
    Ok(Json(RoomBatchOutcome { rooms, errors }))
}

/// `PUT /api/rooms/{id}`：整对象替换（未给字段回默认值）。
async fn update_room(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(input): Json<RoomInput>,
) -> ApiResult<Json<RoomObject>> {
    apply_room_update(st, id, input, true).await
}

/// `PATCH /api/rooms/{id}`：单字段原子更新（`04§3.7`）或整对象局部更新。
///
/// # 两种 body 形态
/// - `{"field":"important","value":true,"version":3}`：单字段更新，走
///   [`crate::state::ConfigEditor::update`] 的 version 乐观锁，与 `PUT /api/config`
///   同语义；版本不符返回 409 `config.version_conflict`（detail 含 submitted/current）。
/// - 其它（顶层无 `field`+`value`）：兼容旧行为，只改 body 里给出的字段。
///
/// `field` 是房间内字段名（`enabled`/`important`/`name`/`profile`），handler 拼成
/// `rooms[idx].<field>` 完整路径再交给 `ConfigEditor::update`——房间侧因此复用
/// 同一套乐观锁/校验/落盘/取号，无需另写一份等价实现。
async fn patch_room(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<RoomObject>> {
    // 判据与 app::parse_field_update 一致：顶层同时含 field+value 才算单字段更新，
    // 避免手写 `{"field":"x"}`（漏 value）被误判、得到莫名的 400。
    let is_field_update = body
        .as_object()
        .map(|o| o.contains_key("field") && o.contains_key("value"))
        .unwrap_or(false);
    if is_field_update {
        let out = patch_room_field(&st, &id, &body)?;
        // 关闭监控（enabled=false）时同步解除武装：否则重新启用后会带着旧武装
        // 自动开录（参考实现同样在 enabled=false 时 set_armed(false)）。
        if !out.0.enabled {
            let _ = st.control.stop(&id).await;
        }
        return Ok(out);
    }
    let input: RoomInput = serde_json::from_value(body)
        .map_err(|e| ApiError::bad_request(codes::ROOM_BAD_VALUE, format!("房间参数非法：{e}")))?;
    apply_room_update(st, id, input, false).await
}

/// 房间单字段原子更新：把房间相对字段拼成 `rooms[idx].<field>` 交给 ConfigEditor。
fn patch_room_field(st: &AppState, id: &str, body: &Value) -> ApiResult<Json<RoomObject>> {
    let mut update: FieldUpdate = serde_json::from_value(body.clone()).map_err(|e| {
        ApiError::bad_request(codes::CONFIG_BAD_PATH, format!("字段更新体非法：{e}"))
    })?;

    // 先定位房间下标：room_id 是 URL 派生 hash，配置里没有这一列，只能全表扫。
    // 与 config 侧 `rooms[i].<field>` 路径同一语义，并发增删由 version 乐观锁兜底。
    let idx = {
        let cfg = st.config.store().load_full();
        find_room_index(&cfg, id).ok_or_else(|| ApiError::not_found(format!("房间不存在：{id}")))?
    };
    // field 只接受房间内白名单字段：挡住 `field:"recorder.interval"` 越权改到房间
    // 以外的配置。url 不在白名单里——改 URL 会换 id，必须走整对象 PATCH。
    match update.field.as_str() {
        "enabled" | "important" | "name" | "profile" => {}
        other => {
            return Err(ApiError::bad_request(
                codes::ROOM_BAD_FIELD,
                format!("房间单字段更新只支持 enabled/important/name/profile，收到：{other}"),
            ))
        }
    }
    update.field = format!("rooms[{idx}].{}", update.field);

    // 生产调用点：复用 ConfigEditor 的 version 乐观锁 / 校验 / 落盘 / 取号，
    // VersionConflict 经 `?` 自动转 409 + detail（error.rs From<UpdateError>）。
    let out = st.config.update(&update)?;
    if out.changed {
        st.publish_fs_change(
            st.config.store().path().to_path_buf(),
            crate::fs_watch::ChangeKind::Modified,
        );
    }

    let cfg = st.config.store().load_full();
    let idx = find_room_index(&cfg, id)
        .ok_or_else(|| ApiError::internal("房间写入后找不到，配置可能被并发替换"))?;
    Ok(Json(room_object(st, id, &cfg.rooms[idx])))
}

async fn apply_room_update(
    st: Arc<AppState>,
    id: String,
    input: RoomInput,
    replace: bool,
) -> ApiResult<Json<RoomObject>> {
    // 裸主播名（如 stripchat `alice`、抖音纯数字房间号）本身不含平台信息，
    // 必须先拿到平台再归一化；否则按 generic 校验会被补成 `https://alice`，
    // 之后探测必然「无法解析用户名」。平台优先取 body 显式值，其次沿用该房间原平台。
    let platform_guess = input
        .platform
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let cfg = st.config.store().load_full();
            find_room_index(&cfg, &id).map(|i| cfg.rooms[i].platform.clone())
        })
        .unwrap_or_else(|| vigilrec_sources::room_url::GENERIC_PLATFORM.to_string());
    let new_url = match input.url.as_deref() {
        Some(u) if !u.trim().is_empty() => Some(normalize_room_url(&platform_guess, u)?),
        Some(_) => return Err(ApiError::bad_request(codes::ROOM_BAD_URL, "URL 不能为空")),
        None => None,
    };
    if let Some(p) = input
        .platform
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let known = platform_known(&st, p);
        if !known {
            return Err(ApiError::bad_request(
                codes::ROOM_UNKNOWN_PLATFORM,
                format!("未知平台：{p}"),
            ));
        }
    }

    // 存在性在锁外先判一次：`mutate` 的闭包只能返 `UpdateError`，把「房间不存在」
    // 塞进去会被压成 `BadValue`（400），用户看到的是「参数不对」而不是「没有这个房间」。
    {
        let cfg = st.config.store().load_full();
        if find_room_index(&cfg, &id).is_none() {
            return Err(ApiError::not_found(format!("房间不存在：{id}")));
        }
    }
    let mut final_url = String::new();
    st.config.mutate(|cfg| {
        let idx = find_room_index(cfg, &id).ok_or_else(|| UpdateError::BadValue {
            field: "rooms".into(),
            msg: format!("房间在更新期间被删除：{id}"),
        })?;
        // 改 URL 可能撞上另一个已存在房间：合并会丢一边的配置，直接拒绝。
        if let Some(u) = &new_url {
            if u != &cfg.rooms[idx].url && cfg.rooms.iter().any(|r| &r.url == u) {
                return Err(UpdateError::BadValue {
                    field: "url".into(),
                    msg: "该 URL 已存在另一个房间".into(),
                });
            }
        }
        let r = &mut cfg.rooms[idx];
        if let Some(u) = new_url {
            r.url = u;
        }
        if let Some(p) = input
            .platform
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            r.platform = p.to_string();
        }
        if replace || input.name.is_some() {
            r.name = input.name.as_deref().unwrap_or("").trim().to_string();
        }
        if replace || input.enabled.is_some() {
            r.enabled = input.enabled;
        }
        if replace || input.important.is_some() {
            r.important = input.important.unwrap_or(false);
        }
        if replace || input.profile.is_some() {
            r.profile = input.profile.as_deref().and_then(non_empty);
        }
        final_url = r.url.clone();
        Ok(true)
    })?;

    // 改了 URL 就是换了 id：按落盘后的 URL 重算，否则返回的对象 id 与列表里的对不上。
    let resolved_id = vigilrec_state::models::room_id_for(&final_url);
    if resolved_id != id {
        st.runtime.remove(&id);
    }
    let cfg = st.config.store().load_full();
    sync_room_records(&st, &cfg);
    let idx = find_room_index(&cfg, &resolved_id)
        .ok_or_else(|| ApiError::internal("房间写入后找不到"))?;
    // 更新后若房间被禁用，立即解除武装并收尾（与 PATCH 单字段行为一致）。
    if !cfg.rooms[idx].is_enabled() {
        let _ = st.control.stop(&resolved_id).await;
    }
    Ok(Json(room_object(&st, &resolved_id, &cfg.rooms[idx])))
}

/// `DELETE /api/rooms/{id}`
///
/// 只删配置，**不删历史**：session/artifact 记录保留（用户可能还要看录像），
/// 但会清掉运行态——否则列表删了、SSE 还在推这个房间的状态。
async fn delete_room(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    {
        let cfg = st.config.store().load_full();
        if find_room_index(&cfg, &id).is_none() {
            return Err(ApiError::not_found(format!("房间不存在：{id}")));
        }
    }
    let mut removed_url = None;
    st.config.mutate(|cfg| {
        let Some(idx) = find_room_index(cfg, &id) else {
            return Ok(false);
        };
        let r = cfg.rooms.remove(idx);
        removed_url = Some(r.url);
        Ok(true)
    })?;
    // 删除即解除武装并收尾：防「删掉再添加同 URL」带着旧武装立刻开录。
    let _ = st.control.stop(&id).await;
    // 任务还在收尾（stop 只发取消、不摘句柄）时别抢跑删运行态：它收尾还会
    // 写回来。没在跑才就地删；在跑的交任务收尾按 token 写回 Idle（房间已
    // 不在配置里，列表/SSE 都不看它）。
    if !st.control.is_running(&id) {
        st.runtime.remove(&id);
    }
    Ok(Json(json!({ "deleted": id, "url": removed_url })))
}

// ------------------------------------------------------- 录制控制端点

/// `POST /api/rooms/{id}/start`
///
/// **点击即接受**：手动开录不再先探测并把「离线/私秀/P2P」直接 409 打回。
/// 平台探测状态可能滞后（刚下播、列表缓存 30s、私-private 标记瞬时抖动），
/// 提前拒绝会让用户看到「点下去就报错」，而不是真的试一次。
///
/// 这里只做「房间存在」校验后立即调度录制任务；真实结论由录制任务按
/// 探测 → 解析 → 进房收流（Agora 无发布者/首帧超时）异步给出。前端收到
/// 200 后先显示「连接中…」，随后由 SSE 把状态切到离线/错误。
async fn start_room(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    ensure_room_exists(&st, &id)?;
    st.control.start(&id).await?;
    // 状态由 run_room 自己按 Starting → Probing 推进；这里再写 Probing 会和
    // 任务收尾的 Idle 抢跑（任务已结束后写回 → 永久停在 Probing）。
    Ok(Json(json!({ "ok": true, "room": id })))
}

/// `POST /api/rooms/{id}/arm`
///
/// 只开启监控（武装），不立刻探测/开录：离线房间也能「开着监控等开播」。
async fn arm_room(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    ensure_room_exists(&st, &id)?;
    st.control.arm(&id).await?;
    Ok(Json(json!({ "ok": true, "room": id })))
}

/// `POST /api/rooms/{id}/stop`
async fn stop_room(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    ensure_room_exists(&st, &id)?;
    st.control.stop(&id).await?;
    // stop 只发取消信号、不摘句柄：任务还要收尾（flush/合并/归档）并自己写
    // 运行态。这里若抢跑写 Idle，任务收尾期间会被它再改回去，甚至盖掉之后
    // 新起一场的状态。还在跑就等任务自己收尾；确认没在跑才就地归 Idle。
    if !st.control.is_running(&id) {
        st.runtime.update(&id, |v| {
            v.state = RoomPhase::Idle;
            v.current_session = None;
        });
    }
    Ok(Json(json!({ "ok": true, "room": id })))
}

/// `POST /api/rooms/{id}/probe` 的查询参数。
///
/// `?lite=1` = 只探测「在播吗」，不解析流协议。开录前预检用它：
/// BIGO 的 resolve 要走 native pJoin/Hub，可能要等约 10 秒。
#[derive(Debug, Default, Deserialize)]
pub struct ProbeQuery {
    #[serde(default)]
    pub lite: bool,
}

/// `POST /api/rooms/{id}/probe`
async fn probe_room(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<ProbeQuery>,
) -> ApiResult<Json<crate::app::ProbeResult>> {
    ensure_room_exists(&st, &id)?;
    let result = if q.lite {
        st.control.probe_lite(&id).await?
    } else {
        st.control.probe(&id).await?
    };
    st.runtime.update(&id, |v| {
        // unknown 不覆盖上次已知状态（与引擎 set_live 同口径）。
        // 用类型判断而不是比字符串：状态词表变了这里不会静默失效。
        let is_unknown = |s: &str| {
            vigilrec_sources::LiveStatus::parse(s) == Some(vigilrec_sources::LiveStatus::Unknown)
        };
        let keep_prev = is_unknown(&result.live_status)
            && !v.live_status.is_empty()
            && !is_unknown(&v.live_status);
        if !keep_prev {
            v.live_status = result.live_status.clone();
            v.online = result.online;
            v.online_kind = result.online_kind.clone();
        }
        if let Some(h) = &result.host_name {
            v.host_name = h.clone();
        }
        if let Some(r) = &result.room_name {
            v.room_name = r.clone();
        }
        if result.stream_plan.is_some() {
            v.stream_plan = result.stream_plan.clone();
        }
    });
    Ok(Json(result))
}

fn ensure_room_exists(st: &AppState, id: &str) -> ApiResult<()> {
    let cfg = st.config.store().load_full();
    find_room_index(&cfg, id)
        .map(|_| ())
        .ok_or_else(|| ApiError::not_found(format!("房间不存在：{id}")))
}

// --------------------------------------------------------------- 历史

/// `GET /api/rooms/{id}/sessions`
async fn room_sessions(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let repo = st.repo()?;
    let mut list = repo.sessions_of_room(&id)?;
    list.sort_by_key(|s| std::cmp::Reverse((s.started_at, s.id)));
    Ok(Json(json!({ "sessions": list })))
}

/// `GET /api/rooms/{id}/artifacts`
async fn room_artifacts(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let repo = st.repo()?;
    let mut list = repo.artifacts_of_room(&id)?;
    list.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(Json(json!({ "artifacts": list })))
}

// --------------------------------------------------------------- 平台

/// `GET /api/platforms`
///
/// **数据源是 `vigilrec_sources` 的能力矩阵，不是接入层写死的表**（红线 1/7：
/// 前端不硬编码平台）。配置里已存在的平台也要出现，即使适配器矩阵里没有——
/// 用户手改 `config.yml` 加了个未来平台，前端得能看见并配置它。
async fn list_platforms(State(st): State<Arc<AppState>>) -> Json<Value> {
    let cfg = st.config.store().load_full();
    let matrix = vigilrec_sources::capability::builtin_matrix();
    let plugin_entries: std::collections::BTreeMap<String, vigilrec_sources::plugin::PluginEntry> =
        st.plugins
            .as_ref()
            .map(|p| p.snapshot())
            .unwrap_or_else(vigilrec_sources::plugin::global_plugins)
            .into_iter()
            .map(|p| (p.manifest.id.clone(), p))
            .collect();
    let mut out: Vec<Value> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for cap in &matrix {
        seen.insert(cap.id.clone());
        let pv = cfg
            .platforms_cfg
            .get(&cap.id)
            .map(|p| PlatformView::from_config(&cap.id, p));
        let plugin = plugin_entries.get(&cap.id);
        let version = plugin.map(|p| p.manifest.version.clone());
        let plugin_source = plugin.map(|p| p.source);
        let plugin_adapter = plugin.map(|p| p.manifest.adapter.as_str());
        let plugin_description = plugin.map(|p| p.manifest.description.clone());
        out.push(json!({
            "id": cap.id,
            "name": cap.name,
            "version": version,
            "plugin_source": plugin_source,
            "plugin_adapter": plugin_adapter,
            "plugin_description": plugin_description,
            // 类别：`platform`（有房间号）或 `transport`（收流通道，如 Agora）。
            // 前端据此决定渲染到「平台管理」卡片网格还是「取流协议 → WebRTC 通道」，
            // 不再靠 id == "agora" 这种硬编码。
            "kind": cap.kind.as_str(),
            // 是否聚合平台（一个入口聚合多个子平台，如鲍鱼/多彩）。
            "aggregator": cap.aggregator,
            // 形态必须进响应：前端要按「标准 HLS / 私有加密 / FLV / WebRTC」分组，
            // 只给 protocols 会让 stripchat 看起来和普通 HLS 平台一样。
            "form": cap.form.as_str(),
            "form_label": cap.form.label(),
            // 取流形态的复用关系与解密需求。「平台解密」分区靠这四项画出
            // 「每个平台走哪条路径」：HLS 家族共用分片引擎，私有加密要专用
            // 模块，WebRTC 走完全另一套 RTP 栈。不塞进列表就要 N+1 次请求。
            "reuses": cap.form.reuses(),
            "needs_crypto_module": cap.form.needs_crypto_module(),
            "needs_webrtc": cap.form.needs_webrtc(),
            "is_hls": cap.form.is_hls(),
            "prerequisites": vigilrec_sources::plan_for(cap.form).prerequisites,
            "protocols": cap.protocols,
            "capabilities": cap.capabilities,
            "auth": cap.auth(),
            "room_types": cap.room_types,
            "live_statuses": cap.live_statuses,
            // 声明式附加面板（`sub_proxy` / `kiwi_gateway` 等），缺了前端
            // 会把进阶页误判成「该平台无额外进阶配置」。
            "ui_features": cap.ui_features,
            // 在线列表分类（前端据此渲染下拉）。空数组表示该平台没有分类。
            "room_tabs": cap.room_tabs,
            // 两级分类（大洲 → 地区）；与 room_tabs 二选一，当前只有 BIGO 使用。
            "room_tab_groups": cap.room_tab_groups,
            // 地区筛选（与分类正交；空数组表示该平台不支持按地区筛选）。
            "room_regions": cap.room_regions,
            "needs_credential": cap.needs_credential,
            "priority": cap.priority.as_str(),
            "fields": cap.fields,
            "configured": pv.is_some(),
            "enabled": pv.as_ref().map(|p| p.enabled).unwrap_or(false),
            "use_proxy": pv.as_ref().map(|p| p.use_proxy).unwrap_or(false),
            "has_credential": pv.as_ref().map(|p| p.has_credential).unwrap_or(false),
        }));
    }
    // 插件里新增、但内置能力矩阵还没有条目的平台：也出现在平台管理里（最小能力卡片）。
    for (id, entry) in &plugin_entries {
        if seen.contains(id) {
            continue;
        }
        seen.insert(id.clone());
        let m = &entry.manifest;
        let pv = cfg
            .platforms_cfg
            .get(id)
            .map(|p| PlatformView::from_config(id, p));
        let form = match m.stream_kind {
            vigilrec_sources::sidecar::StreamKind::Hls => "standard_hls",
            vigilrec_sources::sidecar::StreamKind::Flv => "flv",
            vigilrec_sources::sidecar::StreamKind::Mp4
            | vigilrec_sources::sidecar::StreamKind::Ts => "direct",
        };
        let protocols: Vec<String> = if m.protocols.is_empty() {
            match m.stream_kind {
                vigilrec_sources::sidecar::StreamKind::Hls => vec!["hls".into()],
                vigilrec_sources::sidecar::StreamKind::Flv => vec!["flv".into()],
                vigilrec_sources::sidecar::StreamKind::Mp4
                | vigilrec_sources::sidecar::StreamKind::Ts => vec!["direct".into()],
            }
        } else {
            m.protocols.clone()
        };
        out.push(json!({
            "id": m.id,
            "name": m.name,
            "version": m.version,
            "plugin_source": entry.source,
            "plugin_adapter": m.adapter.as_str(),
            "plugin_description": m.description,
            "kind": m.kind.as_str(),
            "aggregator": false,
            "form": form,
            "form_label": form,
            "reuses": "",
            "needs_crypto_module": false,
            "needs_webrtc": protocols.iter().any(|p| p == "webrtc"),
            "is_hls": protocols.iter().any(|p| p == "hls"),
            "prerequisites": Vec::<String>::new(),
            "protocols": protocols,
            "capabilities": {
                "room_list": false,
                "candidate_search": false,
                "extra_modal": false,
                "login": false,
                "multi_guest": false,
            },
            "auth": vigilrec_sources::capability::PlatformAuth::none(),
            "room_types": Vec::<vigilrec_sources::capability::RoomTypeSpec>::new(),
            "live_statuses": Vec::<vigilrec_sources::capability::LiveStatusSpec>::new(),
            "ui_features": Vec::<String>::new(),
            "room_tabs": Vec::<vigilrec_sources::capability::RoomTab>::new(),
            "room_tab_groups": Vec::<vigilrec_sources::capability::RoomTabGroup>::new(),
            "room_regions": Vec::<vigilrec_sources::capability::RoomTab>::new(),
            "needs_credential": false,
            "priority": "P3",
            "fields": Vec::<vigilrec_sources::capability::PlatformField>::new(),
            "configured": pv.is_some(),
            "enabled": pv.as_ref().map(|p| p.enabled).unwrap_or(false),
            "use_proxy": pv.as_ref().map(|p| p.use_proxy).unwrap_or(false),
            "has_credential": pv.as_ref().map(|p| p.has_credential).unwrap_or(false),
        }));
    }
    for (id, p) in &cfg.platforms_cfg {
        if seen.contains(id) {
            continue;
        }
        let pv = PlatformView::from_config(id, p);
        out.push(json!({
            "id": id,
            "name": id,
            // 矩阵外的手写平台一律当平台：它们没有 form/kind 声明，
            // 归到「通道」会让设置页凭空多出一张无法配置的卡。
            "kind": "platform",
            // 矩阵外的手写平台没有形态声明，按「未知」处理：
            // 不声称复用任何引擎、不声称需要解密，让用户自己去填 room。
            "reuses": "",
            "needs_crypto_module": false,
            "needs_webrtc": false,
            "is_hls": false,
            "prerequisites": Vec::<String>::new(),
            "protocols": [],
            "auth": vigilrec_sources::capability::PlatformAuth::none(),
            "room_types": Vec::<vigilrec_sources::capability::RoomTypeSpec>::new(),
            "live_statuses": Vec::<vigilrec_sources::capability::LiveStatusSpec>::new(),
            "needs_credential": true,
            "priority": "unknown",
            "fields": [],
            "configured": true,
            "enabled": pv.enabled,
            "use_proxy": pv.use_proxy,
            "has_credential": pv.has_credential,
        }));
    }
    // 按优先级排序（P0 在前），同优先级按 id——把 P3 平台排最前会让用户
    // 以为它最该用。`unknown`（配置里手写、矩阵没有的平台）排最后。
    out.sort_by(|a, b| {
        let rank = |v: &Value| {
            vigilrec_sources::Priority::parse(v["priority"].as_str().unwrap_or(""))
                .map_or(u8::MAX, vigilrec_sources::Priority::rank)
        };
        rank(a).cmp(&rank(b)).then_with(|| {
            a["id"]
                .as_str()
                .unwrap_or("")
                .cmp(b["id"].as_str().unwrap_or(""))
        })
    });
    let (last_check_ms, last_error, last_report) = st
        .plugins
        .as_ref()
        .map_or((None, None, None), |p| p.last_check());
    Json(json!({
        "platforms": out,
        "matrix_version": crate::app::PLATFORM_MATRIX_VERSION,
        "plugins": {
            "index_url": cfg.plugins.index_url,
            "auto_update": cfg.plugins.auto_update,
            "check_interval_hours": cfg.plugins.check_interval_hours,
            "last_check_ms": last_check_ms,
            "last_error": last_error,
            "last_report": last_report,
        },
    }))
}

/// `GET /api/platforms/{id}`：单平台详情（`04-数据模型与API契约` §3.3）。
///
/// 除矩阵字段外还回**接入计划**（[`vigilrec_sources::AdmissionPlan`]）：
/// 运维点开某个平台时最想知道的是「接它要额外做什么」，而 `form` 与
/// `needs_crypto_module` 只说明形态，不说明工作量。
async fn get_platform(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let cap = vigilrec_sources::capability::find(&id).ok_or_else(|| {
        ApiError::not_found(format!("未知平台 `{id}`；平台列表见 GET /api/platforms"))
    })?;
    let plan = vigilrec_sources::plan_for(cap.form);
    let cfg = st.config.store().load_full();
    let pv = cfg
        .platforms_cfg
        .get(&cap.id)
        .map(|p| PlatformView::from_config(&cap.id, p));
    Ok(Json(json!({
        "id": cap.id,
        "name": cap.name,
        "kind": cap.kind.as_str(),
        "aggregator": cap.aggregator,
        "form": cap.form.as_str(),
        "form_label": cap.form.label(),
        "reuses": cap.form.reuses(),
        "protocols": cap.protocols,
        "auth": cap.auth(),
        "room_types": cap.room_types,
        "live_statuses": cap.live_statuses,
        "ui_features": cap.ui_features,
        "room_tabs": cap.room_tabs,
        "room_tab_groups": cap.room_tab_groups,
        "needs_credential": cap.needs_credential,
        "priority": cap.priority.as_str(),
        "priority_label": cap.priority.label(),
        "fields": cap.fields,
        "configured": pv.is_some(),
        "enabled": pv.as_ref().map(|p| p.enabled).unwrap_or(false),
        "use_proxy": pv.as_ref().map(|p| p.use_proxy).unwrap_or(false),
        "has_credential": pv.as_ref().map(|p| p.has_credential).unwrap_or(false),
        "admission": {
            "summary": plan.summary(),
            "needs_crypto_module": plan.needs_crypto_module,
            "needs_webrtc": plan.needs_webrtc,
            "prerequisites": plan.prerequisites,
            "steps": plan.steps,
        },
    })))
}

/// `POST /api/platforms/{id}/test` 的请求体。
#[derive(Debug, Deserialize)]
pub struct PlatformTestRequest {
    /// 要试跑的直播间链接（或该平台接受的房间号形态）。
    pub url: String,
}

/// `POST /api/platforms/{id}/test`
///
/// 配置完平台参数（Cookie / 清晰度 / 账号）后当场验证用：拿该平台的适配器
/// 跑一遍 probe + resolve，**不建房间、不落库、不写运行态**。
///
/// 与 `POST /api/rooms/{id}/probe` 的分工：后者作用于已存在的房间，会更新
/// 房间运行态并计入探测指标；本接口是「平台自检」，平台一个房间都没有时
/// 也能用，也不该让面板误以为有房间在播。
///
/// 平台必须在能力矩阵里（`capability::find`）——否则任何拼错的 id 都会走到
/// 「未知平台」分支，错误信息反而比 404 更难懂。
async fn test_platform(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<PlatformTestRequest>,
) -> ApiResult<Json<crate::app::ProbeResult>> {
    if vigilrec_sources::capability::find(&id).is_none() {
        return Err(ApiError::not_found(format!(
            "未知平台 `{id}`；平台列表见 GET /api/platforms"
        )));
    }
    let url = req.url.trim();
    if url.is_empty() {
        return Err(ApiError::bad_request("bad_request", "url 不能为空"));
    }
    let result = st.control.test_platform(&id, url).await?;
    Ok(Json(result))
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// 供测试与外部构造：把 `StreamPlanTag` 转成 JSON。
pub fn stream_plan_json(tag: &StreamPlanTag) -> Value {
    json!({
        "protocol": tag.protocol,
        "format": tag.format,
        "quality": tag.quality,
    })
}

/// 供测试与外部构造：房间视图。
pub fn room_view(id: &str, r: &vigilrec_config::RoomConfig) -> RoomView {
    let _ = id;
    RoomView::from_config(r)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn resolve_create_platform_prefers_detected_full_url() {
        assert_eq!(
            super::resolve_create_platform(Some("douyin"), "https://stripchat.com/alice"),
            "stripchat"
        );
        assert_eq!(
            super::resolve_create_platform(Some("douyin"), "60829777"),
            "douyin"
        );
        assert_eq!(
            super::resolve_create_platform(None, "https://stripchat.com/alice"),
            "stripchat"
        );
    }

    #[test]
    fn known_live_status_covers_every_live_status_value() {
        for s in vigilrec_sources::LiveStatus::ALL {
            assert!(
                is_known_live_status(s.as_str()),
                "种子状态白名单漏了 {}",
                s.as_str()
            );
        }
    }

    #[test]
    fn normalize_room_url_accepts_bare_ids_for_known_platforms() {
        // 抖音裸房间号：原样保留，交给适配器 web_rid 解析。
        assert_eq!(
            normalize_room_url("douyin", "60829777").unwrap(),
            "60829777"
        );
        // stripchat 裸主播名：原样保留。
        assert_eq!(normalize_room_url("stripchat", "alice").unwrap(), "alice");
        // 鲍鱼自定义 scheme：原样保留。
        assert_eq!(
            normalize_room_url("baoyu", "baoyu://449/12345").unwrap(),
            "baoyu://449/12345"
        );
        assert_eq!(
            normalize_room_url("baoyu", "449/12345").unwrap(),
            "449/12345"
        );
        // 标准链接：走 validate_url 补 scheme。
        assert_eq!(
            normalize_room_url("douyin", "live.douyin.com/123").unwrap(),
            "https://live.douyin.com/123"
        );
    }

    #[test]
    fn normalize_room_url_generic_requires_http_url() {
        // 通用直链：裸 ID 无法播放，必须拒。
        assert!(normalize_room_url("generic", "60829777").is_err());
        // 真链接：通过。
        assert_eq!(
            normalize_room_url("generic", "https://example.com/x.m3u8").unwrap(),
            "https://example.com/x.m3u8"
        );
        // 空串：任何平台都拒。
        assert!(normalize_room_url("douyin", "   ").is_err());
    }

    /// 装配只含房间路由的 router，配置可预设房间。
    fn rooms_router(f: impl FnOnce(&mut vigilrec_config::Config)) -> Router {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yml");
        let mut cfg = vigilrec_config::Config::default();
        cfg.normalize();
        f(&mut cfg);
        let store = Arc::new(vigilrec_config::store::ConfigStore::from_config(path, cfg));
        let fs = crate::fsguard::PathGuard::new(vec![dir.path().to_path_buf()]);
        std::mem::forget(dir);
        crate::app::build_router(Arc::new(crate::app::AppState::new(store, fs)))
    }

    async fn patch_on(router: Router, path: &str, body: &str) -> (StatusCode, String) {
        let resp = router
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    #[tokio::test]
    async fn patch_room_field_update_and_whole_object_compat() {
        let r = rooms_router(|c| {
            c.rooms.push(vigilrec_config::RoomConfig {
                platform: "generic".into(),
                url: "https://a.b/c".into(),
                name: "old".into(),
                ..Default::default()
            });
        });
        let id = vigilrec_state::models::room_id_for("https://a.b/c");
        let path = format!("/api/rooms/{id}");

        // 单字段原子更新：只动 important，name 保持原值。
        let (status, body) =
            patch_on(r.clone(), &path, r#"{"field":"important","value":true}"#).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["important"], true, "{body}");
        assert_eq!(v["name"], "old", "单字段更新不该动 name：{body}");

        // 整对象 PATCH 兼容：无 field 时走原逻辑，只改 name，不丢刚改的 important。
        let (status, body) = patch_on(r.clone(), &path, r#"{"name":"new"}"#).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["name"], "new", "{body}");
        assert_eq!(
            v["important"], true,
            "整对象 PATCH 不该丢已有 important：{body}"
        );
    }

    #[tokio::test]
    async fn patch_room_field_update_version_conflict_is_409() {
        let r = rooms_router(|c| {
            c.rooms.push(vigilrec_config::RoomConfig {
                platform: "generic".into(),
                url: "https://a.b/c".into(),
                name: "old".into(),
                ..Default::default()
            });
        });
        let id = vigilrec_state::models::room_id_for("https://a.b/c");
        let path = format!("/api/rooms/{id}");

        // 先做一次真实写入把版本推到 1（与 put_config 的乐观锁测试同一套计数）。
        let (status, body) =
            patch_on(r.clone(), &path, r#"{"field":"important","value":true}"#).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // 带旧版本 0 再提交 → 409 + detail 给出两边版本号。
        let (status, body) = patch_on(
            r.clone(),
            &path,
            r#"{"field":"important","value":false,"version":0}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("config.version_conflict"), "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["error"]["detail"]["submitted"], 0, "{body}");
        assert_eq!(v["error"]["detail"]["current"], 1, "{body}");
    }

    async fn post_on(router: Router, path: &str, body: &str) -> (StatusCode, String) {
        let resp = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    #[tokio::test]
    async fn create_room_batch_adds_valid_items_and_reports_bad_ones() {
        let r = rooms_router(|_| {});
        let body = r#"{"items":[
            {"platform":"generic","url":"https://a.b/c","name":"A"},
            {"platform":"generic","url":"https://d.e/f","name":"B"},
            {"platform":"generic","url":"   "}
        ]}"#;
        let (status, out) = post_on(r.clone(), "/api/rooms/batch", body).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["rooms"].as_array().unwrap().len(), 2, "{out}");
        assert_eq!(v["errors"].as_array().unwrap().len(), 1, "{out}");
        assert_eq!(v["errors"][0]["index"], 2, "{out}");

        // 整批只动一次版本号（一次 config.mutate）。
        let resp = r
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/rooms")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let v: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&bytes)).unwrap();
        assert_eq!(v["rooms"].as_array().unwrap().len(), 2, "{v}");
        assert_eq!(v["version"], 1, "{v}");

        // 幂等：同 URL 再提交不新增。
        let again = r#"{"items":[{"platform":"generic","url":"https://a.b/c"}]}"#;
        let (status, out) = post_on(r.clone(), "/api/rooms/batch", again).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["rooms"].as_array().unwrap().len(), 1, "{out}");
    }

    #[test]
    fn url_validation_adds_scheme() {
        assert_eq!(
            validate_url("live.example.com/room/1").unwrap(),
            "https://live.example.com/room/1"
        );
        assert_eq!(validate_url("  http://a.b/c  ").unwrap(), "http://a.b/c");
    }

    #[test]
    fn url_validation_rejects_junk() {
        assert!(validate_url("").is_err());
        assert!(validate_url("   ").is_err());
        assert!(validate_url("ftp://a.b/c").is_err());
        assert!(validate_url("https://").is_err());
    }

    #[test]
    fn unknown_url_falls_back_to_generic() {
        assert_eq!(detect_platform("https://nope.invalid/x"), "generic");
    }

    #[test]
    fn room_id_is_stable_across_calls() {
        let a = vigilrec_state::models::room_id_for("https://a.b/c");
        let b = vigilrec_state::models::room_id_for("https://a.b/c");
        assert_eq!(a, b);
        assert_eq!(a.len(), 32);
    }

    #[test]
    fn find_room_index_matches_by_derived_id() {
        let mut cfg = vigilrec_config::Config::default();
        cfg.rooms.push(vigilrec_config::RoomConfig {
            platform: "generic".into(),
            url: "https://a.b/c".into(),
            name: "x".into(),
            ..Default::default()
        });
        let id = vigilrec_state::models::room_id_for("https://a.b/c");
        assert_eq!(find_room_index(&cfg, &id), Some(0));
        assert_eq!(find_room_index(&cfg, "deadbeef"), None);
    }

    #[test]
    fn non_empty_trims_and_filters() {
        assert_eq!(non_empty("  a  "), Some("a".to_string()));
        assert_eq!(non_empty("   "), None);
    }

    #[test]
    fn stream_plan_json_shape() {
        let tag = StreamPlanTag {
            protocol: "hls".into(),
            format: "mp4".into(),
            quality: "1080p".into(),
        };
        let v = stream_plan_json(&tag);
        assert_eq!(v["protocol"], "hls");
        assert_eq!(v["quality"], "1080p");
    }
}
