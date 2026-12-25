use crate::adapter::AdapterCtx;
use crate::adapters::baoyu::{Baoyu, BaoyuRoom};
use crate::adapters::fc2::{Fc2, FC2_ROOM_LIMIT_MAX};
use crate::adapters::stripchat::{Stripchat, STRIPCHAT_ROOM_LIMIT_MAX};
use crate::adapters::{duocai, RoomSummary};
use crate::add_model::{add_model_for, CandidatePage, CandidateQuery, CandidateRoom, PagingMode};
use crate::error::SourceError;
use crate::types::RoomRef;

const MAX_SEARCH_PAGES: u32 = 10;

/// 统一候选查询（方式一搜索 / 方式二列表共用）。
pub async fn candidates(
    ctx: &AdapterCtx,
    platform: &str,
    query: &CandidateQuery,
) -> Result<CandidatePage, SourceError> {
    let sel = &query.selectors;
    let keyword = query.q.trim().to_lowercase();
    let raw_q = query.q.trim();
    let limit = query.limit.max(1);
    let offset = query.offset;

    let model = add_model_for(platform)
        .ok_or_else(|| SourceError::Unsupported(format!("未知平台：{platform}")))?;
    let Some(spec) = model.candidate else {
        if !model.search.resolve_only {
            return Err(SourceError::Unsupported(format!(
                "平台 {platform} 不提供候选列表"
            )));
        }
        return resolve_single(ctx, platform, &query.q).await;
    };

    let page = match platform {
        "stripchat" => {
            let tab = sel.get("tab").map(String::as_str).unwrap_or("girls");
            let lim = limit.min(STRIPCHAT_ROOM_LIMIT_MAX);
            let (items, total) = if keyword.is_empty() {
                let (rooms, total) =
                    Stripchat::list_rooms(ctx, tab, "stripRanking", "", lim, offset).await?;
                (
                    rooms.iter().map(|r| map_stripchat(platform, r)).collect(),
                    total,
                )
            } else {
                let page_size = lim.max(1);
                let kw = keyword.clone();
                let (rooms, total) = collect_matches(
                    &keyword,
                    lim,
                    offset,
                    page_size,
                    move |r: &crate::adapters::stripchat::StripchatRoom, _| {
                        r.username.to_lowercase().contains(&kw)
                    },
                    |p| {
                        let tab = tab.to_string();
                        async move {
                            Stripchat::list_rooms(
                                ctx,
                                &tab,
                                "stripRanking",
                                "",
                                page_size,
                                p.saturating_mul(page_size),
                            )
                            .await
                        }
                    },
                )
                .await?;
                if rooms.is_empty() && !keyword.is_empty() {
                    // 在线列表搜不到：按输入精确复核离线/隐藏主播（实测 username
                    // `476952`：broadcasts 404 但 `user-ids` 有 id，在线列表永远搜不到）。
                    // 命中补成一条离线候选，添加后保持监控等待开播。
                    if let Ok(Some((uname, is_live, cover))) =
                        crate::adapters::stripchat::lookup_candidate(ctx, raw_q).await
                    {
                        let url =
                            format!("{}/{}", crate::adapters::stripchat::sc_ref_host(ctx), uname);
                        let item = CandidateRoom {
                            key: uname.clone(),
                            platform: platform.to_string(),
                            url,
                            name: uname,
                            title: String::new(),
                            cover,
                            online: is_live,
                            viewers: 0,
                            adult: false,
                            promoted: false,
                            badges: Vec::new(),
                        };
                        return Ok(CandidatePage {
                            items: vec![item],
                            total: 1,
                            next_offset: None,
                            has_more: false,
                        });
                    }
                }
                (
                    rooms.iter().map(|r| map_stripchat(platform, r)).collect(),
                    total,
                )
            };
            finish_page(items, total, offset, spec.paging)
        }
        "fc2" => {
            let tab = sel.get("tab").map(String::as_str).unwrap_or("all");
            let lim = limit.min(FC2_ROOM_LIMIT_MAX);
            let (items, total) = if keyword.is_empty() {
                let (rooms, total) = Fc2::list_rooms(ctx, tab, lim, offset).await?;
                (rooms.iter().map(|r| map_fc2(platform, r)).collect(), total)
            } else {
                let page_size = lim.max(1);
                let kw = keyword.clone();
                let (rooms, total) = collect_matches(
                    &keyword,
                    lim,
                    offset,
                    page_size,
                    move |r: &crate::adapters::fc2::Fc2Room, _| {
                        r.name.to_lowercase().contains(&kw) || r.title.to_lowercase().contains(&kw)
                    },
                    |p| {
                        let tab = tab.to_string();
                        async move {
                            Fc2::list_rooms(ctx, &tab, page_size, p.saturating_mul(page_size)).await
                        }
                    },
                )
                .await?;
                (rooms.iter().map(|r| map_fc2(platform, r)).collect(), total)
            };
            finish_page(items, total, offset, spec.paging)
        }
        "pandatv" | "soop" => {
            let tab = compose_nsfw_tab(platform, sel);
            let adult = sel.get("adult").map(String::as_str).unwrap_or("all");
            let needs_filter = !keyword.is_empty() || (adult != "all" && !adult.is_empty());
            let (rooms, total) = if !needs_filter {
                fetch_list(ctx, platform, &tab, limit, offset).await?
            } else {
                let page_size = limit.max(1);
                let kw = keyword.clone();
                collect_matches(
                    &keyword,
                    limit,
                    offset,
                    page_size,
                    move |r: &RoomSummary, _| {
                        let kw_ok = kw.is_empty()
                            || r.name.to_lowercase().contains(&kw)
                            || r.title.to_lowercase().contains(&kw);
                        let adult_ok = match adult {
                            "adult" => r.adult,
                            "normal" => !r.adult,
                            _ => true,
                        };
                        kw_ok && adult_ok
                    },
                    |p| {
                        let tab = tab.clone();
                        async move {
                            fetch_list(ctx, platform, &tab, page_size, p.saturating_mul(page_size))
                                .await
                        }
                    },
                )
                .await?
            };
            let items = rooms
                .iter()
                .map(|r| map_room_summary(platform, r))
                .collect();
            finish_page(items, total, offset, spec.paging)
        }
        "bigo" => {
            let tab = sel.get("tab").map(String::as_str).unwrap_or("ALL");
            let rooms = crate::adapters::bigo::Bigo::list_rooms(ctx, tab).await?;
            let items: Vec<CandidateRoom> = rooms
                .iter()
                .filter(|r| {
                    keyword.is_empty()
                        || r.name.to_lowercase().contains(&keyword)
                        || r.title.to_lowercase().contains(&keyword)
                })
                .map(|r| map_bigo(platform, r))
                .collect();
            let total = items.len() as u64;
            finish_page(items, total, 0, PagingMode::None)
        }
        "baoyu" | "duocai" => {
            let sub_raw = sel.get("sub").map(String::as_str).unwrap_or("");
            let sub: i64 = sub_raw
                .parse()
                .map_err(|_| SourceError::Unsupported(format!("子平台必须是数字 ID：{sub_raw}")))?;
            let rooms = if platform == "baoyu" {
                Baoyu::sub_rooms(ctx, sub, raw_q).await?
            } else {
                duocai::DuoCai::sub_rooms(ctx, sub, raw_q).await?
            };
            let items = rooms.iter().map(|r| map_baoyu(platform, sub, r)).collect();
            let total = rooms.len() as u64;
            finish_page(items, total, 0, PagingMode::None)
        }
        _ => {
            return Err(SourceError::Unsupported(format!(
                "平台 {platform} 暂未接入统一候选源"
            )))
        }
    };
    Ok(page)
}

