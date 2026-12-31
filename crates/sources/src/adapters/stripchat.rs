//! stripchat 适配器（对齐 06-L1适配器扩展规范 §6.3）。
//!
//! 主参考：refs/StripchatRecorder/backend/src/platform/stripchat/{api.rs,stream.rs}、
//! refs/StreaMonitor/streamonitor/sites/stripchat.py（第三方标准实现，girlcams 不作参考）。
//!
//! 取流标准流程（对齐 girlscam/sources/src/adapters/stripchat.rs）：
//! 1. 探测：按**用户名**走 v1 `/api/front/v1/broadcasts/{username}` → `json.item`
//!    （isLive / status / username / modelId / snapshotTimestamp / streamName / previewUrl）。
//!    （v2 只认 model_id，传 username 会 404 空页，误判「不存在」，故必须用 v1。）
//! 2. 取 token：`/api/front/v2/models/{uid}/cam?uniq={rand}` → `cam.modelToken`，
//!    直播时随 master 请求作 `aclAuth` 鉴权参数。
//! 3. 取流：对所有 CDN TLD 竞速 `edge-hls.{tld}/hls/{model_id}/master/{model_id}_auto.m3u8`
//!    `?aclAuth={token}`（可选 `&preferredVideoCodec={codec}`）。竞速保留 VigilRec 更优的两阶段方案。
//!    **referer/origin 必须用根域 `https://stripchat.com`**（`sc_ref_host` 强制剥子域）——
//!    `zh.` 等子域 referer 会被 CloudFront 拦成 404 空页，是此前探测失败根因。
//! 4. codec 降级链：VIDEO_CODECS=["h264","H265","AV1"] 升序，链 = 首选 + 其下所有降序；
//!    仅当"拉到了但 CODECS 不含该编码族"才降一级，拉取失败不降级；链末无条件接受。
//! 5. master 解析：收集所有 `#EXT-X-MOUFLON:PSCH:{psch}:{pkey}` 对；变体按 BANDWIDTH/RESOLUTION
//!    (height=min(w,h))；preferred_resolution=0 取最高带宽。
//! 6. MOUFLON：按用户 keys 顺序找第一个匹配 pkey 取对应 psch，拼 `psch=&pkey=`；无匹配回退第一个。
//! 7. 精确判死：`is_gone_body` 仅 title=="An error occurred" 且 description ∈
//!    ["entity \"model\" not found","model already deleted"] 才判「不存在」（宽松 "not found" 会误判）。
//!
//! 本 crate 只产出 StreamPlan；MOUFLON 解密器在 `vigilrec_media::m3u8`，psch/pkey 挂 HlsPlan.mouflon。

use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::adapters::list_cache::ListCache;
use crate::error::SourceError;
use crate::types::{
    HlsKeys, HlsPlan, LiveStatus, MouflonSpec, Probe, ProbeData, ProxyLeg, RoomRef, StreamPlan,
    VariantPolicy,
};

/// 当前毫秒时间戳（共享件 C11）。
use vigilrec_net::now_ms;

/// stripchat 适配器。
///
/// 唯一的状态是离线封面缓存：对齐 `refs/StripchatRecorder` 的 `cached_preview_url`
/// 日更口径——在线探测时顺手刷新，离线命中缓存就不再额外打 `cam` 接口（每轮少一次请求）。
#[derive(Default)]
pub struct Stripchat {
    /// `model_id -> (取到时刻 ms, 封面 URL)`。
    offline_preview: std::sync::Mutex<std::collections::HashMap<i64, (i64, String)>>,
}

/// 离线封面色有效期：超过即重新向 `cam` 取一次（对齐 refs 的每日刷新）。
const PREVIEW_TTL_MS: i64 = 24 * 60 * 60 * 1_000;

impl Stripchat {
    fn preview_guard(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<i64, (i64, String)>> {
        self.offline_preview
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 离线封面色是否该重新取（缓存缺失或已过期）。
    fn preview_due(&self, model_id: i64) -> bool {
        let now = now_ms();
        self.preview_guard()
            .get(&model_id)
            .is_none_or(|(at, url)| url.is_empty() || now.saturating_sub(*at) > PREVIEW_TTL_MS)
    }

    /// 命中且未过期的离线封面色。
    fn cached_preview(&self, model_id: i64) -> Option<String> {
        let now = now_ms();
        self.preview_guard()
            .get(&model_id)
            .filter(|(at, url)| !url.is_empty() && now.saturating_sub(*at) <= PREVIEW_TTL_MS)
            .map(|(_, url)| url.clone())
    }

    /// 记下离线封面色（在线探测也顺手刷新，下次离线直接用）。
    fn remember_preview(&self, model_id: i64, url: String) {
        if model_id > 0 && !url.is_empty() {
            self.preview_guard().insert(model_id, (now_ms(), url));
        }
    }
}

/// 出厂入口域名（`platforms_cfg.stripchat.extra.host` 可覆盖）。
pub const HOST_DEFAULT: &str = "https://stripchat.com";

/// referer/origin 用的根域（对齐 girlscam `request()`：CloudFront 对 `zh.` 子域的
/// Referer/Origin 直接回 404 空页，这也是之前 stripchat「未解析/网络错误」的根因）。
/// 若配置把 host 指到子域（如 `zh.stripchat.com`），这里仍剥到根域 `https://stripchat.com`。
pub(crate) fn sc_ref_host(ctx: &AdapterCtx) -> String {
    let host = sc_host(ctx);
    match host.split_once("://") {
        Some((scheme, rest)) => {
            let bare = rest.trim_end_matches('/');
            // 去掉最左一段子域（zh/m.ru 等），保留 stripchat.com 根域。
            let root = bare
                .split_once('.')
                .map(|(_sub, tail)| tail)
                .filter(|tail| tail.ends_with("stripchat.com"))
                .unwrap_or(bare);
            format!("{scheme}://{root}")
        }
        None => host,
    }
}

/// 当前生效的入口域名。
///
/// 平台换域名 / 用户要走特定地区站（`zh.` 与主站年龄验证策略不同）时，
/// 靠改配置就行，不必重新编译。空值回落出厂值——配置里留空表示「用默认」，
/// 而不是「用空字符串拼出一个坏 URL」。
fn sc_host(ctx: &AdapterCtx) -> String {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("host"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| HOST_DEFAULT.to_string())
}

/// CDN TLD 全集（对齐 StripchatRecorder CDN_TLDS）。
pub const CDN_TLDS: &[&str] = &[
    "doppiocdn.com",
    "doppiocdn.media",
    "doppiocdn.net",
    "doppiocdn.org",
    "doppiocdn.live",
];

/// 可选视频编码（升序，对齐 StripchatRecorder VIDEO_CODECS）。
const VIDEO_CODECS: &[&str] = &["h264", "H265", "AV1"];

/// 内置可解密的 MOUFLON pkey 白名单（与 `vigilrec_media::m3u8::BUILTIN_KEYS` 对齐，
/// 用于在主清单里挑出一个我们能解密的 pkey；主清单第一对常是不可解的诱饵 pkey）。
/// 不直接引 media crate 以免 sources→media 反向依赖。
const KNOWN_PKEYS: &[&str] = &[
    "Zeechoej4aleeshi",
    "Zokee2OhPh9kugh4",
    "Ook7quaiNgiyuhai",
    "Fq6m2TO2ZeBkRPm9",
];

fn user_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)stripchat\.com/(?:profile/)?([A-Za-z0-9_\-]{2,})").expect("regex")
    })
}

/// 从 URL 提取用户名，排除保留路径段。
fn sc_username(url: &str) -> Result<String, SourceError> {
    let u = url.trim();
    if !u.contains("://") && !u.contains('/') && !u.is_empty() {
        return Ok(u.to_string());
    }
    if let Some(c) = user_re().captures(u) {
        let name = c[1].to_string();
        let low = name.to_lowercase();
        const RESERVED: &[&str] = &[
            "api", "login", "signup", "tags", "models", "girls", "couples", "trans", "profile",
        ];
        if !RESERVED.contains(&low.as_str()) {
            return Ok(name);
        }
    }
    Err(SourceError::Unsupported(format!(
        "无法解析 stripchat 用户名: {url}"
    )))
}

fn sc_headers(ctx: &AdapterCtx) -> Vec<(String, String)> {
    // referer/origin 一律用根域（见 `sc_ref_host`），避免 zh. 子域被 CloudFront 404。
    sc_base_headers(ctx, format!("{}/", sc_ref_host(ctx)))
}

/// API 调用头：`Referer` 就是所调接口自身地址（对齐 refs `api_get` + `referer_for_path`），
/// 并带 `Priority: u=0, i`（refs `api_get` 固定附加）。
fn sc_api_headers(ctx: &AdapterCtx, path: &str) -> Vec<(String, String)> {
    let mut h = sc_base_headers(
        ctx,
        format!("{}/{}", sc_ref_host(ctx), path.trim_start_matches('/')),
    );
    h.push(("priority".into(), "u=0, i".into()));
    h
}

fn sc_base_headers(ctx: &AdapterCtx, referer: String) -> Vec<(String, String)> {
    let mut h = vec![
        ("referer".into(), referer),
        ("origin".into(), sc_ref_host(ctx)),
        ("accept".into(), "application/json, text/plain, */*".into()),
    ];
    if let Some(pc) = ctx.platform_cfg() {
        // cookie 支持多行（每行一个账号，`#`/`;` 开头注释忽略）；单次请求只带首个账号，
        // 避免把多行 cookie 原样拼进请求头导致非法头/校验失败。
        if let Some(cookie) = parse_cookie_lines(&pc.cookie).into_iter().next() {
            h.push(("cookie".into(), cookie));
        }
        if !pc.language.is_empty() {
            h.push(("accept-language".into(), pc.language.clone()));
        }
    }
    h
}

/// 解析配置里的多账号 Cookie：每行一条完整 Cookie 串，忽略空行与 `#`/`;` 注释行
/// （对齐 `refs/XhRec` `users.txt` 加载口径）。
pub fn parse_cookie_lines(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with(';'))
        .map(ToString::to_string)
        .collect()
}

/// 单个 Cookie 账号校验结果（不含 Cookie 值，凭据不出后端）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct StripchatCookieAccount {
    pub index: usize,
    pub user_id: String,
    pub username: String,
    pub coins: i64,
    pub valid: bool,
    pub error: String,
}

/// 逐条校验 Stripchat Cookie 并检测账号余额。
///
/// 对齐 `refs/XhRec` `ApiClient.getUserFromCookie`：用各自 Cookie 调
/// `GET /api/front/v3/config/initial`，从 `initial.client.user` 取
/// `id` / `username` / `tokens`（余额）。逐条隔离错误，不因一条坏 Cookie 中断。
pub async fn check_cookies(ctx: &AdapterCtx) -> Result<Vec<StripchatCookieAccount>, SourceError> {
    let cookies = ctx
        .platform_cfg()
        .map(|pc| parse_cookie_lines(&pc.cookie))
        .unwrap_or_default();
    let path = "api/front/v3/config/initial";
    let url = format!("{}/{}", sc_host(ctx), path);
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let mut out = Vec::with_capacity(cookies.len());
    for (index, cookie) in cookies.into_iter().enumerate() {
        let mut headers = sc_api_headers(ctx, path);
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
        headers.push(("cookie".into(), cookie));
        let mut acc = StripchatCookieAccount {
            index,
            ..Default::default()
        };
        match api.get(&url, &headers).await {
            Ok(resp) if resp.is_success() => match parse_initial_user(&resp.body) {
                Ok((id, username, coins)) => {
                    acc.user_id = id;
                    acc.username = username;
                    acc.coins = coins;
                    acc.valid = true;
                }
                Err(e) => acc.error = e,
            },
            Ok(resp) => acc.error = format!("HTTP {}", resp.status),
            Err(e) => acc.error = format!("网络失败: {e}"),
        }
        out.push(acc);
    }
    Ok(out)
}

