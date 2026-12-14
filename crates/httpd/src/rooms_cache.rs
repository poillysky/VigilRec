//! 房间列表微缓存：同参数短时间内重复打开，不再打上游。
//!
//! 房间列表是「打开弹窗 / 切回标签页」就会重发的请求。这里只做 **3 秒**的
//! 瞬时防抖：吸收同一弹窗内的重复渲染/双击，语义缓存（TTL + 单飞 + 失败退旧）
//! 统一由平台适配器的 `adapters::list_cache::ListCache` 负责。两层都做长 TTL
//! 会让「手动刷新后仍看到上一份」的延迟叠加，违背「准第一」。
//!
//! 只缓存**无关键字**的整页结果，键是 `(platform, tab, limit, offset)`。
//!
//! 有意不做的两件事：
//!
//! - **single-flight**：并发两次未命中最多重复打一次上游，底层 ListCache 已
//!   单飞，这里不重复实现。
//! - **缓存关键字搜索**：搜索要跨页回溯（[`crate::room_search`]），结果与
//!   扫描页数强相关，缓存它只会让「刷新后搜不到刚开播的人」。
//!
//! 规模：`limit` 1..=120 × 任意 `offset` 的组合是无界的，所以条目数到
//! [`MAX_ENTRIES`] 就整表清空重来——列表缓存丢掉只是下次多打一次上游。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// 瞬时防抖窗口（语义缓存交给平台适配器的 `ListCache`）。
pub const TTL: Duration = Duration::from_secs(3);

/// 条目上限（到顶整表清空，不做逐条 LRU）。
pub const MAX_ENTRIES: usize = 64;

/// 一页房间列表：`(本页条目, 上游总数)`。
pub type Page<T> = (Vec<T>, u64);

/// 缓存键：同一组查询参数才复用。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    /// 平台 id（小写）。
    pub platform: String,
    /// 分类标签。
    pub tab: String,
    /// 单页条数。
    pub limit: u32,
    /// 上游偏移。
    pub offset: u32,
    /// 平台私有的额外维度（当前只有 Stripchat 用：`sort|tag`；其它平台为空串）。
    pub variant: String,
}

impl Key {
    /// 构造一个缓存键（对外字段一律按接入层归一化后的值传）。
    #[must_use]
    pub fn new(platform: &str, tab: &str, limit: u32, offset: u32) -> Self {
        Self {
            platform: platform.to_string(),
            tab: tab.to_string(),
            limit,
            offset,
            variant: String::new(),
        }
    }

    /// 追加平台私有维度（`sort|tag`）；空串等于不区分。
    #[must_use]
    pub fn with_variant(mut self, variant: &str) -> Self {
        self.variant = variant.to_string();
        self
    }
}

/// 带 TTL 的房间列表缓存。
#[derive(Debug)]
pub struct RoomsCache<T> {
    entries: Mutex<HashMap<Key, Entry<T>>>,
}

#[derive(Debug)]
struct Entry<T> {
    value: T,
    expires: Instant,
}

impl<T> Default for RoomsCache<T> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<T: Clone> RoomsCache<T> {
    /// 新建空缓存。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 取一条未过期的缓存值（过期条目顺手清掉）。
    #[must_use]
    pub fn get(&self, key: &Key) -> Option<T> {
        let now = vigilrec_config::clock::mono();
        let mut map = self.entries.lock();
        match map.get(key) {
            Some(e) if e.expires > now => Some(e.value.clone()),
            Some(_) => {
                map.remove(key);
                None
            }
            None => None,
        }
    }

    /// 写入一条缓存；到上限先整表清空（见模块注释的规模说明）。
    pub fn put(&self, key: Key, value: T) {
        let mut map = self.entries.lock();
        if map.len() >= MAX_ENTRIES {
            map.clear();
        }
        map.insert(
            key,
            Entry {
                value,
                expires: vigilrec_config::clock::mono() + TTL,
            },
        );
    }

    /// 当前条目数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }
}

/// 命中直接返回缓存；未命中调 `fetch` 回源并回填；`refresh` 为真时强制回源。
///
/// **只回填成功结果**：上游报错不缓存，避免一次抖动被钉住几秒。
pub async fn cached<T, E, F, Fut>(
    cache: &RoomsCache<T>,
    key: Key,
    refresh: bool,
    fetch: F,
) -> Result<T, E>
where
    T: Clone,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    if !refresh {
        if let Some(hit) = cache.get(&key) {
            return Ok(hit);
        }
    }
    let value = fetch().await?;
    cache.put(key, value.clone());
    Ok(value)
}

/// `refresh=1` / `refresh=true` → 绕过缓存（前端「手动刷新」用）。
#[must_use]
pub fn wants_refresh(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim),
        Some(s) if s == "1" || s.eq_ignore_ascii_case("true")
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 假上游：只记账，返回固定一页。
    async fn fake_fetch(calls: &AtomicUsize) -> Result<Page<u32>, ()> {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok((vec![1, 2, 3], 99))
    }

    #[tokio::test]
    async fn second_call_hits_cache_and_refresh_bypasses() {
        let cache = RoomsCache::new();
        let calls = AtomicUsize::new(0);
        let key = Key::new("stripchat", "girls", 99, 0);

        let a = cached(&cache, key.clone(), false, || fake_fetch(&calls))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // 同键第二次：走缓存，不再打上游。
        let b = cached(&cache, key.clone(), false, || fake_fetch(&calls))
            .await
            .unwrap();
        assert_eq!(a, b);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "第二次必须命中缓存");

        // refresh 绕过缓存并回填。
        let _ = cached(&cache, key.clone(), true, || fake_fetch(&calls))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "refresh 必须回源");

        // 键里任一维不同 → 各自回源。
        let _ = cached(
            &cache,
            Key::new("stripchat", "girls", 99, 120),
            false,
            || fake_fetch(&calls),
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn upstream_error_is_not_cached() {
        let cache: RoomsCache<Page<u32>> = RoomsCache::new();
        let calls = AtomicUsize::new(0);
        let key = Key::new("chaturbate", "all", 60, 0);

        let err = cached(&cache, key.clone(), false, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err::<Page<u32>, &str>("上游 502")
        })
        .await;
        assert!(err.is_err());
        assert!(cache.is_empty(), "失败不缓存");

        // 下一次仍然要回源（不会被上一条错误钉住）。
        let _ = cached(&cache, key, false, || fake_fetch(&calls)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn overflow_clears_instead_of_growing() {
        let cache: RoomsCache<Page<u32>> = RoomsCache::new();
        for i in 0..MAX_ENTRIES as u32 {
            cache.put(Key::new("p", "t", 1, i), (Vec::new(), u64::from(i)));
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        cache.put(Key::new("p", "t", 1, MAX_ENTRIES as u32), (Vec::new(), 0));
        assert_eq!(cache.len(), 1, "到上限整表清空重来");
    }

    #[test]
    fn refresh_flags() {
        assert!(wants_refresh(Some("1")));
        assert!(wants_refresh(Some("true")));
        assert!(wants_refresh(Some(" TRUE ")));
        assert!(!wants_refresh(Some("0")));
        assert!(!wants_refresh(None));
    }
}
