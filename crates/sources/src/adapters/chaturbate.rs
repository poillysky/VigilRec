//! Chaturbate 适配器。
//!
//! 主参考：`refs/StreaMonitor/streamonitor/sites/chaturbate.py`（第三方标准实现）。
//!
//! 取流链路（无浏览器，纯 HTTP）：
//! 1. `POST {host}/get_edge_hls_url_ajax/`（form `room_slug={slug}&bandwidth=high`，
//!    头 `X-Requested-With: XMLHttpRequest`）→ `room_status` + `url`。
//! 2. `room_status=public` 且有 `url` 才是在播；`private`/`hidden` 是私密；
//!    `public` 但 `url` 为空说明平台在线但本机拿不到流（地区/风控），标 `restricted`。
//! 3. `cmaf_edge` 为真时把 `playlist.m3u8` 换成 `playlist_sfm4s.m3u8`，并把
//!    `live-<x>amlst` 改写成 `live-c-fhls/amlst`（对齐参考 `getVideoUrl`）。

use async_trait::async_trait;
use serde::Deserialize;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::adapters::room_list::{region_matches, region_of_country_code, RoomSummary};
use crate::error::SourceError;
use crate::types::{
    HlsKeys, HlsPlan, LiveStatus, Probe, ProbeData, ProbeFlags, ProxyLeg, RoomRef, StreamPlan,
    VariantPolicy,
};

/// Chaturbate 适配器。
pub struct Chaturbate;

/// 出厂入口域名（`platforms_cfg.chaturbate.extra.host` 可覆盖）。
pub const HOST_DEFAULT: &str = "https://chaturbate.com";

fn host(ctx: &AdapterCtx) -> String {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("host"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| HOST_DEFAULT.to_string())
}

/// 从 URL 或裸用户名取 room slug。
///
/// 支持 `https://chaturbate.com/{name}/`、`https://www.chaturbate.com/{name}/`
/// 与纯用户名。保留路径段（`api`/`auth`/`tags`…）不当房间名。
fn room_slug(url: &str) -> Result<String, SourceError> {
    let u = url.trim();
    if u.is_empty() {
        return Err(SourceError::Unsupported("chaturbate 房间为空".into()));
    }
    if !u.contains('/') {
        return Ok(u.to_string());
    }
    let path = u
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(u)
        .split_once('/')
        .map(|(_, p)| p)
        .unwrap_or("");
    let slug = path
        .split(['/', '?', '#'])
        .find(|s| !s.is_empty())
        .unwrap_or("");
    const RESERVED: &[&str] = &[
        "api",
        "auth",
        "tags",
        "affiliates",
        "girls",
        "couples",
        "trans",
        "male",
        "female",
        "featured",
        "search",
        "terms",
        "privacy",
        "about",
    ];
    if slug.is_empty() || RESERVED.contains(&slug.to_ascii_lowercase().as_str()) {
        return Err(SourceError::Unsupported(format!(
            "无法解析 chaturbate 用户名: {url}"
        )));
    }
    Ok(slug.to_string())
}

fn cb_headers(ctx: &AdapterCtx) -> Vec<(String, String)> {
    let host = host(ctx);
    let mut h = vec![
        ("referer".into(), format!("{host}/")),
        ("origin".into(), host),
        ("accept".into(), "application/json, text/plain, */*".into()),
        ("x-requested-with".into(), "XMLHttpRequest".into()),
    ];
    if let Some(pc) = ctx.platform_cfg() {
        if !pc.cookie.is_empty() {
            h.push(("cookie".into(), pc.cookie.clone()));
        }
        if !pc.language.is_empty() {
            h.push(("accept-language".into(), pc.language.clone()));
        }
    }
    h
}

#[derive(Debug, Default, Deserialize)]
struct EdgeResp {
    #[serde(default)]
    room_status: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    cmaf_edge: serde_json::Value,
    /// 部分账号/接口会附带展示名；缺失时后面会回落列表缓存/已知展示名。
    #[serde(default, alias = "displayName")]
    display_name: String,
}