fn json_id(v: &serde_json::Value) -> String {
    v.as_i64()
        .map(|n| n.to_string())
        .or_else(|| v.as_str().map(ToString::to_string))
        .unwrap_or_default()
}

/// 解析 `/api/front/v3/config/initial`：取 `initial.client.user.{id,username,tokens}`。
fn parse_initial_user(body: &[u8]) -> Result<(String, String, i64), String> {
    let v: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("响应解析失败: {e}"))?;
    let user = &v["initial"]["client"]["user"];
    let id = json_id(&user["id"]);
    let username = user["username"].as_str().unwrap_or("").to_string();
    let coins = user["tokens"]
        .as_i64()
        .or_else(|| user["tokens"].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0);
    if id.is_empty() || username.trim().is_empty() {
        return Err("Cookie 未登录或已失效".into());
    }
    Ok((id, username, coins))
}

// ===== 接口结构 =====

/// `/api/front/v1/broadcasts/{username}` 响应：`{"item":{...}}`（对齐 girlscam `fetch_broadcast`）。
#[derive(Debug, Default, Deserialize)]
struct BroadcastResp {
    #[serde(default)]
    item: Option<BroadcastItem>,
}

#[derive(Debug, Default, Deserialize)]
struct BroadcastItem {
    #[serde(default, rename = "isLive")]
    is_live: bool,
    #[serde(default)]
    status: String,
    #[serde(default)]
    username: String,
    #[serde(default, rename = "modelId")]
    model_id: Option<i64>,
    #[serde(default, rename = "snapshotTimestamp")]
    snapshot_timestamp: Option<i64>,
    #[serde(default, rename = "streamName")]
    stream_name: String,
    #[serde(default, rename = "previewUrl")]
    preview_url: String,
}

