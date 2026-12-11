//! `AppState`、控制接缝与路由装配（`docs/2-分层设计/16-L7接入层.md` §12）。
//!
//! # 控制接缝
//!
//! 接入层不认识录制引擎，只认识 [`RoomControl`] / [`PostControl`] 两个 trait。
//! 依赖方向是 `app → httpd`（`docs/1-架构/03-目录结构.md` §2），若 `httpd` 直接持有
//! `capture::SessionRunner`，装配顺序就被焊死在 crate 图里——单测要拉起整套录制栈，
//! 而路由测试真正关心的只是「房间不存在时返 404」。
//!
//! 未接引擎时用 [`NoopControl`]，端点统一返 503 `unavailable`（**不是 500**）：
//! 500 会让前端以为后端崩了并弹重试，而这里只是「功能还没装好」。
//!
//! # 鉴权白名单
//!
//! `GET /api/info` 与 `/api/auth/*` 必须在鉴权层之外：前端要先知道 `api_version`
//! 才能决定用哪套协议，要先能登录才能拿到 token。把它们塞进受保护路由会让
//! 「启用鉴权后前端连版本号都读不到」——首次配置就锁死。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::{extract_token, Authenticator};
use crate::error::{codes, ApiError, ApiResult};
use crate::events::{format_sse, BusEvent, EventBus, SseEvent, VersionedFrame};
use crate::fs_watch::{ChangeKind, FsChange};
use crate::fsguard::PathGuard;
use crate::state::{build_snapshot, AppSnapshot, ConfigEditor};
use vigilrec_config::metrics::PipelineMetrics;
use vigilrec_config::obs::{global_process_sampler, global_sampler, now_wall_ms};
use vigilrec_config::status::{Liveness, Readiness, DEFAULT_MAX_IDLE_SECS};
use vigilrec_config::store::ConfigStore;

/// API 版本（`docs/1-架构/04-数据模型与API契约.md` §6）。破坏性变更才升 major。
pub const API_VERSION: &str = "1.0";
/// 能力矩阵版本：平台列表形状变化时递增，前端据此失效本地缓存。
/// v2：新增 `room_tab_groups`（BIGO 大洲 → 地区），Stripchat/FC2 分类改由矩阵下发。
pub const PLATFORM_MATRIX_VERSION: u32 = 2;
/// 服务名。
pub const SERVICE_NAME: &str = "vigilrecd";

/// 探测结果（`POST /api/rooms/{id}/probe` 的响应体）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    /// 是否在播。
    pub live: bool,
    /// 直播状态串（public/private/offline/not_found/rate_limited/...）。
    pub live_status: String,
    /// 是否有主播在线（公开/私秀/P2P/群秀都为 `true`）。
    ///
    /// 与 `live_status` 并存：`live_status` 表达平台语义态，本字段回答前端
    /// 最关心的「人在不在」。旧前端只读 `live_status`，不受影响。
    #[serde(default)]
    pub online: bool,
    /// 在线二级形态（`lobby`/`private`/`p2p`/`group_show`；非在线为空串）。
    #[serde(default)]
    pub online_kind: String,
    /// 主播名。
    pub host_name: Option<String>,
    /// 房间标题。
    pub room_name: Option<String>,
    /// 封面图地址（原站 URL；空则前端走占位块）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub cover: Option<String>,
    /// 取流方案摘要（protocol/format/quality）。
    pub stream_plan: Option<StreamPlanTag>,
    /// 解析取流地址失败的原因（成功时 `None`）。
    ///
    /// 只由 `POST /api/platforms/{id}/test` 填充：那个接口的用途是「配置完
    /// 当场验证」，而「在播但取不到流」与「链接都不通」是两种完全不同的故障，
    /// 折进同一个 error 会让用户分不清该查 Cookie 还是查链接。房间级 probe
    /// 仍然只报 `probe_failed`——那里失败会进状态机退避，语义已足够。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub stream_error: Option<String>,
}

/// 半糖签名自检结果（`POST /api/agora/sign_test`）。
///
/// **不回传 token 本体**：token 是可直接进房的凭据，一律不进日志/文档/git；
/// 这里只回前缀与长度，足够确认「签发链路通了」，又不会把凭据带出进程。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgoraSignTestResult {
    /// 实际签发的频道。
    pub channel: String,
    /// 实际使用的 uid（`uid` 传空时由身份文件补全）。
    pub uid: String,
    /// 签发返回的 app id。
    pub app_id: String,
    /// token 前缀（前 8 个字符，仅用于确认 `007e` 开头）。
    pub token_prefix: String,
    /// token 总长度。
    pub token_len: usize,
    /// 本次签发耗时（毫秒）。
    pub elapsed_ms: u64,
}

/// 取流方案摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamPlanTag {
    /// 协议（hls/flv/direct/webrtc）。
    pub protocol: String,
    /// 容器/格式（mp4/flv/ts）。
    pub format: String,
    /// 画质标签。
    pub quality: String,
}

/// 房间运行态（只读派生，**不持久化**，重启后重建）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomRuntimeView {
    /// 房间状态（与 `capture::actor::RoomPhase` 同字符串口径）。
    pub state: String,
    /// 直播状态。
    pub live_status: String,
    /// 是否有主播在线（公开/私秀/P2P/群秀都为 `true`）。
    #[serde(default)]
    pub online: bool,
    /// 在线二级形态（`lobby`/`private`/`p2p`/`group_show`；非在线为空串）。
    #[serde(default)]
    pub online_kind: String,
    /// 主播名。
    pub host_name: String,
    /// 房间标题。
    pub room_name: String,
    /// 封面图**原始外站 URL**（`Probe::cover` 原样存，不做改写）。
    ///
    /// 存原 URL 而不是 `/api/cover?...`：改写是展示层的事，前端换域名/换端点
    /// 时不该要求后端跟着改。前端拿 `coverUrl()` 包装一次即可。
    pub cover: Option<String>,
    /// 当前取流方案。
    pub stream_plan: Option<StreamPlanTag>,
    /// 当前会话 id。
    pub current_session: Option<u64>,
    /// 最近一次错误。
    pub last_error: Option<ErrorBriefView>,
    /// 是否允许通知。
    pub notify_enabled: bool,
    /// 是否已武装（开启监控）：武装后主播一开播就自动录制；停止监控即解除。
    ///
    /// 与 `enabled` 的区别：`enabled` 是「要不要探这个房间」，`armed` 是
    /// 「探到在播要不要录」。新加房间默认不武装（只监控不录）。
    #[serde(default)]
    pub armed: bool,
    /// 录制中实时进度（未录制为 `None`）。
    ///
    /// 与参考实现 `recorder {bytes, segments, gaps, duration}` 同口径：引擎在录制
    /// 期间按秒采样写盘账本写入，前端「正在录制」显示字节、「已录制」显示时长。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorder: Option<RecorderProgressView>,
}

/// 录制中实时进度（只读派生）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderProgressView {
    /// 当前会话 id。
    pub session_id: u64,
    /// 已写字节。
    pub bytes: u64,
    /// 已写分片数。
    pub segments: u64,
    /// 已知缺口数。
    pub gaps: u64,
    /// 已录时长（毫秒）。
    pub duration_ms: u64,
}

/// 最近一次错误（对外形状）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBriefView {
    /// 错误码。
    pub code: String,
    /// 错误消息。
    pub message: String,
    /// 发生时刻（ms）。
    pub at: i64,
}

/// 房间运行态注册表。
///
/// 按 `room_id` 存；未登记的默认 `Idle`/`unknown`。**刻意不做清理**：房间删了
/// 之后残留一条 `Idle` 记录只占几十字节，而「删房间时顺手清运行态」要在
/// 三个写入点各加一次同步，漏一处就会在列表里看到幽灵房间。
#[derive(Debug, Default)]
pub struct RuntimeRegistry {
    rooms: Mutex<std::collections::BTreeMap<String, RoomRuntimeView>>,
    /// 房间「上次已知」的主播名/标题/封面原 URL，落盘到 `data/room_meta.json`。
    ///
    /// 运行态是内存态，进程重启或平台临时不可达时这些字段会丢，列表就退化成
    /// 房间 id/链接。持久化一份只读缓存后，离线房间仍能显示主播名和头像。
    meta: Mutex<std::collections::BTreeMap<String, RoomMeta>>,
    /// 落盘仓储（redb `rooms` 表）。未接入时只保留内存缓存（单测/纯 API 模式）。
    store: Mutex<Option<Arc<vigilrec_state::repo::Repo>>>,
}

/// 离线展示用的房间元数据（只存展示字段，不存任何凭据）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomMeta {
    /// 主播名。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_name: String,
    /// 历次用过的旧主播名（不含当前名）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_aliases: Vec<String>,
    /// 房间标题。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub room_name: String,
    /// 封面原 URL（前端仍走 `/api/cover`，可命中磁盘图缓存）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    /// 上次已知的直播状态（`LiveStatus::as_str()` 线上值）。
    ///
    /// 重启后首屏没有探测结果，若 `live_status` 为空前端会停在「检测中…」。
    /// 缓存一份只读状态即可先用上次结果渲染，下一轮探测会自然纠正。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_live_status: String,
}

impl RuntimeRegistry {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 接入状态库：把 `rooms` 表加载进内存缓存（首屏直接可用）。
    pub fn attach_repo(&self, repo: Arc<vigilrec_state::repo::Repo>) {
        self.reload_meta_from_store(&repo);
        *self.store.lock() = Some(repo);
    }

    /// 旧版 `room_meta.json` 一次性迁移：只填空记录，不覆盖表中已有数据。
    pub fn import_legacy_meta(&self, path: &Path) {
        let Some(repo) = self.store.lock().clone() else {
            return;
        };
        let Ok(raw) = std::fs::read(path) else {
            return;
        };
        let Ok(map) = serde_json::from_slice::<std::collections::BTreeMap<String, RoomMeta>>(&raw)
        else {
            tracing::warn!(path = %path.display(), "旧房间元数据缓存解析失败，跳过迁移");
            return;
        };
        let now = vigilrec_config::clock::wall_ms();
        let mut seeded = 0usize;
        for (id, m) in &map {
            match repo.seed_room_meta(
                id,
                &m.host_name,
                &m.room_name,
                m.cover.as_deref(),
                &m.last_live_status,
                now,
            ) {
                Ok(true) => seeded += 1,
                Ok(false) => {}
                Err(e) => tracing::warn!(room = %id, error = %e, "旧房间元数据迁移失败"),
            }
        }
        if seeded > 0 {
            self.reload_meta_from_store(&repo);
            tracing::info!(seeded, "旧房间元数据已迁移到 rooms 表");
        }
    }

    fn reload_meta_from_store(&self, repo: &vigilrec_state::repo::Repo) {
        let Ok(rooms) = repo.list_rooms() else {
            return;
        };
        let mut meta = self.meta.lock();
        meta.clear();
        for r in rooms {
            meta.insert(
                r.id,
                RoomMeta {
                    host_name: r.host_name,
                    host_aliases: r.host_aliases,
                    room_name: r.room_name,
                    cover: r.cover,
                    last_live_status: r.last_live_status,
                },
            );
        }
    }

    /// 读一个房间的运行态（未登记返回默认值）。
    ///
    /// 展示字段为空时用持久缓存兜底：平台离线/进程刚重启时列表仍显示主播名和头像。
    pub fn get(&self, room_id: &str) -> RoomRuntimeView {
        let mut v = self.rooms.lock().get(room_id).cloned().unwrap_or_default();
        if let Some(m) = self.meta.lock().get(room_id) {
            if v.host_name.is_empty() {
                v.host_name.clone_from(&m.host_name);
            }
            if v.room_name.is_empty() {
                v.room_name.clone_from(&m.room_name);
            }
            if v.cover.is_none() {
                v.cover.clone_from(&m.cover);
            }
            // 首屏状态回填：只在内存态尚未探测过时用上次结果，避免旧状态
            // 覆盖本轮已刷新的值。
            if v.live_status.is_empty() {
                v.live_status.clone_from(&m.last_live_status);
            }
        }
        // `online`/`online_kind` 是 `live_status` 的派生视图，统一在这里归一化，
        // 引擎与缓存回填两条路径都得到一致的两级状态。
        Self::normalize(v)
    }

    /// 把 `live_status` 派生出的两级状态补齐（`online` / `online_kind`）。
    fn normalize(mut v: RoomRuntimeView) -> RoomRuntimeView {
        if let Some(status) = vigilrec_sources::LiveStatus::parse(&v.live_status) {
            let kind = status.online_kind();
            v.online = kind.is_some();
            // 门票房的细分（积分 `point` vs 门票 `ticket`）由引擎写进 `online_kind`；
            // 这里只在不是这种细分时才用 status 派生的默认值覆盖，否则会把引擎
            // 写入的 `point` 冲回 `ticket`。
            if v.online_kind != "point" {
                v.online_kind = kind.map(|k| k.as_str().to_string()).unwrap_or_default();
            }
        }
        v
    }

    /// 覆盖写。
    pub fn set(&self, room_id: impl Into<String>, view: RoomRuntimeView) {
        let id = room_id.into();
        self.remember(&id, &view);
        self.rooms.lock().insert(id, view);
    }

    /// 改一个房间（不存在则从默认值起改）。
    pub fn update<F>(&self, room_id: &str, f: F)
    where
        F: FnOnce(&mut RoomRuntimeView),
    {
        let view = {
            let mut g = self.rooms.lock();
            let entry = g.entry(room_id.to_string()).or_default();
            f(entry);
            entry.clone()
        };
        self.remember(room_id, &view);
    }

    /// 删除。
    pub fn remove(&self, room_id: &str) -> bool {
        // 刻意保留 `meta`：房间删了再加回来，离线时还能直接显示名字/头像。
        self.rooms.lock().remove(room_id).is_some()
    }

    /// 全部条目。
    pub fn snapshot(&self) -> std::collections::BTreeMap<String, RoomRuntimeView> {
        let raw = self.rooms.lock().clone();
        raw.into_iter()
            .map(|(id, v)| (id, Self::normalize(v)))
            .collect()
    }

    /// 某房间的历史主播名（不含当前名）。
    pub fn host_aliases(&self, room_id: &str) -> Vec<String> {
        self.meta
            .lock()
            .get(room_id)
            .map(|m| m.host_aliases.clone())
            .unwrap_or_default()
    }