/// 无列表能力平台（douyin/generic）把单行输入解析成单个候选。
pub async fn resolve_single(
    ctx: &AdapterCtx,
    platform: &str,
    input: &str,
) -> Result<CandidatePage, SourceError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(SourceError::Unsupported("请输入主播 ID 或房间链接".into()));
    }
    let adapter = crate::registry::AdapterRegistry::builtin()
        .for_platform(platform)
        .ok_or_else(|| SourceError::Unsupported(format!("未知平台：{platform}")))?;
    let roomref = RoomRef {
        platform,
        url: input,
        name: "",
    };
    let (name, title, cover, online) = match adapter.probe(ctx, &roomref).await {
        Ok(p) => {
            let online = p.live();
            (
                if p.streamer.trim().is_empty() {
                    input.to_string()
                } else {
                    p.streamer.clone()
                },
                p.title.clone(),
                p.cover.filter(|c| !c.is_empty()),
                online,
            )
        }
        Err(_) => (input.to_string(), String::new(), None, false),
    };
    let item = CandidateRoom {
        key: input.to_string(),
        platform: platform.to_string(),
        url: input.to_string(),
        name,
        title,
        cover,
        online,
        viewers: 0,
        adult: false,
        promoted: false,
        badges: Vec::new(),
    };
    Ok(CandidatePage {
        items: vec![item],
        total: 1,
        next_offset: None,
        has_more: false,
    })
}