/// 展示名优先级：探测响应 > 列表缓存（v1/v2 的 `display_name`）> 已记住的真实名 > URL slug。
///
/// chaturbate 用户名（URL slug）官方不可修改，但展示名可变；只用 slug 会导致
/// 昵称改名永远检测不到。
fn pick_streamer(slug: &str, resp_name: &str, cached: Option<&str>, known: Option<&str>) -> String {
    for cand in [Some(resp_name), cached, known].into_iter().flatten() {
        let t = cand.trim();
        if !t.is_empty() && !t.eq_ignore_ascii_case(slug) {
            return t.to_string();
        }
    }
    for cand in [Some(resp_name), cached, known].into_iter().flatten() {
        let t = cand.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    slug.to_string()
}

/// 从 v1/v2 列表缓存里按 slug 找当前展示名（只读已缓存页面，不额外打上游）。
async fn cached_display_name(slug: &str) -> Option<String> {
    for page in list_cache().snapshot().await.into_values() {
        for r in page {
            if r.room.id.eq_ignore_ascii_case(slug) {
                let name = r.room.name.trim();
                if !name.is_empty() && !name.eq_ignore_ascii_case(slug) {
                    return Some(name.to_string());
                }
            }
        }
    }
    for page in v2_cache().snapshot().await.into_values() {
        for r in page.rooms {
            if r.id.eq_ignore_ascii_case(slug) {
                let name = r.name.trim();
                if !name.is_empty() && !name.eq_ignore_ascii_case(slug) {
                    return Some(name.to_string());
                }
            }
        }
    }
    None
}

/// `room_status` → 语义态。认不出的串落 `Unknown`，不兜底成离线（docs/04 §5 规则 4）。
///
/// `password protected` 对齐 yt-dlp `_ERROR_MAP`：密码房是「要授权才能看」，
/// 归 `Private`，不能落 `Unknown`（否则面板显示未知、用户无从下手）。
fn map_status(raw: &str) -> LiveStatus {
    match raw.trim().to_ascii_lowercase().as_str() {
        "public" => LiveStatus::Public,
        "private" | "hidden" | "password protected" => LiveStatus::Private,
        "offline" | "away" => LiveStatus::Offline,
        "" => LiveStatus::Offline,
        _ => LiveStatus::Unknown,
    }
}

fn truthy(v: &serde_json::Value) -> bool {
    crate::jsonx::as_i64(Some(v)).is_some_and(|n| n > 0)
        || v.as_bool().is_some_and(|b| b)
        || v.as_str().is_some_and(|s| s == "true" || s == "1")
}

/// 档位策略：`extra.quality` 非 0 时取最接近该短边的变体，
/// 否则最高带宽（对齐 StreaMonitor `WANTED_RESOLUTION` / streamget `OD`）。
fn variant_policy(ctx: &AdapterCtx) -> VariantPolicy {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("quality"))
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|h| *h > 0)
        .map(VariantPolicy::MaxHeight)
        .unwrap_or(VariantPolicy::HighestBitrate)
}

/// cmaf_edge 流的地址改写（对齐参考 `getVideoUrl`）。
fn rewrite_cmaf(url: &str) -> String {
    let mut out = url.replace("playlist.m3u8", "playlist_sfm4s.m3u8");
    if let Some(start) = out.find("live-") {
        if let Some(rel) = out[start..].find("amlst") {
            let end = start + rel;
            out.replace_range(start..end, "live-c-fhls/");
        }
    }
    out
}

async fn fetch_edge(ctx: &AdapterCtx, slug: &str) -> Result<EdgeResp, SourceError> {
    let url = format!("{}/get_edge_hls_url_ajax/", host(ctx));
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let mut headers = cb_headers(ctx);
    headers.push((
        "content-type".into(),
        "application/x-www-form-urlencoded".into(),
    ));
    let body = vigilrec_net::form_encode(&[("room_slug", slug), ("bandwidth", "high")]);
    let resp = http.post(&url, &headers, body).await?;
    match resp.status {
        429 => {
            return Err(SourceError::RateLimited {
                message: "chaturbate 429".into(),
                retry_after: None,
            })
        }
        403 => return Err(SourceError::Unknown("chaturbate 403".into())),
        404 | 410 => return Err(SourceError::Unknown("chaturbate 404".into())),
        s if !(200..300).contains(&s) => {
            return Err(SourceError::Upstream(format!("chaturbate HTTP {s}")))
        }
        _ => {}
    }
    serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("chaturbate 解析失败: {e}")))
}

/// 在线房间列表缓存：上游一次返回全量（数 MB），60s 内复用。
/// 同时保留上游 `gender`（f/m/c/s）与 `is_new`/`is_hd`，供分类筛选。
#[derive(Clone)]
struct CbRoom {
    room: RoomSummary,
    gender: String,
    is_new: bool,
    is_hd: bool,
    /// 2 字母国家码（大写）；上游列表没给时为空。
    country: String,
}