    /// 把展示字段写进内存缓存与 redb `rooms` 表；有变化才写（探测高频）。
    ///
    /// **空字段不覆盖上次已知值**：离线房间的探测拿不到封面/标题，若把空值写进
    /// 表，重启后就会退化成占位图——而这份数据存在的意义正是离线时还能显示。
    fn remember(&self, room_id: &str, view: &RoomRuntimeView) {
        let cover = view.cover.clone().filter(|c| !c.trim().is_empty());
        let status = view.live_status.trim();
        if view.host_name.is_empty()
            && view.room_name.is_empty()
            && cover.is_none()
            && status.is_empty()
        {
            return;
        }
        let (changed, stored_status) = {
            let mut meta = self.meta.lock();
            let e = meta.entry(room_id.to_string()).or_default();
            let mut changed = false;
            if vigilrec_state::models::record_host_name(
                &mut e.host_name,
                &mut e.host_aliases,
                &view.host_name,
            ) {
                changed = true;
            }
            if !view.room_name.is_empty() && e.room_name != view.room_name {
                e.room_name.clone_from(&view.room_name);
                changed = true;
            }
            if let Some(c) = cover.as_ref() {
                if e.cover.as_deref() != Some(c.as_str()) {
                    e.cover = Some(c.clone());
                    changed = true;
                }
            }
            // 只缓存能还原的合法状态，脏值不写盘（下一轮探测会覆盖内存态）。
            if !status.is_empty()
                && vigilrec_sources::LiveStatus::parse(status).is_some()
                && e.last_live_status != status
            {
                status.clone_into(&mut e.last_live_status);
                changed = true;
            }
            (changed, e.last_live_status.clone())
        };
        if !changed {
            return;
        }
        let Some(repo) = self.store.lock().clone() else {
            return;
        };
        let now = vigilrec_config::clock::wall_ms();
        if let Err(e) = repo.patch_room_meta(
            room_id,
            &view.host_name,
            &view.room_name,
            cover.as_deref(),
            &stored_status,
            now,
        ) {
            // 写库失败不回滚内存态：下一次字段变化会再试。
            tracing::warn!(room = %room_id, error = %e, "房间元数据写入 rooms 表失败");
        }
    }
}

/// 录制引擎接缝。
///
/// 用 `#[async_trait]` 而非原生 `async fn`：`AppState` 里存的是 `Arc<dyn RoomControl>`，
/// 原生 async trait 方法不是 dyn 兼容的，`Arc<dyn ...>` 直接编译失败。
#[async_trait::async_trait]
pub trait RoomControl: Send + Sync {
    /// 开始录制一个房间。
    async fn start(&self, room_id: &str) -> Result<(), ApiError>;
    /// 停止录制一个房间。
    async fn stop(&self, room_id: &str) -> Result<(), ApiError>;
    /// 只开启监控（武装），不立刻探测/开录。
    ///
    /// 语义是「这个主播开播就录」：房间离线时也能开，等调度器探到在播再拉起。
    /// 没接引擎时退回 `start`，行为与旧版一致。
    async fn arm(&self, room_id: &str) -> Result<(), ApiError> {
        self.start(room_id).await
    }
    /// 立即探测一次。
    async fn probe(&self, room_id: &str) -> Result<ProbeResult, ApiError>;

    /// 轻量探测：只回答「在播吗」，跳过流协议解析。
    ///
    /// 开录前预检只需要 `live`；对 BIGO 这类走 native 握手的平台，
    /// resolve 可能要等约 10 秒，预检不该为此阻塞。默认委托 `probe`，
    /// 没接引擎时行为与 `probe` 一致。
    async fn probe_lite(&self, room_id: &str) -> Result<ProbeResult, ApiError> {
        self.probe(room_id).await
    }

