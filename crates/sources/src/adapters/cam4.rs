//! Cam4 适配器。
//!
//! 主参考：`refs/StreaMonitor/streamonitor/sites/cam4.py`（第三方标准实现）。
//!
//! 取流链路（无浏览器，纯 HTTP）：
//! 1. `GET {host}/rest/v1.0/profile/{slug}/info` → `online`；403 = 地区受限，
//!    404/410 = 用户不存在，其它非 200 落 `unknown`。
//! 2. `GET https://webchat.cam4.com/requestAccess?roomname={slug}` →
//!    `privateStream=true` 即私密。
//! 3. `GET {host}/rest/v1.0/profile/{slug}/streamInfo` → `cdnURL`；204 = 离线。
//!
//! `host` 默认 `https://hu.cam4.com`（参考实现用的欧洲入口），可配置覆盖。

use async_trait::async_trait;
use serde::Deserialize;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::adapters::room_list::RoomSummary;
use crate::error::SourceError;
use crate::types::{
    HlsKeys, HlsPlan, LiveStatus, Probe, ProbeData, ProbeFlags, ProxyLeg, RoomRef, StreamPlan,
    VariantPolicy,
};

/// Cam4 适配器。
pub struct Cam4;

/// 出厂入口域名（`platforms_cfg.cam4.extra.host` 可覆盖）。
pub const HOST_DEFAULT: &str = "https://hu.cam4.com";
/// 私聊/私密状态查询入口（与入口域名不同域，跟随参考实现写死）。
const WEBCHAT: &str = "https://webchat.cam4.com";

fn host(ctx: &AdapterCtx) -> String {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("host"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| HOST_DEFAULT.to_string())
}

