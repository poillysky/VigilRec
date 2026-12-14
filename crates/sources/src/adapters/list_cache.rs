//! 在线房间列表的统一缓存与刷新策略（**准第一，快第二**）。
//!
//! 所有提供列表的平台（chaturbate / cam4 / camsoda / amateurtv / pandatv /
//! soop / duocai）都走同一条取数路径，不再各写一套 TTL：
//!
//! 1. **新鲜**（`age <= ttl`）→ 直接返回，零上游请求；
//! 2. **过期**（含进程启动时从磁盘恢复的快照）→ **先回源**，成功就用新数据；
//! 3. **回源失败** → 只有 `age <= max_stale`（默认 30 分钟）的旧快照才兜底，
//!    比这更旧的宁可报错——「打开列表看到几小时前的数据」比「加载失败」更糟；
//! 4. **同 key 并发单飞**：只有第一个请求回源，其余等它（分片锁，不随 key 增长）；
//! 5. 错误**不缓存**：下次请求继续回源。
//!
//! 平台只需要提供「怎么拉一页/一份列表」，缓存粒度由 key 决定：
//! 服务端分页的平台 key 带 `page/offset`，本地过滤的平台 key 是原始页。

use std::collections::HashMap;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use crate::error::SourceError;

/// 过期列表回源失败时的兜底上限：更旧的快照宁可直接报错（准第一）。
pub(crate) const MAX_STALE: Duration = Duration::from_secs(30 * 60);

/// 单飞锁分片数：固定大小，不随 key 数量增长；不同 key 偶尔共用一把锁只
/// 影响并发度，不影响正确性。
const GATES: usize = 32;

struct Entry<T> {
    value: T,
    /// 写入/恢复时已经过的时长（磁盘恢复由文件 mtime 推算；正常写入为 0）。
    known_age: Duration,
    /// 本进程写入时刻，用来在 `known_age` 上继续累计。
    stored_at: Instant,
}

impl<T> Entry<T> {
    fn age(&self) -> Duration {
        self.known_age.saturating_add(self.stored_at.elapsed())
    }
}

/// 通用列表缓存（见模块文档）。
pub(crate) struct ListCache<T> {
    ttl: Duration,
    max_stale: Duration,
    data: tokio::sync::Mutex<HashMap<String, Entry<T>>>,
    gates: Box<[tokio::sync::Mutex<()>]>,
}

impl<T> ListCache<T> {
    /// `ttl`：新鲜窗口；`max_stale`：回源失败时旧快照的可兜底上限。
    pub(crate) fn new(ttl: Duration, max_stale: Duration) -> Self {
        Self {
            ttl,
            max_stale,
            data: tokio::sync::Mutex::new(HashMap::new()),
            gates: (0..GATES)
                .map(|_| tokio::sync::Mutex::new(()))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        }
    }

    fn gate(&self, key: &str) -> &tokio::sync::Mutex<()> {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        &self.gates[(h.finish() as usize) % self.gates.len()]
    }
}

