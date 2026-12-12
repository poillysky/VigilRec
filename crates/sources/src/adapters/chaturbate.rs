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
use crate::adapters::room_list::RoomSummary;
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

/// 档位策略：`extra.preferred_resolution` 非 0 时取最接近该短边的变体，
/// 否则最高带宽（对齐 StreaMonitor `WANTED_RESOLUTION` / streamget `OD`）。
fn variant_policy(ctx: &AdapterCtx) -> VariantPolicy {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("preferred_resolution"))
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
}

type ListCache = tokio::sync::Mutex<Option<(std::time::Instant, Vec<CbRoom>)>>;
static LIST_CACHE: std::sync::OnceLock<ListCache> = std::sync::OnceLock::new();
const LIST_TTL: std::time::Duration = std::time::Duration::from_secs(60);

fn affiliate(ctx: &AdapterCtx) -> String {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("affiliate"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("DkfRj")
        .to_string()
}

async fn fetch_all_rooms(ctx: &AdapterCtx) -> Result<Vec<CbRoom>, SourceError> {
    let cache = LIST_CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    {
        let guard = cache.lock().await;
        if let Some((at, rooms)) = guard.as_ref() {
            if at.elapsed() < LIST_TTL {
                return Ok(rooms.clone());
            }
        }
    }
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
            },
        });
    }
    *cache.lock().await = Some((vigilrec_config::clock::mono(), rooms.clone()));
    Ok(rooms)
}

impl Chaturbate {
    /// 在线房间列表（上游 `gender` / `is_new` / `is_hd` 本地筛选后分页）。
    ///
    /// 上游一次返回全量，分类筛选不会破坏分页；`tab` 取值：
    /// `all` / `f` 女 / `m` 男 / `c` 情侣 / `s` 跨性别 / `new` 新人 / `hd` 高清。
    pub async fn list_rooms(
        ctx: &AdapterCtx,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<RoomSummary>, u64), SourceError> {
        let tab = tab.trim().to_ascii_lowercase();
        if !matches!(tab.as_str(), "all" | "f" | "m" | "c" | "s" | "new" | "hd") {
            return Err(SourceError::Unsupported(format!(
                "未知 chaturbate 分类: {tab}（可用: all/f/m/c/s/new/hd）"
            )));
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
            Err(e) => return Err(e),
        };

        let mut status = map_status(&resp.room_status);
        let mut flags = ProbeFlags::NONE;
        // 平台报 public 却没有播放地址：在线但本机拉不到流（地区/风控）。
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
            streamer: slug.clone(),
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
}