/// 从 URL 或裸用户名取 slug。
fn room_slug(url: &str) -> Result<String, SourceError> {
    let u = url.trim();
    if u.is_empty() {
        return Err(SourceError::Unsupported("cam4 房间为空".into()));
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
    let slug = path
        .split('/')
        .rfind(|s| !s.is_empty() && *s != "profile")
        .unwrap_or("");
    if slug.is_empty() {
        return Err(SourceError::Unsupported(format!(
            "无法解析 cam4 用户名: {url}"
        )));
    }
    Ok(slug.to_string())
}

fn cam4_headers(ctx: &AdapterCtx) -> Vec<(String, String)> {
    let host = host(ctx);
    let mut h = vec![
        ("referer".into(), format!("{host}/")),
        ("origin".into(), host),
        (
            "accept".into(),
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,*/*;q=0.8".into(),
        ),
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

fn is_online(v: &serde_json::Value) -> bool {
    v.get("online")
        .and_then(|x| crate::jsonx::as_i64(Some(x)))
        .is_some_and(|n| n > 0)
        || v.get("online").and_then(|x| x.as_bool()).unwrap_or(false)
}

fn private_stream(v: &serde_json::Value) -> bool {
    v.get("privateStream")
        .and_then(|x| x.as_bool())
        .unwrap_or(false)
}

/// 资料接口里的展示名（`displayName`/`nickName`，或与 slug 不同的 `username`）。
fn pick_display_name(j: &serde_json::Value, slug: &str) -> Option<String> {
    for key in [
        "displayName",
        "display_name",
        "nickName",
        "nickname",
        "username",
    ] {
        let Some(s) = j
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !s.eq_ignore_ascii_case(slug) {
            return Some(s.to_string());
        }
    }
    None
}

/// 平台内部稳定 ID（`userId` 优先，其次 `id`）。
fn source_id_of(j: &serde_json::Value) -> Option<String> {
    for key in ["userId", "user_id", "id"] {
        match j.get(key) {
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => {
                return Some(s.trim().to_string())
            }
            Some(serde_json::Value::Number(n)) => return Some(n.to_string()),
            _ => {}
        }
    }
    None
}

/// 展示名优先级：资料接口真实名 > 已记住展示名 > slug（slug 是登录/URL 唯一标识，不主动覆盖真名）。
fn resolve_streamer(slug: &str, resp: Option<&str>, known: Option<&str>) -> String {
    for cand in [resp, known].into_iter().flatten() {
        let t = cand.trim();
        if !t.is_empty() {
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

/// 上游目录接口每页固定 60 条。
const CAM4_PAGE_SIZE: usize = 60;

/// 目录页缓存（统一 [`crate::adapters::list_cache::ListCache`]）：按
/// `tab:region:page` 分键，60s 内直读；过期必回源；失败才退旧快照。
static PAGE_CACHE: std::sync::OnceLock<crate::adapters::list_cache::ListCache<DirectoryPage>> =
    std::sync::OnceLock::new();
const PAGE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

fn page_cache() -> &'static crate::adapters::list_cache::ListCache<DirectoryPage> {
    PAGE_CACHE.get_or_init(|| {
        crate::adapters::list_cache::ListCache::new(
            PAGE_TTL,
            crate::adapters::list_cache::MAX_STALE,
        )
    })
}

#[derive(Debug, Default, Clone, Deserialize)]
struct DirectoryPage {
    #[serde(default, rename = "totalCount")]
    total_count: u64,
    #[serde(default)]
    users: Vec<DirectoryUser>,
}

#[derive(Debug, Default, Clone, Deserialize)]
struct DirectoryUser {
    #[serde(default)]
    username: String,
    /// 目录/资料接口若下发独立展示名则优先展示，缺失回落用户名。
    #[serde(
        default,
        rename = "displayName",
        alias = "display_name",
        alias = "nickName"
    )]
    display_name: String,
    #[serde(default, rename = "profileImageLink")]
    profile_image: String,
    #[serde(default, rename = "snapshotImageLink")]
    snapshot_image: String,
    #[serde(default)]
    viewers: i64,
    #[serde(default, rename = "statusMessage")]
    status_message: String,
    #[serde(default, rename = "privateRoom")]
    private_room: bool,
}

async fn fetch_directory_page(
    ctx: &AdapterCtx,
    page: u32,
    tab: &str,
    region: &str,
) -> Result<DirectoryPage, SourceError> {
    let key = format!("{tab}:{region}:{page}");
    page_cache()
        .get_or_load(&key, || {
            fetch_directory_page_uncached(ctx, page, tab, region)
        })
        .await
}

/// 不带缓存的目录页拉取（统一缓存的回源实现）。
async fn fetch_directory_page_uncached(
    ctx: &AdapterCtx,
    page: u32,
    tab: &str,
    region: &str,
) -> Result<DirectoryPage, SourceError> {
    let mut url = format!(
        "{}/api/directoryCams?directoryJson=true&online=true&url=true&page={page}",
        host(ctx)
    );
    match tab {
        "female" | "male" | "shemale" => {
            url.push_str("&gender=");
            url.push_str(tab);
        }
        "new" => url.push_str("&newPerformer=true"),
        _ => {}
    }
    // 服务端地区过滤：值必须大写（实测小写会被忽略、退化成全量）。
    if !region.is_empty() {
        url.push_str("&regional=");
        url.push_str(region);
    }
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = http.get(&url, &cam4_headers(ctx)).await?;
    if resp.status == 429 {
        return Err(SourceError::RateLimited {
            message: "cam4 目录 429".into(),
            retry_after: None,
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Upstream(format!(
            "cam4 目录 HTTP {}",
            resp.status
        )));
    }
    serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("cam4 目录解析失败: {e}")))
}

impl Cam4 {
    /// 在线房间列表（按上游 60 条/页翻页，本地裁剪到 `offset..offset+limit`）。
    /// `tab` 取值：`all` / `female` 女 / `male` 男 / `shemale` 跨性别 / `new` 新人。
    /// `region` 走上游 `regional` 服务端过滤（大写地区码，空 = 全部）。
    pub async fn list_rooms(
        ctx: &AdapterCtx,
        tab: &str,
        region: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<RoomSummary>, u64), SourceError> {
        let tab = tab.trim().to_ascii_lowercase();
        if !matches!(tab.as_str(), "all" | "female" | "male" | "shemale" | "new") {
            return Err(SourceError::Unsupported(format!(
                "未知 cam4 分类: {tab}（可用: all/female/male/shemale/new）"
            )));
        }
        let region = region.trim().to_ascii_uppercase();
        if !matches!(
            region.as_str(),
            "" | "WEU" | "EEU" | "NA" | "SA" | "AS" | "AF" | "OC"
        ) {
            return Err(SourceError::Unsupported(format!(
                "未知 cam4 地区: {region}（可用: WEU/EEU/NA/SA/AS/AF/OC）"
            )));
        }
        let base = host(ctx);
        let mut out = Vec::with_capacity(limit as usize);
        let mut page = offset / CAM4_PAGE_SIZE as u32 + 1;
        let mut skip = offset as usize % CAM4_PAGE_SIZE;
        let mut total = 0;
        // 上限 20 页（1200 条）足够前端候选弹窗，避免异常上游导致死循环。
        for _ in 0..20 {
            let dir = fetch_directory_page(ctx, page, &tab, &region).await?;
            total = dir.total_count;
            if dir.users.is_empty() {
                break;
            }
            for u in dir.users.into_iter().skip(skip) {
                if out.len() >= limit as usize {
                    break;
                }
                let username = u.username.trim();
                if username.is_empty() {
                    continue;
                }
                let cover = [u.profile_image.trim(), u.snapshot_image.trim()]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .map(ToString::to_string);
                let display_name = u.display_name.trim();
                out.push(RoomSummary {
                    id: username.to_string(),
                    name: if display_name.is_empty() {
                        username.to_string()
                    } else {
                        display_name.to_string()
                    },
                    title: u.status_message,
                    cover,
                    url: format!("{base}/{username}"),
                    viewers: u.viewers.max(0) as u64,
                    status: if u.private_room { "private" } else { "public" }.to_string(),
                    online: true,
                    adult: false,
                    promoted: false,
                });
            }
            skip = 0;
            if out.len() >= limit as usize
                || (page as usize).saturating_mul(CAM4_PAGE_SIZE) >= total as usize
            {
                break;
            }
            page += 1;
        }
        Ok((out, total))
    }
}

#[async_trait]
impl SourceAdapter for Cam4 {
    fn name(&self) -> &'static str {
        "cam4"
    }

    fn matches(&self, url: &str) -> bool {
        url.to_ascii_lowercase().contains("cam4.com")
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let slug = room_slug(room.url)?;
        let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
        let headers = cam4_headers(ctx);

        let info = http
            .get(
                &format!("{}/rest/v1.0/profile/{slug}/info", host(ctx)),
                &headers,
            )
            .await?;
        match info.status {
            403 => {
                let mut flags = ProbeFlags::NONE;
                flags.insert(ProbeFlags::RESTRICTED);
                let streamer = resolve_streamer(&slug, None, ctx.known_host_name.as_deref());
                return Ok(Probe {
                    status: LiveStatus::Restricted,
                    raw_status: Some("403".into()),
                    flags,
                    title: String::new(),
                    streamer,
                    cover: None,
                    opaque: None,
                });
            }
            404 | 410 => return Ok(Probe::offline(slug, LiveStatus::NotFound)),
            s if !(200..300).contains(&s) => {
                tracing::debug!(status = s, "cam4 info 非 2xx，探测无法判定，落 unknown");
                return Ok(Probe::offline(slug, LiveStatus::Unknown));
            }
            _ => {}
        }
        let info_json: serde_json::Value = match serde_json::from_slice(&info.body) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "cam4 info 解析失败，落 unknown");
                return Ok(Probe::offline(slug, LiveStatus::Unknown));
            }
        };
        let resp_name = pick_display_name(&info_json, &slug);
        let streamer =
            resolve_streamer(&slug, resp_name.as_deref(), ctx.known_host_name.as_deref());
        let source_id = source_id_of(&info_json);
        let with_profile = |mut p: Probe| -> Probe {
            if !streamer.is_empty() {
                p.streamer = streamer.clone();
            }
            if let Some(id) = source_id.as_deref() {
                p.set_source_id(id);
            }
            p
        };
        if !is_online(&info_json) {
            return Ok(with_profile(Probe::offline(slug, LiveStatus::Offline)));
        }

        // 在线后再问私密，最后取流地址。
        let access = http
            .get(
                &format!("{WEBCHAT}/requestAccess?roomname={slug}"),
                &headers,
            )
            .await?;
        if !(200..300).contains(&access.status) {
            return Ok(with_profile(Probe::offline(slug, LiveStatus::Unknown)));
        }
        let access_json: serde_json::Value = match serde_json::from_slice(&access.body) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "cam4 requestAccess 解析失败，落 unknown");
                return Ok(with_profile(Probe::offline(slug, LiveStatus::Unknown)));
            }
        };
        if private_stream(&access_json) {
            return Ok(with_profile(Probe::offline(slug, LiveStatus::Private)));
        }

        let stream = http
            .get(
                &format!("{}/rest/v1.0/profile/{slug}/streamInfo", host(ctx)),
                &headers,
            )
            .await?;
        match stream.status {
            204 => Ok(with_profile(Probe::offline(slug, LiveStatus::Offline))),
            200 => {
                let json: serde_json::Value = match serde_json::from_slice(&stream.body) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::debug!(error = %e, "cam4 streamInfo 解析失败，落 unknown");
                        return Ok(with_profile(Probe::offline(slug, LiveStatus::Unknown)));
                    }
                };
                let cdn = json
                    .get("cdnURL")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                // 接口说在线、streamInfo 也 200，但没给地址：在线无流。
                let status = if cdn.is_empty() {
                    LiveStatus::Stalled
                } else {
                    LiveStatus::Public
                };
                Ok(with_profile(Probe {
                    status,
                    raw_status: Some("streamInfo=200".into()),
                    flags: ProbeFlags::NONE,
                    title: String::new(),
                    streamer: streamer.clone(),
                    cover: None,
                    opaque: Some(ProbeData(
                        serde_json::json!({ "slug": slug, "cdn_url": cdn }),
                    )),
                }))
            }
            _ => Ok(with_profile(Probe::offline(slug, LiveStatus::Unknown))),
        }
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        if !probe.live() {
            return Err(SourceError::Offline);
        }
        let data = probe
            .opaque
            .as_ref()
            .ok_or_else(|| SourceError::Upstream("cam4 probe 缺少 opaque".into()))?;
        let url = data
            .0
            .get("cdn_url")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if url.is_empty() {
            return Err(SourceError::Unknown("cam4 无播放地址".into()));
        }
        let host = host(ctx);
        Ok(StreamPlan::Hls(HlsPlan {
            url: url.to_string(),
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
        assert_eq!(room_slug("https://hu.cam4.com/alice").unwrap(), "alice");
        assert_eq!(
            room_slug("https://www.cam4.com/profile/alice?x=1").unwrap(),
            "alice"
        );
        assert!(room_slug("https://hu.cam4.com/").is_err());
    }

    #[test]
    fn extracts_display_name_and_user_id() {
        let j = serde_json::json!({
            "username": "alice",
            "displayName": "Alice ❤",
            "userId": 18254589,
            "online": true
        });
        assert_eq!(pick_display_name(&j, "alice").as_deref(), Some("Alice ❤"));
        assert_eq!(source_id_of(&j).as_deref(), Some("18254589"));
        // 只有 slug 本身时不算真实展示名，交给已知名/回落。
        let j2 = serde_json::json!({ "username": "alice", "online": false });
        assert_eq!(pick_display_name(&j2, "alice"), None);
        assert_eq!(resolve_streamer("alice", None, Some("Alice ❤")), "Alice ❤");
        assert_eq!(resolve_streamer("alice", None, None), "alice");
    }
}
