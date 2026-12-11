//! Amateur.tv 适配器。
//!
//! 主参考：`refs/StreaMonitor/streamonitor/sites/amateurtv.py`（第三方标准实现）。
//!
//! 取流链路（无浏览器，纯 HTTP）：
//! 1. `GET {host}/v3/readmodel/show/{slug}/en`（`Referer: https://amateur.tv/`）
//!    → `status` / `privateChatStatus` / `message` / `result`。
//! 2. `status=="online"` 且 `privateChatStatus==null` = 公开在播；
//!    `privateChatStatus` 非空 = 私密；`status=="offline"` = 离线；
//!    `message=="NOT_FOUND"` = 不存在。
//! 3. 拉流地址：`videoTechnologies.fmp4` 拼 `&variant={height}`，`height` 取
//!    `qualities`（`"1280x720"` 这类）里的最高档。

use async_trait::async_trait;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::adapters::room_list::RoomSummary;
use crate::error::SourceError;
use crate::types::{
    HlsKeys, HlsPlan, LiveStatus, Probe, ProbeData, ProbeFlags, ProxyLeg, RoomRef, StreamPlan,
    VariantPolicy,
};

/// Amateur.tv 适配器。
pub struct AmateurTv;

/// 出厂入口域名（`platforms_cfg.amateurtv.extra.host` 可覆盖）。
pub const HOST_DEFAULT: &str = "https://www.amateur.tv";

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
        return Err(SourceError::Unsupported("amateurtv 房间为空".into()));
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
        .rfind(|s| !s.is_empty() && !matches!(*s, "videos" | "models" | "en" | "es"))
        .unwrap_or("");
    if slug.is_empty() {
        return Err(SourceError::Unsupported(format!(
            "无法解析 amateurtv 用户名: {url}"
        )));
    }
    Ok(slug.to_string())
}

fn atv_headers(ctx: &AdapterCtx) -> Vec<(String, String)> {
    let mut h = vec![
        ("referer".into(), "https://amateur.tv/".into()),
        ("origin".into(), "https://amateur.tv".into()),
        ("content-type".into(), "application/json".into()),
        ("accept".into(), "application/json, text/plain, */*".into()),
    ];
    if let Some(pc) = ctx.platform_cfg() {
        if !pc.cookie.is_empty() {
            h.push(("cookie".into(), pc.cookie.clone()));
        }
    }
    h
}

/// `extra.preferred_resolution`：`0`/未填 = 不限（取最高档）。
fn preferred_resolution(ctx: &AdapterCtx) -> Option<u32> {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("preferred_resolution"))
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|h| *h > 0)
}

/// 从 `qualities` 里选档：有目标高度时取最接近的（同距离取更高），否则最高。
/// 元素形如 `"1280x720"`；解析不出高度的项忽略。
fn pick_height(qualities: &serde_json::Value, target: Option<u32>) -> Option<u32> {
    let heights: Vec<u32> = qualities
        .as_array()?
        .iter()
        .filter_map(|q| {
            let s = q.as_str()?;
            let (_w, h) = s.split_once('x')?;
            h.trim().parse::<u32>().ok()
        })
        .collect();
    match target {
        // 同距离时取更高档（对齐 StreaMonitor `closest` 的稳定排序口径）。
        Some(t) => heights
            .into_iter()
            .min_by_key(|h| (h.abs_diff(t), std::cmp::Reverse(*h))),
        None => heights.into_iter().max(),
    }
}

/// 在线列表缓存：按分类键缓存 60s（`all` 为四类聚合）。
type ListCache =
    tokio::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Vec<RoomSummary>)>>;
static LIST_CACHE: std::sync::OnceLock<ListCache> = std::sync::OnceLock::new();
const LIST_TTL: std::time::Duration = std::time::Duration::from_secs(60);
/// Cumination 的分类缩写：women / couples / men / trans。
const GENRES: [&str; 4] = ["w", "c", "m", "t"];

async fn fetch_filtered_cams(
    ctx: &AdapterCtx,
    genre: &str,
) -> Result<serde_json::Value, SourceError> {
    let url = format!(
        "{}/v3/readmodel/cache/filteredcams?genre=%5B%22{genre}%22%5D&page=1",
        host(ctx)
    );
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = http.get(&url, &atv_headers(ctx)).await?;
    if resp.status == 429 {
        return Err(SourceError::RateLimited {
            message: "amateurtv 列表 429".into(),
            retry_after: None,
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Upstream(format!(
            "amateurtv 列表 HTTP {}",
            resp.status
        )));
    }
    serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("amateurtv 列表解析失败: {e}")))
}