/// v1 全量列表缓存（统一 [`crate::adapters::list_cache::ListCache`]）：
/// 60s 内直读；过期必回源；回源失败才退回 30 分钟内的旧快照。
static LIST_CACHE: std::sync::OnceLock<crate::adapters::list_cache::ListCache<Vec<CbRoom>>> =
    std::sync::OnceLock::new();
const LIST_TTL: std::time::Duration = std::time::Duration::from_secs(60);

fn list_cache() -> &'static crate::adapters::list_cache::ListCache<Vec<CbRoom>> {
    LIST_CACHE.get_or_init(|| {
        crate::adapters::list_cache::ListCache::new(
            LIST_TTL,
            crate::adapters::list_cache::MAX_STALE,
        )
    })
}

fn affiliate(ctx: &AdapterCtx) -> String {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("affiliate"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("DkfRj")
        .to_string()
}

async fn fetch_all_rooms(ctx: &AdapterCtx) -> Result<Vec<CbRoom>, SourceError> {
    list_cache()
        .get_or_load("v1:all", || fetch_all_rooms_uncached(ctx))
        .await
}

/// 不带缓存的全量拉取（统一缓存的回源实现）。
async fn fetch_all_rooms_uncached(ctx: &AdapterCtx) -> Result<Vec<CbRoom>, SourceError> {
    let url = format!(
        "{}/affiliates/api/onlinerooms/?format=json&wm={}",
        host(ctx),
        affiliate(ctx)
    );
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = http.get(&url, &cb_headers(ctx)).await?;
    if resp.status == 429 {
        return Err(SourceError::RateLimited {
            message: "chaturbate 列表 429".into(),
            retry_after: None,
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Upstream(format!(
            "chaturbate 列表 HTTP {}",
            resp.status
        )));
    }
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("chaturbate 列表解析失败: {e}")))?;

    let base = host(ctx);
    let mut rooms = Vec::with_capacity(rows.len());
    for v in rows {
        let username = v
            .get("username")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .trim();
        if username.is_empty() {
            continue;
        }
        let cover = v
            .get("image_url_360x270")
            .or_else(|| v.get("image_url"))
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        rooms.push(CbRoom {
            gender: v
                .get("gender")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase(),
            is_new: v.get("is_new").and_then(|x| x.as_bool()).unwrap_or(false),
            is_hd: v.get("is_hd").and_then(|x| x.as_bool()).unwrap_or(false),
            country: v
                .get("country")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .trim()
                .to_ascii_uppercase(),
            room: RoomSummary {
                id: username.to_string(),
                name: v
                    .get("display_name")
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(username)
                    .to_string(),
                title: v
                    .get("room_subject")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string(),
                cover,
                url: format!("{base}/{username}/"),
                viewers: crate::jsonx::as_i64(v.get("num_users")).unwrap_or(0).max(0) as u64,
                status: v
                    .get("current_show")
                    .and_then(|x| x.as_str())
                    .unwrap_or("public")
                    .to_string(),
                online: true,
                // 联盟列表没有分级字段，不按站点性质猜。
                adult: false,
                promoted: false,
            },
        });
    }
    Ok(rooms)
}

/// v2 公共联盟接口的一页结果。
#[derive(Clone)]
struct CbV2Page {
    rooms: Vec<RoomSummary>,
    /// 上游匹配总数（响应 `count`）。
    total: u64,
}

/// 分类 → v2 `gender` 参数（v2 的跨性别是 `t`，v1 是 `s`）。
fn v2_gender(tab: &str) -> Option<&'static str> {
    match tab {
        "f" => Some("f"),
        "m" => Some("m"),
        "c" => Some("c"),
        "s" => Some("t"),
        _ => None,
    }
}

/// v2 页缓存（统一 [`crate::adapters::list_cache::ListCache`]）：按
/// `tab:region:limit:offset` 分键，60s 内直读；过期必回源。
static V2_CACHE: std::sync::OnceLock<crate::adapters::list_cache::ListCache<CbV2Page>> =
    std::sync::OnceLock::new();

fn v2_cache() -> &'static crate::adapters::list_cache::ListCache<CbV2Page> {
    V2_CACHE.get_or_init(|| {
        crate::adapters::list_cache::ListCache::new(
            LIST_TTL,
            crate::adapters::list_cache::MAX_STALE,
        )
    })
}