    /// 用某平台的适配器试跑一条链接（不建房间、不落库、不改运行态）。
    ///
    /// 默认实现返回 503：平台自检是「配置完当场验证」的入口，没接引擎时
    /// 宁可明确报不可用，也不要退回一个假成功——那会让用户以为 Cookie 配对了。
    async fn test_platform(&self, _platform: &str, _url: &str) -> Result<ProbeResult, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 用当前 `agora.identity_file` 现场签发一次半糖（kiwi）Agora token（自检用）。
    ///
    /// 默认实现返回 503，理由与 `test_platform` 一致：签名依赖身份文件与
    /// 8003/9875 链路，没接引擎时返回假成功会让用户误以为身份配置可用。
    async fn agora_sign_test(
        &self,
        _channel: &str,
        _uid: &str,
    ) -> Result<AgoraSignTestResult, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 密钥表只读快照。
    ///
    /// 默认实现返回 503：密钥表在引擎内存里，没接引擎时返回空表会让人以为
    /// 「一条密钥都没有」，而真相是「这个接缝没接」。
    fn mouflon_keys(&self) -> Result<Vec<vigilrec_media::MouflonEntry>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 写入/覆盖一条密钥。`pdkey` 与 `keystream` 至少给一个。
    fn mouflon_insert(
        &self,
        _pkey: &str,
        _pdkey: Option<&str>,
        _keystream: Option<&str>,
    ) -> Result<(), ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 删一条密钥，返回是否真的删掉了。
    fn mouflon_remove(&self, _pkey: &str) -> Result<bool, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 立刻从 Worker 同步一次，返回新增条数。
    async fn mouflon_sync(&self) -> Result<usize, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 列出鲍鱼子平台（聚合平台的会员账号下有哪些子站）。
    ///
    /// 默认实现返回 503，理由与 `test_platform` 一致：返回空表在 UI 上就是
    /// 「一个子平台都没有」，用户会去怀疑账号；真相是这个接缝没接。
    async fn baoyu_platforms(
        &self,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuSubPlatform>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 拉某子平台的房间列表（`keyword` 为空表示全部）。
    async fn baoyu_rooms(
        &self,
        _plat_id: i64,
        _keyword: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuRoom>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 用当前保存的账号密码强制登录一次（「账号登录」按钮）。
    async fn baoyu_login(&self) -> Result<bool, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 强制走游客登录一次（「游客登录」按钮）。
    async fn baoyu_guest_login(&self) -> Result<bool, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 当前登录态快照（只读缓存，不触发登录）。
    async fn baoyu_token_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::baoyu::TokenState, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 多采子平台列表（复用鲍鱼聚合平台；多彩=449 同一后端）。
    async fn duocai_platforms(
        &self,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuSubPlatform>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 多彩某子平台的房间列表。
    async fn duocai_rooms(
        &self,
        _plat_id: i64,
        _keyword: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuRoom>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 多彩账号强制登录。
    async fn duocai_login(&self) -> Result<bool, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 多彩游客登录。
    async fn duocai_guest_login(&self) -> Result<bool, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 多彩登录态快照。
    async fn duocai_token_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::baoyu::TokenState, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// BIGO 官网在线房间列表（`tab` 已由接入层校验过大写白名单）。
    async fn bigo_rooms(
        &self,
        _tab: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::bigo::BigoRoom>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// Stripchat 在线房间列表（`tab` 已由接入层校验过小写白名单）。
    async fn stripchat_rooms(
        &self,
        _tab: &str,
        _limit: u32,
        _offset: u32,
    ) -> Result<
        (
            Vec<vigilrec_sources::adapters::stripchat::StripchatRoom>,
            u64,
        ),
        ApiError,
    > {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// FC2 在线房间列表（`tab` 已由接入层校验过小写白名单）。
    async fn fc2_rooms(
        &self,
        _tab: &str,
        _limit: u32,
        _offset: u32,
    ) -> Result<(Vec<vigilrec_sources::adapters::fc2::Fc2Room>, u64), ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 通用在线房间列表（Chaturbate / Cam4 等有列表接口的平台）。
    ///
    /// 默认 503：没接录制引擎时绝不用空列表冒充「没有在线房间」。
    async fn nsfw_rooms(
        &self,
        _platform: &str,
        _tab: &str,
        _limit: u32,
        _offset: u32,
    ) -> Result<(Vec<vigilrec_sources::adapters::RoomSummary>, u64), ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }
}

/// 后处理接缝。
#[async_trait::async_trait]
pub trait PostControl: Send + Sync {
    /// 对某个成品跑一遍后处理流水线。
    async fn run_artifact(&self, artifact_id: &str) -> Result<(), ApiError>;

    /// 删除一条成品录制，必须经 PostQueue 四权守卫（cancel / busy）。
    ///
    /// 默认实现返回 503：没接后处理服务时，handler 不退回自己 `remove_file`
    /// ——那会绕过四权守卫，在后处理写盘时删文件留下半截产物。
    async fn delete_artifact(&self, _path: &Path) -> Result<(), ApiError> {
        Err(ApiError::unavailable("后处理服务"))
    }
}

/// 未接引擎时的空实现：一律 503。
#[derive(Debug, Default)]
pub struct NoopControl;

#[async_trait::async_trait]
impl RoomControl for NoopControl {
    async fn start(&self, _room_id: &str) -> Result<(), ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    async fn stop(&self, _room_id: &str) -> Result<(), ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    async fn probe(&self, _room_id: &str) -> Result<ProbeResult, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }
}

#[async_trait::async_trait]
impl PostControl for NoopControl {
    async fn run_artifact(&self, _artifact_id: &str) -> Result<(), ApiError> {
        Err(ApiError::unavailable("后处理服务"))
    }
}

/// 共享状态。
/// 默认就绪探针：配置可读 + 输出盘水位可开新录制。
///
/// **不把「redb 可写」写进默认集**：`AppState::new` 时 `repo` 还是 `None`
/// （由 `with_repo` 后注入），此时加一条恒失败的 db 探针会让 `/readyz`
/// 在纯 API 模式下永久 503。db 探针由装配层在拿到 `Repo` 后自行追加。
pub fn default_readiness(
    config: &Arc<ConfigEditor>,
    lifecycle: &Arc<Mutex<vigilrec_capture::LifecycleSet>>,
) -> Readiness {
    let mut r = Readiness::new();

    let store = config.store().clone();
    r.register("config", move || {
        let cfg = store.load_full();
        if cfg.output.staging.trim().is_empty() {
            return Err("output.staging 为空".to_string());
        }
        Ok(())
    });

    // 按域探盘（12§9.1）：每个 profile 有自己的 `storage_root` 与 `disk_watermark`。
    // 用整机口径会把「NSFW 小盘满了」误报成「整机不可用」，也会把「FSW 大盘还宽裕」
    // 误当成「NSFW 还能录」——两个域一起停或一起放行，都是错的。
    let lifecycle = lifecycle.clone();
    r.register("disk", move || {
        let guard = lifecycle.lock();
        for d in guard.domains() {
            let wm = d.watermark();
            for path in d
                .staging_roots()
                .iter()
                .map(std::path::PathBuf::as_path)
                .chain(std::iter::once(d.archive()))
            {
                if !path.exists() {
                    // 目录还没建出来不算不就绪：首次启动时 staging 由录制层创建，
                    // 这里判失败会让新装实例永远起不来。
                    continue;
                }
                let space = vigilrec_state::disk::probe_disk(path)
                    .map_err(|e| format!("[{}] {} 探测失败：{e}", d.domain(), path.display()))?;
                if vigilrec_state::disk::judge(space, wm) == vigilrec_state::disk::WaterLevel::Stop
                {
                    return Err(format!(
                        "[{}] {} 剩余 {:.1}%（低于停录水位）",
                        d.domain(),
                        path.display(),
                        space.available_pct()
                    ));
                }
            }
        }
        Ok(())
    });

    r
}

pub struct AppState {
    /// 配置编辑器（唯一写入口）。
    pub config: Arc<ConfigEditor>,
    /// 事件总线（流水通道）。
    pub bus: Arc<Mutex<EventBus>>,
    /// 房间实时状态权威缓存（状态通道，SSE 从这里订阅）。
    pub state_hub: Arc<Mutex<vigilrec_capture::StateHub>>,
    /// 鉴权。
    pub auth: Arc<Mutex<Authenticator>>,
    /// 房间运行态。
    pub runtime: Arc<RuntimeRegistry>,
    /// 文件系统白名单。
    pub fs: Arc<PathGuard>,
    /// 录制引擎。
    pub control: Arc<dyn RoomControl>,
    /// 后处理。
    pub post: Arc<dyn PostControl>,
    /// 状态库（可选：未初始化时相关端点返 503）。
    pub repo: Option<Arc<vigilrec_state::repo::Repo>>,
    /// 进程启动时刻（ms）。
    pub started_ms: i64,
    /// 存活信号（主循环每轮 beat）。
    pub liveness: Arc<Liveness>,
    /// 就绪探针集合。
    pub readiness: Arc<Readiness>,
    /// 指标注册表。
    pub metrics: Arc<PipelineMetrics>,
    /// 通知分发中枢（`18§5` / N-10：改 `alert` 配置后热重载）。
    pub notify: Arc<vigilrec_notify::NotifyHub>,
    /// 代理三腿注册表（PX-2：`PUT /api/config` 后热加载）。
    pub legs: Arc<vigilrec_net::LegRegistry>,
    /// 代理出口跟踪（PX-6：出口 IP 漂移检测）。
    pub exits: Arc<vigilrec_net::ExitTracker>,
    /// 最近一次单腿探测结果（PX-6 周期任务写、`/api/proxy/status` 读）。
    ///
    /// 键是腿名；周期任务与手动 `/api/proxy/test` 共用同一份缓存，避免出现
    /// 「刚测过但状态页看不到」或两套结果互相覆盖。
    pub proxy_last: Arc<Mutex<std::collections::BTreeMap<String, crate::proxy_api::LastProbe>>>,
    /// 指纹档名（探测时复用同一档，避免「探测能通、录制不通」）。
    pub profile_name: String,
    /// 自更新进度槽（`update-progress` SSE 的唯一来源）。
    pub update: Arc<crate::update_api::UpdateSlot>,
    /// 文件变更队列（`fs-change` SSE 的生产源，按路径防抖后入队）。
    pub fs_changes: Arc<Mutex<VecDeque<FsChange>>>,
    /// SSE 帧版本号（单调递增，供前端丢弃旧帧）。
    frame_version: AtomicU64,
    /// 域磁盘生命周期（12§9.1）：一域一实例，各自探各自的盘、各自的留存策略。
    ///
    /// 放在 `AppState` 而不是 `Engine` 里，是因为就绪探针、`/api/system/disk`、
    /// 观测快照三处都要读它，而这三处只拿到 `AppState`。装配层用
    /// [`AppState::with_lifecycle`] 注入与调度器共享的同一份。
    pub lifecycle: Arc<Mutex<vigilrec_capture::LifecycleSet>>,
    /// ECH 客户端集合（22§2.2）：base 兼 DoH 传输与 fail-open 回退，
    /// 各目标主机的 ECHConfigList 由借用源域动态解析。
    pub ech: Arc<vigilrec_net::EchClients>,
    /// 运行态目录（`data/state/`）：`/api/cache` 靠它定位可再生的缓存文件。
    ///
    /// 不放进 `AppState::new` 的必填参数，是因为纯路由单测没有数据目录；
    /// 未注入时缓存端点按「无缓存」返回，而不是 panic 或 503。
    pub state_dir: PathBuf,
    /// 凭据目录（`data/secrets/`）：访问密码等落盘位置。
    ///
    /// 与运行态分开放：`state/` 可整体备份/迁移，`secrets/` 不进备份产物。
    pub secrets_dir: PathBuf,
    /// 在线预测引擎（L2-15）：`/api/cache` 要读样本条数与模型就绪态。
    ///
    /// 与 `Engine` 共享同一份 `Arc`——各持一份会让「清完缓存但预测引擎
    /// 还拿着旧样本」，清缓存看起来没生效。
    pub predictor: Option<Arc<vigilrec_net::PredictionEngine>>,
    /// CDN 选路器（L2-14）：清缓存要连同它的内存评分账一起归零，
    /// 否则退出时 `CdnStateGuard` 会把刚删掉的 `cdn_selector.json` 写回去。
    pub cdn: Option<Arc<vigilrec_net::CdnSelector>>,
    /// 封面图缓存索引（`/api/cover`）。
    ///
    /// 图片本体在 `data/state/covers/`，内存只留「键 → MIME/到期」的索引。放在
    /// `AppState` 而不是某个 `Engine` 字段里，是因为它**与录制无关**：任何
    /// 页面渲染封面都走它，而 `Engine` 在只读路由单测里根本不存在。
    pub covers: Arc<crate::cover_cache::CoverCache>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("started_ms", &self.started_ms)
            .field("has_repo", &self.repo.is_some())
            .finish_non_exhaustive()
    }
}

impl AppState {
    /// 用配置存储装配（引擎用空实现）。
    pub fn new(store: Arc<ConfigStore>, fs: PathGuard) -> Self {
        let mut bus = EventBus::new(crate::events::EVENT_BUFFER_CAP);
        let _ = bus.publish(
            BusEvent::new(
                crate::events::EventLevel::Info,
                crate::events::NotifyCategory::System,
                "system.started",
                i64::try_from(now_wall_ms()).unwrap_or(0),
            )
            .with_detail("version", env!("CARGO_PKG_VERSION")),
        );
        let config = Arc::new(ConfigEditor::new(store));
        let alert = config.store().load_full().alert.clone();
        let notify = vigilrec_notify::NotifyHub::from_config(
            &alert,
            vigilrec_notify::Client::new(
                vigilrec_net::PlainClient::new() as Arc<dyn vigilrec_net::HttpClient>
            ),
        );
        let bus = Arc::new(Mutex::new(bus));
        // 通知中枢的应用内接收端：告警既发外部渠道，也进通知中心（18§7）。
        notify.attach_sink(crate::notify_bridge::NotifyBridge::new(bus.clone()).shared());
        let full = config.store().load_full();
        let ech = vigilrec_net::NetClient::build_ech_clients(
            vigilrec_net::ClientProfile::browser(&full.net.browser_profile),
            &full.net.ech_hosts,
        );
        let legs = Arc::new(
            vigilrec_net::LegRegistry::from_net_config(
                &full.net,
                vigilrec_net::ClientProfile::browser(&full.net.browser_profile),
                None,
                vigilrec_net::HostLimiter::new(vigilrec_net::LimitConfig::from_net(
                    &full.net.limits,
                )),
            )
            .unwrap_or_else(|e| {
                // 配置非法时**不 panic**：HTTP 服务起不来会让用户连改配置的
                // 页面都打不开。留三腿全直连，等用户改完配置触发热加载。
                tracing::warn!("代理配置非法，三腿暂按直连：{e}");
                vigilrec_net::LegRegistry::new(
                    vigilrec_net::ClientProfile::browser(&full.net.browser_profile),
                    None,
                    vigilrec_net::HostLimiter::new(vigilrec_net::LimitConfig::from_net(
                        &full.net.limits,
                    )),
                )
            }),
        );
        let profile_name = full.net.browser_profile.clone();
        let lifecycle = Arc::new(Mutex::new(vigilrec_capture::LifecycleSet::from_config(
            &full,
        )));
        Self {
            update: crate::update_api::UpdateSlot::new(),
            fs_changes: Arc::new(Mutex::new(VecDeque::new())),
            readiness: Arc::new(default_readiness(&config, &lifecycle)),
            lifecycle,
            ech,
            notify,
            legs,
            exits: Arc::new(vigilrec_net::ExitTracker::new()),
            proxy_last: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            profile_name,
            config,
            bus,
            state_hub: Arc::new(Mutex::new(vigilrec_capture::StateHub::new())),
            auth: Arc::new(Mutex::new(Authenticator::disabled())),
            runtime: Arc::new(RuntimeRegistry::new()),
            fs: Arc::new(fs),
            control: Arc::new(NoopControl),
            post: Arc::new(NoopControl),
            repo: None,
            started_ms: i64::try_from(now_wall_ms()).unwrap_or(0),
            liveness: Arc::new(Liveness::new()),
            metrics: Arc::new(PipelineMetrics::new()),
            frame_version: AtomicU64::new(1),
            state_dir: PathBuf::from("./data/state"),
            secrets_dir: PathBuf::from("./data/secrets"),
            predictor: None,
            cdn: None,
            covers: Arc::new(crate::cover_cache::CoverCache::new()),
        }
    }

    /// 注入运行态/凭据目录与预测引擎（`/api/cache` 的数据来源）。
    #[must_use]
    pub fn with_cache_sources(
        mut self,
        state_dir: PathBuf,
        secrets_dir: PathBuf,
        predictor: Option<Arc<vigilrec_net::PredictionEngine>>,
        cdn: Option<Arc<vigilrec_net::CdnSelector>>,
    ) -> Self {
        self.state_dir = state_dir;
        self.secrets_dir = secrets_dir;
        // 旧版 `room_meta.json` 只做一次性迁移：读过即止，之后新数据只写 redb。
        self.runtime
            .import_legacy_meta(&self.state_dir.join("room_meta.json"));
        // 封面名字索引随状态目录懒加载：多彩按主播名复用鲍鱼半糖封面靠它。
        self.covers.load_name_index(&self.state_dir);
        self.predictor = predictor;
        self.cdn = cdn;
        self
    }

    // ------------------------------------------------------ 密钥表委托
    //
    // 密钥表在 `Engine` 里（`Arc<RwLock<MouflonKeys>>`），`AppState` 只经
    // `RoomControl` 接缝访问。不把 `Arc<RwLock<..>>` 直接塞进 `AppState` 的理由
    // 与 `predictor`/`cdn` 相反：那两个是**只读查询**（清缓存时归零），密钥表
    // 有「增 / 删 / 覆盖」三种写语义，接缝上多一个写入口就等于多一条绕过引擎
    // 的路径——引擎在录制时正是从同一把锁里读密钥的。

    /// 读密钥表快照。
    pub fn mouflon_keys(&self) -> Result<Vec<vigilrec_media::MouflonEntry>, ApiError> {
        self.control.mouflon_keys()
    }

    /// 写入/覆盖一条密钥。
    pub fn mouflon_insert(
        &self,
        pkey: &str,
        pdkey: Option<&str>,
        keystream: Option<&str>,
    ) -> Result<(), ApiError> {
        self.control.mouflon_insert(pkey, pdkey, keystream)
    }

    /// 删一条密钥。
    pub fn mouflon_remove(&self, pkey: &str) -> Result<bool, ApiError> {
        self.control.mouflon_remove(pkey)
    }

    /// 立刻同步一次。
    pub async fn mouflon_sync(&self) -> Result<usize, ApiError> {
        self.control.mouflon_sync().await
    }

    /// 鲍鱼子平台列表（委托录制引擎，见 `RoomControl::baoyu_platforms`）。
    pub async fn baoyu_platforms(
        &self,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuSubPlatform>, ApiError> {
        self.control.baoyu_platforms().await
    }

    /// 鲍鱼子平台房间列表。
    pub async fn baoyu_rooms(
        &self,
        plat_id: i64,
        keyword: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuRoom>, ApiError> {
        self.control.baoyu_rooms(plat_id, keyword).await
    }

    /// 鲍鱼强制登录。
    pub async fn baoyu_login(&self) -> Result<bool, ApiError> {
        self.control.baoyu_login().await
    }

    /// 鲍鱼游客登录（委托录制引擎，见 `RoomControl::baoyu_guest_login`）。
    pub async fn baoyu_guest_login(&self) -> Result<bool, ApiError> {
        self.control.baoyu_guest_login().await
    }

    /// 鲍鱼登录态快照（委托录制引擎，见 `RoomControl::baoyu_token_state`）。
    pub async fn baoyu_token_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::baoyu::TokenState, ApiError> {
        self.control.baoyu_token_state().await
    }

    /// 多彩子平台列表（委托录制引擎，见 `RoomControl::duocai_platforms`）。
    pub async fn duocai_platforms(
        &self,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuSubPlatform>, ApiError> {
        self.control.duocai_platforms().await
    }

    /// 多彩子平台房间列表。
    pub async fn duocai_rooms(
        &self,
        plat_id: i64,
        keyword: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuRoom>, ApiError> {
        self.control.duocai_rooms(plat_id, keyword).await
    }

    /// 多彩强制登录。
    pub async fn duocai_login(&self) -> Result<bool, ApiError> {
        self.control.duocai_login().await
    }

    /// 多彩游客登录。
    pub async fn duocai_guest_login(&self) -> Result<bool, ApiError> {
        self.control.duocai_guest_login().await
    }

    /// 多彩登录态快照。
    pub async fn duocai_token_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::baoyu::TokenState, ApiError> {
        self.control.duocai_token_state().await
    }

    /// BIGO 官网在线房间列表（委托录制引擎，见 `RoomControl::bigo_rooms`）。
    pub async fn bigo_rooms(
        &self,
        tab: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::bigo::BigoRoom>, ApiError> {
        self.control.bigo_rooms(tab).await
    }

    /// Stripchat 在线房间列表（委托录制引擎，见 `RoomControl::stripchat_rooms`）。
    pub async fn stripchat_rooms(
        &self,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<
        (
            Vec<vigilrec_sources::adapters::stripchat::StripchatRoom>,
            u64,
        ),
        ApiError,
    > {
        self.control.stripchat_rooms(tab, limit, offset).await
    }

    /// FC2 在线房间列表（委托录制引擎，见 `RoomControl::fc2_rooms`）。
    pub async fn fc2_rooms(
        &self,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<vigilrec_sources::adapters::fc2::Fc2Room>, u64), ApiError> {
        self.control.fc2_rooms(tab, limit, offset).await
    }

    /// 通用在线房间列表（委托录制引擎，见 `RoomControl::nsfw_rooms`）。
    pub async fn nsfw_rooms(
        &self,
        platform: &str,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<vigilrec_sources::adapters::RoomSummary>, u64), ApiError> {
        self.control.nsfw_rooms(platform, tab, limit, offset).await
    }

    /// 换录制引擎。
    #[must_use]
    pub fn with_control(mut self, control: Arc<dyn RoomControl>) -> Self {
        self.control = control;
        self
    }

    /// 换后处理。
    #[must_use]
    pub fn with_post(mut self, post: Arc<dyn PostControl>) -> Self {
        self.post = post;
        self
    }

    /// 换通知中枢（装配层可注入带真实 `NetClient` 的实例）。
    #[must_use]
    pub fn with_notify(mut self, notify: Arc<vigilrec_notify::NotifyHub>) -> Self {
        // 换中枢时把应用内接收端重新挂上——否则注入的新 hub 只发外部渠道，
        // 通知中心会突然变空（用户看到的是「告警没了」而不是「换了 hub」）。
        notify.attach_sink(crate::notify_bridge::NotifyBridge::new(self.bus.clone()).shared());
        self.notify = notify;
        self
    }

    /// 接状态库。
    #[must_use]
    pub fn with_repo(mut self, repo: Arc<vigilrec_state::repo::Repo>) -> Self {
        // 房间元数据以 redb `rooms` 表为唯一本地来源：接入时先把表读进内存缓存，
        // 列表首屏即可显示主播名/标题/封面，不必等本轮探测。
        self.runtime.attach_repo(repo.clone());
        self.repo = Some(repo);
        self
    }

    /// 注入与录制引擎共享的房间状态总线（SSE 状态订阅的唯一来源）。
    #[must_use]
    pub fn with_state_hub(mut self, hub: Arc<Mutex<vigilrec_capture::StateHub>>) -> Self {
        self.state_hub = hub;
        self
    }

    /// 换运行态注册表（装配层需要与录制引擎共享同一份）。
    ///
    /// 引擎写、HTTP 读。不共享的话录制在跑而面板全是 `Idle`，用户只能靠
    /// 磁盘上多出来的文件判断录没录。
    #[must_use]
    pub fn with_runtime(mut self, runtime: Arc<RuntimeRegistry>) -> Self {
        self.runtime = runtime;
        self
    }

    /// 换指标账本（装配层需要与录制引擎共享同一份）。
    ///
    /// 引擎累加、`/metrics` 与 `/api/stats` 读。各持一份会让「录制在跑但
    /// `recorder_bytes_total` 一直是 0」，`RoomStuckRecording` 告警天天响。
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<PipelineMetrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// 换就绪探针集合。
    ///
    /// 默认集里只有 `config` 与 `disk`（`default_readiness`）。`db` 探针**不能**
    /// 放进默认集：纯 API 模式（没接 `Repo`）下它会永久失败，`/readyz` 永远 503，
    /// 容器编排会一直重启一个其实健康的实例。所以由装配层在拿到 `Repo` 之后追加。
    #[must_use]
    pub fn with_readiness(mut self, readiness: Readiness) -> Self {
        self.readiness = Arc::new(readiness);
        self
    }

    /// 换域磁盘生命周期总控。
    ///
    /// 装配层必须注入与调度器共享的同一份：调度器按它判「域满盘停录」，
    /// 接入层按它探盘/出快照。各持一份会让面板显示还有空间、调度器却已经停录。
    #[must_use]
    pub fn with_lifecycle(mut self, lifecycle: Arc<Mutex<vigilrec_capture::LifecycleSet>>) -> Self {
        self.lifecycle = lifecycle;
        self
    }

    /// 换鉴权器。
    #[must_use]
    pub fn with_auth(mut self, auth: Authenticator) -> Self {
        self.auth = Arc::new(Mutex::new(auth));
        self
    }

    /// 挂载事件/通知落盘（`data/state/events.jsonl` / `data/state/notifications.json`）。
    ///
    /// 必须在开始对外服务前调用：会把「本次启动期已产生的事件」接到历史之后，
    /// 并载回未读数与已读态。失败只降级为纯内存，不影响启动。
    pub fn enable_event_persistence(&self, state_dir: &std::path::Path) {
        self.bus.lock().attach_persistence(state_dir);
    }

    /// 取下一个帧版本。
    pub fn next_frame_version(&self) -> u64 {
        self.frame_version.fetch_add(1, Ordering::SeqCst)
    }

    /// 记录一次文件变更，供 SSE `fs-change` 帧消费。
    ///
    /// 队列有上限：文件改动风暴时丢弃最旧的，避免 SSE 连接长期断开后一次性
    /// 吐出几千条变更把浏览器打死。
    pub fn publish_fs_change(&self, path: PathBuf, kind: ChangeKind) {
        let now = i64::try_from(now_wall_ms()).unwrap_or(0);
        let mut q = self.fs_changes.lock();
        if q.len() >= crate::fs_watch::MAX_PENDING_PATHS {
            q.pop_front();
        }
        q.push_back(FsChange {
            path,
            kind,
            class: "config".into(),
            first_seen_ms: now,
            last_seen_ms: now,
            repeats: 1,
        });
    }

    /// 取走待推送的文件变更（每条只推一次）。
    pub fn drain_fs_changes(&self) -> Vec<FsChange> {
        let mut q = self.fs_changes.lock();
        q.drain(..).collect()
    }

    /// 状态库，未接入时 503。
    pub fn repo(&self) -> ApiResult<&Arc<vigilrec_state::repo::Repo>> {
        self.repo
            .as_ref()
            .ok_or_else(|| ApiError::unavailable("状态库"))
    }
}

/// 默认指标路径（`21§6`）。
pub const DEFAULT_METRICS_PATH: &str = "/metrics";

/// 不可被 `observe.metrics_path` 占用的路径。
///
/// 占用它们会让探针 / 鉴权 / 静态兜底失效：`/healthz` 变成 Prometheus 文本 →
/// 编排层判死并重启；`/api/...` 变成指标 → 前端 `JSON.parse` 报错。
const RESERVED_PATHS: &[&str] = &[
    "/healthz",
    "/readyz",
    "/api/info",
    "/api/config",
    "/api/events",
    "/api/system",
    "/api/system/self_update",
    "/api/stats",
    "/api/settings/ia",
    "/api/alert/test",
];

/// 当前生效的指标路径：非法或与内建路由冲突时回退默认值。
///
/// 请求时动态判定，因此改 `observe.metrics_path` 无需重启即可生效。
fn effective_metrics_path(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() || !raw.starts_with('/') || RESERVED_PATHS.contains(&raw) {
        DEFAULT_METRICS_PATH.to_string()
    } else {
        raw.to_string()
    }
}

/// 装配全部路由。
///
/// 公开路由（无需鉴权）：`GET /api/info`、`/api/auth/*`。
/// 其余一律过 [`require_auth`]。
pub fn build_router(state: Arc<AppState>) -> Router {
    // 指标路径可配（`21§6`）。默认 `/metrics`；配成与内建路由撞车时回退默认值——
    // 用户把 `metrics_path` 填成 `/healthz` 会让探针变成 Prometheus 文本，
    // 编排层拿不到 `status: ok` 就把进程反复重启，而错在配置里不在进程里。
    // 实际匹配放在 `static_handler` 里做，确保运行期改路径后下一请求即生效。
    {
        let raw = state
            .config
            .store()
            .load_full()
            .observe
            .metrics_path
            .trim()
            .to_string();
        if effective_metrics_path(&raw) != raw {
            tracing::warn!("observe.metrics_path 非法或与内建路由冲突，回退 /metrics：{raw}");
        }
    }
    let public = Router::new()
        .route("/api/info", get(info))
        .route("/api/auth/status", get(auth_status))
        .route("/api/auth/setup", post(auth_setup))
        .route("/api/auth/login", post(auth_login))
        // 探针与指标**必须在鉴权层外**：k8s / Prometheus 的抓取端不带 token，
        // 挡在后面等于探针永远 401、进程被反复重启。三个端点都只回非敏感信息。
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        // 前端产物挂在兜底上，**必须在鉴权层外**：前端本身不含敏感信息
        // （凭据都在 API 后面），但把登录页也挡在鉴权后面会死锁——没有 token
        // 就取不到登录页，也就永远拿不到 token。
        // 指标路径也由兜底按当前配置动态匹配（见 `static_handler`）。
        .fallback(static_handler);

    let protected = Router::new()
        .route("/api/system", get(system_overview))
        .route("/api/system/load", get(system_load))
        .route("/api/system/disk", get(system_disk))
        .route("/api/stats", get(stats_overview))
        .route("/api/settings/ia", get(settings_ia))
        .route("/api/app_state", get(app_state_handler))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/raw-config", get(get_raw_config).put(put_raw_config))
        .route("/api/events", get(crate::routes_sse::events_handler))
        .route("/api/events/clear", post(crate::routes_sse::clear_events))
        .route(
            "/api/notifications",
            get(crate::routes_sse::list_notifications)
                .delete(crate::routes_sse::clear_notifications),
        )
        .route(
            "/api/notifications/read",
            post(crate::routes_sse::mark_notifications_read),
        )
        .route("/api/auth/logout", post(auth_logout))
        .merge(crate::meta_api::router())
        .merge(crate::proxy_api::router())
        .merge(crate::diagnose_api::router())
        .merge(crate::alert_api::router())
        .merge(crate::update_api::router())
        .merge(crate::rooms_api::router())
        .merge(crate::data_api::router())
        .merge(crate::cache_api::router())
        .merge(crate::secret_api::router())
        .merge(crate::mouflon_api::router())
        .merge(crate::platform_health_api::router())
        .merge(crate::cover_cache::router());

    // 平台专属接口统一由 `platform_api::routers()` 提供：装配层不认识平台名，
    // 新增平台只改那一张表。必须在 `.layer(require_auth)` 之前合并，否则后并进来
    // 的路由会绕过鉴权层。
    let protected = crate::platform_api::routers()
        .into_iter()
        .fold(protected, |acc, r| acc.merge(r))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_auth,
        ));

    public.merge(protected).with_state(state)
}

/// `/healthz`：只回「进程还活着」，不碰磁盘/网络/redb。
///
/// 刻意不看 `readyz` 的那些条件：依赖挂了应该由 `readyz` 表达并由调度器
/// 停止派活，而不是让编排层把进程重启一遍——重启救不了满盘。
async fn healthz(State(st): State<Arc<AppState>>) -> Response {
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
async fn readyz(State(st): State<Arc<AppState>>) -> Response {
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
fn metrics_response(st: &AppState) -> Response {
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
async fn system_overview(
    State(st): State<Arc<AppState>>,
) -> Json<vigilrec_observe::api::SystemView> {
    Json(crate::observe_bridge::system_view(&st))
}

/// `/api/stats`：按状态、协议、成品的细分统计（`20-执行与运维` §2.1）。
///
/// 额外挂 `process` 字段：进程级 CPU/内存分账（main / module / ffmpeg / other）。
/// 用 `Value` 而不是 `StatsView` 是为了不惊动 `observe` 的纯编码契约——那份
/// `StatsView` 由 `observe_bridge` 统一生成，这里的包装只加一个观测面字段。
async fn stats_overview(State(st): State<Arc<AppState>>) -> Json<Value> {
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

/// 鉴权中间件。
///
/// token 来源三选一：`Authorization: Bearer <t>`、`X-Auth-Token: <t>`、
/// `?token=<t>`。**必须支持 query**：浏览器的 `EventSource` 无法设置请求头，
/// 只认 header 会让「启用鉴权后 SSE 永远 401」——而 SSE 正是唯一的状态通道。
pub async fn require_auth(State(st): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let enabled = st.auth.lock().is_enabled();
    if !enabled {
        return next.run(req).await;
    }

    let token = token_from_request(&req);
    let Some(token) = token else {
        return ApiError::unauthorized(codes::AUTH_MISSING, "缺少访问令牌").into_response();
    };
    let ip = client_ip(req.headers());
    let now = i64::try_from(now_wall_ms()).unwrap_or(0);
    // 校验结果先取出来再 await：`parking_lot` 的守卫不是 `Send`，把它带过
    // `next.run(req).await` 会让整个中间件的 Future 变成非 `Send`，axum 直接
    // 拒绝这个 layer（报错只说「Service 未实现」，看不出真实原因）。
    let verdict = {
        let mut auth = st.auth.lock();
        auth.verify(&token, ip.as_deref().unwrap_or(""), now)
    };
    match verdict {
        Ok(_) => next.run(req).await,
        Err(e) => ApiError::from(e).into_response(),
    }
}

/// 从请求里取 token。
pub fn token_from_request(req: &Request) -> Option<String> {
    if let Some(t) = extract_token(
        req.headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
    ) {
        return Some(t);
    }
    if let Some(t) = req
        .headers()
        .get("x-auth-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(t.to_string());
    }
    req.uri().query().and_then(|q| {
        q.split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == "token")
            .map(|(_, v)| crate::fsguard::decode_path_param(v))
            .filter(|s| !s.is_empty())
    })
}

/// 取客户端 IP。
///
/// **只信 socket 层，不信 `X-Forwarded-For`**：本项目默认直接对外监听，
/// 没有可信反向代理；采信客户端自己写的头等于让攻击者用 `X-Forwarded-For: 127.0.0.1`
/// 绕过按 IP 的锁定计数。
fn client_ip(_headers: &HeaderMap) -> Option<String> {
    None
}

// ------------------------------------------------------------------ info

/// `GET /api/info`
async fn info(State(st): State<Arc<AppState>>) -> Json<Value> {
    let uptime_ms = i64::try_from(now_wall_ms()).unwrap_or(0) - st.started_ms;
    Json(json!({
        "name": SERVICE_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "api_version": API_VERSION,
        "build": option_env!("VIGILREC_BUILD").unwrap_or("dev"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "platform_matrix_version": PLATFORM_MATRIX_VERSION,
        "uptime_ms": uptime_ms.max(0),
        "auth_enabled": st.auth.lock().is_enabled(),
        "config_version": st.config.version(),
    }))
}

// ---------------------------------------------------------------- system

/// `GET /api/system/load`
///
/// `mem_total` / `mem_used` 直接用采样器给的字节数：采样器跑的是 `sysinfo`，
/// 各平台都能拿到真值。早先这里走 `total_memory_bytes()` 读 `/proc/meminfo`，
/// macOS 上恒返回 0，面板因此永远显示「内存 0%」。
async fn system_load() -> Json<Value> {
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
async fn system_disk(State(st): State<Arc<AppState>>) -> Json<Value> {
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

// ------------------------------------------------------------- app_state

/// `GET /api/app_state`
///
/// 四切片一次给全（契约 §1 第 3 条）：`rooms`/`platforms`/`settings`/`events`。
async fn app_state_handler(State(st): State<Arc<AppState>>) -> Json<AppSnapshot> {
    let cfg = st.config.store().load_full();
    let bus = st.bus.lock();
    let version = st.config.version();
    Json(build_snapshot(&cfg, Some(&bus), version))
}

// ----------------------------------------------------------------- config

/// `GET /api/config`：**已脱敏**的整份配置。
async fn get_config(State(st): State<Arc<AppState>>) -> Json<Value> {
    let cfg = st.config.store().load_full();
    let masked = cfg.masked();
    Json(json!({
        "config": serde_json::to_value(&masked).unwrap_or(Value::Null),
        "version": st.config.version(),
    }))
}

/// `PUT /api/config`：**两种请求体形态共用一个端点**。
///
/// # 形态一：单字段原子更新（契约 `04§3.7` / `16§12.3`）
///
/// body 是 `{"field": "...", "value": ..., "version": ...}`，走
/// [`crate::state::ConfigEditor::update`]：只改这一个字段、带乐观锁、不碰其它
/// 并发改动。**这是前端唯一在用的形态**（`web/src/api/client.ts` 的
/// `updateField`），也是文档 `04§3.7` 点名的契约。
///
/// # 形态二：整份替换（保留给 CLI / 运维脚本）
///
/// body 是裸配置对象，或 `{"config": {...}}`。走
/// [`crate::state::ConfigEditor::replace`]。
///
/// # 为什么必须分流
///
/// `Config` 没有 `deny_unknown_fields`，所以 `{"field":"a","value":1}` 会被
/// 静默反序列化成**一份全默认配置**——`replace` 随后把 `config.yml` 覆盖成
/// 默认值。用户点一下「仅录制音频」开关，整个配置（房间、凭据、代理）就没了。
/// 判据取「顶层同时含 `field` 且含 `value`」：整份配置里没有叫 `field` 的段，
/// 也不会有人把房间列表写成 `value`，所以这个判据不会误伤形态二。
/// 04§12.4/§12.5 三张治理表的机器可读镜像；纯静态，不读配置。
pub async fn settings_ia() -> Json<serde_json::Value> {
    Json(vigilrec_config::layering::ia_snapshot())
}

async fn put_config(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    if let Some(update) = parse_field_update(&body)? {
        return put_field_update(&st, update);
    }
    if contains_mask(&body) {
        return Err(ApiError::bad_request(
            codes::CONFIG_MASKED_PAYLOAD,
            "提交的配置含脱敏占位符 `***`，整份替换会覆盖真实凭据；请改用单字段更新",
        ));
    }
    let raw = body.get("config").cloned().unwrap_or(body);
    let cfg: vigilrec_config::Config = serde_json::from_value(raw).map_err(|e| {
        ApiError::bad_request(codes::CONFIG_BAD_VALUE, format!("配置解析失败：{e}"))
    })?;
    let out = st.config.replace(cfg)?;
    // 配置落盘即文件变更：SSE 推 fs-change，前端据此刷新列表而非轮询。
    st.publish_fs_change(st.config.store().path().to_path_buf(), ChangeKind::Modified);
    let reloaded = reload_notify(&st);
    // 代理热加载失败不该让整个配置保存失败：配置本身可能已经落盘（用户改的
    // 是别的字段），回滚配置会让「只是顺手点保存」变成配置丢失。
    let proxy = reload_proxy(&st)
        .map(|r| json!({ "generation": r.generation, "changed": r.changed.len() }))
        .map_err(|e| e.to_string());
    reload_lifecycle(&st);
    Ok(Json(json!({
        "changed": out.changed,
        "version": out.version,
        "notify": reloaded,
        "proxy": proxy,
    })))
}

/// 判定请求体是不是单字段更新形态，是则解析出来。
///
/// 只有**顶层同时含 `field` 与 `value`** 才算：这是 `04§3.7` 的 body 形状。
/// 判据刻意不用「含 `field` 就够了」——那样一个手滑写成
/// `{"field":"x"}`（漏了 value）的整份配置会被当成单字段更新，得到一条
/// 莫名其妙的 400，而正确的反馈是「配置解析失败：缺少 rooms」。
fn parse_field_update(body: &Value) -> ApiResult<Option<crate::state::FieldUpdate>> {
    let obj = match body.as_object() {
        Some(o) => o,
        None => return Ok(None),
    };
    if !obj.contains_key("field") || !obj.contains_key("value") {
        return Ok(None);
    }
    let update: crate::state::FieldUpdate = serde_json::from_value(body.clone()).map_err(|e| {
        ApiError::bad_request(codes::CONFIG_BAD_PATH, format!("字段更新体非法：{e}"))
    })?;
    Ok(Some(update))
}

/// 执行一次单字段更新并返回契约响应。
///
/// 响应体与整份替换保持同形（`changed`/`version`/`notify`/`proxy`），前端
/// `UpdateOutcome` 只读前三个，多给的字段不会破契约。
fn put_field_update(st: &AppState, update: crate::state::FieldUpdate) -> ApiResult<Json<Value>> {
    // 掩码回写：前端拿到的是 `***`（旧版服务端可能为 `ab***yz`），原样提交回来会把真实凭据覆盖成星号。
    //
    // 这里**静默跳过而不是报错**，因为这是前端正常路径：`PlatformConfigModal`
    // 的 draft 初值就是已脱敏快照，用户「只改 language 点保存」时密码框里预填
    // 的正是掩码。若返 400，整批字段更新会在密码那一项中断，用户看到的是
    // 「平台配置保存失败」而真正的原因藏在第五个字段里。跳过的语义与「留空
    // 表示不修改」（输入框 placeholder 的承诺）一致。
    if crate::state::is_mask_writeback(&update.value) {
        return Ok(Json(json!({
            "changed": false,
            "version": st.config.version(),
            "field": update.field,
            "skipped": "masked",
            "notify": Value::Null,
            "proxy": Value::Null,
        })));
    }
    let out = st.config.update(&update)?;
    // 只有真的改动了才热重载：`changed:false` 意味着磁盘和内存都没动，
    // 重建通知渠道/代理腿纯属浪费，还会打断在途扇出。
    let (reloaded, proxy) = if out.changed {
        st.publish_fs_change(st.config.store().path().to_path_buf(), ChangeKind::Modified);
        let n = reload_notify(st);
        let p = reload_proxy(st)
            .map(|r| json!({ "generation": r.generation, "changed": r.changed.len() }))
            .map_err(|e| e.to_string());
        // 改了 `profiles.*`/`recorder.min_file_size_mb` 就得让域水位跟上新阈值，
        // 否则新配的 stop_pct 要等到重启才生效。
        reload_lifecycle(st);
        (n, p)
    } else {
        (None, Ok(Value::Null))
    };
    Ok(Json(json!({
        "changed": out.changed,
        "version": out.version,
        "field": out.field,
        "notify": reloaded,
        "proxy": proxy,
    })))
}

/// 配置变更后热重载通知渠道（`18§5.2` / N-10）。
///
/// 只在 `alert` 段真的变了才重建渠道：每次 `PUT /api/config` 都重建会让
/// 去重表被搬运一遍（虽然逻辑上无损），且会打断正在进行中的扇出。
/// 返回值是 `(旧渠道数, 新渠道数)`，`None` 表示没动。
fn reload_notify(st: &AppState) -> Option<(usize, usize)> {
    let cfg = st.config.store().load_full();
    let (before, after) = st.notify.reload(&cfg.alert);
    if before == after && !st.notify.current().has_sink() {
        return None;
    }
    Some((before, after))
}

/// 按当前配置重建代理三腿（PX-2）。
///
/// **只重建代理相关部分**：profile 档、ECH、限流器都不动——重建限流器会把
/// 全局并发信号量归零，等于让所有在途请求的配额凭空消失。
pub fn reload_proxy(st: &AppState) -> Result<vigilrec_net::ReloadReport, String> {
    let cfg = st.config.store().load_full();
    let legs = vigilrec_net::ProxyLegs::from(&cfg.net.proxies);
    let auth = vigilrec_net::auth_from_config(&cfg.net.proxy_auth);
    // `net.limits.*` 与三腿共用同一个热加载入口：改了每 host 速率或全局
    // 并发上限，必须立刻生效。只在这里做而不在启动时单独处理，是因为
    // 启动路径本来就会 `from_net_config` 建一遍，两条路径各写一遍必然漂移。
    st.legs
        .limiter()
        .reload(vigilrec_net::LimitConfig::from_net(&cfg.net.limits));
    st.legs
        .apply(
            &legs,
            &auth,
            vigilrec_net::ProxyFallback::parse(&cfg.net.proxy_fallback),
            &cfg.net.proxy_backups,
        )
        .map_err(|e| e.to_string())
}

/// 配置变更后同步域磁盘生命周期（12§9.1）。
///
/// 不重建整个 `LifecycleSet` 而是增量 [`vigilrec_capture::LifecycleSet::sync_from_config`]：
/// 域根没变时保留清扫进度，否则每改一个无关开关都会把清扫周期打回「立刻到点」，
/// 触发一轮全量清扫。
fn reload_lifecycle(st: &AppState) {
    let cfg = st.config.store().load_full();
    st.lifecycle.lock().sync_from_config(&cfg);
}

impl AppState {
    /// 从磁盘重读配置并跑完整的热重载链（L0-7）。
    ///
    /// 这条路径专供**文件监听**：用户手改 `config.yml` 时走它，与走 HTTP 的三条
    /// 写入口（`PUT /api/config`、单字段更新、`PUT /api/raw-config`）等价——
    /// 都要经过 [`ConfigEditor`]、都要推进版本号、都要重载通知/代理/域水位。
    ///
    /// 三件事必须绑在一起，少一件就会出问题：
    ///
    /// - 只 `store.swap` 不推版本号 → 前端乐观锁永远 409（它拿的 `version` 不前进）。
    /// - 推了版本号但不重载代理 → 改了 `net.proxies` 却还在用旧出口，且用户以为生效了。
    /// - 不重载域水位 → 改了 `profiles.*.disk_watermark` 要等重启才按新阈值停录。
    ///
    /// 内容与当前快照相同时直接返回 `changed: false`：程序自己 `save()` 触发的
    /// 那次回调必然走到这里，不提前返回就会「保存→监听→再保存」无限循环。
    pub fn reload_from_disk(
        &self,
    ) -> Result<crate::state::UpdateOutcome, crate::state::UpdateError> {
        let out = self.config.replace_from_disk()?;
        if !out.changed {
            return Ok(out);
        }
        let _ = reload_notify(self);
        // 代理重建失败不该回滚配置：配置本身已经合法（validate 过了），失败的是
        // 建连（比如新代理地址不可解析）。把配置退回旧值会让用户「改完保存成功
        // 但刷新后变回去」，比代理暂时不通更难排查。
        if let Err(e) = reload_proxy(self) {
            tracing::warn!(error = %e, "配置热重载：代理三腿重建失败，继续使用旧出口");
        }
        reload_lifecycle(self);
        // 房间清单一律以配置为权威：热重载后同步进 redb `rooms` 表，
        // 但不覆盖表里已有的主播名/标题/封面/上次状态与统计。
        if let Some(repo) = &self.repo {
            let cfg = self.config.store().load_full();
            if let Err(e) = repo.sync_rooms(&cfg.rooms, vigilrec_config::clock::wall_ms()) {
                tracing::warn!(error = %e, "热重载同步房间元数据表失败");
            }
        }
        Ok(out)
    }

    /// 把事件交给通知中枢（后台执行，不阻塞请求）。
    ///
    /// `notify` 内部会做过滤/去重/扇出/重试，最坏情况要等 8s 超时 ×2 次重试。
    /// 在请求处理器里 await 会让「探测代理」这种诊断端点卡十几秒。
    pub fn spawn_notify(&self, ev: vigilrec_notify::Event) {
        let hub = self.notify.clone();
        let ts = ev.ts;
        vigilrec_task::TaskSet::process_global().spawn("notify-dispatch", async move {
            hub.notify(&ev, ts).await;
        });
    }

    /// 记录某腿最近一次探测结果（PX-6）。
    pub fn record_last_probe(
        &self,
        leg: vigilrec_net::ProxyLeg,
        outcome: crate::proxy_api::LastProbe,
    ) {
        self.proxy_last
            .lock()
            .insert(leg.as_str().to_string(), outcome);
    }

    /// 读某腿最近一次探测结果（`/api/proxy/status`）。
    pub fn last_probe(&self, leg: vigilrec_net::ProxyLeg) -> Option<crate::proxy_api::LastProbe> {
        self.proxy_last.lock().get(leg.as_str()).cloned()
    }
}

/// `GET /api/raw-config`：原文 YAML（**凭据已脱敏**）。
async fn get_raw_config(State(st): State<Arc<AppState>>) -> ApiResult<String> {
    let cfg = st.config.store().load_full();
    let masked = cfg.masked();
    let text = serde_yaml::to_string(&masked)
        .map_err(|e| ApiError::internal(format!("配置序列化失败：{e}")))?;
    Ok(text)
}

/// `PUT /api/raw-config`：按 YAML 原文整份替换。
async fn put_raw_config(State(st): State<Arc<AppState>>, body: String) -> ApiResult<Json<Value>> {
    if body.contains(crate::state::MASK_TOKEN) {
        return Err(ApiError::bad_request(
            codes::CONFIG_MASKED_PAYLOAD,
            "提交的配置含脱敏占位符 `***`，整份替换会覆盖真实凭据",
        ));
    }
    let cfg: vigilrec_config::Config = serde_yaml::from_str(&body).map_err(|e| {
        ApiError::bad_request(codes::CONFIG_BAD_VALUE, format!("YAML 解析失败：{e}"))
    })?;
    let out = st.config.replace(cfg)?;
    let _ = reload_notify(&st);
    reload_lifecycle(&st);
    let proxy = reload_proxy(&st)
        .map(|r| json!({ "generation": r.generation, "changed": r.changed.len() }))
        .map_err(|e| e.to_string());
    Ok(Json(json!({
        "changed": out.changed,
        "version": out.version,
        "proxy": proxy,
    })))
}

/// 递归查找掩码占位符。
///
/// 认 [`vigilrec_config::mask::is_masked`] 的两种形态（`***` 与 `ab***yz`）：
/// 只比 `== "***"` 会漏掉带首尾的掩码，而 `/api/config` 吐出来的密码字段
/// 正是后者——整份写回时漏判一次就等于销毁全部凭据。
fn contains_mask(v: &Value) -> bool {
    match v {
        Value::String(s) => vigilrec_config::mask::is_masked(s),
        Value::Array(items) => items.iter().any(contains_mask),
        Value::Object(map) => map.values().any(contains_mask),
        _ => false,
    }
}

// ------------------------------------------------------------------- auth

/// `GET /api/auth/status`
async fn auth_status(State(st): State<Arc<AppState>>) -> Json<Value> {
    let a = st.auth.lock();
    Json(json!({
        "enabled": a.is_enabled(),
        "needs_setup": a.needs_setup(),
        "has_password": a.has_password(),
        "session_count": a.session_count(),
    }))
}

/// `POST /api/auth/setup`：首次设置密码（**免登录**，仅在 `needs_setup` 时可用）。
///
/// 注意 `needs_setup` 要求 `enabled && password 为空`。默认 `disabled()` 起步的
/// 实例 `needs_setup()` 恒 false，setup 会被拒。但前端"设密码即启用"的交互是
/// 走的这条：disabled 时也应允许设密码来启用。因此这里把放行条件放宽为
/// 「尚未设密码」（`!has_password()`），设密码后 `set_password` 自动 enable。
#[derive(Debug, Deserialize)]
struct SetupBody {
    password: String,
}

async fn auth_setup(
    State(st): State<Arc<AppState>>,
    Json(body): Json<SetupBody>,
) -> ApiResult<Json<Value>> {
    let persist_path = st.secrets_dir.join("auth_pass");
    {
        let mut a = st.auth.lock();
        if a.has_password() {
            return Err(ApiError::conflict(
                codes::AUTH_ALREADY_SETUP,
                "密码已设置，请走登录接口",
            ));
        }
        a.set_password(&body.password)?;
        // 落盘失败只告警不阻断：内存已启用，本次运行是安全的；重启退回 disabled
        // 属于可接受降级，由用户重设。但不能静默——打 warn。
        if let Err(e) = a.persist_to(&persist_path) {
            tracing::warn!(path = %persist_path.display(), error = %e, "访问密码落盘失败");
        }
    }
    let mut bus = st.bus.lock();
    let _ = bus.publish_notifiable(
        BusEvent::new(
            crate::events::EventLevel::Warn,
            crate::events::NotifyCategory::System,
            "auth.password_set",
            i64::try_from(now_wall_ms()).unwrap_or(0),
        ),
        false,
        None,
        i64::try_from(now_wall_ms()).unwrap_or(0),
    );
    Ok(Json(json!({ "ok": true })))
}

/// `POST /api/auth/login`
#[derive(Debug, Deserialize)]
struct LoginBody {
    password: String,
}

async fn auth_login(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> ApiResult<Json<Value>> {
    let now = i64::try_from(now_wall_ms()).unwrap_or(0);
    let ip = client_ip(&headers);
    let token = generate_token();
    let mut a = st.auth.lock();
    let session = a.login(&body.password, ip.as_deref().unwrap_or(""), &token, now)?;
    Ok(Json(json!({
        "token": session.token,
        "expires_ms": session.expires_ms,
        "expires_in_secs": session.remaining_secs(now),
    })))
}

/// `POST /api/auth/logout`
async fn auth_logout(State(st): State<Arc<AppState>>, req: Request) -> Json<Value> {
    let token = token_from_request(&req);
    let mut a = st.auth.lock();
    let removed = token.map(|t| a.logout(&t)).unwrap_or(false);
    Json(json!({ "ok": removed }))
}

/// 生成会话 token。
///
/// 用操作系统 CSPRNG（`getrandom`）取 24 字节（192 位熵）再转 48 hex，与会话
/// 8h 有效期匹配且长度对齐日志。早期版本用「系统时间 + 进程号 + 单调计数器」
/// 做 blake3 摘要——那些输入对攻击者部分可预测（进程号可从 `/proc` 读），
/// 熵不足。CSPRNG 失败时退回「时间+计数器」兜底（不 panic，token 只是暂时性
/// 弱化，绝不让登录直接崩）。
fn generate_token() -> String {
    let mut buf = [0u8; 24];
    if getrandom::getrandom(&mut buf).is_ok() {
        let mut s = String::with_capacity(48);
        for b in buf {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
        }
        return s;
    }
    // 兜底：CSPRNG 不可用的极端情况下，仍拼出唯一 token。
    use std::sync::atomic::AtomicU64;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let nanos = vigilrec_config::clock::wall_nanos();
    let seed = format!("{}:{}:{}:{}", std::process::id(), nanos, seq, now_wall_ms());
    let a = vigilrec_state::models::room_id_for(&seed);
    let b = vigilrec_state::models::room_id_for(&format!("{seed}:salt"));
    format!("{a}{b}")[..48].to_string()
}

// ------------------------------------------------------------------- SSE

/// 构造首帧快照事件。
///
/// 帧号（`next_frame_version()`）只放在**外层** `VersionedFrame::version`；
/// 载荷里的 `config_version` 是乐观锁号。两者不可互换：前端用帧号丢旧帧，
/// 用锁号回传给 `PUT /api/config`。早期版本让载荷也装帧号，导致前端把 1565
/// 当成锁号回传，写接口每次都 409。
pub fn snapshot_frame(st: &AppState) -> VersionedFrame<AppSnapshot> {
    let cfg = st.config.store().load_full();
    let bus = st.bus.lock();
    let frame_version = st.next_frame_version();
    let config_version = st.config.version();
    VersionedFrame {
        version: frame_version,
        payload: build_snapshot(&cfg, Some(&bus), config_version),
    }
}

/// 把一条总线事件转成 SSE 帧。
pub fn bus_frame(e: &BusEvent) -> String {
    let data = serde_json::to_string(e).unwrap_or_else(|_| "{}".into());
    format_sse(SseEvent::Event, Some(e.seq), &data)
}

/// 构造心跳帧。
pub fn heartbeat_frame(at_ms: i64) -> String {
    format_sse(
        SseEvent::Heartbeat,
        None,
        &json!({ "at_ms": at_ms }).to_string(),
    )
}

/// 构造 rooms 增量帧。
///
/// `version` 必须由调用方从 [`AppState::next_frame_version`] 取，不得传
/// `config.version()`：后者是 REST 乐观锁号，与 SSE 帧号是两套空间。
pub fn rooms_frame(version: u64, rooms: &[(String, crate::RoomRuntimeView)]) -> String {
    let data = json!({
        "version": version,
        "rooms": rooms
            .iter()
            .map(|(id, rt)| json!({ "id": id, "runtime": rt }))
            .collect::<Vec<_>>(),
    });
    format_sse(SseEvent::Rooms, None, &data.to_string())
}

/// 构造 settings 增量帧（脱敏口径与首帧快照一致）。
pub fn settings_frame(st: &AppState) -> String {
    let cfg = st.config.store().load_full();
    let version = st.next_frame_version();
    let snapshot = build_snapshot(&cfg, None, st.config.version());
    let data = json!({ "version": version, "settings": snapshot.settings }).to_string();
    format_sse(SseEvent::Settings, None, &data)
}

/// 构造 platforms 增量帧。
pub fn platforms_frame(st: &AppState) -> String {
    let cfg = st.config.store().load_full();
    let version = st.next_frame_version();
    let snapshot = build_snapshot(&cfg, None, st.config.version());
    let data = json!({ "version": version, "platforms": snapshot.platforms }).to_string();
    format_sse(SseEvent::Platforms, None, &data)
}

/// 构造 fs-change 增量帧。
///
/// `fs-change` 在契约里不是 versioned 状态帧，但仍统一从
/// [`AppState::next_frame_version`] 取号：同一条 SSE 上出现的所有 `version`
/// 必须来自同一空间，否则前端那份共用水位线会被 REST 号污染。
pub fn fs_change_frame(st: &AppState, changes: &[FsChange]) -> String {
    let data = json!({
        "version": st.next_frame_version(),
        "changes": changes,
    })
    .to_string();
    format_sse(SseEvent::FsChange, None, &data)
}

/// 取状态码对应的标准名（测试与日志用）。
pub fn status_name(code: StatusCode) -> &'static str {
    code.canonical_reason().unwrap_or("Unknown")
}

/// 构造 204 响应。
pub fn no_content() -> StatusCode {
    StatusCode::NO_CONTENT
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::events::EventLevel;

    fn test_state() -> Arc<AppState> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        let store = Arc::new(ConfigStore::from_config(
            path,
            vigilrec_config::Config::default(),
        ));
        let fs = PathGuard::new(vec![dir.path().to_path_buf()]);
        std::mem::forget(dir);
        Arc::new(AppState::new(store, fs))
    }

    #[test]
    fn bridge_is_attached_so_alerts_reach_the_notification_center() {
        let st = test_state();
        assert!(
            st.notify.current().has_sink(),
            "通知中心接收端必须在装配时就挂上，否则告警只发外部渠道、前端永远收不到"
        );
    }

    #[tokio::test]
    async fn alert_event_lands_in_the_bus_through_the_hub() {
        let st = test_state();
        let before = st.bus.lock().len();
        st.notify
            .notify(
                &vigilrec_notify::Event::new(
                    vigilrec_notify::AlertKind::DiskLow,
                    "剩余 3GB",
                    1_700_000_000_000,
                ),
                1_700_000_000_000,
            )
            .await;
        let bus = st.bus.lock();
        assert_eq!(bus.len(), before + 1);
        let last = bus.recent(1);
        assert_eq!(last[0].message_key, "notify.disk_low");
        assert_eq!(last[0].category, crate::events::NotifyCategory::Storage);
    }

    #[test]
    fn notify_hub_reload_keeps_sink_attached() {
        let st = test_state();
        assert!(st.notify.current().has_sink());
        let cfg = st.config.store().load_full();
        st.notify.reload(&cfg.alert);
        assert!(
            st.notify.current().has_sink(),
            "热重载后接收端必须仍在，否则改一次配置通知中心就静音"
        );
    }

    #[test]
    fn state_starts_with_one_system_event() {
        let st = test_state();
        let bus = st.bus.lock();
        assert_eq!(bus.len(), 1);
        assert_eq!(bus.recent(1)[0].message_key, "system.started");
    }

    #[test]
    fn frame_version_is_monotonic() {
        let st = test_state();
        let a = st.next_frame_version();
        let b = st.next_frame_version();
        assert!(b > a);
    }

    #[test]
    fn runtime_registry_defaults_and_updates() {
        let r = RuntimeRegistry::new();
        assert_eq!(r.get("nope").state, "");
        r.update("a", |v| {
            v.state = "Recording".into();
            v.host_name = "alice".into();
        });
        assert_eq!(r.get("a").state, "Recording");
        assert_eq!(r.get("a").host_name, "alice");
        assert!(r.remove("a"));
        assert!(!r.remove("a"));
        assert_eq!(r.get("a").state, "");
    }

    fn mem_repo() -> Arc<vigilrec_state::repo::Repo> {
        Arc::new(vigilrec_state::repo::Repo::in_memory().unwrap())
    }

    #[test]
    fn runtime_meta_persists_in_rooms_table_and_survives_restart() {
        let repo = mem_repo();
        let r = RuntimeRegistry::new();
        r.attach_repo(repo.clone());
        r.update("room-1", |v| {
            v.host_name = "阿离".into();
            v.room_name = "今晚一起看".into();
            v.cover = Some("https://cdn.example/a.jpg".into());
        });
        assert!(
            repo.get_room("room-1").unwrap().is_some(),
            "展示字段应写入 rooms 表"
        );
        // 主播改名：旧名进历史，当前名更新。
        r.update("room-1", |v| v.host_name = "新名".into());
        let rec = repo.get_room("room-1").unwrap().unwrap();
        assert_eq!(rec.host_name, "新名");
        assert_eq!(rec.host_aliases, vec!["阿离".to_string()]);

        // 模拟进程重启：新注册表从表里恢复，没有任何运行态。
        let r2 = RuntimeRegistry::new();
        r2.attach_repo(repo);
        let v = r2.get("room-1");
        assert_eq!(v.host_name, "新名");
        assert_eq!(r2.host_aliases("room-1"), vec!["阿离".to_string()]);
        assert_eq!(v.room_name, "今晚一起看");
        assert_eq!(v.cover.as_deref(), Some("https://cdn.example/a.jpg"));
        assert_eq!(v.state, "", "运行态不应被缓存伪造");
    }

    #[test]
    fn runtime_meta_keeps_last_known_fields_on_empty_update() {
        let repo = mem_repo();
        let r = RuntimeRegistry::new();
        r.attach_repo(repo.clone());
        r.update("room-1", |v| {
            v.host_name = "阿离".into();
            v.room_name = "今晚一起看".into();
            v.cover = Some("https://cdn.example/a.jpg".into());
        });
        // 离线探测拿不到展示字段，只更新状态：不能把上次已知封面清掉。
        r.update("room-1", |v| v.live_status = "offline".into());
        let r2 = RuntimeRegistry::new();
        r2.attach_repo(repo);
        let v = r2.get("room-1");
        assert_eq!(v.host_name, "阿离");
        assert_eq!(v.room_name, "今晚一起看");
        assert_eq!(v.cover.as_deref(), Some("https://cdn.example/a.jpg"));
    }

    /// 首屏状态缓存：重启后没有探测结果时，用上次状态回填并派生两级在线态。
    #[test]
    fn runtime_meta_restores_last_live_status_and_online_kind() {
        let repo = mem_repo();
        let r = RuntimeRegistry::new();
        r.attach_repo(repo.clone());
        r.update("room-1", |v| v.live_status = "private".into());
        assert_eq!(
            repo.get_room("room-1").unwrap().unwrap().last_live_status,
            "private"
        );

        let r2 = RuntimeRegistry::new();
        r2.attach_repo(repo);
        let v = r2.get("room-1");
        assert_eq!(v.live_status, "private", "首屏应显示上次状态");
        assert!(v.online);
        assert_eq!(v.online_kind, "private");
    }

    /// 旧 `room_meta.json` 只迁移进空记录，之后不再覆盖表里的新数据。
    #[test]
    fn legacy_room_meta_json_is_migrated_once() {
        let dir = std::env::temp_dir().join(format!(
            "vigilrec-roommeta-migrate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("room_meta.json");
        std::fs::write(
            &path,
            r#"{"room-1":{"host_name":"阿离","room_name":"标题","cover":"https://cdn/x.jpg","last_live_status":"live"}}"#,
        )
        .unwrap();
        let repo = mem_repo();
        let r = RuntimeRegistry::new();
        r.attach_repo(repo);
        r.import_legacy_meta(&path);
        let v = r.get("room-1");
        assert_eq!(v.host_name, "阿离");
        assert_eq!(v.cover.as_deref(), Some("https://cdn/x.jpg"));

        // 表里已有数据后再次导入：不能把更新的值覆盖回去。
        r.update("room-1", |v| v.host_name = "新人".into());
        r.import_legacy_meta(&path);
        assert_eq!(r.get("room-1").host_name, "新人");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn runtime_snapshot_is_a_copy() {
        let r = RuntimeRegistry::new();
        r.update("a", |v| v.state = "Idle".into());
        let snap = r.snapshot();
        r.update("a", |v| v.state = "Recording".into());
        assert_eq!(snap["a"].state, "Idle");
        assert_eq!(r.get("a").state, "Recording");
    }

    #[test]
    fn noop_control_reports_unavailable() {
        let c = NoopControl;
        let err = futures::executor::block_on(c.start("x")).unwrap_err();
        assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(err.message.contains("录制引擎"));
    }

    #[test]
    fn masked_payload_is_detected_recursively() {
        let v = json!({ "a": { "b": [ { "c": "***" } ] } });
        assert!(contains_mask(&v));
        assert!(!contains_mask(&json!({ "a": "**" })));
        assert!(!contains_mask(&json!({ "a": 1 })));
    }

    #[test]
    fn tokens_are_unique_and_long_enough() {
        let a = generate_token();
        let b = generate_token();
        assert_ne!(a, b);
        assert_eq!(a.len(), 48);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn snapshot_frame_carries_version_and_rooms() {
        let st = test_state();
        let frame = snapshot_frame(&st);
        assert!(frame.version >= 1);
        assert!(frame.payload.events.len() <= crate::state::SNAPSHOT_EVENT_LIMIT);
    }

    /// 帧号与乐观锁号必须分居两层，且不能相等地被混用。
    #[test]
    fn snapshot_keeps_frame_version_out_of_payload() {
        let st = test_state();
        // 先把帧号推高，制造两个空间数值不同的局面。
        for _ in 0..5 {
            st.next_frame_version();
        }
        let frame = snapshot_frame(&st);
        assert!(frame.version >= 6, "外层是帧号");
        assert_eq!(
            frame.payload.config_version,
            st.config.version(),
            "载荷里必须是乐观锁号"
        );
        // 把外层帧号当锁号回传应当被拒——这正是修复前每次都 409 的原因。
        let wrong = frame.version;
        let right = frame.payload.config_version;
        assert_ne!(wrong, right, "两个空间在此刻必须不同，否则测不出混用");
    }

    #[test]
    fn bus_and_heartbeat_frames_are_well_formed() {
        let mut e = BusEvent::new(
            EventLevel::Info,
            crate::events::NotifyCategory::System,
            "x",
            5,
        );
        e.seq = 5;
        let f = bus_frame(&e);
        // 有 seq 时 `id:` 在前（契约 §4：`Last-Event-ID` 依赖它做断线续传）。
        assert!(f.starts_with("id: 5\nevent: event\n"));
        assert!(f.contains("data: "));
        assert!(f.ends_with("\n\n"));

        let h = heartbeat_frame(7);
        assert!(h.starts_with("event: heartbeat\n"));
        assert!(h.contains("\"at_ms\":7"));
    }

    #[test]
    fn rooms_frame_lists_runtime_objects() {
        let rt = crate::RoomRuntimeView {
            state: "Recording".into(),
            ..Default::default()
        };
        let f = rooms_frame(3, &[("r1".to_string(), rt)]);
        assert!(f.contains("\"version\":3"));
        assert!(f.contains("\"id\":\"r1\""));
        assert!(f.contains("Recording"));
    }

    #[test]
    fn state_frames_share_one_version_space() {
        let st = test_state();
        // 所有状态帧的 version 必须来自 next_frame_version：config.version()
        // 是 REST 乐观锁号，混进来会让前端共用水位线错乱。
        let base = st.next_frame_version();
        let snap = snapshot_frame(&st);
        assert_eq!(snap.version, base + 1, "外层是帧号");
        assert_eq!(
            snap.payload.config_version,
            st.config.version(),
            "载荷里必须是乐观锁号，不能是帧号"
        );

        let rooms = rooms_frame(st.next_frame_version(), &[]);
        let settings = settings_frame(&st);
        let platforms = platforms_frame(&st);
        st.publish_fs_change(PathBuf::from("config.yml"), ChangeKind::Modified);
        let changes = st.drain_fs_changes();
        let fs = fs_change_frame(&st, &changes);

        for (frame, want, kind) in [
            (&rooms, base + 2, "event: rooms\n"),
            (&settings, base + 3, "event: settings\n"),
            (&platforms, base + 4, "event: platforms\n"),
            (&fs, base + 5, "event: fs-change\n"),
        ] {
            assert!(frame.starts_with(kind), "{frame}");
            assert!(frame.contains(&format!("\"version\":{want}")), "{frame}");
        }
    }

    #[test]
    fn fs_change_frame_reports_published_changes_once() {
        let st = test_state();
        st.publish_fs_change(PathBuf::from("data/a.mp4"), ChangeKind::Created);
        st.publish_fs_change(PathBuf::from("data/b.mp4"), ChangeKind::Removed);
        let changes = st.drain_fs_changes();
        assert_eq!(changes.len(), 2);
        // 每条变更只推一次。
        assert!(st.drain_fs_changes().is_empty());

        let frame = fs_change_frame(&st, &changes);
        assert!(frame.contains("event: fs-change\n"));
        assert!(frame.contains("\"kind\":\"created\""));
        assert!(frame.contains("\"kind\":\"removed\""));
        assert!(frame.contains("data/a.mp4"));
    }

    #[test]
    fn token_extraction_prefers_authorization_header() {
        let req = Request::builder()
            .header(header::AUTHORIZATION, "Bearer abc")
            .uri("/api/x?token=zzz")
            .body(axum::body::Body::empty())
            .expect("req");
        assert_eq!(token_from_request(&req).as_deref(), Some("abc"));
    }

    #[test]
    fn token_extraction_falls_back_to_query_for_sse() {
        let req = Request::builder()
            .uri("/api/events?token=t0k3n")
            .body(axum::body::Body::empty())
            .expect("req");
        assert_eq!(token_from_request(&req).as_deref(), Some("t0k3n"));
    }

    #[test]
    fn token_extraction_accepts_custom_header() {
        let req = Request::builder()
            .header("x-auth-token", "  hdr  ")
            .uri("/api/x")
            .body(axum::body::Body::empty())
            .expect("req");
        assert_eq!(token_from_request(&req).as_deref(), Some("hdr"));
    }

    #[test]
    fn token_extraction_returns_none_without_any_source() {
        let req = Request::builder()
            .uri("/api/x")
            .body(axum::body::Body::empty())
            .expect("req");
        assert!(token_from_request(&req).is_none());
    }

    #[test]
    fn sampler_reports_memory_bytes() {
        // 采样器从 sysinfo 取内存，各平台都该给出非零总量；给 0 时面板显示未知。
        let s = global_sampler().snapshot();
        assert!(s.mem_total == 0 || s.mem_total > 1024 * 1024);
        assert!(s.mem_used <= s.mem_total);
    }
}

/// 前端资源处理器（SPA history 路由兜底）。
///
/// 挂在公开路由的 `fallback` 上：任何非 `/api/*` 的 GET 都会走到这里。
/// `spa_fallback=true` 让 `/rooms`、`/storage` 这类前端路由刷新时能拿到
/// `index.html`——否则浏览器真的会请求 `/rooms`，后端 404，用户看到白屏。
async fn static_handler(State(st): State<Arc<AppState>>, uri: axum::http::Uri) -> Response {
    // `/api/*` 的未知路径绝不能回落到 index.html：前端拿到一坨 HTML 去
    // `JSON.parse` 会报 "Unexpected token '<'"，比 404 难查十倍。
    if uri.path().starts_with("/api/") {
        return (
            axum::http::StatusCode::NOT_FOUND,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            r#"{"error":{"code":"api.not_found","message":"接口不存在"}}"#,
        )
            .into_response();
    }
    // 指标路径按当前配置动态匹配：运行期改 `observe.metrics_path` 后
    // 下一次抓取就命中新路径，无需重启。
    let cfg = st.config.store().load_full();
    if uri.path() == effective_metrics_path(&cfg.observe.metrics_path) {
        return metrics_response(&st);
    }
    crate::assets::resolve(&uri, true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod router_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn router() -> Router {
        router_with(|_| {})
    }

    /// 允许在装配前改配置（`/metrics` 的开关、房间列表等）。
    fn router_with(f: impl FnOnce(&mut vigilrec_config::Config)) -> Router {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        let mut cfg = vigilrec_config::Config::default();
        cfg.normalize();
        f(&mut cfg);
        let store = Arc::new(ConfigStore::from_config(path, cfg));
        let fs = PathGuard::new(vec![dir.path().to_path_buf()]);
        std::mem::forget(dir);
        build_router(Arc::new(AppState::new(store, fs)))
    }

    async fn get_on(router: Router, path: &str) -> (StatusCode, String) {
        let resp = router
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).to_string())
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

    /// `PUT` + JSON 体（单字段更新的契约方法）。
    async fn put_on(router: Router, path: &str, body: &str) -> (StatusCode, String) {
        let resp = router
            .oneshot(
                Request::builder()
                    .method("PUT")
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
    async fn alert_status_reports_zero_channels_by_default() {
        let (status, body) = get("/api/alert/status").await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["channels"], 0);
        assert_eq!(v["list"].as_array().unwrap().len(), 0);
        assert!(v["min_interval_ms"].as_i64().unwrap() >= 0);
    }

    #[tokio::test]
    async fn alert_test_without_channels_explains_why() {
        // 没配渠道不是错误：要能明确告诉用户「先去配一个渠道」，
        // 而不是回一个空数组让他以为接口坏了。
        let (status, body) = post_on(router(), "/api/alert/test", "{}").await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["channels"], 0);
        assert!(v["hint"].as_str().unwrap().contains("渠道"));
    }

    #[tokio::test]
    async fn alert_test_rejects_unknown_channel_filter() {
        let (status, body) = post_on(router(), "/api/alert/test", r#"{"only":"nope"}"#).await;
        assert_eq!(status, StatusCode::OK, "零渠道时先走「没渠道」分支");
        // 有渠道但名字不存在时才 404 —— 这里用带渠道的 router 单独验。
        let (status2, body2) = post_on(
            router_with(|c| {
                c.alert.channels = vec![vigilrec_config::AlertChannel {
                    kind: "generic".into(),
                    url: "https://example.com/hook".into(),
                    extra: String::new(),
                }];
            }),
            "/api/alert/test",
            r#"{"only":"nope"}"#,
        )
        .await;
        assert_eq!(status2, StatusCode::NOT_FOUND);
        assert!(body2.contains("alert.unknown_channel"), "{body2}");
        let _ = body;
    }

    #[tokio::test]
    async fn self_update_check_without_manifest_does_not_hit_network() {
        // 离线部署是常态：没配清单必须立刻返回，且明确说明原因。
        let (status, body) = get("/api/system/self_update").await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["has_update"], false);
        assert_eq!(v["can_replace"], false);
        assert!(v["reason"].as_str().unwrap().contains("manifest_url"));
    }

    #[tokio::test]
    async fn self_update_replace_is_forbidden_by_default() {
        let (status, body) = post_on(
            router(),
            "/api/system/self_update",
            r#"{"confirm":"0.1.0"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("update.replace_disabled"), "{body}");
    }

    async fn get(path: &str) -> (StatusCode, String) {
        let resp = router()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).to_string())
    }

    #[tokio::test]
    async fn info_is_reachable_without_auth() {
        let (status, body) = get("/api/info").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("\"api_version\""));
    }

    #[tokio::test]
    async fn rooms_endpoint_returns_list() {
        let (status, body) = get("/api/rooms").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("\"rooms\""));
    }

    #[tokio::test]
    async fn app_state_returns_four_slices() {
        let (status, body) = get("/api/app_state").await;
        assert_eq!(status, StatusCode::OK);
        // 载荷里的版本字段是 `config_version`（乐观锁号），不是 SSE 帧号：
        // 两者同名会让前端把帧号当锁号回传，写接口永久 409。
        for key in ["rooms", "platforms", "settings", "events", "config_version"] {
            assert!(body.contains(&format!("\"{key}\"")), "缺少 {key}: {body}");
        }
    }

    #[tokio::test]
    async fn config_is_masked() {
        let (status, body) = get("/api/config").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("\"config\""));
    }

    // ── 04§12.5 域 Profile / 指标导出 设置页（台账 L0-12） ──────────

    #[tokio::test]
    async fn put_config_writes_profile_leg_and_keeps_other_domains() {
        let r = router_with(|c| {
            c.profiles.insert(
                "nsfw-adult".into(),
                vigilrec_config::ProfileConfig::default(),
            );
            c.profiles
                .insert("fsw".into(), vigilrec_config::ProfileConfig::default());
            c.observe.room_label_len = 8;
        });
        let (status, _) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"profiles.nsfw-adult.platform_proxies.stripchat.cdn","value":"socks5://adult-cdn:1080"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, body) = get_on(r.clone(), "/api/config").await;
        assert!(body.contains("adult-cdn"), "域代理腿没写进去: {body}");
        assert_eq!(
            body.matches("adult-cdn").count(),
            1,
            "只应写入 nsfw 域那一条腿"
        );
    }

    #[tokio::test]
    async fn put_config_masks_credentials_in_profile_leg() {
        let r = router_with(|c| {
            c.profiles
                .insert("nsfw".into(), vigilrec_config::ProfileConfig::default());
        });
        let (status, body) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"profiles.nsfw.platform_proxies.stripchat.api","value":"http://u:p@proxy:8080"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, body) = get_on(r, "/api/config").await;
        assert!(!body.contains("u:p@proxy"), "代理凭据 leaked: {body}");
        assert!(body.contains("***@proxy:8080"), "{body}");
    }

    #[tokio::test]
    async fn put_config_writes_observe_fields() {
        let r = router();
        let (status, _) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"observe.prometheus","value":true}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"observe.room_label_len","value":16}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, body) = get_on(r.clone(), "/api/config").await;
        assert!(body.contains("\"prometheus\":true"), "{body}");
        assert!(body.contains("\"room_label_len\":16"), "{body}");
    }

    #[tokio::test]
    async fn settings_ia_exposes_all_three_governance_tables() {
        let (status, body) = get("/api/settings/ia").await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["groups"].as_array().unwrap().len(), 5);
        assert!(v["ownership"].as_array().unwrap().len() >= 18);
        assert!(!v["legacy"].as_array().unwrap().is_empty());
    }

    // ── 单字段更新（04§3.7 / 16§12.3 / 台账 L7-4） ────────────────

    /// 契约形态的 `PUT /api/config` 必须**只改那一个字段**。
    ///
    /// 这是本项目最贵的一次事故的回归测试：`Config` 没有
    /// `deny_unknown_fields`，`{"field":..,"value":..}` 曾被静默反序列化成
    /// 一份全默认配置，`replace` 随后把 `config.yml` 覆写成默认值——用户点
    /// 一下「仅录制音频」，房间列表与所有凭据一起消失。
    #[tokio::test]
    async fn put_config_field_update_touches_only_that_field() {
        let r = router_with(|c| {
            c.recorder.interval = 60;
            c.recorder.max_concurrent = 7;
            c.rooms.push(vigilrec_config::RoomConfig {
                platform: "stripchat".into(),
                url: "stripchat://alice".into(),
                name: "Alice".into(),
                enabled: Some(true),
                important: false,
                profile: None,
            });
        });
        let (status, body) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"recorder.interval","value":120}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["changed"], true, "{body}");
        assert_eq!(v["field"], "recorder.interval", "{body}");

        // 只改了 interval：其它字段与房间列表必须原样还在。
        let (_, cfg_body) = get_on(r, "/api/config").await;
        let cfg: serde_json::Value = serde_json::from_str(&cfg_body).unwrap();
        assert_eq!(cfg["config"]["recorder"]["interval"], 120, "{cfg_body}");
        assert_eq!(cfg["config"]["recorder"]["max_concurrent"], 7, "{cfg_body}");
        assert_eq!(
            cfg["config"]["rooms"].as_array().unwrap().len(),
            1,
            "房间列表被整份替换冲掉了：{cfg_body}"
        );
    }

    /// 平台凭据字段必须可写（否则用户只能手改 `config.yml`，违反红线 4）。
    #[tokio::test]
    async fn put_config_accepts_platform_credential_fields() {
        let r = router_with(|c| {
            c.platforms_cfg.insert(
                "baoyu".into(),
                vigilrec_config::PlatformConfig {
                    enabled: true,
                    ..Default::default()
                },
            );
        });
        for (field, value) in [
            ("platforms_cfg.baoyu.username", "u1"),
            ("platforms_cfg.baoyu.password", "p1"),
            ("platforms_cfg.baoyu.cookie", "c1"),
            ("platforms_cfg.baoyu.language", "zh-CN"),
        ] {
            let body = serde_json::json!({ "field": field, "value": value }).to_string();
            let (status, resp) = put_on(r.clone(), "/api/config", &body).await;
            assert_eq!(status, StatusCode::OK, "{field}: {resp}");
        }
        let (_, cfg_body) = get_on(r, "/api/config").await;
        let cfg: serde_json::Value = serde_json::from_str(&cfg_body).unwrap();
        let p = &cfg["config"]["platforms_cfg"]["baoyu"];
        assert_eq!(p["username"], "u1", "{cfg_body}");
        assert_eq!(p["language"], "zh-CN", "{cfg_body}");
        // 凭据在响应里必须是掩码，绝不能回显明文。
        assert_ne!(
            p["password"], "p1",
            "密码明文出现在 /api/config：{cfg_body}"
        );
        assert_eq!(p["password"], "***", "{cfg_body}");
    }

    /// 掩码回写必须被**跳过**（不是 400）：前端密码框预填的就是掩码，
    /// 「只改别的字段点保存」是正常路径，报错会让整批更新中断。
    #[tokio::test]
    async fn put_config_skips_mask_writeback() {
        let r = router_with(|c| {
            c.platforms_cfg.insert(
                "baoyu".into(),
                vigilrec_config::PlatformConfig {
                    enabled: true,
                    password: "real-secret".into(),
                    ..Default::default()
                },
            );
        });
        let (status, body) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"platforms_cfg.baoyu.password","value":"re***et"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["changed"], false, "{body}");
        assert_eq!(v["skipped"], "masked", "{body}");

        // 真实值没被动过：掩码回写若落盘，密码就变成 `re***et` 六个字符。
        // GET 吐的是整段 `***`（新口径），所以这里断言脱敏后的形态，
        // 同时上面的提交值刻意用旧形态 `re***et`，顺便验证 is_masked 的兼容判据。
        let (_, cfg_body) = get_on(r, "/api/config").await;
        assert!(
            cfg_body.contains("\"password\":\"***\""),
            "原始密码被覆盖了：{cfg_body}"
        );
    }

    /// 能力矩阵声明的平台私有字段（`extra`）可写：`douyin.quality`、`agora.app_id`。
    ///
    /// 这几个 key 是矩阵里的 `PlatformField`，前端按同一套控件渲染；后端若只
    /// 认固定字段名，用户填完 quality 点保存会得到 403，且矩阵里新增平台还得
    /// 改接入层的 match 分支。
    #[tokio::test]
    async fn put_config_writes_declared_platform_extra() {
        let r = router_with(|c| {
            for id in ["douyin", "agora"] {
                c.platforms_cfg
                    .insert(id.into(), vigilrec_config::PlatformConfig::default());
            }
        });
        let (status, body) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"platforms_cfg.douyin.quality","value":"hd"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["changed"], true, "{body}");

        let (status, body) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"platforms_cfg.agora.app_id","value":"A1"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (_, cfg_body) = get_on(r, "/api/config").await;
        let cfg: serde_json::Value = serde_json::from_str(&cfg_body).unwrap();
        assert_eq!(
            cfg["config"]["platforms_cfg"]["douyin"]["extra"]["quality"],
            "hd"
        );
        assert_eq!(
            cfg["config"]["platforms_cfg"]["agora"]["extra"]["app_id"],
            "A1"
        );
    }

    /// 矩阵没声明的 key 不能借 `extra` 写进去：适配器把 `extra` 当可信参数读，
    /// 放开任意 key 等于让前端能改内部开关。
    ///
    /// 探针 key 故意取一个**矩阵永远不会声明**的名字。早先这里用
    /// `mouflon_keys`，等它被正式声明进 stripchat 之后这个测试就失去了
    /// 意义——它守的是「未声明即拒绝」，不是「某个特定 key 被拒绝」。
    #[tokio::test]
    async fn put_config_rejects_undeclared_platform_extra() {
        let (status, body) = put_on(
            router(),
            "/api/config",
            r#"{"field":"platforms_cfg.stripchat.internal_switch","value":"k"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("config.not_writable"), "{body}");
    }

    /// 反过来：正式声明进矩阵的 key 必须能写进去。
    ///
    /// 这两个测试是一对——只有「未声明拒绝」而没有「已声明可写」，矩阵就
    /// 退化成装饰品：字段出现在 UI 上、保存却 403。
    #[tokio::test]
    async fn put_config_accepts_declared_platform_extra() {
        let (status, body) = put_on(
            router(),
            "/api/config",
            r#"{"field":"platforms_cfg.stripchat.mouflon_keys","value":"k1,k2"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["changed"], true, "{body}");
    }

    /// 全掩码形态（`***`）同样跳过。
    #[tokio::test]
    async fn put_config_skips_plain_mask_writeback() {
        let (status, body) = put_on(
            router(),
            "/api/config",
            r#"{"field":"platforms_cfg.baoyu.password","value":"***"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["skipped"], "masked", "{body}");
    }

    /// 真实密码里含连续星号时**不能**被误判成掩码。
    #[tokio::test]
    async fn put_config_accepts_password_containing_stars() {
        let r = router_with(|c| {
            c.platforms_cfg
                .insert("baoyu".into(), vigilrec_config::PlatformConfig::default());
        });
        let (status, body) = put_on(
            r,
            "/api/config",
            r#"{"field":"platforms_cfg.baoyu.password","value":"p***w0rd!"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["changed"], true, "含星号的真实密码被误判成掩码：{body}");
    }

    /// 不在白名单的字段要 403 且带稳定错误码，不能静默成功。
    #[tokio::test]
    async fn put_config_rejects_unwritable_field() {
        let (status, body) = put_on(
            router(),
            "/api/config",
            r#"{"field":"agora.token","value":"x"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("config.not_writable"), "{body}");
    }

    /// 乐观锁：带旧版本提交必须 409，且响应里给出两边版本号。
    #[tokio::test]
    async fn put_config_version_conflict_is_409() {
        let r = router();
        // 先做一次真实写入把版本推到 1。
        let (status, _) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"recorder.interval","value":33}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"recorder.interval","value":44,"version":0}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("config.version_conflict"), "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["error"]["detail"]["submitted"], 0, "{body}");
        assert_eq!(v["error"]["detail"]["current"], 1, "{body}");
        // 冲突时不能落盘：内存里还是 33。
        let (_, cfg_body) = get_on(r, "/api/config").await;
        assert!(
            cfg_body.contains("\"interval\": 33") || cfg_body.contains("\"interval\":33"),
            "{cfg_body}"
        );
    }

    /// 值没变时不取号：否则其它客户端的乐观锁会无端失败。
    #[tokio::test]
    async fn put_config_unchanged_value_does_not_bump_version() {
        let r = router_with(|c| c.recorder.interval = 42);
        let (status, body) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"recorder.interval","value":42}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["changed"], false, "{body}");
        assert_eq!(v["version"], 0, "{body}");
    }

    /// 整份替换的形态必须继续可用（CLI / 运维脚本依赖它）。
    #[tokio::test]
    async fn put_config_still_accepts_full_config() {
        let r = router();
        let (_, cfg_body) = get_on(r.clone(), "/api/config").await;
        let cfg: serde_json::Value = serde_json::from_str(&cfg_body).unwrap();
        let body = serde_json::json!({ "config": cfg["config"] }).to_string();
        let (status, resp) = put_on(r, "/api/config", &body).await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["changed"], false, "{resp}");
    }

    #[tokio::test]
    async fn unknown_api_path_is_404_not_index() {
        // `/api/*` 前缀的未知路径绝不能回落到 index.html：
        // 前端拿到一坨 HTML 去 `JSON.parse` 会报错，比 404 更难查。
        let (status, body) = get("/api/definitely-missing").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.contains("<!doctype"), "不应回落到 index.html");
    }

    #[tokio::test]
    async fn non_api_path_falls_back_to_frontend() {
        let (status, body) = get("/rooms").await;
        assert!(
            status == StatusCode::OK || status == StatusCode::NOT_FOUND,
            "unexpected {status}"
        );
        if status == StatusCode::OK {
            assert!(body.contains("<html") || body.contains("<!doctype"));
        }
    }

    #[tokio::test]
    async fn healthz_is_public_and_reports_ok() {
        let (status, body) = get("/healthz").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("\"status\":\"ok\""), "{body}");
        assert!(body.contains("uptime_ms"));
    }