/// `/api/front/v2/models/{uid}/cam?uniq=...` 响应（对齐 girlscam CamResp）：
/// 取 `cam.modelToken` 作为 `aclAuth`，`user.user.previewUrlThumbSmall` 作离线封面。
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CamResp {
    user: Option<CamUser>,
    model: Option<CamModel>,
    cam: Option<CamInfo>,
    error: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CamUser {
    user: Option<CamModel>,
    #[serde(rename = "isGeoBanned")]
    is_geo_banned: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CamModel {
    id: Option<i64>,
    username: String,
    status: String,
    #[serde(rename = "isDeleted")]
    is_deleted: bool,
    #[serde(rename = "isBlocked")]
    is_blocked: bool,
    /// 离线封面（对齐 refs `get_cam_preview_url` 取 `user.user.previewUrl`）。
    #[serde(rename = "previewUrl")]
    preview_url_full: String,
    #[serde(rename = "previewUrlThumbSmall")]
    preview_url: String,
    /// 主播头像（离线候选无直播封面时用它兜底）。
    #[serde(rename = "avatarUrl")]
    avatar_url: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CamInfo {
    #[serde(rename = "isCamAvailable")]
    available: bool,
    /// `isCamActive` 在 2026-12 起的 v2 cam 响应里已不再返回（实测在播房间
    /// 该字段缺失）。缺省必须当「未知」，不能按 `false` 判停流。
    #[serde(rename = "isCamActive")]
    active: Option<bool>,
    #[serde(rename = "modelToken")]
    token: String,
    /// 群秀细分（`cam.show`）：对齐 `refs/StripchatRecorder` 的 `get_group_show_detail`。
    show: Option<CamShow>,
}

/// `cam.show`：`mode == "groupShow"` 且 `details.groupShow.type` 非空 → 门票/按分钟。
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CamShow {
    mode: String,
    details: CamShowDetails,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CamShowDetails {
    #[serde(rename = "groupShow")]
    group_show: CamGroupShow,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CamGroupShow {
    /// `ticket`（一次性门票）/ `perMinute`（按分钟扣点）等。
    #[serde(rename = "type")]
    kind: String,
}

/// cam 事实 → 「在线但没流」。
///
/// `isCamActive` 缺失（新版 v2 接口）表示未知，不参与判定；只有字段存在且为
/// `false` 时才等同于 `isCamAvailable=false` 判停流。
fn is_cam_unavailable(ci: &CamInfo) -> bool {
    !ci.available || matches!(ci.active, Some(false))
}

/// 状态字符串 → LiveStatus（对齐 StripchatRecorder status 映射）。
fn map_status(status: &str) -> LiveStatus {
    use std::sync::OnceLock;
    static MAP: OnceLock<crate::status::StatusMap> = OnceLock::new();
    MAP.get_or_init(|| {
        crate::status::StatusMap::new(
            &[
                ("public", LiveStatus::Public),
                ("private", LiveStatus::Private),
                ("virtualprivate", LiveStatus::VirtualPrivate),
                ("virtual_private", LiveStatus::VirtualPrivate),
                ("p2p", LiveStatus::P2P),
                ("p2pvoice", LiveStatus::P2P),
                ("groupshow", LiveStatus::GroupShow),
                ("off", LiveStatus::Offline),
                ("idle", LiveStatus::Idle),
                ("", LiveStatus::Offline),
            ],
            // 未知状态串不兜底成离线（docs/04 §5 规则 4）：一次上游改词表就
            // 把在播房间标成「未开播」比显示「未知」更难排查。
            LiveStatus::Unknown,
        )
    })
    .map(status)
}

/// 把「接口状态 + cam 事实 + 删号标志」合成基础态。
///
/// 判定顺序对齐 `refs/StreaMonitor/streamonitor/sites/stripchat.py:237-250`：
/// 删号优先于在线/受限；`public` 必须 `isCamAvailable && isCamActive`，否则是
/// 「在线但没流」（Stalled）；离线状态不会被删号覆盖。
///
/// **不叠加 `ProbeFlags`**：封禁/受限由 `Probe::resolved()` 统一处理（docs/04 §3），
/// 否则同一判序会出现两份实现。
fn resolve_status(base: LiveStatus, deleted: bool, cam_unavailable: bool) -> LiveStatus {
    let mut status = base;
    if deleted && status != LiveStatus::Offline {
        return LiveStatus::NotFound;
    }
    if status == LiveStatus::Public && cam_unavailable {
        status = LiveStatus::Stalled;
    }
    status
}

/// 群秀/秀类型细分：按 `refs/StripchatRecorder` 的 `get_group_show_detail` 逐项区分：
/// - `groupShow:ticket` → 票务秀（Ticket）
/// - `groupShow:perMinute` → 计时秀（PerMinute）
/// - `private` → 私密秀（Private）；`virtualPrivate` → 虚拟私密（VirtualPrivate）
/// - `p2p`/`p2pVoice` → P2P
/// - 空/未知 type → 保持群秀（GroupShow）
///
/// 只改基础态；封禁/删号仍由 [`resolve_status`] 决定。
fn refine_group_show(base: LiveStatus, cam: Option<&CamInfo>) -> LiveStatus {
    if base != LiveStatus::GroupShow {
        return base;
    }
    let Some(show) = cam.and_then(|c| c.show.as_ref()) else {
        return base;
    };
    match show.mode.trim().to_ascii_lowercase().as_str() {
        "groupshow" => {
            match show
                .details
                .group_show
                .kind
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "ticket" => LiveStatus::Ticket,
                "perminute" | "per_minute" => LiveStatus::PerMinute,
                _ => base,
            }
        }
        "private" => LiveStatus::Private,
        "virtualprivate" | "virtual_private" => LiveStatus::VirtualPrivate,
        "p2p" | "p2pvoice" | "p2p_voice" => LiveStatus::P2P,
        _ => base,
    }
}

/// master 变体（对齐 StripchatRecorder parse_master_playlist 的 Variant）。
struct Variant {
    url: String,
    bandwidth: u64,
    height: Option<u32>,
}

/// 解析 master playlist：返回 (选中变体 URL, 全部 mouflon_pairs)。
/// 对齐 StripchatRecorder parse_master_playlist（§parse_master）。
fn parse_master_playlist(
    playlist: &str,
    preferred_resolution: u32,
    prefers_higher: bool,
) -> Option<(String, Vec<(String, String)>)> {
    let normalized = playlist.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').map(|l| l.trim()).collect();

    // 收集所有 Mouflon PSCH 参数对 (psch, pkey)
    let mut mouflon_pairs: Vec<(String, String)> = Vec::new();
    for &line in &lines {
        if let Some(rest) = line.strip_prefix("#EXT-X-MOUFLON:PSCH:") {
            if let Some((scheme, key)) = rest.split_once(':') {
                mouflon_pairs.push((scheme.to_string(), key.to_string()));
            }
        }
    }

    // 解析变体
    let mut variants: Vec<Variant> = Vec::new();
    let mut pending: Option<(u64, Option<u32>)> = None;
    for &line in &lines {
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let bandwidth = attrs
                .split(',')
                .find_map(|seg| seg.trim().strip_prefix("BANDWIDTH="))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let height = attrs
                .split(',')
                .find_map(|seg| seg.trim().strip_prefix("RESOLUTION="))
                .and_then(|v| v.split_once('x'))
                .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                .map(|(w, h)| w.min(h));
            pending = Some((bandwidth, height));
        } else if !line.is_empty() && !line.starts_with('#') {
            if let Some((bandwidth, height)) = pending.take() {
                variants.push(Variant {
                    url: line.to_string(),
                    bandwidth,
                    height,
                });
            }
        } else {
            pending = None;
        }
    }

    let selected = if preferred_resolution == 0 {
        variants.iter().max_by_key(|v| v.bandwidth)
    } else {
        let at_or_below = || {
            variants
                .iter()
                .filter(|v| v.height.is_some_and(|h| h <= preferred_resolution))
                .max_by_key(|v| (v.height.unwrap_or(0), v.bandwidth))
        };
        let at_or_above = || {
            variants
                .iter()
                .filter(|v| v.height.is_some_and(|h| h >= preferred_resolution))
                .min_by(|a, b| {
                    a.height
                        .cmp(&b.height)
                        .then_with(|| b.bandwidth.cmp(&a.bandwidth))
                })
        };
        let chosen = if prefers_higher {
            at_or_above().or_else(at_or_below)
        } else {
            at_or_below().or_else(at_or_above)
        };
        chosen.or_else(|| variants.iter().max_by_key(|v| v.bandwidth))
    };

    selected.map(|v| (v.url.clone(), mouflon_pairs))
}

/// 判断 master 是否提供某编码族变体（对齐 StripchatRecorder master_playlist_offers_codec）。
/// 编码族按大小写不敏感子串匹配：h264/avc、h265/hevc、av1。
/// master 清单是否提供指定编码族（对齐 StripchatRecorder `master_playlist_offers_codec`）。
///
/// 逐行只处理 `#EXT-X-STREAM-INF:`，定位 `CODECS="` 后取到下一个引号为止——因为 CODECS 值
/// 本身含逗号（视频+音频 token），不能按逗号切属性串。前缀集：AV1→`av01`，H265→`hvc1`/`hev1`，
/// 其它（含 H264）→`avc1`/`avc2`/`avc3`。整份清单没有任何 CODECS 声明时返回 `true`（视为可用）。
fn master_offers_codec(playlist: &str, codec: &str) -> bool {
    let prefixes: &[&str] = if codec.eq_ignore_ascii_case("AV1") {
        &["av01"]
    } else if codec.eq_ignore_ascii_case("H265") {
        &["hvc1", "hev1"]
    } else {
        &["avc1", "avc2", "avc3"]
    };

    let mut declared_any = false;
    let normalized = playlist.replace("\r\n", "\n").replace('\r', "\n");
    for line in normalized.split('\n').map(str::trim) {
        let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") else {
            continue;
        };
        let Some(codecs_attr) = attrs
            .find("CODECS=\"")
            .and_then(|start| attrs[start + "CODECS=\"".len()..].split('"').next())
        else {
            continue;
        };
        declared_any = true;
        if codecs_attr
            .split(',')
            .map(str::trim)
            .any(|tok| prefixes.iter().any(|p| tok.starts_with(p)))
        {
            return true;
        }
    }
    !declared_any
}

#[async_trait]
impl SourceAdapter for Stripchat {
    fn name(&self) -> &'static str {
        "stripchat"
    }
    fn matches(&self, url: &str) -> bool {
        user_re().is_match(url)
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let username = sc_username(room.url)?;
        // 主路径按内部 ID 查询（有 model_id 时）：改名后旧用户名已经查不到，只有 ID
        // 还认人。没有 ID 的旧数据按用户名走 v1，成功一次即由编排层回填。
        let known_id = ctx
            .known_source_id
            .as_deref()
            .and_then(|s| s.trim().parse::<i64>().ok());
        let item = match known_id {
            Some(id) => fetch_broadcast_by_id(ctx, id).await,
            None => fetch_broadcast(ctx, &username).await,
        };
        let item = match item {
            Ok(v) => v,
            // 429 是平台明确限流：落成状态（「限流中」）而不是探测错误，面板可见并走限流退避。
            Err(SourceError::RateLimited { .. }) => {
                return Ok(Probe::offline(username, LiveStatus::RateLimited));
            }
            // 上游 5xx / 解析失败属于「无法判定」：落 unknown 保留上次状态，
            // 不挂面板红字、不计平台熔断；传输层错误仍按错误退避。
            Err(SourceError::Upstream(msg)) | Err(SourceError::Unknown(msg)) => {
                tracing::debug!(error = %msg, "stripchat 探测无法判定，落 unknown");
                return Ok(Probe::offline(username, LiveStatus::Unknown));
            }
            Err(e) => return Err(e),
        };
        // broadcasts 404/410 不一定是删号：离线/隐藏主播也会 404（实测 username
        // `476952`：`user-ids` 返回 id，但 `broadcasts` 404）。用 `user-ids` 复核：
        // 账号仍在 → `Offline`（保持监控等待开播）；`user-ids` 也明确不存在 →
        // `NotFound` 终态（编排层摘房间）。
        let Some(item) = item else {
            return match lookup_user_id(ctx, &username).await {
                Ok(Some(_)) => Ok(Probe::offline(username, LiveStatus::Offline)),
                Ok(None) => Ok(Probe::offline(username, LiveStatus::NotFound)),
                Err(e) => {
                    tracing::debug!(error = %e, "stripchat user-ids 复核失败，落 unknown");
                    Ok(Probe::offline(username, LiveStatus::Unknown))
                }
            };
        };

        let uid = item.model_id.or(known_id).unwrap_or(0);
        // 改名跟随：`item.username` 是当前真实用户名，与 URL 里的旧名不一致即改名；
        // 展示用新名，探测继续按 ID 走（对齐 refs `renamed_to`）。
        if !item.username.is_empty() && !item.username.eq_ignore_ascii_case(&username) {
            tracing::info!(
                room = %username,
                new = %item.username,
                model_id = uid,
                "stripchat 主播改名，按 model_id 继续探测"
            );
        }
        // `is_live` 是平台单独的在线标志：它说未开播时，状态串偶尔仍停在
        // public/private，不能据此判在播（旧口径 `live = is_live && status==Public`）。
        let mut base = if !item.is_live {
            LiveStatus::Offline
        } else if item.status.eq_ignore_ascii_case("groupshow") {
            LiveStatus::GroupShow
        } else {
            map_status(&item.status)
        };

        // cam 按需：在线要 token/群秀细分/封禁标志；离线只在封面缓存过期时补一次
        // （对齐 refs 的 `cached_preview_url` 日更，其余每轮只打 broadcasts 一个请求）。
        let cam = if uid > 0 && (item.is_live || self.preview_due(uid)) {
            match fetch_cam(ctx, uid).await {
                Ok(c) => Some(c),
                Err(e) => {
                    if item.is_live {
                        if matches!(e, SourceError::RateLimited { .. }) {
                            return Ok(Probe::offline(username, LiveStatus::RateLimited));
                        }
                        // 在线房拿不到 cam 就没有 token/封禁/地区标志：硬报在线只会
                        // 每轮开录必败，本轮判未知等下一轮。
                        tracing::warn!(error = %e, "stripchat 在线房 cam 接口失败，本轮判未知");
                        return Ok(Probe::offline(username, LiveStatus::Unknown));
                    }
                    None
                }
            }
        } else {
            None
        };

        // 封禁 / 地区受限覆盖在线态（对齐 04§4 矩阵：isGeoBanned→restricted、isBlocked→blocked）。
        // 这两种情况下即便平台仍报 public，我们也拉不到流，判在播只会每轮开录失败。
        let mut flags = crate::types::ProbeFlags::NONE;
        let mut deleted = false;
        let mut cam_unavailable = false;
        if let Some(c) = cam.as_ref() {
            let model = c
                .user
                .as_ref()
                .and_then(|u| u.user.as_ref())
                .or(c.model.as_ref());
            if let Some(m) = model {
                deleted = m.is_deleted;
                if m.is_blocked {
                    flags.insert(crate::types::ProbeFlags::BLOCKED);
                }
            }
            if c.user.as_ref().is_some_and(|u| u.is_geo_banned) {
                flags.insert(crate::types::ProbeFlags::RESTRICTED);
            }
            // 对齐 StreaMonitor `stripchat.py:238`：cam 可用才可能 public；`isCamActive`
            // 仅在显式 false 时判停流（新版接口已不返回该字段，见 `is_cam_unavailable`）。
            if let Some(ci) = c.cam.as_ref() {
                cam_unavailable = is_cam_unavailable(ci);
            }
        }
        // 群秀细分：`cam.show.details.groupShow.type` 非空（ticket/perMinute）→ 门票，
        // 否则保持 GroupShow（对齐 StripchatRecorder `get_group_show_detail`）。
        base = refine_group_show(base, cam.as_ref().and_then(|c| c.cam.as_ref()));
        let status = resolve_status(base, deleted, cam_unavailable);
        let live = status.is_live();
        let token = if live {
            cam.as_ref()
                .and_then(|c| c.cam.as_ref().map(|ci| ci.token.clone()))
                .unwrap_or_default()
        } else {
            String::new()
        };

        // 封面三级：在线优先实时快照 thumbs/{ts}/{streamName} → previewUrl → cam 的 previewUrl。
        let snapshot_cover =
            if live && item.snapshot_timestamp.unwrap_or(0) > 0 && !item.stream_name.is_empty() {
                Some(format!(
                    "https://img.doppiocdn.net/thumbs/{}/{}",
                    item.snapshot_timestamp.unwrap_or(0),
                    item.stream_name
                ))
            } else {
                None
            };
        // cam 里的离线封面：`user.user.previewUrl` 优先，回退 `previewUrlThumbSmall`
        // （对齐 refs `get_cam_preview_url`）；拿到即记缓存，下次离线不必再打接口。
        let cam_preview = cam
            .as_ref()
            .and_then(|c| c.user.as_ref())
            .and_then(|u| u.user.as_ref())
            .map(|m| {
                if m.preview_url_full.is_empty() {
                    m.preview_url.clone()
                } else {
                    m.preview_url_full.clone()
                }
            })
            .filter(|s| !s.is_empty());
        if let Some(p) = cam_preview.as_ref() {
            self.remember_preview(uid, p.clone());
        }
        let cover = snapshot_cover
            .or_else(|| Some(item.preview_url.clone()).filter(|s| !s.is_empty()))
            .or_else(|| cam_preview.clone())
            .or_else(|| self.cached_preview(uid));

        let mut probe = Probe {
            status,
            raw_status: Some(item.status.clone()),
            flags,
            title: String::new(),
            streamer: if item.username.is_empty() {
                username
            } else {
                item.username.clone()
            },
            cover,
            opaque: Some(ProbeData(serde_json::json!({
                "username": item.username,
                "uid": uid,
                "model_id": uid,
                "token": token,
                "status": item.status,
                "is_live": item.is_live,
            }))),
        };
        // 回填平台内部 ID：编排层落到 `RoomRecord.source_model_id`，下一轮起走
        // `v2/broadcasts/{id}` 主路径（docs/04 §4）。
        if uid > 0 {
            probe.set_source_id(uid.to_string());
        }
        Ok(probe)
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        if !probe.live() {
            return Err(SourceError::Offline);
        }
        let data = probe
            .opaque
            .as_ref()
            .ok_or_else(|| SourceError::Upstream("probe 缺少 opaque".into()))?;
        let model_id = data
            .0
            .get("model_id")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| SourceError::Upstream("probe 缺少 model_id".into()))?;
        let token = data
            .0
            .get("token")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();

        let pc = ctx.platform_cfg();
        let preferred_codec = pc
            .map(|c| c.preferred_codec.clone())
            .filter(|s| !s.is_empty())
            .and_then(|s| normalize_codec(&s));
        let preferred_resolution = pc
            .and_then(|c| c.extra.get("quality"))
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        // 默认 `false` 对齐 refs（`platform/stripchat.rs:258`）：未显式配置时
        // 同分辨率取低档，不为了一点点码率把带宽翻倍。
        let prefers_higher = pc
            .and_then(|c| c.extra.get("prefers_higher_resolution"))
            .map(|s| s == "true")
            .unwrap_or(false);
        let mouflon_keys: Vec<String> = pc
            .and_then(|c| c.extra.get("mouflon_keys"))
            .map(|s| {
                s.split(',')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        // codec 降级链：首选 + 其下所有（升序数组，其下=更小的索引）降序。
        let chain = build_codec_chain(preferred_codec.as_deref());

        // 逐档拉取并校验编码：拉取失败直接报错不降级；仅"拉到了但缺编码"才降级；链末无条件接受。
        let mut playlist: Option<(String, String)> = None;
        for (idx, codec) in chain.iter().enumerate() {
            let (tld, text) = fetch_auto_playlist(ctx, model_id, &token, *codec).await?;
            let last = idx + 1 == chain.len();
            if last || codec.is_none_or(|c| master_offers_codec(&text, c)) {
                playlist = Some((tld, text));
                break;
            }
        }
        let (winning_tld, playlist_text) =
            playlist.ok_or_else(|| SourceError::Upstream("stripchat codec 链为空".into()))?;

        let (variant_url, mouflon_pairs) =
            parse_master_playlist(&playlist_text, preferred_resolution, prefers_higher)
                .ok_or_else(|| SourceError::Upstream("stripchat master 无可用变体".into()))?;

        // 拼最终 URL：相对路径补 **竞速胜出的那个** CDN 前缀。
        //
        // 之前固定用 `CDN_TLDS[0]`（doppiocdn.com），master 若从 .media/.net 等
        // TLD 返回，variant 仍去 .com 拉，会 404 或长时间无帧
        //（对齐 girlcams `masterUsed` 的解析方式）。
        let mut final_url = if variant_url.starts_with("http") {
            // 绝对地址也认胜出 TLD：master 可能把 variant 指到已挂的 TLD，
            // 原样用会 404/长时间无帧（对齐 refs `cdn.rs::rewrite_for_tld`）。
            retarget_host(&variant_url, &winning_tld)
        } else {
            let base = format!("https://edge-hls.{winning_tld}");
            if variant_url.starts_with('/') {
                format!("{base}{variant_url}")
            } else {
                format!("{base}/{variant_url}")
            }
        };

        // MOUFLON：优先挑「能解密」的 pkey（内置密钥表 ∪ 用户配置 keys），
        // 绝不因为主清单第一对是未知诱饵 pkey 就选它——已知可解密的那对往往排在后面
        //（对齐 girlscam pick_mouflon / KNOWN_PKEYS）。都无命中才回退**最后一条**
        //（对齐参考 manager.go 的 `pairs[len-1]`，首对常是不可解诱饵）。
        let mouflon = if mouflon_pairs.is_empty() {
            None
        } else {
            let known =
                |pkey: &str| KNOWN_PKEYS.contains(&pkey) || mouflon_keys.iter().any(|k| k == pkey);
            let (psch, pkey) = mouflon_pairs
                .iter()
                .find(|(_, pkey)| known(pkey))
                .cloned()
                .unwrap_or_else(|| mouflon_pairs[mouflon_pairs.len() - 1].clone());
            let sep = if final_url.contains('?') { "&" } else { "?" };
            final_url = format!("{final_url}{sep}psch={psch}&pkey={pkey}");
            Some(MouflonSpec { pkey: pkey.clone() })
        };

        Ok(StreamPlan::Hls(HlsPlan {
            // 对齐 `refs/StripchatRecorder` 的录制模型：它用 ffmpeg `-c copy` 拉 HLS，
            // 本质是**单连接顺序取片**。doppiocdn 的多 TLD/边缘抖动下，单连接顺序
            // 反而更稳（并发会在同一节点上互相压），与 SOOP/pandatv 的 A/B 结论一致。
            single_connection: true,
            url: final_url,
            alternates: Vec::new(),
            headers: vec![
                ("referer".into(), format!("{}/", sc_ref_host(ctx))),
                ("origin".into(), sc_ref_host(ctx)),
            ],
            proxy: ProxyLeg::Cdn,
            keys: match mouflon {
                Some(spec) => HlsKeys::mouflon(spec),
                None => HlsKeys::PLAIN,
            },
            variant: VariantPolicy::HighestBitrate,
        }))
    }
}

/// 探测：优先按内部 ID 走 `/api/front/v2/broadcasts/{model_id}`（主路径），
/// 没有 ID 时回退 `/api/front/v1/broadcasts/{username}`（对齐 refs `get_stream_info`）。
///
/// 回退路径必须用 **v1**：stripchat 的 v2 只接受内部 model_id，传 username 会
/// 404 空页（会被误判「用户不存在」）。首次查询成功后编排层回填 `model_id`，
/// 下一轮起就走主路径。
///
/// `Ok(None)` 专指「账号不存在/已删除」（404/410 或精确错误体）；网络、限流、
/// 解析错误仍走 `Err`，避免把代理偶发的 404 当成永久删号。
async fn fetch_broadcast(
    ctx: &AdapterCtx,
    name: &str,
) -> Result<Option<BroadcastItem>, SourceError> {
    let path = format!("/api/front/v1/broadcasts/{}", urlencode(name));
    broadcast_get(ctx, &path, name).await
}

/// `/api/front/v2/broadcasts/{model_id}`：按内部 ID 查询（对齐 refs
/// `fetch_stream_info_by_model_id`）。
///
/// 响应结构与 v1 相同（取 `item`），但**不依赖用户名**——主播改名后 URL 里的
/// 旧名已经查不到，只有 ID 还认人；`item.username` 就是当前真实用户名。
async fn fetch_broadcast_by_id(
    ctx: &AdapterCtx,
    model_id: i64,
) -> Result<Option<BroadcastItem>, SourceError> {
    let path = format!("/api/front/v2/broadcasts/{model_id}");
    broadcast_get(ctx, &path, &model_id.to_string()).await
}

/// `/broadcasts` 公共请求与错误口径（v1/v2 共用，`label` 只进错误消息）。
async fn broadcast_get(
    ctx: &AdapterCtx,
    path: &str,
    label: &str,
) -> Result<Option<BroadcastItem>, SourceError> {
    let url = format!("{}{}", sc_host(ctx), path);
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = match api.get(&url, &sc_api_headers(ctx, path)).await {
        Ok(r) => r,
        // 404/410 也会以 NetError::Status 形式抛出（视客户端实现而定）。
        Err(vigilrec_net::NetError::Status {
            status: 404 | 410, ..
        }) => return Ok(None),
        Err(e) => return Err(SourceError::Network(e)),
    };
    // 有的镜像/代理会在 2xx 里塞错误体，精确识别「主播不存在/已删除」。
    if is_gone_body(&resp.body) {
        return Ok(None);
    }
    if !resp.is_success() {
        return match resp.status {
            404 | 410 => Ok(None),
            429 => Err(SourceError::RateLimited {
                message: format!("stripchat 限流: {url}"),
                retry_after: None,
            }),
            _ => Err(SourceError::Upstream(format!(
                "broadcasts {} ({label})",
                resp.status
            ))),
        };
    }
    let r: BroadcastResp = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("broadcasts 解析: {e}")))?;
    r.item
        .map(Some)
        .ok_or_else(|| SourceError::Upstream("broadcasts 响应缺 item".into()))
}