/// 拉一页 v2 列表（带统一缓存）。
async fn fetch_v2_page_cached(
    ctx: &AdapterCtx,
    tab: &str,
    region: &str,
    limit: u32,
    offset: u32,
) -> Result<CbV2Page, SourceError> {
    let key = format!("{tab}:{region}:{limit}:{offset}");
    v2_cache()
        .get_or_load(&key, || fetch_v2_page(ctx, tab, region, limit, offset))
        .await
}

/// 拉一页 v2 列表（`/api/public/affiliates/onlinerooms/`）。
///
/// 与 v1 全量接口相比：`limit/offset` 服务端分页、`gender/region/hd/tag` 服务端
/// 过滤，响应只有一页（几十 KB），不再一次传几 MB；地区也由服务端筛选。
/// 参数与响应形状对齐 `chaturbate-mcp` 的 `buildQuery`（`count` + `results[]`）。
async fn fetch_v2_page(
    ctx: &AdapterCtx,
    tab: &str,
    region: &str,
    limit: u32,
    offset: u32,
) -> Result<CbV2Page, SourceError> {
    let mut url = format!(
        "{}/api/public/affiliates/onlinerooms/?wm={}&client_ip=request_ip&format=json&limit={limit}&offset={offset}",
        host(ctx),
        affiliate(ctx)
    );
    if let Some(g) = v2_gender(tab) {
        url.push_str("&gender=");
        url.push_str(g);
    }
    if !region.is_empty() && region != "all" {
        url.push_str("&region=");
        url.push_str(region);
    }
    if tab == "hd" {
        url.push_str("&hd=true");
    }
    // `new` 新人：v2 用标签过滤（与站点 /tags/new/ 同口径）。
    if tab == "new" {
        url.push_str("&tag=new");
    }
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = http.get(&url, &cb_headers(ctx)).await?;
    if matches!(resp.status, 429 | 403) {
        return Err(SourceError::RateLimited {
            message: format!("chaturbate 列表 {}", resp.status),
            retry_after: None,
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Upstream(format!(
            "chaturbate v2 列表 HTTP {}",
            resp.status
        )));
    }
    let json: serde_json::Value = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("chaturbate v2 列表解析失败: {e}")))?;
    let results = json
        .get("results")
        .and_then(|v| v.as_array())
        .ok_or_else(|| SourceError::Upstream("chaturbate v2 列表缺少 results".into()))?;
    let total = json
        .get("count")
        .and_then(|v| v.as_u64())
        .unwrap_or(results.len() as u64);
    let base = host(ctx);
    let mut rooms = Vec::with_capacity(results.len());
    for v in results {
        let username = v
            .get("username")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .trim();
        if username.is_empty() {
            continue;
        }
        let cover = v
            .get("image_url_360x270")
            .or_else(|| v.get("image_url"))
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        // 房间 URL **必须用 canonical 地址**：v2 的 `chat_room_url` 是
        // `chaturbate.com/in/?tour=...&room=<name>` 联盟跳转，`room_slug` 会把
        // 路径首段 `in` 当主播名，探测必错。统一按用户名拼。
        rooms.push(RoomSummary {
            id: username.to_string(),
            name: v
                .get("display_name")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(username)
                .to_string(),
            title: v
                .get("room_subject")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string(),
            cover,
            url: format!("{base}/{username}/"),
            viewers: crate::jsonx::as_i64(v.get("num_users")).unwrap_or(0).max(0) as u64,
            // 列表只返回在线房间；`current_show` 缺失时按公开处理。
            status: v
                .get("current_show")
                .and_then(|x| x.as_str())
                .unwrap_or("public")
                .to_string(),
            online: true,
            adult: false,
            promoted: false,
        });
    }
    Ok(CbV2Page { rooms, total })
}