async fn fetch_list(
    ctx: &AdapterCtx,
    platform: &str,
    tab: &str,
    limit: u32,
    offset: u32,
) -> Result<(Vec<RoomSummary>, u64), SourceError> {
    match platform {
        "pandatv" => crate::adapters::pandatv::PandaTv::list_rooms(ctx, tab, limit, offset).await,
        "soop" => crate::adapters::soop::Soop::list_rooms(ctx, tab, limit, offset).await,
        _ => Err(SourceError::Unsupported(format!(
            "平台 {platform} 不提供在线房间列表"
        ))),
    }
}

/// 跨页回溯收集匹配条目（offset 语义 = 已展示的匹配条数）。
async fn collect_matches<T, F, Fut>(
    keyword: &str,
    limit: u32,
    offset: u32,
    page_size: u32,
    matches: impl Fn(&T, &str) -> bool,
    fetch_page: F,
) -> Result<(Vec<T>, u64), SourceError>
where
    T: Clone,
    F: Fn(u32) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<T>, u64), SourceError>>,
{
    let want = offset.saturating_add(limit) as usize;
    let page_size = page_size.max(1);
    let mut found: Vec<T> = Vec::new();
    for page in 0..MAX_SEARCH_PAGES {
        let (items, total) = fetch_page(page).await?;
        let short = (items.len() as u32) < page_size;
        for item in items {
            if matches(&item, keyword) {
                found.push(item);
            }
        }
        if found.len() >= want || short {
            break;
        }
        if (page as u64 + 1) * page_size as u64 >= total {
            break;
        }
    }
    let total = found.len() as u64;
    let start = (offset as usize).min(found.len());
    let end = want.min(found.len());
    Ok((found[start..end].to_vec(), total))
}

fn finish_page(
    items: Vec<CandidateRoom>,
    total: u64,
    offset: u32,
    paging: PagingMode,
) -> CandidatePage {
    let next_offset = match paging {
        PagingMode::Offset => {
            let consumed = offset.saturating_add(items.len() as u32);
            ((consumed as u64) < total).then_some(consumed)
        }
        PagingMode::None => None,
    };
    CandidatePage {
        items,
        total,
        has_more: next_offset.is_some(),
        next_offset,
    }
}

fn compose_nsfw_tab(platform: &str, sel: &std::collections::BTreeMap<String, String>) -> String {
    let tab = sel.get("tab").map(String::as_str).unwrap_or("all");
    let sort = sel.get("sort").map(String::as_str).unwrap_or("");
    if matches!(platform, "pandatv" | "soop") && !sort.is_empty() {
        format!("{tab}:{sort}")
    } else {
        tab.to_string()
    }
}