/// `/api/front/v2/models/{uid}/cam?uniq=...` → CamResp（对齐 girlscam `fetch_cam`）。
/// 在线取 `modelToken` 作 aclAuth，离线取封面。
async fn fetch_cam(ctx: &AdapterCtx, uid: i64) -> Result<CamResp, SourceError> {
    let path = format!("/api/front/v2/models/{uid}/cam?uniq={}", rand_uniq());
    let url = format!("{}{}", sc_host(ctx), path);
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = api
        .get(&url, &sc_api_headers(ctx, &path))
        .await
        .map_err(SourceError::Network)?;
    if !resp.is_success() {
        return match resp.status {
            429 => Err(SourceError::RateLimited {
                message: "stripchat cam 限流".into(),
                retry_after: None,
            }),
            _ => Err(SourceError::Upstream(format!("cam {}", resp.status))),
        };
    }
    serde_json::from_slice(&resp.body).map_err(|e| SourceError::Upstream(format!("cam 解析: {e}")))
}

// ===== 实时房间列表（对齐 `refs/StripchatRecorder/backend/src/platform/stripchat/api.rs::list_models`） =====

/// 首页分区。合法值只有 `girls`/`couples`/`men`/`trans`——refs 实测 `guys`
/// 会被上游 400（`api.rs:373-378`），「男生」必须传 `men`。
pub const STRIPCHAT_ROOM_TABS: &[&str] = &["girls", "couples", "trans", "men"];

/// 排序口径白名单（refs `sort_by`）：`stripRanking`（默认）/`trending`。
pub const STRIPCHAT_ROOM_SORTS: &[&str] = &["stripRanking", "trending"];

/// 单页上限。girlcams 注释写「<=120」，但线上实测 `limit>=100` 直接返回
/// 400 `invalid 'limit' value`（99 有效），故按线上实际限制取 99。
pub const STRIPCHAT_ROOM_LIMIT_MAX: u32 = 99;

/// `/api/front/models` 响应（对齐 girlcams `scListResp`）。
#[derive(Debug, Default, Deserialize)]
struct ModelsResp {
    #[serde(default)]
    models: Vec<ModelItem>,
    /// 当前筛选条件下的总数（前端翻页用）。
    #[serde(default, rename = "filteredCount")]
    filtered_count: u64,
}

#[derive(Debug, Default, Deserialize)]
struct ModelItem {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    username: String,
    #[serde(default)]
    status: String,
    #[serde(default, rename = "isOnline")]
    is_online: bool,
    #[serde(default, rename = "isLive")]
    is_live: bool,
    #[serde(default, rename = "viewersCount")]
    viewers_count: u64,
    #[serde(default, rename = "previewUrlThumbSmall")]
    preview_url: String,
    /// 实时快照时间戳：上游给数字，个别镜像给字符串，两种都收。
    #[serde(default, rename = "snapshotTimestamp")]
    snapshot_timestamp: serde_json::Value,
    /// 本场流的名字（拼实时快照封面用）。
    #[serde(default, rename = "streamName")]
    stream_name: String,
    #[serde(default, rename = "avatarUrl")]
    avatar_url: String,
    #[serde(default)]
    country: String,
    #[serde(default, rename = "broadcastGender")]
    broadcast_gender: String,
    #[serde(default, rename = "genderGroup")]
    gender_group: String,
    #[serde(default, rename = "isNew")]
    is_new: bool,
    #[serde(default, rename = "isHd")]
    is_hd: bool,
    #[serde(default, rename = "isVr")]
    is_vr: bool,
    #[serde(default, rename = "isMobile")]
    is_mobile: bool,
    #[serde(default, rename = "isNonNude")]
    is_non_nude: bool,
    #[serde(default, rename = "isLovense")]
    is_lovense: bool,
    #[serde(default, rename = "isKiiroo")]
    is_kiiroo: bool,
}

impl ModelItem {
    /// 卡片封面：优先实时快照 `img.doppiocdn.net/thumbs/{snapshot_ts}/{stream_name}`
    /// （与详情同一构造，卡片显示的是这一场的画面），缺字段才回退
    /// `previewUrlThumbSmall`（静态旧图）。对齐 refs `list_models`。
    fn cover_url(&self) -> String {
        let ts = self
            .snapshot_timestamp
            .as_i64()
            .or_else(|| {
                self.snapshot_timestamp
                    .as_str()
                    .and_then(|s| s.trim().parse().ok())
            })
            .unwrap_or(0);
        if ts > 0 && !self.stream_name.is_empty() {
            format!("https://img.doppiocdn.net/thumbs/{ts}/{}", self.stream_name)
        } else {
            self.preview_url.clone()
        }
    }

    /// 互动玩具：上游 `isLovense` / `isKiiroo` 任一即视为有玩具（refs 同口径）。
    fn has_toy(&self) -> bool {
        self.is_lovense || self.is_kiiroo
    }
}

