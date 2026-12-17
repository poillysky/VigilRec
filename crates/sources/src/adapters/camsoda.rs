//! CamSoda 适配器。
//!
//! 主参考：`refs/StreaMonitor/streamonitor/sites/camsoda.py`（第三方标准实现）。
//!
//! 取流链路（无浏览器，纯 HTTP）：
//! 1. `GET {host}/api/v1/chat/react/{slug}` → `stream`。
//! 2. `edge_servers` 非空 = 公开在播；`private_servers` 非空 = 私密；
//!    只有 `token` 没有 server = 离线；`error=="No username found."` = 不存在。
//! 3. 拉流地址：`https://{edge_servers[0]}/{stream_name}_v1/index.ll.m3u8`
//!    `?filter=tracks:v4v3v2v1a1a2&multitrack=true&token={token}`。

use async_trait::async_trait;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::adapters::room_list::{region_matches, region_of_country_code, RoomSummary};
use crate::error::SourceError;
use crate::types::{
    HlsKeys, HlsPlan, LiveStatus, Probe, ProbeData, ProbeFlags, ProxyLeg, RoomRef, StreamPlan,
    VariantPolicy,
};

/// CamSoda 适配器。
pub struct CamSoda;

/// 出厂入口域名（`platforms_cfg.camsoda.extra.host` 可覆盖）。
pub const HOST_DEFAULT: &str = "https://www.camsoda.com";

fn host(ctx: &AdapterCtx) -> String {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("host"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| HOST_DEFAULT.to_string())
}

fn room_slug(url: &str) -> Result<String, SourceError> {
    let u = url.trim();
    if u.is_empty() {
        return Err(SourceError::Unsupported("camsoda 房间为空".into()));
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
    let path = path.split(['?', '#']).next().unwrap_or("");
    let slug = path.split('/').rfind(|s| !s.is_empty()).unwrap_or("");
    if slug.is_empty() {
        return Err(SourceError::Unsupported(format!(
            "无法解析 camsoda 用户名: {url}"
        )));
    }
    Ok(slug.to_string())
}

fn cs_headers(ctx: &AdapterCtx) -> Vec<(String, String)> {
    let host = host(ctx);
    let mut h = vec![
        ("referer".into(), format!("{host}/")),
        ("origin".into(), host),
        ("accept".into(), "application/json, text/plain, */*".into()),
    ];
    if let Some(pc) = ctx.platform_cfg() {
        if !pc.cookie.is_empty() {
            h.push(("cookie".into(), pc.cookie.clone()));
        }
    }
    h
}

fn non_empty_array(v: &serde_json::Value) -> bool {
    v.as_array().is_some_and(|a| !a.is_empty())
}

fn text_field(j: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        j.get(*k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    })
}

/// 从探测响应里取真实展示名（根字段或常见用户对象；缺失时返回 `None`）。
fn pick_display_name(j: &serde_json::Value, slug: &str) -> Option<String> {
    let nested = [
        j.get("user"),
        j.get("model"),
        j.get("performer"),
        j.get("broadcaster"),
    ];
    for obj in std::iter::once(j).chain(nested.into_iter().flatten()) {
        if let Some(s) = text_field(
            obj,
            &["displayName", "display_name", "nickName", "nickname"],
        ) {
            return Some(s);
        }
    }
    let username = text_field(j, &["username"])?;
    (!username.eq_ignore_ascii_case(slug)).then_some(username)
}

