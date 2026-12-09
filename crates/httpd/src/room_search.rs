//! 在线房间列表的关键字搜索：上游没有搜索参数，只能按页回溯 + 本地过滤。
//!
//! 只在**当前页**过滤会让用户必须反复点「加载更多」才可能搜到目标房间，
//! 命中率随页数骤降。这里改为跨页扫描，并把 `offset` 语义定为「已展示的
//! **匹配**条数」——与前端续页时按展示条数推进一致，避免上游偏移与本地
//! 过滤后条数错位导致重叠/漏页。

use crate::error::ApiError;

/// 搜索时最多回溯的上游页数（防止一次搜索把上游打穿）。
pub const MAX_SEARCH_PAGES: u32 = 10;

/// 跨页收集匹配 `keyword` 的条目。
///
/// - `offset`：已展示的匹配条数（不是上游偏移）。
/// - `page_size`：每次向上游请求的条数（须与 `fetch_page` 内部一致）。
/// - `fetch_page(page)`：拉第 `page` 页（0 起），返回 `(本页条目, 上游总数)`。
///
/// 返回 `(本页匹配切片, 已扫描到的匹配总数)`。
pub async fn collect<T, F, Fut>(
    keyword: &str,
    limit: u32,
    offset: u32,
    page_size: u32,
    matches: impl Fn(&T, &str) -> bool,
    fetch_page: F,
) -> Result<(Vec<T>, u64), ApiError>
where
    T: Clone,
    F: Fn(u32) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<T>, u64), ApiError>>,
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
        // 已拉到上游尾部就停，别空转。
        if (page as u64 + 1) * page_size as u64 >= total {
            break;
        }
    }
    let total = found.len() as u64;
    let start = (offset as usize).min(found.len());
    let end = want.min(found.len());
    Ok((found[start..end].to_vec(), total))
}