    #[tokio::test]
    async fn readyz_is_public_and_lists_probes() {
        let (status, body) = get("/readyz").await;
        // 探针结果由环境决定（staging 目录可能不存在），但结构必须稳定。
        assert!(status == StatusCode::OK || status == StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("\"probes\""), "{body}");
        assert!(body.contains("\"config\""), "缺少 config 探针: {body}");
        assert!(body.contains("\"disk\""), "缺少 disk 探针: {body}");
    }

    /// `observe.prometheus=false`（默认）时 `/metrics` 返 404。
    ///
    /// 刻意不用 403：403 会让 Prometheus 把目标标成 `up=0` 并触发 `ProcessDown`
    /// 告警，而这里只是没开这个功能。
    #[tokio::test]
    async fn metrics_is_404_when_prometheus_disabled() {
        let (status, _) = get("/metrics").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn metrics_is_public_prometheus_text_when_enabled() {
        let r = router_with(|c| c.observe.prometheus = true);
        let (status, body) = get_on(r, "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("vigilrec_up 1"), "{body}");
        assert!(
            body.contains("# TYPE vigilrec_disk_used_ratio gauge"),
            "{body}"
        );
        // 默认配置没有房间，room 维度的 HELP/TYPE 只在有房间时写（否则空指标族
        // 会让 Grafana 把「没有房间」显示成「无数据」）。rooms_total 恒有。
        assert!(body.contains("# TYPE vigilrec_rooms_total gauge"), "{body}");
    }

    #[tokio::test]
    async fn system_overview_has_documented_fields() {
        let (status, body) = get("/api/system").await;
        assert_eq!(status, StatusCode::OK);
        for k in [
            "rooms_total",
            "rooms_live",
            "rooms_recording",
            "rooms_failed",
            "max_concurrent",
            "uptime",
            "disk",
            "alert_enabled",
        ] {
            assert!(body.contains(&format!("\"{k}\"")), "缺 {k}: {body}");
        }
    }

    /// `/api/cache` 必须能出报告，且**绝不**把状态库或录像算进缓存。
    ///
    /// 这条守的是「清缓存」按钮的安全性：白名单漏一个 `VigilRec.redb`，
    /// 用户点一下就把会话/成品索引删了，录像文件还在但永远查不到。
    #[tokio::test]
    async fn cache_status_never_counts_state_db_or_media() {
        let (status, body) = get("/api/cache").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for k in ["bytes", "files", "items", "cdn_samples", "dir"] {
            assert!(body.contains(&format!("\"{k}\"")), "缺 {k}: {body}");
        }
        assert!(
            !body.contains("VigilRec.redb"),
            "状态库不能进缓存清单：{body}"
        );
        assert!(!body.contains("media/"), "录像不能进缓存清单：{body}");
    }

    /// 清缓存回包必须带 `freed_bytes` / `removed`，前端才能提示「已清理 X」。
    #[tokio::test]
    async fn cache_clear_reports_freed_bytes() {
        let (status, body) = post_on(router(), "/api/cache/clear", "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("\"freed_bytes\""), "{body}");
        assert!(body.contains("\"removed\""), "{body}");
        assert!(
            body.contains("\"cdn_samples\":0"),
            "清完样本必须为 0: {body}"
        );
    }

    /// 未接引擎时密钥表端点必须 503，**不能**返回空表。
    ///
    /// 空表与「这个接缝没接」在 UI 上是同一种表现（都是「0 条密钥」），但用户
    /// 看到 0 条会去手改配置；返回 503 才能让前端明确显示「引擎未接入」。这条
    /// 与 `RoomControl::test_platform` 的默认实现是同一个原则。
    #[tokio::test]
    async fn mouflon_endpoints_are_unavailable_without_engine() {
        for path in ["/api/mouflon", "/api/mouflon/keys"] {
            let (status, body) = get(path).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
        }
    }

    #[tokio::test]
    async fn stats_overview_has_four_slices() {
        let (status, body) = get("/api/stats").await;
        assert_eq!(status, StatusCode::OK);
        for k in ["uptime", "rooms", "sessions", "recordings", "post"] {
            assert!(body.contains(&format!("\"{k}\"")), "缺 {k}: {body}");
        }
        assert!(body.contains("\"by_state\""));
    }

    /// `observe.metrics_path` 生效。
    #[tokio::test]
    async fn metrics_path_is_configurable() {
        let r = router_with(|c| {
            c.observe.prometheus = true;
            c.observe.metrics_path = "/obs".into();
        });
        let (status, body) = get_on(r.clone(), "/obs").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("vigilrec_up 1"));
        // 原路径此时不再是指标：非 `/api/*` 会落到前端兜底，返回的是 HTML
        // 而不是 Prometheus 文本。断言内容而不是状态码——兜底对 SPA 是 200。
        let (_, old_body) = get_on(r, "/metrics").await;
        assert!(!old_body.contains("vigilrec_up"), "旧路径不应再是指标");
    }