/// 在线房间条目（字段对齐 refs `list_models` 的条目投影）。
#[derive(Debug, Clone, Serialize)]
pub struct StripchatRoom {
    pub username: String,
    pub model_id: i64,
    /// 可直接建房间的直播间地址。
    pub url: String,
    pub online: bool,
    pub status: String,
    pub viewers: u64,
    /// 卡片封面（实时快照优先，回退静态图）。
    pub cover: String,
    /// 主播头像。
    pub avatar: String,
    pub country: String,
    /// 本场播音 `broadcastGender`。
    pub gender: String,
    /// 站点性别分组 `genderGroup`。
    pub gender_group: String,
    pub is_new: bool,
    pub is_hd: bool,
    pub is_vr: bool,
    pub is_mobile: bool,
    pub is_non_nude: bool,
    /// 互动玩具（`isLovense || isKiiroo`）。
    pub has_toy: bool,
}

/// 归一化分区值：白名单外 `None`（`guys` 上游 400，必须由前端用 `men`）。
fn normalize_room_tab(tab: &str) -> Option<&'static str> {
    let tab = tab.trim().to_ascii_lowercase();
    STRIPCHAT_ROOM_TABS
        .iter()
        .copied()
        .find(|t| *t == tab.as_str())
}

/// 归一化排序：白名单外回落 `stripRanking`（refs 同口径：`"trending"` 之外一律默认）。
fn normalize_room_sort(sort: &str) -> &'static str {
    let sort = sort.trim();
    STRIPCHAT_ROOM_SORTS
        .iter()
        .copied()
        .find(|s| s.eq_ignore_ascii_case(sort))
        .unwrap_or("stripRanking")
}

/// 标签只放行字母数字 slug（refs 同口径，防注入）。
fn sanitize_room_tag(tag: &str) -> Option<&str> {
    let tag = tag.trim();
    if tag.is_empty() {
        return None;
    }
    tag.chars()
        .all(|c| c.is_ascii_alphanumeric())
        .then_some(tag)
}

/// 拼 `/api/front/models` 的请求路径（含排序与标签筛选）。
fn models_path(
    tab: &str,
    sort: &str,
    tag: &str,
    limit: u32,
    offset: u32,
) -> Result<String, SourceError> {
    let tab = normalize_room_tab(tab).ok_or_else(|| {
        SourceError::Unsupported(format!(
            "未知 stripchat 分区: {tab}（可用: {}）",
            STRIPCHAT_ROOM_TABS.join("/")
        ))
    })?;
    if !tag.trim().is_empty() && sanitize_room_tag(tag).is_none() {
        return Err(SourceError::Unsupported(format!(
            "非法 stripchat 标签: {tag}（只允许字母数字）"
        )));
    }
    let mut path = format!(
        "/api/front/models?limit={limit}&offset={offset}&primaryTag={tab}&sortBy={}",
        normalize_room_sort(sort)
    );
    if let Some(t) = sanitize_room_tag(tag) {
        path.push_str(&format!("&filterGroupTags=%5B%5B%22{t}%22%5D%5D"));
    }
    Ok(path)
}

impl Stripchat {
    /// 拉一页在线房间（`GET /api/front/models`）。
    ///
    /// - `tab` 必须是 [`STRIPCHAT_ROOM_TABS`] 之一（`men` 不是 `guys`）；
    /// - `sort` 走 [`STRIPCHAT_ROOM_SORTS`]，白名单外回落 `stripRanking`；
    /// - `tag` 为空表示不筛标签，非空只接受字母数字 slug；
    /// - `limit=0` 表示取上限。
    ///
    /// 只保留 `isOnline && username` 的房间，返回（房间, 上游总数）。
    ///
    /// 走统一 [`ListCache`]：同参数 60s 内直读；过期必回源（准第一）；
    /// 回源失败才退回 30 分钟内的旧快照。
    pub async fn list_rooms(
        ctx: &AdapterCtx,
        tab: &str,
        sort: &str,
        tag: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<StripchatRoom>, u64), SourceError> {
        let key = format!("{tab}:{sort}:{tag}:{limit}:{offset}");
        list_cache()
            .get_or_load(&key, || {
                list_rooms_uncached(ctx, tab, sort, tag, limit, offset)
            })
            .await
    }
}

/// 列表页缓存（统一 [`crate::adapters::list_cache::ListCache`]）：按
/// `tab:sort:tag:limit:offset` 分键。
static LIST_CACHE: OnceLock<ListCache<(Vec<StripchatRoom>, u64)>> = OnceLock::new();
const LIST_TTL: Duration = Duration::from_secs(60);

fn list_cache() -> &'static ListCache<(Vec<StripchatRoom>, u64)> {
    LIST_CACHE.get_or_init(|| ListCache::new(LIST_TTL, crate::adapters::list_cache::MAX_STALE))
}

/// 不带缓存的拉取（统一缓存的回源实现）。
async fn list_rooms_uncached(
    ctx: &AdapterCtx,
    tab: &str,
    sort: &str,
    tag: &str,
    limit: u32,
    offset: u32,
) -> Result<(Vec<StripchatRoom>, u64), SourceError> {
    let limit = if limit == 0 {
        STRIPCHAT_ROOM_LIMIT_MAX
    } else {
        limit.min(STRIPCHAT_ROOM_LIMIT_MAX)
    };
    let path = models_path(tab, sort, tag, limit, offset)?;
    let url = format!("{}{path}", sc_host(ctx));
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = api
        .get(&url, &sc_headers(ctx))
        .await
        .map_err(SourceError::Network)?;
    if !resp.is_success() {
        return match resp.status {
            429 => Err(SourceError::RateLimited {
                message: "stripchat 列表限流".into(),
                retry_after: None,
            }),
            status => Err(SourceError::Upstream(format!("models {status}"))),
        };
    }
    let parsed: ModelsResp = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("models 解析: {e}")))?;
    let total = parsed.filtered_count;
    let rooms = parsed
        .models
        .into_iter()
        .filter(|m| m.is_online && !m.username.trim().is_empty())
        .map(|m| {
            let cover = m.cover_url();
            let has_toy = m.has_toy();
            StripchatRoom {
                url: format!("{}/{}", sc_ref_host(ctx), m.username),
                username: m.username,
                model_id: m.id,
                online: m.is_live,
                status: m.status,
                viewers: m.viewers_count,
                cover,
                avatar: m.avatar_url,
                country: m.country,
                gender: m.broadcast_gender,
                gender_group: m.gender_group,
                is_new: m.is_new,
                is_hd: m.is_hd,
                is_vr: m.is_vr,
                is_mobile: m.is_mobile,
                is_non_nude: m.is_non_nude,
                has_toy,
            }
        })
        .collect();
    Ok((rooms, total))
}

/// 一次性的 `uniq` 查询参数（纳秒时间戳 + 进程内自增，避免同毫秒撞）。
fn rand_uniq() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = vigilrec_config::clock::wall_nanos();
    format!("{nanos:x}{seq:x}")
}

/// `/broadcasts`（及 `cam.error`）表示「主播已不存在/已删除」的 title 取值。
const API_ERROR_TITLE: &str = "An error occurred";
/// title 恒为 [`API_ERROR_TITLE`] 时，description（不区分大小写）等于其中之一即判死。
const BROADCAST_GONE_DESCRIPTIONS: &[&str] =
    &["entity \"model\" not found", "model already deleted"];

/// 精确判定「主播不存在/已删除」响应体：title==API_ERROR_TITLE 且 description 精确命中。
fn is_gone_body(body: &[u8]) -> bool {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    if json.get("title").and_then(|v| v.as_str()) != Some(API_ERROR_TITLE) {
        return false;
    }
    let Some(desc) = json.get("description").and_then(|v| v.as_str()) else {
        return false;
    };
    BROADCAST_GONE_DESCRIPTIONS.contains(&desc.trim().to_ascii_lowercase().as_str())
}

/// 精确判定「用户不存在」响应体：`title==API_ERROR_TITLE` 且
/// `description == "User {username} not found"`（不区分大小写）。
///
/// 这是 `/api/front/users/user-ids/{username}` 的判死口径（对齐 refs
/// `fetch_model_id_by_username`）：宽松包含 `not found` 会把别的主语/别的错误
/// 也当不存在，所以必须整串比较。
fn is_user_missing_body(body: &[u8], username: &str) -> bool {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    if json.get("title").and_then(|v| v.as_str()) != Some(API_ERROR_TITLE) {
        return false;
    }
    let Some(desc) = json.get("description").and_then(|v| v.as_str()) else {
        return false;
    };
    desc.trim()
        .eq_ignore_ascii_case(&format!("User {username} not found"))
}

/// 按用户名查平台内部 `model_id`（`GET /api/front/users/user-ids/{username}`）。
///
/// 添加房间时的一次性预校验（对齐 refs `verify_user_exists`）：成功即回填
/// `RoomRecord.source_model_id`，之后探测直接走 v2 按 ID 查询、改名也能跟随。
///
/// - `Ok(Some(id))`：存在；
/// - `Ok(None)`：上游**精确**回答该用户不存在（`is_user_missing_body`）；
/// - `Err(..)`：网络/限流/其它非 2xx——调用方应放行添加（docs/04 §5 硬规则 2，
///   不因上游抖动把用户挡在门外），只记警告。
pub async fn lookup_user_id(ctx: &AdapterCtx, room_url: &str) -> Result<Option<i64>, SourceError> {
    let username = sc_username(room_url)?;
    let path = format!("/api/front/users/user-ids/{username}");
    let url = format!("{}{path}", sc_host(ctx));
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = api
        .get(&url, &sc_api_headers(ctx, &path))
        .await
        .map_err(SourceError::Network)?;
    if !resp.is_success() {
        if is_user_missing_body(&resp.body, &username) {
            return Ok(None);
        }
        return match resp.status {
            429 => Err(SourceError::RateLimited {
                message: "stripchat 用户名校验限流".into(),
                retry_after: None,
            }),
            status => Err(SourceError::Upstream(format!("user-ids {status}"))),
        };
    }
    let json: serde_json::Value = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("user-ids 解析: {e}")))?;
    json.get("id")
        .and_then(|v| v.as_i64())
        .map(Some)
        .ok_or_else(|| SourceError::Upstream("user-ids 响应缺 id 字段".into()))
}