impl Chaturbate {
    /// 在线房间列表（v2 服务端分页/过滤优先，v1 全量接口仅作兜底）。
    ///
    /// `tab`：`all` / `f` 女 / `m` 男 / `c` 情侣 / `s` 跨性别 / `new` 新人 / `hd` 高清；
    /// `region` 是正交的地区筛选（空 / `all` = 全部）。
    pub async fn list_rooms(
        ctx: &AdapterCtx,
        tab: &str,
        region: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<RoomSummary>, u64), SourceError> {
        let tab = tab.trim().to_ascii_lowercase();
        if !matches!(tab.as_str(), "all" | "f" | "m" | "c" | "s" | "new" | "hd") {
            return Err(SourceError::Unsupported(format!(
                "未知 chaturbate 分类: {tab}（可用: all/f/m/c/s/new/hd）"
            )));
        }
        let region = region.trim().to_ascii_lowercase();
        if !matches!(
            region.as_str(),
            "" | "all" | "asia" | "europe_russia" | "northamerica" | "southamerica" | "other"
        ) {
            return Err(SourceError::Unsupported(format!(
                "未知 chaturbate 地区: {region}（可用: asia/europe_russia/northamerica/southamerica/other）"
            )));
        }
        // v2 优先：服务端分页 + 分类/地区过滤，响应只有一页，避免 v1 全量
        // 列表（数 MB）在代理下超时。限流/风控直接上抛；网络失败也不回退
        // （同域 v1 会走同一条网络，回退只会把超时翻倍）；只有 v2 端点本身
        // 4xx/5xx 或结构异常时才回退 v1。
        match fetch_v2_page_cached(ctx, &tab, &region, limit, offset).await {
            Ok(page) => return Ok((page.rooms, page.total)),
            Err(e @ (SourceError::RateLimited { .. } | SourceError::Network(_))) => return Err(e),
            Err(e) => {
                tracing::debug!(error = %e, "chaturbate v2 列表失败，回退联盟全量接口");
            }
        }
        let all = fetch_all_rooms(ctx).await?;
        let all: Vec<RoomSummary> = all
            .into_iter()
            .filter(|r| match tab.as_str() {
                "all" => true,
                "f" | "m" | "c" | "s" => r.gender == tab,
                "new" => r.is_new,
                "hd" => r.is_hd,
                _ => false,
            })
            .filter(|r| region_matches(&region, region_of_country_code(&r.country)))
            .map(|r| r.room)
            .collect();
        let total = all.len() as u64;
        let start = (offset as usize).min(all.len());
        let end = start.saturating_add(limit as usize).min(all.len());
        Ok((all[start..end].to_vec(), total))
    }
}