fn id_value(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// 平台内部稳定 ID（`userId` 优先，嵌套用户对象可回落 `id`/`modelId`）。
fn source_id_of(j: &serde_json::Value) -> Option<String> {
    for key in ["userId", "user_id"] {
        if let Some(id) = j.get(key).and_then(id_value) {
            return Some(id);
        }
    }
    let nested = [
        j.get("user"),
        j.get("model"),
        j.get("performer"),
        j.get("broadcaster"),
    ];
    for obj in nested.into_iter().flatten() {
        for key in ["userId", "user_id", "modelId", "id"] {
            if let Some(id) = obj.get(key).and_then(id_value) {
                return Some(id);
            }
        }
    }
    None
}

/// 从已缓存的 `browse/react` 原始页里按 username 找 `(displayName, userId)`。
async fn cached_profile(slug: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut id = None;
    for page in raw_cache().snapshot().await.into_values() {
        let Some(list) = page.get("userList").and_then(|v| v.as_array()) else {
            continue;
        };
        for cam in list {
            let Some(username) = cam.get("username").and_then(|v| v.as_str()) else {
                continue;
            };
            if !username.eq_ignore_ascii_case(slug) {
                continue;
            }
            if let Some(s) = cam
                .get("displayName")
                .or_else(|| cam.get("display_name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(slug))
            {
                name = Some(s.to_string());
            }
            if id.is_none() {
                id = cam
                    .get("userId")
                    .or_else(|| cam.get("user_id"))
                    .and_then(id_value);
            }
        }
    }
    (name, id)
}

/// 展示名优先级：探测响应 > 列表缓存 > 已记住展示名 > slug。
fn resolve_streamer(
    slug: &str,
    resp: Option<&str>,
    cached: Option<&str>,
    known: Option<&str>,
) -> String {
    for cand in [resp, cached, known].into_iter().flatten() {
        let t = cand.trim();
        if !t.is_empty() && !t.eq_ignore_ascii_case(slug) {
            return t.to_string();
        }
    }
    slug.to_string()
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

/// 在线列表每页条数：显式传给上游 `perPage`，让 `offset → page` 的换算稳定。
///
/// 不传时上游默认页大小可能变化（实测参考实现用 98），而分页起点在首包
/// 返回前就要算出来；写死请求值比「先猜后改」可靠。
const LIST_PER_PAGE_SIZE: usize = 60;

/// 在线列表每页条数（上游首包会回 `perPageCount`，正常应等于请求值）。
static LIST_PER_PAGE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(LIST_PER_PAGE_SIZE);

/// 原始 JSON 页缓存（统一 [`crate::adapters::list_cache::ListCache`]）：
/// 地区筛选要回扫多页，60s 内复用；过期必回源；失败才退旧快照。
static RAW_CACHE: std::sync::OnceLock<crate::adapters::list_cache::ListCache<serde_json::Value>> =
    std::sync::OnceLock::new();
const RAW_TTL: std::time::Duration = std::time::Duration::from_secs(60);

fn raw_cache() -> &'static crate::adapters::list_cache::ListCache<serde_json::Value> {
    RAW_CACHE.get_or_init(|| {
        crate::adapters::list_cache::ListCache::new(RAW_TTL, crate::adapters::list_cache::MAX_STALE)
    })
}

async fn fetch_browse_page(
    ctx: &AdapterCtx,
    page: u32,
    hide: Option<&str>,
) -> Result<serde_json::Value, SourceError> {
    let cache_key = format!("{}:{page}", hide.unwrap_or(""));
    raw_cache()
        .get_or_load(&cache_key, || fetch_browse_page_uncached(ctx, page, hide))
        .await
}

/// 不带缓存的原始页拉取（统一缓存的回源实现）。
async fn fetch_browse_page_uncached(
    ctx: &AdapterCtx,
    page: u32,
    hide: Option<&str>,
) -> Result<serde_json::Value, SourceError> {
    let url = match hide {
        Some(h) => format!(
            "{}/api/v1/browse/react?p={page}&perPage={LIST_PER_PAGE_SIZE}&gender-hide={h}",
            host(ctx)
        ),
        None => format!(
            "{}/api/v1/browse/react?p={page}&perPage={LIST_PER_PAGE_SIZE}",
            host(ctx)
        ),
    };
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = http.get(&url, &cs_headers(ctx)).await?;
    if resp.status == 429 {
        return Err(SourceError::RateLimited {
            message: "camsoda 列表 429".into(),
            retry_after: None,
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Upstream(format!(
            "camsoda 列表 HTTP {}",
            resp.status
        )));
    }
    let j: serde_json::Value = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("camsoda 列表解析失败: {e}")))?;
    Ok(j)
}

/// 解析 `browse/react` 一页：返回 `(房间, totalCount, perPageCount, 原始条数)`。
///
/// 字段对齐 Cumination `plugin.video.cumination/.../sites/camsoda.py::List`：
/// `userList[]` 的 `username`/`displayName`/`subjectText`/`thumbUrl`/`connectionCount`/`status`。
/// 地区筛选按每项 `countryCode` 本地过滤；`region` 为空表示全部。
fn parse_browse_page(
    j: &serde_json::Value,
    base: &str,
    region: &str,
) -> (Vec<RoomSummary>, u64, usize, usize) {
    let total = crate::jsonx::as_i64(j.get("totalCount"))
        .unwrap_or(0)
        .max(0) as u64;
    let per_page = crate::jsonx::as_i64(j.get("perPageCount"))
        .filter(|n| *n > 0)
        .unwrap_or(LIST_PER_PAGE_SIZE as i64) as usize;
    let mut out = Vec::new();
    let mut raw_len = 0usize;
    if let Some(list) = j.get("userList").and_then(|v| v.as_array()) {
        raw_len = list.len();
        for cam in list {
            let country = cam
                .get("countryCode")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if !region_matches(region, region_of_country_code(country)) {
                continue;
            }
            let username = cam
                .get("username")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim();
            if username.is_empty() {
                continue;
            }
            let cover = cam
                .get("thumbUrl")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let raw_status = cam
                .get("status")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("public");
            // 上游列表里的 `status` 常见值是 `online`；统一归一成前端认识的
            // `public`/`private`，避免把在播房间误判成离线。
            let status = match raw_status.to_ascii_lowercase().as_str() {
                "online" | "public" | "" => "public",
                "private" | "priv" => "private",
                _ => raw_status,
            };
            out.push(RoomSummary {
                id: username.to_string(),
                name: cam
                    .get("displayName")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(username)
                    .to_string(),
                title: cam
                    .get("subjectText")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                cover,
                url: format!("{base}/{username}"),
                viewers: crate::jsonx::as_i64(cam.get("connectionCount"))
                    .unwrap_or(0)
                    .max(0) as u64,
                status: status.to_string(),
                online: true,
                adult: false,
                promoted: false,
            });
        }
    }
    (out, total, per_page, raw_len)
}

impl CamSoda {
    /// 在线房间列表（`browse/react` 分页，逐页补齐 `offset..offset+limit`）。
    ///
    /// `tab` 通过上游 `gender-hide` 过滤：female 隐藏 `c,t,m`；couple 隐藏
    /// `f,t,m`；male 隐藏 `c,t,f`；trans 隐藏 `c,f,m`（对齐 Cumination
    /// `sites/camsoda.py::Categories`）。`region` 按每项 `countryCode` 本地过滤
    /// （上游没有地区参数）：非空时从第 1 页回扫，直到凑够 `offset+limit`。
    pub async fn list_rooms(
        ctx: &AdapterCtx,
        tab: &str,
        region: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<RoomSummary>, u64), SourceError> {
        let tab = tab.trim().to_ascii_lowercase();
        let region = region.trim().to_ascii_lowercase();
        if !matches!(
            region.as_str(),
            "" | "all"
                | "asia"
                | "europe_russia"
                | "northamerica"
                | "southamerica"
                | "africa"
                | "oceania"
                | "other"
        ) {
            return Err(SourceError::Unsupported(format!(
                "未知 camsoda 地区: {region}（可用: asia/europe_russia/northamerica/southamerica/africa/oceania/other）"
            )));
        }
        let hide = match tab.as_str() {
            "all" => None,
            "female" => Some("c,t,m"),
            "couple" => Some("f,t,m"),
            "male" => Some("c,t,f"),
            "trans" => Some("c,f,m"),
            _ => {
                return Err(SourceError::Unsupported(format!(
                    "未知 camsoda 分类: {tab}（可用: all/female/couple/male/trans）"
                )))
            }
        };
        let base = host(ctx);
        let per = LIST_PER_PAGE
            .load(std::sync::atomic::Ordering::Relaxed)
            .max(1);
        // 无地区筛选：直接按 offset 算起始页。
        if region.is_empty() || region == "all" {
            let start_page = offset as usize / per + 1;
            let mut skip = offset as usize % per;
            let mut out = Vec::with_capacity(limit as usize);
            let mut total = 0;
            for page in start_page..start_page.saturating_add(20) {
                let j = fetch_browse_page(ctx, page as u32, hide).await?;
                let (page_rooms, page_total, page_size, _raw) = parse_browse_page(&j, &base, "");
                total = page_total;
                LIST_PER_PAGE.store(page_size.max(1), std::sync::atomic::Ordering::Relaxed);
                if page_rooms.is_empty() {
                    break;
                }
                for r in page_rooms.into_iter().skip(skip) {
                    if out.len() >= limit as usize {
                        break;
                    }
                    out.push(r);
                }
                skip = 0;
                if out.len() >= limit as usize || page.saturating_mul(page_size) >= total as usize {
                    break;
                }
            }
            return Ok((out, total));
        }
        // 有地区筛选：本地过滤后 offset 语义按匹配条数算，必须从第 1 页回扫。
        let target = offset.saturating_add(limit) as usize;
        let mut matched = Vec::new();
        let mut exhausted = false;
        for page in 1u32..=20 {
            let j = fetch_browse_page(ctx, page, hide).await?;
            let (rooms, _total, size, raw) = parse_browse_page(&j, &base, &region);
            LIST_PER_PAGE.store(size.max(1), std::sync::atomic::Ordering::Relaxed);
            matched.extend(rooms);
            if raw == 0 {
                exhausted = true;
                break;
            }
            if matched.len() >= target {
                break;
            }
        }
        let known = offset as u64 + matched.len() as u64;
        let total = if exhausted {
            known
        } else {
            known.saturating_add(1)
        };
        let start = (offset as usize).min(matched.len());
        let end = start.saturating_add(limit as usize).min(matched.len());
        Ok((matched[start..end].to_vec(), total))
    }
}

#[async_trait]
impl SourceAdapter for CamSoda {
    fn name(&self) -> &'static str {
        "camsoda"
    }

    fn matches(&self, url: &str) -> bool {
        url.to_ascii_lowercase().contains("camsoda.com")
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let slug = room_slug(room.url)?;
        let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
        let resp = http
            .get(
                &format!("{}/api/v1/chat/react/{slug}", host(ctx)),
                &cs_headers(ctx),
            )
            .await?;
        if resp.status == 403 {
            // 403 是 camsoda 的限流/风控回执（docs/04 矩阵 RATE_LIMITED），落成状态显示「限流中」。
            return Ok(Probe::offline(slug, LiveStatus::RateLimited));
        }
        if !(200..300).contains(&resp.status) {
            return Ok(Probe::offline(slug, LiveStatus::Unknown));
        }
        let json: serde_json::Value = match serde_json::from_slice(&resp.body) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "camsoda 探测无法判定，落 unknown");
                return Ok(Probe::offline(slug, LiveStatus::Unknown));
            }
        };

        if json.get("error").and_then(|v| v.as_str()) == Some("No username found.") {
            return Ok(Probe::offline(slug, LiveStatus::NotFound));
        }
        let (cached_name, cached_id) = cached_profile(&slug).await;
        let resp_name = pick_display_name(&json, &slug);
        let streamer = resolve_streamer(
            &slug,
            resp_name.as_deref(),
            cached_name.as_deref(),
            ctx.known_host_name.as_deref(),
        );
        let source_id = source_id_of(&json).or(cached_id);
        let with_profile = |mut p: Probe| -> Probe {
            if !streamer.is_empty() {
                p.streamer = streamer.clone();
            }
            if let Some(id) = source_id.as_deref() {
                p.set_source_id(id);
            }
            p
        };
        let Some(stream) = json.get("stream") else {
            return Ok(with_profile(Probe::offline(slug, LiveStatus::Unknown)));
        };
        if non_empty_array(
            stream
                .get("edge_servers")
                .unwrap_or(&serde_json::Value::Null),
        ) {
            let server = stream["edge_servers"][0].as_str().unwrap_or_default();
            let name = stream
                .get("stream_name")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let token = stream
                .get("token")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            return Ok(with_profile(Probe {
                status: LiveStatus::Public,
                raw_status: Some("edge_servers".into()),
                flags: ProbeFlags::NONE,
                title: String::new(),
                streamer: streamer.clone(),
                cover: None,
                opaque: Some(ProbeData(serde_json::json!({
                    "server": server,
                    "stream_name": name,
                    "token": token,
                }))),
            }));
        }
        if non_empty_array(
            stream
                .get("private_servers")
                .unwrap_or(&serde_json::Value::Null),
        ) {
            return Ok(with_profile(Probe::offline(slug, LiveStatus::Private)));
        }
        if stream.get("token").is_some() {
            return Ok(with_profile(Probe::offline(slug, LiveStatus::Offline)));
        }
        Ok(with_profile(Probe::offline(slug, LiveStatus::Unknown)))
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        if !probe.live() {
            return Err(SourceError::Offline);
        }
        let data = probe
            .opaque
            .as_ref()
            .ok_or_else(|| SourceError::Upstream("camsoda probe 缺少 opaque".into()))?;
        let server = data
            .0
            .get("server")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let name = data
            .0
            .get("stream_name")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let token = data
            .0
            .get("token")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if server.is_empty() || name.is_empty() || token.is_empty() {
            return Err(SourceError::Upstream("camsoda 缺少取流参数".into()));
        }
        let url = format!(
            "https://{server}/{name}_v1/index.ll.m3u8?filter=tracks:v4v3v2v1a1a2&multitrack=true&token={token}"
        );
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
        assert_eq!(
            room_slug("https://www.camsoda.com/alice?x=1").unwrap(),
            "alice"
        );
        assert!(room_slug("https://www.camsoda.com/").is_err());
    }

    #[test]
    fn parses_browse_page() {
        let j = serde_json::json!({
            "totalCount": 2,
            "perPageCount": 60,
            "userList": [
                {
                    "username": "alice",
                    "displayName": "Alice",
                    "subjectText": "hello",
                    "thumbUrl": "https://cdn/alice.jpg",
                    "connectionCount": 12,
                    "status": "public"
                },
                { "username": "bob" }
            ]
        });
        let (rooms, total, per, _raw) = parse_browse_page(&j, "https://www.camsoda.com", "");
        assert_eq!(total, 2);
        assert_eq!(per, 60);
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms[0].id, "alice");
        assert_eq!(rooms[0].name, "Alice");
        assert_eq!(rooms[0].url, "https://www.camsoda.com/alice");
        assert_eq!(rooms[0].viewers, 12);
        assert_eq!(rooms[1].name, "bob");
        assert_eq!(rooms[1].status, "public");
    }

    #[test]
    fn extracts_display_name_and_user_id() {
        let slug = "alice";
        let j = serde_json::json!({
            "user": { "displayName": "Alice ❤", "userId": 12345 },
            "stream": { "edge_servers": ["e1"], "stream_name": "alice", "token": "t" }
        });
        assert_eq!(pick_display_name(&j, slug).as_deref(), Some("Alice ❤"));
        assert_eq!(source_id_of(&j).as_deref(), Some("12345"));
        assert_eq!(
            resolve_streamer(slug, None, Some("缓存名"), Some("已知名")),
            "缓存名"
        );
        assert_eq!(resolve_streamer(slug, None, None, Some("已知名")), "已知名");
        assert_eq!(resolve_streamer(slug, None, Some("alice"), None), "alice");
        // 顶层的 username 与 slug 不同时视为改名后的真实用户名。
        let j2 = serde_json::json!({ "username": "alice_new", "stream": {} });
        assert_eq!(pick_display_name(&j2, slug).as_deref(), Some("alice_new"));
    }

    #[test]
    fn normalizes_online_status() {
        let j = serde_json::json!({
            "userList": [
                { "username": "a", "status": "online" },
                { "username": "b", "status": "private" },
                { "username": "c" }
            ]
        });
        let (rooms, _, _, _) = parse_browse_page(&j, "https://x", "");
        assert_eq!(rooms[0].status, "public");
        assert_eq!(rooms[1].status, "private");
        assert_eq!(rooms[2].status, "public");
    }

    /// 地区筛选按 `countryCode` 本地过滤；空国家码不归任何具体地区。
    #[test]
    fn filters_by_country_region() {
        let j = serde_json::json!({
            "userList": [
                { "username": "us1", "countryCode": "us" },
                { "username": "de1", "countryCode": "de" },
                { "username": "au1", "countryCode": "au" },
                { "username": "unknown" }
            ]
        });
        let (na, _, _, _) = parse_browse_page(&j, "https://x", "northamerica");
        assert_eq!(
            na.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["us1"]
        );
        let (eu, _, _, _) = parse_browse_page(&j, "https://x", "europe_russia");
        assert_eq!(
            eu.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["de1"]
        );
        let (oc, _, _, _) = parse_browse_page(&j, "https://x", "oceania");
        assert_eq!(
            oc.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["au1"]
        );
        // 「其他」兜住非洲/大洋洲；没有 countryCode 的房间只在「全部地区」出现。
        let (other, _, _, _) = parse_browse_page(&j, "https://x", "other");
        assert_eq!(
            other.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["au1"]
        );
    }
}