/// 候选搜索兜底：按输入（用户名或房间 URL）精确查主播，离线也可命中。
///
/// 返回 `(当前用户名, 是否在播, 封面)`；`None` 表示平台明确查无此人。
/// 在线列表搜不到时用它把离线主播补成一条候选（添加后保持监控等待开播）。
pub(crate) async fn lookup_candidate(
    ctx: &AdapterCtx,
    input: &str,
) -> Result<Option<(String, bool, Option<String>)>, SourceError> {
    let username = sc_username(input)?;
    let (name, is_live, model_id, item_cover) = match fetch_broadcast(ctx, &username).await? {
        Some(it) => {
            let name = if it.username.trim().is_empty() {
                username.clone()
            } else {
                it.username.trim().to_string()
            };
            let cover = Some(it.preview_url.clone()).filter(|s| !s.trim().is_empty());
            (name, it.is_live, it.model_id, cover)
        }
        None => {
            // broadcasts 404：离线/隐藏主播仍可能账号存在（见 probe 同口径复核）。
            match lookup_user_id(ctx, &username).await? {
                Some(id) => (username.clone(), false, Some(id), None),
                None => return Ok(None),
            }
        }
    };
    let mut cover = item_cover;
    if cover.is_none() {
        // 离线/隐藏主播没有直播封面：cam 的 `user.user.avatarUrl` 是主播头像图，
        // 不在线时用它兜底（在线但不在当前分区时用直播封面）。`476952` 这类
        // cam 403 的账号再试 profile 的 `avatarUrl`；仍为空则保持 None。
        if let Some(uid) = model_id {
            if let Ok(c) = fetch_cam(ctx, uid).await {
                cover = c
                    .user
                    .as_ref()
                    .and_then(|u| u.user.as_ref())
                    .or(c.model.as_ref())
                    .and_then(|m| {
                        let avatar = m.avatar_url.trim();
                        let preview = if m.preview_url_full.trim().is_empty() {
                            m.preview_url.trim()
                        } else {
                            m.preview_url_full.trim()
                        };
                        let pick = if is_live {
                            if preview.is_empty() {
                                avatar
                            } else {
                                preview
                            }
                        } else if avatar.is_empty() {
                            preview
                        } else {
                            avatar
                        };
                        (!pick.is_empty()).then(|| pick.to_string())
                    });
            }
            if cover.is_none() {
                cover = fetch_profile_avatar(ctx, uid).await;
            }
        }
    }
    Ok(Some((name, is_live, cover)))
}

/// 读 `GET /api/front/v2/users/{uid}/profile` 的 `avatarUrl`（主播头像图）。
/// cam 403 的隐藏账号兜底用；没有头像或请求失败返回 `None`。
async fn fetch_profile_avatar(ctx: &AdapterCtx, uid: i64) -> Option<String> {
    let path = format!("/api/front/v2/users/{uid}/profile");
    let url = format!("{}{}", sc_host(ctx), path);
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = api.get(&url, &sc_api_headers(ctx, &path)).await.ok()?;
    if !resp.is_success() {
        return None;
    }
    let j: serde_json::Value = serde_json::from_slice(&resp.body).ok()?;
    let avatar = j
        .pointer("/item/avatarUrl")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim();
    (!avatar.is_empty()).then(|| avatar.to_string())
}

/// 竞速 CDN TLD 拉 `{model_id}_auto.m3u8` master，返回最先成功且含 STREAM-INF 的文本。
///
/// 两阶段抢答统一走 [`CdnRacer`]（4s 首选 / 12s 全量 / ECH 延迟 2s / 404 quorum=2）：
/// 顺序由 `AdapterCtx::cdn`（L2-14 的 EWMA 选路 + L2-15 的 GBDT 预测）给出，
/// 历史快的 TLD 排前面；`CdnRacer` 只打前两条，都不成才全量竞速。参考实现是
/// 无条件全 TLD 并发——5 条 TLD 就是 5 个请求，命中率高的节点每次都要陪着另外
/// 4 条一起打，长期看是被 CDN 侧限流的主因；两阶段只多一次往返，换取 60% 的
/// 请求量下降。
async fn fetch_auto_playlist(
    ctx: &AdapterCtx,
    model_id: i64,
    token: &str,
    codec: Option<&str>,
) -> Result<(String, String), SourceError> {
    use vigilrec_net::{CdnCandidate, CdnRacer};

    let now = now_ms();
    let order: Vec<&'static str> = match &ctx.cdn {
        Some(sel) => {
            // 首次调用时把 TLD 全集注册进去（空表时 `select` 只能返回空）。
            if sel.hosts().is_empty() {
                sel.update_hosts(CDN_TLDS.iter().map(|s| (*s).to_string()).collect());
            }
            let ranked = sel.ranked_hosts(now, false);
            let mut v: Vec<&'static str> = Vec::with_capacity(CDN_TLDS.len());
            for h in ranked {
                if let Some(found) = CDN_TLDS.iter().find(|t| **t == h) {
                    v.push(*found);
                }
            }
            // 选路器里只有部分主机（配置换过 TLD 全集）时补齐，保证不漏试。
            for t in CDN_TLDS {
                if !v.contains(t) {
                    v.push(t);
                }
            }
            v
        }
        None => CDN_TLDS.to_vec(),
    };

    let candidates: Vec<CdnCandidate> = order
        .iter()
        .map(|tld| {
            let mut url = format!(
                "https://edge-hls.{}/hls/{}/master/{}_auto.m3u8",
                tld, model_id, model_id
            );
            // aclAuth=token 必须在场（在线拉流鉴权），再按需带 preferredVideoCodec。
            let mut qs: Vec<String> = Vec::new();
            if !token.is_empty() {
                qs.push(format!("aclAuth={}", urlencode(token)));
            }
            if let Some(c) = codec {
                qs.push(format!("preferredVideoCodec={c}"));
            }
            if !qs.is_empty() {
                url.push('?');
                url.push_str(&qs.join("&"));
            }
            CdnCandidate::new(*tld, url)
        })
        .collect();

    // CDN TLD 竞速打的是 edge-hls.*，必须走 cdn 腿（代理/指纹/限流全在里面）。
    // ECH 取 Cdn 腿那份通道池：只在直连全部 TLD 都失败后兜底重试（钉 CF 任播
    // IP 会绕开 CDN 地理调度），未装配时传 None，只跑直连基线。
    let racer = CdnRacer::new(
        ctx.http_for(vigilrec_config::ProfileLeg::Cdn),
        ctx.ech
            .as_ref()
            .and_then(|e| e.for_leg(vigilrec_net::ProxyLeg::Cdn))
            .map(|e| (**e).clone()),
        vec![],
    );
    let hdrs = sc_headers(ctx);
    let sel = ctx.cdn.as_deref();
    let win = racer
        .race(&candidates, &hdrs, |tld, res, elapsed_ms| {
            // ECH 腿标签形如 "doppiocdn.com+ech"，选路器按主 TLD 记账。
            let tld = tld.strip_suffix("+ech").unwrap_or(tld);
            let ok = matches!(
                res,
                Ok(resp)
                    if resp.is_success()
                        && String::from_utf8_lossy(&resp.body).contains("#EXT-X-STREAM-INF")
            );
            if let Some(sel) = sel {
                if ok {
                    sel.record(tld, elapsed_ms as i64, now_ms());
                } else {
                    sel.record_failure(tld, now_ms());
                }
            }
            ok
        })
        .await
        .map_err(|e| match e {
            vigilrec_net::CdnError::NotFound(url) => {
                // URL 的 query 里带 aclAuth token，不能原样进错误/日志。
                SourceError::Upstream(format!(
                    "stripchat CDN 资源不存在: {}",
                    vigilrec_config::security::redact_url(&url)
                ))
            }
            _ => SourceError::Upstream(format!(
                "stripchat 所有 CDN TLD 均无 master (model {model_id})"
            )),
        })?;

    let body = String::from_utf8(win.response.body)
        .map_err(|e| SourceError::Upstream(format!("master 非 UTF-8: {e}")))?;
    // 把胜出的 TLD 一并返回：相对 variant 必须拼同一 TLD，否则跨 TLD 会 404。
    Ok((win.tld, body))
}

fn urlencode(s: &str) -> String {
    vigilrec_net::percent_encode(s)
}

/// 编码名规范化到 VIDEO_CODECS（大小写不敏感、忽略空白）；非法返回 None。
fn normalize_codec(s: &str) -> Option<String> {
    let t = s.trim().to_lowercase();
    VIDEO_CODECS
        .iter()
        .find(|c| c.to_lowercase() == t)
        .map(|c| c.to_string())
}

/// 构造 codec 降级链：首选 + 其下所有编码（升序数组，其下=更小索引）降序。
/// 无首选 → 单元素 [None]（不带 preferredVideoCodec 参数）。
fn build_codec_chain(preferred: Option<&str>) -> Vec<Option<&'static str>> {
    let mut chain: Vec<Option<&'static str>> = Vec::new();
    if let Some(pref) = preferred {
        if let Some(pos) = VIDEO_CODECS
            .iter()
            .position(|c| c.eq_ignore_ascii_case(pref))
        {
            chain.push(Some(VIDEO_CODECS[pos]));
            chain.extend(VIDEO_CODECS[..pos].iter().rev().copied().map(Some));
        } else {
            chain.push(None);
        }
    } else {
        chain.push(None);
    }
    chain
}

/// 封面：snapshotTimestamp + streamName 拼 doppiocdn 缩略图，回退 previewUrl。
#[cfg_attr(not(test), allow(dead_code))]
fn build_cover(item: &BroadcastItem) -> Option<String> {
    if item.is_live {
        if let (Some(ts), true) = (item.snapshot_timestamp, !item.stream_name.is_empty()) {
            if ts > 0 {
                return Some(format!(
                    "https://img.doppiocdn.net/thumbs/{}/{}",
                    ts, item.stream_name
                ));
            }
        }
        if !item.preview_url.is_empty() {
            return Some(item.preview_url.clone());
        }
        None
    } else if !item.preview_url.is_empty() {
        Some(item.preview_url.clone())
    } else {
        None
    }
}

/// 把绝对 variant URL 的主机改到「竞速胜出」的 TLD。
///
/// 只替换 TLD 段（`edge-hls.doppiocdn.com` → `edge-hls.doppiocdn.live`），路径与
/// query 原样保留；主机不在 [`CDN_TLDS`] 名单里（第三方 CDN）时不动
/// （对齐 refs `cdn.rs::rewrite_for_tld`）。
fn retarget_host(url: &str, winner: &str) -> String {
    if url.contains(winner) {
        return url.to_string();
    }
    match CDN_TLDS.iter().find(|t| url.contains(&format!(".{t}"))) {
        Some(src) => url.replacen(src, winner, 1),
        None => url.to_string(),
    }
}

