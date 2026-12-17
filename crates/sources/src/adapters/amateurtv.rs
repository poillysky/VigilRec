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
use crate::adapters::room_list::{region_matches, region_of_country_name, RoomSummary};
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

/// `show` 响应里的平台内部 ID（`camId`，字符串或数字）；缺失返回 `None`。
///
/// amateur.tv 的展示名只有 username（无独立昵称字段），`camId` 是唯一稳定
/// 的账号 ID，回填后供后续按 ID 能力演进/排障使用。
fn cam_id_from_show(j: &serde_json::Value) -> Option<String> {
    match j.get("camId")? {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// `extra.quality`：`0`/未填 = 不限（取最高档）。
fn preferred_resolution(ctx: &AdapterCtx) -> Option<u32> {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("quality"))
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

/// 一页结果：`(房间及大区, 上游总数, 原始节点数)`。
type PageData = (Vec<(RoomSummary, &'static str)>, Option<u64>, usize);

/// 页缓存（统一 [`crate::adapters::list_cache::ListCache`]）：按 `genre:page`
/// 分键，60s 内直读；过期必回源；回源失败才退回旧快照。
static LIST_CACHE: std::sync::OnceLock<crate::adapters::list_cache::ListCache<PageData>> =
    std::sync::OnceLock::new();
const LIST_TTL: std::time::Duration = std::time::Duration::from_secs(60);

fn list_cache() -> &'static crate::adapters::list_cache::ListCache<PageData> {
    LIST_CACHE.get_or_init(|| {
        crate::adapters::list_cache::ListCache::new(
            LIST_TTL,
            crate::adapters::list_cache::MAX_STALE,
        )
    })
}
/// Cumination 的分类缩写：women / couples / men / trans。
const GENRES: [&str; 4] = ["w", "c", "m", "t"];
/// 单次列表最多回溯的页数（防上游异常导致死循环）。
const MAX_PAGES: u32 = 10;

async fn fetch_filtered_cams(
    ctx: &AdapterCtx,
    genre: &str,
    page: u32,
) -> Result<serde_json::Value, SourceError> {
    let url = format!(
        "{}/v3/readmodel/cache/filteredcams?genre=%5B%22{genre}%22%5D&page={page}",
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

/// 从响应里取上游总数（不同地区/版本字段名不统一，逐个尝试）。
fn page_total(j: &serde_json::Value) -> Option<u64> {
    let cams = j.get("cams");
    [
        j.get("totalCount"),
        j.get("total"),
        cams.and_then(|c| c.get("totalCount")),
        cams.and_then(|c| c.get("total")),
    ]
    .into_iter()
    .flatten()
    .find_map(|v| v.as_u64())
}

/// 取一页（带统一缓存）：`(房间及大区, 上游总数, 原始节点数)`。
///
/// 缓存存**未按地区过滤**的结果（附每项所属大区），地区筛选在合并时做，
/// 否则同一页要为每个地区各缓存一份。
async fn fetch_page(ctx: &AdapterCtx, genre: &str, page: u32) -> Result<PageData, SourceError> {
    let cache_key = format!("{genre}:{page}");
    list_cache()
        .get_or_load(&cache_key, || fetch_page_uncached(ctx, genre, page))
        .await
}

/// 不带缓存的回源实现。
async fn fetch_page_uncached(
    ctx: &AdapterCtx,
    genre: &str,
    page: u32,
) -> Result<PageData, SourceError> {
    let j = fetch_filtered_cams(ctx, genre, page).await?;
    let size = j
        .get("cams")
        .and_then(|c| c.get("nodes"))
        .and_then(|v| v.as_array())
        .map_or(0, |a| a.len());
    let base = host(ctx);
    let mut rooms = Vec::new();
    let mut seen = std::collections::HashSet::new();
    parse_filtered_page(&j, &base, &mut rooms, &mut seen);
    let total = page_total(&j);
    Ok((rooms, total, size))
}

/// 把一页 `filteredcams` 的 `cams.nodes` 追加到 `out`（跨分类按用户名去重）。
///
/// 字段对齐 Cumination `.../sites/amateurtv.py::List`：`online`、`user.username`、
/// `imageURL`、`viewers.totalNumber`、`quality`、`topic.text`、`isInPrivateExclusive`。
///
/// `country` 是完整国家名（实测 `Spain`），映射成大区后随房间一起返回；
/// 上游没给国家名时大区为空串（不命中任何具体地区）。
fn parse_filtered_page(
    j: &serde_json::Value,
    base: &str,
    out: &mut Vec<(RoomSummary, &'static str)>,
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
        let country = cam
            .get("country")
            .and_then(|v| v.as_str())
            .or_else(|| {
                cam.get("user")
                    .and_then(|u| u.get("country"))
                    .and_then(|v| v.as_str())
            })
            .or_else(|| cam.get("countryCode").and_then(|v| v.as_str()))
            .unwrap_or_default();
        let cover = cam
            .get("imageURL")
            .and_then(|v| v.as_str())
            .map(|s| s.split('?').next().unwrap_or(s).replace("/en.", "/www."))
            .filter(|s| !s.is_empty());
        out.push((
            RoomSummary {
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
                adult: false,
                promoted: false,
            },
            region_of_country_name(country),
        ));
    }
}

/// 顺序拉取到能覆盖 `offset..offset+limit` 为止（每页 60s 缓存）。
///
/// `all` 是四个 genre 的并集：每页把四类都取一遍再按用户名去重；分类视图只取
/// 单个 genre。上游不给总数时用「还有下一页」的保守总数（`offset+len+1`），
/// 下一次请求拿到空页再把总数收敛到真实条数，前端「加载更多」不会提前消失。
async fn fetch_rooms_upto(
    ctx: &AdapterCtx,
    tab: &str,
    region: &str,
    offset: u32,
    limit: u32,
) -> Result<(Vec<RoomSummary>, u64), SourceError> {
    let target = offset.saturating_add(limit) as usize;
    let single = tab;
    let genres: &[&str] = if tab == "all" {
        &GENRES
    } else {
        std::slice::from_ref(&single)
    };
    let mut out: Vec<RoomSummary> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut total_hint: Option<u64> = None;
    let mut exhausted = false;
    let mut page = 1u32;
    while page <= MAX_PAGES {
        let mut raw_count = 0usize;
        for g in genres {
            let (rooms, total, size) = fetch_page(ctx, g, page).await?;
            raw_count += size;
            // 总数是「该 genre 的绝对总数」，只在第一页累加一次。
            if page == 1 {
                if let Some(t) = total {
                    total_hint = Some(total_hint.unwrap_or(0).saturating_add(t));
                }
            }
            for (r, r_region) in rooms {
                // 地区筛选在合并时做（页缓存是跨地区的）。
                if !region_matches(region, r_region) {
                    continue;
                }
                if seen.insert(r.id.clone()) {
                    out.push(r);
                }
            }
        }
        // 整页都没有节点 = 已到末页。
        if raw_count == 0 {
            exhausted = true;
            break;
        }
        if out.len() >= target {
            break;
        }
        page += 1;
    }
    // 页数上限也视为「本次能取到的都取完了」，避免前端无限点「加载更多」。
    if page > MAX_PAGES {
        exhausted = true;
    }
    // 人气降序，和参考列表的默认观感一致。
    out.sort_by_key(|r| std::cmp::Reverse(r.viewers));
    let known = offset as u64 + out.len() as u64;
    // 地区筛选时上游总数是全站口径，不能当成本地区总数；直接用「已匹配条数」
    // 的保守值（没扫完 +1 保留「加载更多」，扫完收敛）。
    let filtered = !(region.is_empty() || region == "all");
    let total = match (total_hint, filtered) {
        (Some(t), false) => t.max(known),
        _ if exhausted => known,
        _ => known.saturating_add(1),
    };
    let start = (offset as usize).min(out.len());
    let end = start.saturating_add(limit as usize).min(out.len());
    Ok((out[start..end].to_vec(), total))
}

impl AmateurTv {
    /// 在线房间列表（`tab` 为上游 genre：`all` / `w` 女 / `c` 情侣 / `m` 男 / `t` 跨性别）。
    ///
    /// `region` 按每项 `country`（完整国家名 → 大区）本地过滤；上游没有地区参数，
    /// 所以非空时从第 1 页回扫，最多 [`MAX_PAGES`] 页。
    pub async fn list_rooms(
        ctx: &AdapterCtx,
        tab: &str,
        region: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<RoomSummary>, u64), SourceError> {
        let tab = tab.trim().to_ascii_lowercase();
        let region = region.trim().to_ascii_lowercase();
        if !matches!(tab.as_str(), "all" | "w" | "c" | "m" | "t") {
            return Err(SourceError::Unsupported(format!(
                "未知 amateurtv 分类: {tab}（可用: all/w/c/m/t）"
            )));
        }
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
                "未知 amateurtv 地区: {region}（可用: asia/europe_russia/northamerica/southamerica/africa/oceania/other）"
            )));
        }
        fetch_rooms_upto(ctx, &tab, &region, offset, limit).await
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
        let json: serde_json::Value = match serde_json::from_slice(&resp.body) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "amateurtv 探测无法判定，落 unknown");
                return Ok(Probe::offline(slug, LiveStatus::Unknown));
            }
        };

        let source_id = cam_id_from_show(&json);
        let with_source = |mut p: Probe| -> Probe {
            if let Some(id) = source_id.as_deref() {
                p.set_source_id(id);
            }
            p
        };
        if json.get("message").and_then(|v| v.as_str()) == Some("NOT_FOUND") {
            return Ok(with_source(Probe::offline(slug, LiveStatus::NotFound)));
        }
        if json.get("result").and_then(|v| v.as_str()) == Some("KO") {
            return Ok(with_source(Probe::offline(slug, LiveStatus::Unknown)));
        }
        let status = json.get("status").and_then(|v| v.as_str()).unwrap_or("");
        match status {
            "online" => {
                let private = json.get("privateChatStatus").is_some_and(|v| !v.is_null());
                if private {
                    return Ok(with_source(Probe::offline(slug, LiveStatus::Private)));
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
                Ok(with_source(Probe {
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
                }))
            }
            "offline" => Ok(with_source(Probe::offline(slug, LiveStatus::Offline))),
            _ => Ok(with_source(Probe::offline(slug, LiveStatus::Unknown))),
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
            Some(h) => {
                let sep = if fmp4.contains('?') { '&' } else { '?' };
                format!("{fmp4}{sep}variant={h}")
            }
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
    fn reads_cam_id_from_show() {
        assert_eq!(
            cam_id_from_show(&serde_json::json!({"camId": "3871711"})).as_deref(),
            Some("3871711")
        );
        assert_eq!(
            cam_id_from_show(&serde_json::json!({"camId": 3871711})).as_deref(),
            Some("3871711")
        );
        assert_eq!(cam_id_from_show(&serde_json::json!({})), None);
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
                        "isInPrivateExclusive": false,
                        "country": "Spain"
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
        let (room, region) = &out[0];
        assert_eq!(room.id, "ana");
        assert_eq!(room.url, "https://www.amateur.tv/videos/ana");
        assert_eq!(room.cover.as_deref(), Some("https://cdn/www.jpg"));
        assert_eq!(room.viewers, 5);
        assert_eq!(room.status, "public");
        assert_eq!(*region, "europe_russia");
    }

    /// 国家名/国家码都能映射到大区；未知非空名字归 `other`，空串不归任何区。
    #[test]
    fn maps_country_name_to_region() {
        use crate::adapters::room_list::{region_matches, region_of_country_name};
        assert_eq!(region_of_country_name("Spain"), "europe_russia");
        assert_eq!(region_of_country_name("united states"), "northamerica");
        assert_eq!(region_of_country_name("Brazil"), "southamerica");
        assert_eq!(region_of_country_name("Japan"), "asia");
        assert_eq!(region_of_country_name("Nigeria"), "africa");
        assert_eq!(region_of_country_name("Australia"), "oceania");
        assert_eq!(region_of_country_name("us"), "northamerica");
        assert_eq!(region_of_country_name("Atlantis"), "other");
        assert_eq!(region_of_country_name("  "), "");
        assert!(!region_matches("asia", region_of_country_name("")));
        assert!(region_matches("other", region_of_country_name("Atlantis")));
    }

    /// 上游总数放在不同层级时都要能取到（缺失则返回 None，交给「保守总数」）。
    #[test]
    fn reads_page_total_variants() {
        assert_eq!(
            page_total(&serde_json::json!({"cams": {"totalCount": 321}})),
            Some(321)
        );
        assert_eq!(
            page_total(&serde_json::json!({"cams": {"total": 654}})),
            Some(654)
        );
        assert_eq!(page_total(&serde_json::json!({"totalCount": 7})), Some(7));
        assert_eq!(
            page_total(&serde_json::json!({"cams": {"nodes": []}})),
            None
        );
    }
}