/// 把一页 `filteredcams` 的 `cams.nodes` 追加到 `out`（跨分类按用户名去重）。
///
/// 字段对齐 Cumination `.../sites/amateurtv.py::List`：`online`、`user.username`、
/// `imageURL`、`viewers.totalNumber`、`quality`、`topic.text`、`isInPrivateExclusive`。
fn parse_filtered_page(
    j: &serde_json::Value,
    base: &str,
    out: &mut Vec<RoomSummary>,
    seen: &mut std::collections::HashSet<String>,
) {
    let Some(cams) = j.get("cams") else { return };
    let Some(nodes) = cams.get("nodes").and_then(|v| v.as_array()) else {
        return;
    };
    for cam in nodes {
        if !cam.get("online").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let username = cam
            .get("user")
            .and_then(|u| u.get("username"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if username.is_empty() || !seen.insert(username.to_string()) {
            continue;
        }
        let cover = cam
            .get("imageURL")
            .and_then(|v| v.as_str())
            .map(|s| s.split('?').next().unwrap_or(s).replace("/en.", "/www."))
            .filter(|s| !s.is_empty());
        out.push(RoomSummary {
            id: username.to_string(),
            name: username.to_string(),
            title: cam
                .get("topic")
                .and_then(|t| t.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            cover,
            url: format!("{base}/videos/{username}"),
            viewers: cam
                .get("viewers")
                .and_then(|v| v.get("totalNumber"))
                .and_then(|v| crate::jsonx::as_i64(Some(v)))
                .unwrap_or(0)
                .max(0) as u64,
            status: if cam
                .get("isInPrivateExclusive")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                "private"
            } else {
                "public"
            }
            .to_string(),
            online: true,
        });
    }
}

async fn fetch_rooms(ctx: &AdapterCtx, tab: &str) -> Result<Vec<RoomSummary>, SourceError> {
    let cache =
        LIST_CACHE.get_or_init(|| tokio::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let guard = cache.lock().await;
        if let Some((at, rooms)) = guard.get(tab) {
            if at.elapsed() < LIST_TTL {
                return Ok(rooms.clone());
            }
        }
    }
    let base = host(ctx);
    let mut rooms = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if tab == "all" {
        for genre in GENRES {
            let j = fetch_filtered_cams(ctx, genre).await?;
            parse_filtered_page(&j, &base, &mut rooms, &mut seen);
        }
    } else {
        let j = fetch_filtered_cams(ctx, tab).await?;
        parse_filtered_page(&j, &base, &mut rooms, &mut seen);
    }
    // 人气降序，和参考列表的默认观感一致。
    rooms.sort_by_key(|r| std::cmp::Reverse(r.viewers));
    cache.lock().await.insert(
        tab.to_string(),
        (vigilrec_config::clock::mono(), rooms.clone()),
    );
    Ok(rooms)
}

impl AmateurTv {
    /// 在线房间列表（`tab` 为上游 genre：`all` / `w` 女 / `c` 情侣 / `m` 男 / `t` 跨性别）。
    pub async fn list_rooms(
        ctx: &AdapterCtx,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<RoomSummary>, u64), SourceError> {
        let tab = tab.trim().to_ascii_lowercase();
        if !matches!(tab.as_str(), "all" | "w" | "c" | "m" | "t") {
            return Err(SourceError::Unsupported(format!(
                "未知 amateurtv 分类: {tab}（可用: all/w/c/m/t）"
            )));
        }
        let all = fetch_rooms(ctx, &tab).await?;
        let total = all.len() as u64;
        let start = (offset as usize).min(all.len());
        let end = start.saturating_add(limit as usize).min(all.len());
        Ok((all[start..end].to_vec(), total))
    }
}

#[async_trait]
impl SourceAdapter for AmateurTv {
    fn name(&self) -> &'static str {
        "amateurtv"
    }

    fn matches(&self, url: &str) -> bool {
        url.to_ascii_lowercase().contains("amateur.tv")
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let slug = room_slug(room.url)?;
        let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
        let resp = http
            .get(
                &format!("{}/v3/readmodel/show/{slug}/en", host(ctx)),
                &atv_headers(ctx),
            )
            .await?;
        if !(200..300).contains(&resp.status) {
            return Ok(Probe::offline(slug, LiveStatus::Unknown));
        }
        let json: serde_json::Value = serde_json::from_slice(&resp.body)
            .map_err(|e| SourceError::Upstream(format!("amateurtv 解析失败: {e}")))?;

        if json.get("message").and_then(|v| v.as_str()) == Some("NOT_FOUND") {
            return Ok(Probe::offline(slug, LiveStatus::NotFound));
        }
        if json.get("result").and_then(|v| v.as_str()) == Some("KO") {
            return Ok(Probe::offline(slug, LiveStatus::Unknown));
        }
        let status = json.get("status").and_then(|v| v.as_str()).unwrap_or("");
        match status {
            "online" => {
                let private = json.get("privateChatStatus").is_some_and(|v| !v.is_null());
                if private {
                    return Ok(Probe::offline(slug, LiveStatus::Private));
                }
                let fmp4 = json
                    .get("videoTechnologies")
                    .and_then(|v| v.get("fmp4"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let height = pick_height(
                    json.get("qualities").unwrap_or(&serde_json::Value::Null),
                    preferred_resolution(ctx),
                );
                let final_status = if fmp4.is_empty() {
                    LiveStatus::Stalled
                } else {
                    LiveStatus::Public
                };
                Ok(Probe {
                    status: final_status,
                    raw_status: Some("online".into()),
                    flags: ProbeFlags::NONE,
                    title: String::new(),
                    streamer: slug.clone(),
                    cover: None,
                    opaque: Some(ProbeData(serde_json::json!({
                        "slug": slug,
                        "fmp4": fmp4,
                        "height": height,
                    }))),
                })
            }
            "offline" => Ok(Probe::offline(slug, LiveStatus::Offline)),
            _ => Ok(Probe::offline(slug, LiveStatus::Unknown)),
        }
    }

    async fn resolve(&self, _ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        if !probe.live() {
            return Err(SourceError::Offline);
        }
        let data = probe
            .opaque
            .as_ref()
            .ok_or_else(|| SourceError::Upstream("amateurtv probe 缺少 opaque".into()))?;
        let fmp4 = data
            .0
            .get("fmp4")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if fmp4.is_empty() {
            return Err(SourceError::Unknown("amateurtv 无播放地址".into()));
        }
        let url = match data
            .0
            .get("height")
            .and_then(|v| v.as_u64())
            .map(|h| h as u32)
        {
            Some(h) => format!("{fmp4}&variant={h}"),
            None => fmp4.to_string(),
        };
        Ok(StreamPlan::Hls(HlsPlan {
            url,
            alternates: Vec::new(),
            headers: vec![
                ("referer".into(), "https://amateur.tv/".into()),
                ("origin".into(), "https://amateur.tv".into()),
            ],
            proxy: ProxyLeg::Cdn,
            keys: HlsKeys::PLAIN,
            variant: VariantPolicy::First,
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
            room_slug("https://www.amateur.tv/videos/alice").unwrap(),
            "alice"
        );
        assert!(room_slug("https://www.amateur.tv/videos/").is_err());
    }

    #[test]
    fn picks_quality_by_target() {
        let q = serde_json::json!(["854x480", "1280x720", "1920x1080"]);
        // 未配置目标：最高档。
        assert_eq!(pick_height(&q, None), Some(1080));
        // 目标 720：精确命中。
        assert_eq!(pick_height(&q, Some(720)), Some(720));
        // 目标 900：480 与 1080 距离相同，取更高档。
        assert_eq!(pick_height(&q, Some(900)), Some(1080));
        assert_eq!(pick_height(&serde_json::json!([]), None), None);
    }

    #[test]
    fn parses_filtered_page() {
        let j = serde_json::json!({
            "cams": {
                "totalCount": 2,
                "nodes": [
                    {
                        "online": true,
                        "user": { "username": "ana" },
                        "imageURL": "https://cdn/en.jpg?token=1",
                        "viewers": { "totalNumber": 5 },
                        "topic": { "text": "hello" },
                        "isInPrivateExclusive": false
                    },
                    { "online": false, "user": { "username": "offline" } },
                    {
                        "online": true,
                        "user": { "username": "ana" },
                        "viewers": { "totalNumber": 9 }
                    }
                ]
            }
        });
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        parse_filtered_page(&j, "https://www.amateur.tv", &mut out, &mut seen);
        // 离线与重复用户名都要过滤掉。
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "ana");
        assert_eq!(out[0].url, "https://www.amateur.tv/videos/ana");
        assert_eq!(out[0].cover.as_deref(), Some("https://cdn/www.jpg"));
        assert_eq!(out[0].viewers, 5);
        assert_eq!(out[0].status, "public");
    }
}