#[cfg(test)]
type SeenRace = (String, Vec<(String, String)>);

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn models_path_uses_men_not_guys() {
        // refs 实测 `guys` 上游 400，合法值只有 girls/couples/men/trans。
        let p = models_path("men", "", "", 99, 0).unwrap();
        assert!(p.contains("primaryTag=men"), "{p}");
        assert!(p.contains("limit=99") && p.contains("offset=0"), "{p}");
        assert!(models_path("guys", "", "", 99, 0).is_err());
        assert!(models_path("GIRLS", "", "", 10, 0)
            .unwrap()
            .contains("primaryTag=girls"));
    }

    #[test]
    fn models_path_normalizes_sort_and_tag() {
        let p = models_path("girls", "", "", 20, 40).unwrap();
        assert!(p.contains("sortBy=stripRanking"), "{p}");
        assert!(!p.contains("filterGroupTags"), "{p}");
        assert!(models_path("girls", "dice", "", 20, 0)
            .unwrap()
            .contains("sortBy=stripRanking"));
        assert!(models_path("girls", "TRENDING", "", 20, 0)
            .unwrap()
            .contains("sortBy=trending"));
        assert!(models_path("girls", "trending", "gaming", 20, 0)
            .unwrap()
            .contains("filterGroupTags=%5B%5B%22gaming%22%5D%5D"));
        // 标签只放行字母数字 slug（refs 同口径），其余一律拒绝。
        assert!(models_path("girls", "", "a b", 20, 0).is_err());
        assert!(models_path("girls", "", "x%22%5D", 20, 0).is_err());
    }

    #[test]
    fn list_cover_prefers_live_snapshot() {
        let m: ModelItem = serde_json::from_str(
            r#"{"id":1,"username":"a","snapshotTimestamp":1765000000,"streamName":"abc",
                "previewUrlThumbSmall":"https://img.doppiocdn.net/previews/old"}"#,
        )
        .unwrap();
        assert_eq!(
            m.cover_url(),
            "https://img.doppiocdn.net/thumbs/1765000000/abc"
        );

        // 字符串时间戳同样接受；两者都缺失才回退静态图。
        let s: ModelItem =
            serde_json::from_str(r#"{"snapshotTimestamp":"1765000001","streamName":"def"}"#)
                .unwrap();
        assert_eq!(
            s.cover_url(),
            "https://img.doppiocdn.net/thumbs/1765000001/def"
        );
        let f: ModelItem =
            serde_json::from_str(r#"{"previewUrlThumbSmall":"https://x/old"}"#).unwrap();
        assert_eq!(f.cover_url(), "https://x/old");
    }

    #[test]
    fn list_item_flags_and_toy_are_mapped() {
        let m: ModelItem = serde_json::from_str(
            r#"{"isVr":true,"isMobile":true,"isNonNude":true,"isKiiroo":true,
                "avatarUrl":"https://x/a.png","genderGroup":"female"}"#,
        )
        .unwrap();
        assert!(m.is_vr && m.is_mobile && m.is_non_nude);
        assert!(m.has_toy());
        assert_eq!(m.avatar_url, "https://x/a.png");
        assert_eq!(m.gender_group, "female");
    }

    #[test]
    fn public_requires_cam_available_and_active() {
        assert_eq!(
            resolve_status(LiveStatus::Public, false, true),
            LiveStatus::Stalled
        );
        assert_eq!(
            resolve_status(LiveStatus::Public, false, false),
            LiveStatus::Public
        );
    }

    #[test]
    fn cam_active_absent_means_unknown_not_stalled() {
        // 2026-12 起 v2 cam 接口不再返回 isCamActive：缺省当未知，不能判停流。
        let live: CamInfo =
            serde_json::from_str(r#"{"isCamAvailable":true,"modelToken":""}"#).unwrap();
        assert!(!is_cam_unavailable(&live));

        let paused: CamInfo =
            serde_json::from_str(r#"{"isCamAvailable":true,"isCamActive":false}"#).unwrap();
        assert!(is_cam_unavailable(&paused));

        let gone: CamInfo =
            serde_json::from_str(r#"{"isCamAvailable":false,"isCamActive":true}"#).unwrap();
        assert!(is_cam_unavailable(&gone));
    }

    #[test]
    fn deleted_beats_online_but_not_offline() {
        assert_eq!(
            resolve_status(LiveStatus::Public, true, false),
            LiveStatus::NotFound
        );
        assert_eq!(
            resolve_status(LiveStatus::Offline, true, false),
            LiveStatus::Offline
        );
    }

    /// groupShow 有 `details.groupShow.type` 才是门票；缺字段保持群秀。
    /// 离线封面色缓存：命中即不再打 cam，超过 TTL 重新取（对齐 refs 日更口径）。
    #[test]
    fn offline_preview_cache_ttl() {
        let a = Stripchat::default();
        assert!(a.preview_due(7));
        a.remember_preview(7, "https://img.example/x.jpg".into());
        assert!(!a.preview_due(7));
        assert_eq!(
            a.cached_preview(7).as_deref(),
            Some("https://img.example/x.jpg")
        );

        // 拨到 TTL 之外：算过期，缓存不再命中。
        a.preview_guard().insert(
            7,
            (
                now_ms() - PREVIEW_TTL_MS - 1,
                "https://img.example/x.jpg".into(),
            ),
        );
        assert!(a.preview_due(7));
        assert_eq!(a.cached_preview(7), None);
    }

    #[test]
    fn group_show_type_refines_to_ticket() {
        let ticket: CamInfo = serde_json::from_str(
            r#"{"isCamAvailable":true,"show":{"mode":"groupShow","details":{"groupShow":{"type":"ticket"}}}}"#,
        )
        .unwrap();
        assert_eq!(
            refine_group_show(LiveStatus::GroupShow, Some(&ticket)),
            LiveStatus::Ticket
        );
        let per_minute: CamInfo = serde_json::from_str(
            r#"{"isCamAvailable":true,"show":{"mode":"groupShow","details":{"groupShow":{"type":"perMinute"}}}}"#,
        )
        .unwrap();
        assert_eq!(
            refine_group_show(LiveStatus::GroupShow, Some(&per_minute)),
            LiveStatus::PerMinute
        );
        let plain: CamInfo = serde_json::from_str(
            r#"{"isCamAvailable":true,"show":{"mode":"groupShow","details":{"groupShow":{}}}}"#,
        )
        .unwrap();
        assert_eq!(
            refine_group_show(LiveStatus::GroupShow, Some(&plain)),
            LiveStatus::GroupShow,
            "没有 type 不能瞎判成门票"
        );
        assert_eq!(
            refine_group_show(LiveStatus::Public, Some(&ticket)),
            LiveStatus::Public,
            "非群秀态不受影响"
        );
        assert_eq!(
            refine_group_show(LiveStatus::GroupShow, None),
            LiveStatus::GroupShow
        );
    }

    /// `cam.show.mode` 的细分必须映射到同一套语义态（对齐 refs 的
    /// private / p2pVoice|p2p / virtualPrivate 分支）。
    #[test]
    fn group_show_mode_refines_to_private_and_p2p() {
        let cam = |json: &str| -> CamInfo { serde_json::from_str(json).unwrap() };
        let private = cam(r#"{"show":{"mode":"private"}}"#);
        assert_eq!(
            refine_group_show(LiveStatus::GroupShow, Some(&private)),
            LiveStatus::Private
        );
        let virtual_private = cam(r#"{"show":{"mode":"virtualPrivate"}}"#);
        assert_eq!(
            refine_group_show(LiveStatus::GroupShow, Some(&virtual_private)),
            LiveStatus::VirtualPrivate
        );
        for mode in ["p2p", "p2pVoice"] {
            let c = cam(&format!(r#"{{"show":{{"mode":"{mode}"}}}}"#));
            assert_eq!(
                refine_group_show(LiveStatus::GroupShow, Some(&c)),
                LiveStatus::P2P,
                "{mode}"
            );
        }
        let other = cam(r#"{"show":{"mode":"whatever"}}"#);
        assert_eq!(
            refine_group_show(LiveStatus::GroupShow, Some(&other)),
            LiveStatus::GroupShow,
            "未知 mode 不瞎判"
        );
    }

    #[test]
    fn user_missing_body_requires_exact_description() {
        let body = |s: &str| s.as_bytes().to_vec();
        assert!(is_user_missing_body(
            &body(r#"{"title":"An error occurred","description":"User alice not found"}"#),
            "alice"
        ));
        // 大小写不敏感（上游会回显用户输入）。
        assert!(is_user_missing_body(
            &body(r#"{"title":"An error occurred","description":"user ALICE not found"}"#),
            "alice"
        ));
        // 别的 not found 不能当「用户不存在」。
        assert!(!is_user_missing_body(
            &body(r#"{"title":"An error occurred","description":"Entity \"model\" not found"}"#),
            "alice"
        ));
        assert!(!is_user_missing_body(
            &body(r#"{"title":"Other","description":"User alice not found"}"#),
            "alice"
        ));
    }

    #[test]
    fn is_gone_body_precise() {
        // title 命中且 description 精确命中 → gone
        assert!(is_gone_body(
            br#"{"title":"An error occurred","description":"entity \"model\" not found"}"#
        ));
        assert!(is_gone_body(
            br#"{"title":"An error occurred","description":"MODEL ALREADY DELETED"}"#
        ));
        // title 不符 / description 不符 → 不判死
        assert!(!is_gone_body(
            br#"{"title":"something else","description":"entity \"model\" not found"}"#
        ));
        assert!(!is_gone_body(
            br#"{"title":"An error occurred","description":"some other error"}"#
        ));
        assert!(!is_gone_body(b"not json"));
    }

    #[test]
    fn ref_host_strips_subdomain() {
        // 默认即根域
        let ctx = AdapterCtx::bare(
            std::sync::Arc::new(RaceHttp {
                master_tld: "",
                empty_tld: "",
                seen: std::sync::Mutex::new(Vec::new()),
            }),
            std::sync::Arc::new(vigilrec_config::Config::default()),
            "stripchat",
        );
        assert_eq!(sc_ref_host(&ctx), "https://stripchat.com");
    }

    #[test]
    fn codec_offers_strict_prefix() {
        // CODECS 值内含逗号，必须逐行取引号内内容再按逗号切
        let pl = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720,CODECS=\"avc1.64001f,mp4a.40.2\"\n720p/index.m3u8\n";
        assert!(master_offers_codec(pl, "h264"));
        assert!(!master_offers_codec(pl, "H265"));
        assert!(!master_offers_codec(pl, "AV1"));
        // 无任何 CODECS 声明 → 视为可用
        let pl2 =
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\n360p/index.m3u8\n";
        assert!(master_offers_codec(pl2, "AV1"));
        // hev1 属于 H265 族
        let pl3 = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"hev1.1.6.L93.B0,mp4a.40.2\"\na.m3u8\n";
        assert!(master_offers_codec(pl3, "H265"));
        assert!(!master_offers_codec(pl3, "h264"));
    }

    #[test]
    fn username_and_reserved() {
        assert_eq!(
            sc_username("https://stripchat.com/profile/alice").unwrap(),
            "alice"
        );
        assert_eq!(sc_username("bob").unwrap(), "bob");
        assert!(sc_username("https://stripchat.com/models").is_err());
    }

    #[test]
    fn status_mapping() {
        assert_eq!(map_status("public"), LiveStatus::Public);
        assert_eq!(map_status("virtualPrivate"), LiveStatus::VirtualPrivate);
        assert_eq!(map_status("idle"), LiveStatus::Idle);
        assert_eq!(map_status("p2pVoice"), LiveStatus::P2P);
        assert_eq!(map_status("groupShow"), LiveStatus::GroupShow);
        assert_eq!(map_status("off"), LiveStatus::Offline);
        assert_eq!(map_status("private"), LiveStatus::Private);
        // 未知串落 Unknown，不再误判离线。
        assert_eq!(map_status("something_new"), LiveStatus::Unknown);
    }

    #[test]
    fn broadcast_parse() {
        let json = r#"{"item":{"isLive":true,"status":"public","username":"alice","snapshotTimestamp":1700000000,"streamName":"abc","previewUrl":"https://x/p.jpg"}}"#;
        let r: BroadcastResp = serde_json::from_str(json).unwrap();
        let it = r.item.unwrap();
        assert!(it.is_live);
        assert_eq!(it.status, "public");
        assert_eq!(it.username, "alice");
        assert_eq!(
            build_cover(&it).unwrap(),
            "https://img.doppiocdn.net/thumbs/1700000000/abc"
        );
    }

    #[test]
    fn master_parse_highest_bandwidth() {
        let m = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=640x360\na.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2000,RESOLUTION=1280x720\nb.m3u8\n";
        let (u, pairs) = parse_master_playlist(m, 0, true).unwrap();
        assert_eq!(u, "b.m3u8");
        assert!(pairs.is_empty());
    }

    #[test]
    fn master_parse_mouflon_pairs() {
        let m = "#EXTM3U\n#EXT-X-MOUFLON:PSCH:v2:ABCDEF\n#EXT-X-MOUFLON:PSCH:v1:ZZZZ\n#EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=640x360\na.m3u8\n";
        let (u, pairs) = parse_master_playlist(m, 0, true).unwrap();
        assert_eq!(u, "a.m3u8");
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0], ("v2".to_string(), "ABCDEF".to_string()));
        assert_eq!(pairs[1], ("v1".to_string(), "ZZZZ".to_string()));
    }

    #[test]
    fn master_parse_preferred_resolution() {
        let m = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=640x360\nlo.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=3000,RESOLUTION=1920x1080\nhi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2000,RESOLUTION=1280x720\nmid.m3u8\n";
        // 目标 720，偏下降：取 <=720 中最高的 720
        let (u, _) = parse_master_playlist(m, 720, false).unwrap();
        assert_eq!(u, "mid.m3u8");
        // 目标 720，偏上升：取 >=720 中最小的 720
        let (u2, _) = parse_master_playlist(m, 720, true).unwrap();
        assert_eq!(u2, "mid.m3u8");
    }

    #[test]
    fn codec_chain_order() {
        // 首选 H265（索引 1）→ 链 = [H265, h264]
        let c = build_codec_chain(Some("H265"));
        assert_eq!(c, vec![Some("H265"), Some("h264")]);
        // 首选 h264（索引 0）→ 链 = [h264]
        let c0 = build_codec_chain(Some("h264"));
        assert_eq!(c0, vec![Some("h264")]);
        // 无首选 → [None]
        let cn = build_codec_chain(None);
        assert_eq!(cn, vec![None]);
    }

    #[test]
    fn codec_offers() {
        let avc = "#EXT-X-STREAM-INF:CODECS=\"avc1.4d401f\"\na.m3u8\n";
        assert!(master_offers_codec(avc, "h264"));
        assert!(!master_offers_codec(avc, "H265"));
        // 无 CODECS 声明 → 视为 true
        assert!(master_offers_codec(
            "#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n",
            "H265"
        ));
    }

    #[test]
    fn absolute_variant_retargets_to_winner() {
        // 绝对地址在别的 TLD 上 → 换到胜出 TLD，路径与 query 不动。
        assert_eq!(
            retarget_host(
                "https://edge-hls.doppiocdn.com/hls/123/playlist.m3u8?aclAuth=t",
                "doppiocdn.net"
            ),
            "https://edge-hls.doppiocdn.net/hls/123/playlist.m3u8?aclAuth=t"
        );
        // 已经在胜出 TLD → 原样。
        let same = "https://edge-hls.doppiocdn.net/x.m3u8";
        assert_eq!(retarget_host(same, "doppiocdn.net"), same);
        // 第三方 CDN（不在 TLD 名单）→ 不动。
        let other = "https://cdn.example.com/x.m3u8";
        assert_eq!(retarget_host(other, "doppiocdn.net"), other);
    }

    const MASTER: &str = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\na.m3u8\n";

    struct RaceHttp {
        master_tld: &'static str,
        empty_tld: &'static str,
        seen: std::sync::Mutex<Vec<SeenRace>>,
    }

    #[async_trait::async_trait]
    impl vigilrec_net::HttpClient for RaceHttp {
        async fn get(
            &self,
            url: &str,
            headers: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            self.seen
                .lock()
                .unwrap()
                .push((url.to_string(), headers.clone()));
            let tld = CDN_TLDS
                .iter()
                .find(|t| url.contains(**t))
                .copied()
                .unwrap_or("");
            if tld == self.master_tld {
                Ok(vigilrec_net::HttpResponse {
                    status: 200,
                    body: MASTER.as_bytes().to_vec(),
                    headers: vec![],
                })
            } else if tld == self.empty_tld {
                Ok(vigilrec_net::HttpResponse {
                    status: 200,
                    body: vec![],
                    headers: vec![("content-length".into(), "0".into())],
                })
            } else {
                Ok(vigilrec_net::HttpResponse {
                    status: 404,
                    body: vec![],
                    headers: vec![],
                })
            }
        }

        async fn post(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _body: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }

        async fn head(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<u16, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }

        async fn get_stream(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _sink: &mut (dyn vigilrec_net::ChunkSink + Send),
        ) -> Result<vigilrec_net::StreamHead, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }
    }

    /// 首选 TLD 直接给 master：第一阶段命中，且请求头走 cdn 腿注入的 referer。
    #[tokio::test]
    async fn cdn_racer_hits_first_stage_master() {
        let http = std::sync::Arc::new(RaceHttp {
            master_tld: "doppiocdn.com",
            empty_tld: "",
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = AdapterCtx::bare(
            http.clone(),
            std::sync::Arc::new(vigilrec_config::Config::default()),
            "stripchat",
        );
        let (tld, body) = fetch_auto_playlist(&ctx, 1234, "", Some("h264"))
            .await
            .unwrap();
        assert_eq!(tld, "doppiocdn.com");
        assert!(body.contains("#EXT-X-STREAM-INF"));
        let seen = http.seen.lock().unwrap();
        assert!(seen
            .iter()
            .any(|(u, _)| u.contains("doppiocdn.com") && u.contains("?preferredVideoCodec=h264")));
        assert!(seen.iter().all(|(_, h)| h
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("referer") && v == "https://stripchat.com/")));
    }

    /// 首选 TLD 返回 200 空体（被 CdnRacer 拒绝），兜底阶段从 .org 拿到 master。
    #[tokio::test]
    async fn cdn_racer_falls_back_after_empty_body() {
        let http = std::sync::Arc::new(RaceHttp {
            master_tld: "doppiocdn.org",
            empty_tld: "doppiocdn.com",
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = AdapterCtx::bare(
            http.clone(),
            std::sync::Arc::new(vigilrec_config::Config::default()),
            "stripchat",
        );
        let (tld, body) = fetch_auto_playlist(&ctx, 5678, "", None).await.unwrap();
        // 扭亏为盈：相对 variant 必须拼「胜出的 .org」，不能退回首选 .com。
        assert_eq!(tld, "doppiocdn.org");
        assert!(body.contains("#EXT-X-STREAM-INF"));
        let seen = http.seen.lock().unwrap();
        assert!(seen
            .iter()
            .any(|(u, _)| u.contains("edge-hls.doppiocdn.org/hls/5678/")));
        assert!(seen
            .iter()
            .any(|(u, _)| u.contains("edge-hls.doppiocdn.com/hls/5678/")));
    }

    #[test]
    fn known_pkeys_cover_builtin_four() {
        // 白名单必须覆盖内置 4 把钥匙，否则诱饵 pkey 也会被选中导致解密失败。
        for k in [
            "Zeechoej4aleeshi",
            "Zokee2OhPh9kugh4",
            "Ook7quaiNgiyuhai",
            "Fq6m2TO2ZeBkRPm9",
        ] {
            assert!(KNOWN_PKEYS.contains(&k), "内置 pkey {k} 不在白名单");
        }
    }

    /// 列表接口：只保留 isOnline 且有 username 的条目，字段按 girlcams 映射。
    struct FakeListing;

    #[async_trait::async_trait]
    impl vigilrec_net::HttpClient for FakeListing {
        async fn get(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            Ok(vigilrec_net::HttpResponse {
                status: 200,
                body: LISTING.as_bytes().to_vec(),
                headers: vec![],
            })
        }

        async fn post(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _body: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }

        async fn head(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<u16, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }

        async fn get_stream(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _sink: &mut (dyn vigilrec_net::ChunkSink + Send),
        ) -> Result<vigilrec_net::StreamHead, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }
    }

    const LISTING: &str = r#"{"filteredCount":321,"models":[
      {"id":1,"username":"alice","status":"public","isOnline":true,"isLive":true,"viewersCount":10,"previewUrlThumbSmall":"https://img/1","country":"US","broadcastGender":"female","isNew":false,"isHd":true},
      {"id":2,"username":"bob","status":"offline","isOnline":false,"isLive":false,"viewersCount":0},
      {"id":3,"username":"","isOnline":true,"isLive":true}
    ]}"#;

    #[tokio::test]
    async fn list_rooms_filters_offline_and_maps_fields() {
        let ctx = AdapterCtx::bare(
            std::sync::Arc::new(FakeListing),
            std::sync::Arc::new(vigilrec_config::Config::default()),
            "stripchat",
        );
        let (rooms, total) = Stripchat::list_rooms(&ctx, "girls", "", "", 0, 0)
            .await
            .unwrap();
        assert_eq!(total, 321);
        assert_eq!(rooms.len(), 1);
        let r = &rooms[0];
        assert_eq!(r.username, "alice");
        assert_eq!(r.url, "https://stripchat.com/alice");
        assert_eq!(r.viewers, 10);
        assert_eq!(r.country, "US");
        assert_eq!(r.gender, "female");
        assert!(r.online && r.is_hd && !r.is_new);
        // 未知分区在发请求前就被拒绝。
        assert!(Stripchat::list_rooms(&ctx, "bogus", "", "", 0, 0)
            .await
            .is_err());
    }

    #[test]
    fn parse_cookie_lines_skips_blank_and_comments() {
        let raw = "\n# comment\n; note\nsession=aaa; foo=1\n\n  session=bbb; bar=2  \n";
        assert_eq!(
            parse_cookie_lines(raw),
            vec!["session=aaa; foo=1", "session=bbb; bar=2"]
        );
        assert!(parse_cookie_lines("  \n# only\n;c\n").is_empty());
    }

    #[test]
    fn parse_initial_user_reads_profile_and_balance() {
        let ok = br#"{"initial":{"client":{"user":{"id":12345,"username":"alice","tokens":321}}}}"#;
        assert_eq!(
            parse_initial_user(ok).unwrap(),
            ("12345".to_string(), "alice".to_string(), 321)
        );
        let guest = br#"{"initial":{"client":{"user":{"id":0,"username":"","tokens":0}}}}"#;
        assert!(parse_initial_user(guest).is_err());
        let no_user = br#"{"initial":{"client":{"user":null}}}"#;
        assert!(parse_initial_user(no_user).is_err());
        assert!(parse_initial_user(b"not-json").is_err());
    }

    #[test]
    fn master_parse_collects_decoy_then_known_pairs() {
        // 模拟主清单：第一对是未知诱饵 pkey，第二对是已知可解密 pkey。
        let m3u = "#EXTM3U\n\
#EXT-X-MOUFLON:PSCH:decoysch:DecoyUnknownKey\n\
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720\n\
index-v1-a1.m3u8\n\
#EXT-X-MOUFLON:PSCH:realsch:Zeechoej4aleeshi\n";
        let (_url, pairs) = parse_master_playlist(m3u, 0, true).unwrap();
        assert_eq!(pairs.len(), 2);
        // 选择逻辑与 resolve 一致：跳过 DecoyUnknownKey，命中已知 Zeechoej4aleeshi。
        let chosen = pairs
            .iter()
            .find(|(_, pkey)| KNOWN_PKEYS.contains(&pkey.as_str()))
            .map(|(p, k)| (p.as_str(), k.as_str()));
        assert_eq!(chosen, Some(("realsch", "Zeechoej4aleeshi")));
    }
}