    /// 运行期改 `observe.metrics_path` 后无需重启，新路径立即生效。
    #[tokio::test]
    async fn metrics_path_hot_reloads_without_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        let mut cfg = vigilrec_config::Config::default();
        cfg.normalize();
        cfg.observe.prometheus = true;
        let store = Arc::new(ConfigStore::from_config(path, cfg));
        let editor = ConfigEditor::new(store.clone());
        let fs = PathGuard::new(vec![dir.path().to_path_buf()]);
        std::mem::forget(dir);
        let r = build_router(Arc::new(AppState::new(store, fs)));
        let (status, body) = get_on(r.clone(), "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("vigilrec_up 1"));
        editor
            .update(&crate::state::FieldUpdate {
                field: "observe.metrics_path".into(),
                value: serde_json::json!("/obs"),
                version: None,
            })
            .expect("改路径");
        let (status, body) = get_on(r.clone(), "/obs").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("vigilrec_up 1"), "{body}");
        let (_, old) = get_on(r, "/metrics").await;
        assert!(!old.contains("vigilrec_up"), "改路径后旧路径不应再是指标");
    }

    /// 把 `metrics_path` 填成探针路径时必须回退，不能顶掉 `/healthz`。
    #[tokio::test]
    async fn metrics_path_cannot_shadow_reserved_routes() {
        let r = router_with(|c| {
            c.observe.prometheus = true;
            c.observe.metrics_path = "/healthz".into();
        });
        let (status, body) = get_on(r, "/healthz").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("\"status\":\"ok\""), "{body}");
    }

    /// 三条观测面对同一份运行态必须给出相同的房间数。
    #[tokio::test]
    async fn observability_surfaces_agree() {
        let r = router_with(|c| {
            c.observe.prometheus = true;
            c.rooms.push(vigilrec_config::RoomConfig {
                platform: "stripchat".into(),
                url: "stripchat://alice".into(),
                name: String::new(),
                enabled: Some(true),
                important: false,
                profile: None,
            });
        });
        let (_, system) = get_on(r.clone(), "/api/system").await;
        let (_, stats) = get_on(r.clone(), "/api/stats").await;
        let (_, metrics) = get_on(r, "/metrics").await;
        assert!(system.contains("\"rooms_total\":1"), "{system}");
        assert!(stats.contains("\"total\":1"), "{stats}");
        assert!(
            metrics.contains("vigilrec_rooms_total{state=\"idle\"} 1"),
            "{metrics}"
        );
    }

    #[tokio::test]
    async fn auth_disabled_means_open_access() {
        // 默认 `Authenticator::disabled()`：本地单机工具开箱即用，
        // 启用鉴权是显式动作（16§12.1 首次 setup）。
        let (status, _) = get("/api/system/load").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn diagnose_aggregates_disk_system_rooms_hints() {
        // 往运行态塞一个「录制中」房间 + 一个「报错」房间，验证聚合诊断把
        // 这两类分别归到 recording / failed，并给出结构化底料与 hints。
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        let mut cfg = vigilrec_config::Config::default();
        cfg.normalize();
        let store = Arc::new(ConfigStore::from_config(path, cfg));
        let fs = PathGuard::new(vec![dir.path().to_path_buf()]);
        std::mem::forget(dir);
        let st = Arc::new(AppState::new(store, fs));
        st.runtime.set(
            "room-rec",
            RoomRuntimeView {
                state: "recording".into(),
                room_name: "小奶糖".into(),
                host_name: "host".into(),
                recorder: Some(RecorderProgressView {
                    session_id: 7,
                    bytes: 1234,
                    segments: 3,
                    gaps: 0,
                    duration_ms: 5000,
                }),
                ..Default::default()
            },
        );
        st.runtime.set(
            "room-err",
            RoomRuntimeView {
                state: "paused".into(),
                room_name: "坏房间".into(),
                last_error: Some(ErrorBriefView {
                    code: "auth_expired".into(),
                    message: "登录已失效".into(),
                    at: 1_700_000_000_000,
                }),
                ..Default::default()
            },
        );
        let router = build_router(st);
        let (status, body) = get_on(router, "/api/diagnose").await;
        assert_eq!(status, StatusCode::OK);
        for k in [
            "disk",
            "system",
            "rooms",
            "hints",
            "uptime_secs",
            "generated_ms",
        ] {
            assert!(body.contains(&format!("\"{k}\"")), "缺 {k}: {body}");
        }
        assert!(body.contains("room-rec"), "缺录制中房间: {body}");
        assert!(body.contains("room-err"), "缺失败房间: {body}");
        assert!(body.contains("\"recording\""), "缺 recording 分组: {body}");
        assert!(body.contains("\"failed\""), "缺 failed 分组: {body}");
    }
}