fn map_room_summary(platform: &str, r: &RoomSummary) -> CandidateRoom {
    CandidateRoom {
        key: r.id.clone(),
        platform: platform.to_string(),
        url: r.url.clone(),
        name: r.name.clone(),
        title: r.title.clone(),
        cover: r.cover.clone().filter(|c| !c.is_empty()),
        online: r.online,
        viewers: r.viewers,
        adult: r.adult,
        promoted: r.promoted,
        badges: Vec::new(),
    }
}

fn map_stripchat(platform: &str, r: &crate::adapters::stripchat::StripchatRoom) -> CandidateRoom {
    let cover = if !r.cover.is_empty() {
        r.cover.clone()
    } else {
        r.avatar.clone()
    };
    CandidateRoom {
        key: r.username.clone(),
        platform: platform.to_string(),
        url: r.url.clone(),
        name: r.username.clone(),
        title: r.status.clone(),
        cover: (!cover.is_empty()).then_some(cover),
        online: r.online,
        viewers: r.viewers,
        adult: false,
        promoted: false,
        badges: Vec::new(),
    }
}

fn map_fc2(platform: &str, r: &crate::adapters::fc2::Fc2Room) -> CandidateRoom {
    CandidateRoom {
        key: r.id.clone(),
        platform: platform.to_string(),
        url: r.url.clone(),
        name: r.name.clone(),
        title: r.title.clone(),
        cover: (!r.cover.is_empty()).then(|| r.cover.clone()),
        online: r.online,
        viewers: r.viewers,
        adult: r.adult,
        promoted: false,
        badges: Vec::new(),
    }
}

fn map_bigo(platform: &str, r: &crate::adapters::bigo::BigoRoom) -> CandidateRoom {
    CandidateRoom {
        key: r.room_id.to_string(),
        platform: platform.to_string(),
        url: format!("https://www.bigo.tv/{}", r.room_id),
        name: r.name.clone(),
        title: r.title.clone(),
        cover: (!r.cover.is_empty()).then(|| r.cover.clone()),
        online: r.online,
        viewers: r.viewers,
        adult: false,
        promoted: false,
        badges: Vec::new(),
    }
}

fn map_baoyu(platform: &str, sub: i64, r: &BaoyuRoom) -> CandidateRoom {
    let mut badges = Vec::new();
    if let Some((label, tone)) = room_type_badge(r.room_type) {
        badges.push(crate::add_model::CandidateBadge {
            kind: "room_type".into(),
            label: label.into(),
            tone: tone.into(),
        });
    }
    if r.paid {
        let label = match r.pay_type {
            2 => "按场",
            4 => "按分钟",
            _ => "付费",
        };
        badges.push(crate::add_model::CandidateBadge {
            kind: "paid".into(),
            label: label.into(),
            tone: "amber".into(),
        });
    }
    if r.in_pk {
        badges.push(crate::add_model::CandidateBadge {
            kind: "pk".into(),
            label: "PK".into(),
            tone: "violet".into(),
        });
    }
    CandidateRoom {
        key: r.room_id.to_string(),
        platform: platform.to_string(),
        url: format!("{sub}/{}", r.room_id),
        name: r.name.clone(),
        title: r.title.clone(),
        cover: (!r.cover.is_empty()).then(|| r.cover.clone()),
        online: r.online,
        viewers: r.viewers.max(0) as u64,
        adult: false,
        promoted: false,
        badges,
    }
}

fn room_type_badge(room_type: i64) -> Option<(&'static str, &'static str)> {
    match room_type {
        1 => Some(("门票", "amber")),
        2 => Some(("计时", "sky")),
        3 => Some(("密码", "violet")),
        4 => Some(("等级", "rose")),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn compose_tab_matches_platform_syntax() {
        let mut sel = std::collections::BTreeMap::new();
        sel.insert("tab".to_string(), "realtime".to_string());
        sel.insert("sort".to_string(), "viewcount".to_string());
        assert_eq!(compose_nsfw_tab("pandatv", &sel), "realtime:viewcount");
        assert_eq!(compose_nsfw_tab("soop", &sel), "realtime:viewcount");
    }
}