#[async_trait]
impl SourceAdapter for Chaturbate {
    fn name(&self) -> &'static str {
        "chaturbate"
    }

    fn matches(&self, url: &str) -> bool {
        url.to_ascii_lowercase().contains("chaturbate.com")
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let slug = room_slug(room.url)?;
        let resp = match fetch_edge(ctx, &slug).await {
            Ok(v) => v,
            Err(SourceError::Unknown(msg)) => {
                tracing::debug!(error = %msg, "chaturbate 探测无法判定，落 unknown");
                return Ok(Probe::offline(slug, LiveStatus::Unknown));
            }
            // 429 落成限流状态（面板可见 + 走限流退避），不再只是探测错误。
            Err(SourceError::RateLimited { .. }) => {
                return Ok(Probe::offline(slug, LiveStatus::RateLimited));
            }
            // 上游 5xx / 解析失败属于「无法判定」：落 unknown 保留上次状态，
            // 不挂面板红字、不计平台熔断；传输层错误仍按错误退避。
            Err(SourceError::Upstream(msg)) => {
                tracing::debug!(error = %msg, "chaturbate 探测无法判定，落 unknown");
                return Ok(Probe::offline(slug, LiveStatus::Unknown));
            }
            Err(e) => return Err(e),
        };

        let streamer = pick_streamer(
            &slug,
            &resp.display_name,
            cached_display_name(&slug).await.as_deref(),
            ctx.known_host_name.as_deref(),
        );
        let mut status = map_status(&resp.room_status);
        let mut flags = ProbeFlags::NONE;
        // 平台报 public 却没有播放地址：在线但本机拿不到流（地区/风控）。
        if status == LiveStatus::Public && resp.url.trim().is_empty() {
            status = LiveStatus::Restricted;
            flags.insert(ProbeFlags::RESTRICTED);
        }

        let opaque = ProbeData(serde_json::json!({
            "slug": slug,
            "url": resp.url,
            "cmaf_edge": truthy(&resp.cmaf_edge),
        }));
        Ok(Probe {
            status,
            raw_status: Some(resp.room_status),
            flags,
            title: String::new(),
            streamer,
            cover: None,
            opaque: Some(opaque),
        })
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        if !probe.live() {
            return Err(SourceError::Offline);
        }
        let data = probe
            .opaque
            .as_ref()
            .ok_or_else(|| SourceError::Upstream("chaturbate probe 缺少 opaque".into()))?;
        let raw = data
            .0
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if raw.is_empty() {
            return Err(SourceError::Unknown("chaturbate 无播放地址".into()));
        }
        let cmaf = data
            .0
            .get("cmaf_edge")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let url = if cmaf {
            rewrite_cmaf(raw)
        } else {
            raw.to_string()
        };
        let host = host(ctx);
        Ok(StreamPlan::Hls(HlsPlan {
            url,
            alternates: Vec::new(),
            headers: vec![
                ("referer".into(), format!("{host}/")),
                ("origin".into(), host),
            ],
            proxy: ProxyLeg::Cdn,
            keys: HlsKeys::PLAIN,
            variant: variant_policy(ctx),
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_slug_forms() {
        assert_eq!(room_slug("alice").unwrap(), "alice");
        assert_eq!(room_slug("https://chaturbate.com/alice/").unwrap(), "alice");
        assert_eq!(
            room_slug("https://www.chaturbate.com/alice/?from=x").unwrap(),
            "alice"
        );
        assert!(room_slug("https://chaturbate.com/tags/").is_err());
    }

    #[test]
    fn maps_statuses() {
        assert_eq!(map_status("public"), LiveStatus::Public);
        assert_eq!(map_status("private"), LiveStatus::Private);
        assert_eq!(map_status("hidden"), LiveStatus::Private);
        // yt-dlp `_ERROR_MAP` 里的密码房（`password protected`）同样是私密。
        assert_eq!(map_status("password protected"), LiveStatus::Private);
        assert_eq!(map_status("offline"), LiveStatus::Offline);
        assert_eq!(map_status("brand-new"), LiveStatus::Unknown);
    }

    #[test]
    fn rewrites_cmaf_url() {
        let url = "https://x/live-abc1234amlst/playlist.m3u8";
        assert_eq!(
            rewrite_cmaf(url),
            "https://x/live-c-fhls/amlst/playlist_sfm4s.m3u8"
        );
    }

    /// v2 的 gender 词表与 v1 不同：跨性别 v1=`s`、v2=`t`。
    #[test]
    fn v2_gender_maps_tabs() {
        assert_eq!(v2_gender("f"), Some("f"));
        assert_eq!(v2_gender("m"), Some("m"));
        assert_eq!(v2_gender("c"), Some("c"));
        assert_eq!(v2_gender("s"), Some("t"));
        assert_eq!(v2_gender("all"), None);
        assert_eq!(v2_gender("new"), None);
        assert_eq!(v2_gender("hd"), None);
    }

    /// 展示名优先级：响应/列表缓存/已记住 > slug，且不把 slug 当改名结果。
    #[test]
    fn picks_real_streamer_name_before_slug() {
        assert_eq!(pick_streamer("alice", "Alice ❤", None, None), "Alice ❤");
        assert_eq!(pick_streamer("alice", "", Some("Alice"), None), "Alice");
        assert_eq!(pick_streamer("alice", "", None, Some("已知名")), "已知名");
        assert_eq!(pick_streamer("alice", "", Some("alice"), None), "alice");
        assert_eq!(pick_streamer("alice", "", None, None), "alice");
    }

    /// 地区筛选：国家码 → 大区，空码不归任何具体地区，未知归 other。
    #[test]
    fn maps_country_to_region() {
        assert_eq!(region_of_country_code("US"), "northamerica");
        assert_eq!(region_of_country_code("ca"), "northamerica");
        assert_eq!(region_of_country_code("BR"), "southamerica");
        assert_eq!(region_of_country_code("DE"), "europe_russia");
        assert_eq!(region_of_country_code("RU"), "europe_russia");
        assert_eq!(region_of_country_code("TH"), "asia");
        assert_eq!(region_of_country_code("NG"), "africa");
        assert_eq!(region_of_country_code("AU"), "oceania");
        assert_eq!(region_of_country_code(""), "");
        assert!(region_matches("", "northamerica"));
        assert!(region_matches("all", "northamerica"));
        assert!(region_matches("northamerica", "northamerica"));
        assert!(!region_matches("northamerica", "asia"));
        // Chaturbate 上游只有 5 个 region 值：非洲/大洋洲归 other。
        assert!(region_matches("other", "africa"));
        assert!(region_matches("other", "oceania"));
        // 没有国家码的房间只在「全部地区」出现。
        assert!(!region_matches("other", ""));
    }
}