impl<T: Clone + Send + 'static> ListCache<T> {
    /// 命中新鲜窗口（不检查是否过期）。
    pub(crate) async fn fresh(&self, key: &str) -> Option<T> {
        let g = self.data.lock().await;
        let e = g.get(key)?;
        (e.age() <= self.ttl).then(|| e.value.clone())
    }

    /// 任意快照（含过期与磁盘恢复），只用于「房间数」这类展示，不参与取数。
    pub(crate) async fn peek(&self, key: &str) -> Option<T> {
        let g = self.data.lock().await;
        g.get(key).map(|e| e.value.clone())
    }

    /// 直接写入新鲜值（平台自己刚拉到数据时用）。
    pub(crate) async fn put(&self, key: &str, value: T) {
        self.data.lock().await.insert(
            key.to_string(),
            Entry {
                value,
                known_age: Duration::ZERO,
                stored_at: vigilrec_config::clock::mono(),
            },
        );
    }

    /// 从磁盘快照恢复：`age` 是快照已经过了多久（由文件 mtime 推算），
    /// 一律按过期处理——只用于回源失败兜底。
    pub(crate) async fn seed(&self, key: &str, value: T, age: Duration) {
        self.data.lock().await.insert(
            key.to_string(),
            Entry {
                value,
                known_age: age,
                stored_at: vigilrec_config::clock::mono(),
            },
        );
    }

    /// 导出全部快照（落盘用）。
    pub(crate) async fn snapshot(&self) -> HashMap<String, T> {
        let g = self.data.lock().await;
        g.iter()
            .map(|(k, e)| (k.clone(), e.value.clone()))
            .collect()
    }

    /// 清空（登录态变化后丢弃旧口径的列表）。
    pub(crate) async fn clear(&self) {
        self.data.lock().await.clear();
    }

    /// 取一份列表：新鲜直读；过期先回源（准）；回源失败才退回仍在
    /// `max_stale` 内的旧快照（快）。同 key 并发请求共享一次回源。
    pub(crate) async fn get_or_load<F, Fut>(&self, key: &str, fetch: F) -> Result<T, SourceError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, SourceError>>,
    {
        if let Some(v) = self.fresh(key).await {
            return Ok(v);
        }
        let gate = self.gate(key);
        let _guard = gate.lock().await;
        // 双检：等锁期间可能已被别的请求刷新。
        if let Some(v) = self.fresh(key).await {
            return Ok(v);
        }
        match fetch().await {
            Ok(v) => {
                self.put(key, v.clone()).await;
                Ok(v)
            }
            Err(e) => {
                let stale = {
                    let g = self.data.lock().await;
                    g.get(key)
                        .filter(|entry| entry.age() <= self.max_stale)
                        .map(|entry| entry.value.clone())
                };
                match stale {
                    Some(v) => {
                        tracing::warn!(key, error = %e, "列表回源失败，退回旧快照");
                        Ok(v)
                    }
                    None => Err(e),
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn short() -> Duration {
        Duration::from_millis(30)
    }

    #[tokio::test]
    async fn fresh_hit_skips_upstream() {
        let c: ListCache<u32> = ListCache::new(Duration::from_secs(60), MAX_STALE);
        let calls = Arc::new(AtomicUsize::new(0));
        let n = calls.clone();
        assert_eq!(
            c.get_or_load("k", || async move {
                n.fetch_add(1, Ordering::SeqCst);
                Ok(1)
            })
            .await
            .unwrap(),
            1
        );
        let n = calls.clone();
        assert_eq!(
            c.get_or_load("k", || async move {
                n.fetch_add(1, Ordering::SeqCst);
                Ok(2)
            })
            .await
            .unwrap(),
            1
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn expired_reloads_upstream() {
        let c: ListCache<u32> = ListCache::new(short(), MAX_STALE);
        c.get_or_load("k", || async { Ok(1) }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        // 过期必须回源（准第一）。
        assert_eq!(c.get_or_load("k", || async { Ok(2) }).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn failure_falls_back_to_old_within_max_stale() {
        let c: ListCache<u32> = ListCache::new(short(), MAX_STALE);
        c.get_or_load("k", || async { Ok(7) }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let got = c
            .get_or_load("k", || async { Err(SourceError::Upstream("boom".into())) })
            .await;
        assert_eq!(got.unwrap(), 7);
    }

    #[tokio::test]
    async fn failure_over_max_stale_reports_error() {
        let c: ListCache<u32> = ListCache::new(short(), Duration::from_millis(1));
        c.get_or_load("k", || async { Ok(7) }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let got = c
            .get_or_load("k", || async { Err(SourceError::Upstream("boom".into())) })
            .await;
        assert!(got.is_err(), "超过 max_stale 不能返回旧数据");
    }

    #[tokio::test]
    async fn seeded_snapshot_uses_real_age() {
        let c: ListCache<u32> = ListCache::new(Duration::from_secs(60), MAX_STALE);
        // 快照据实只有 5s 前：算新鲜，无需回源。
        c.seed("k", 9, Duration::from_secs(5)).await;
        assert_eq!(c.get_or_load("k", || async { Ok(10) }).await.unwrap(), 9);
        // 快照 10 分钟前：必须回源。
        c.seed("k", 9, Duration::from_secs(600)).await;
        assert_eq!(c.get_or_load("k", || async { Ok(10) }).await.unwrap(), 10);
        assert_eq!(c.fresh("k").await, Some(10));
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_fetch() {
        let c: Arc<ListCache<u32>> = Arc::new(ListCache::new(short(), MAX_STALE));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let c = c.clone();
            let n = calls.clone();
            tasks.push(tokio::spawn(async move {
                c.get_or_load("same", || async move {
                    n.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Ok(5)
                })
                .await
            }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap().unwrap(), 5);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "同 key 必须单飞");
    }
}
