//! 凭据预热（C4）：抓一次「引导页/引导接口」，从响应里抠出凭据（cookie/token），
//! 带 TTL 缓存，失效时重取。
//!
//! 这是抖音 `ttwid` 那套「抓首页 → 缓存 → 过期重取 → 解析失败清缓存重试」的
//! 通用化。同类需求在多个平台反复出现（各家都有「先拿一个匿名 cookie/token 才能
//! 调业务接口」的前置），所以判定规则不该在适配器里各写一遍。
//!
//! 与 [`crate::token`] 的区别：
//! - `TokenManager` 管的是**登录态**（有账号、会顶号、要落盘、要退避）；
//! - 本模块管的是**匿名预热凭据**（无账号、可随时重取、丢了没损失），
//!   所以只放内存、不加退避——失败了下次调用再抓就是了。
//!
//! 单飞：`get_or_refresh` 持 `tokio::Mutex` 跨越抓取 `await`，并发调用只会
//! 真抓一次，其余等它写完直接读缓存（与 `TokenManager` 同一套做法）。

use std::future::Future;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

/// 一份进程内预热凭据缓存。
///
/// 用 `const fn new` 构造，可直接放 `static`：
///
/// ```ignore
/// static TTWID: WarmupCredential = WarmupCredential::new(Duration::from_secs(7200));
/// ```
pub struct WarmupCredential {
    ttl: Duration,
    state: Mutex<State>,
}

struct State {
    value: String,
    /// `None` = 从未取到过。
    expires_at: Option<Instant>,
}

impl WarmupCredential {
    /// `ttl` 是取到之后的有效期。
    pub const fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            state: Mutex::const_new(State {
                value: String::new(),
                expires_at: None,
            }),
        }
    }

    /// 只看缓存，不触发抓取；已过期或未取到返回 `None`。
    pub async fn peek(&self) -> Option<String> {
        let st = self.state.lock().await;
        usable(&st).map(str::to_string)
    }

    /// 取可用值；缺失/过期则调用 `fetch` 抓一次并写入缓存。
    ///
    /// `fetch` 返回 `None`/空串视为抓取失败：不写缓存、不推进过期时刻，
    /// 直接返回 `None` 让调用方按「拿不到凭据」降级。失败不做退避——
    /// 匿名凭据重取代价低，退避反而会让下一个正常请求也拿不到。
    pub async fn get_or_refresh<F, Fut>(&self, fetch: F) -> Option<String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<String>>,
    {
        let mut st = self.state.lock().await;
        // 单飞：拿锁后再查一次，等锁期间别人可能已经抓好了。
        if let Some(v) = usable(&st) {
            return Some(v.to_string());
        }
        let fetched = fetch().await?;
        let fetched = fetched.trim();
        if fetched.is_empty() {
            return None;
        }
        st.value = fetched.to_string();
        st.expires_at = Some(vigilrec_config::clock::mono() + self.ttl);
        Some(st.value.clone())
    }

    /// 主动失效（响应异常、怀疑凭据过期时调用），下次 `get_or_refresh` 强制重取。
    pub async fn invalidate(&self) {
        let mut st = self.state.lock().await;
        st.value.clear();
        st.expires_at = None;
    }
}

fn usable(st: &State) -> Option<&str> {
    if st.value.is_empty() {
        return None;
    }
    match st.expires_at {
        Some(exp) if vigilrec_config::clock::mono() < exp => Some(&st.value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn fetches_once_then_uses_cache() {
        let cred = WarmupCredential::new(Duration::from_secs(60));
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let v = cred
            .get_or_refresh(|| {
                let c = c.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Some("ttwid=abc".to_string())
                }
            })
            .await;
        assert_eq!(v.as_deref(), Some("ttwid=abc"));

        let c = calls.clone();
        let v2 = cred
            .get_or_refresh(|| async move {
                c.fetch_add(1, Ordering::SeqCst);
                Some("should-not-run".to_string())
            })
            .await;
        assert_eq!(v2.as_deref(), Some("ttwid=abc"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn empty_fetch_is_failure_and_not_cached() {
        let cred = WarmupCredential::new(Duration::from_secs(60));
        assert!(cred.get_or_refresh(|| async { None }).await.is_none());
        assert!(cred.peek().await.is_none());
        // 失败不写缓存，下次还能再抓。
        let v = cred
            .get_or_refresh(|| async { Some("ok".to_string()) })
            .await;
        assert_eq!(v.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn invalidate_forces_refetch() {
        let cred = WarmupCredential::new(Duration::from_secs(60));
        let _ = cred
            .get_or_refresh(|| async { Some("first".to_string()) })
            .await;
        cred.invalidate().await;
        assert!(cred.peek().await.is_none());
        let v = cred
            .get_or_refresh(|| async { Some("second".to_string()) })
            .await;
        assert_eq!(v.as_deref(), Some("second"));
    }

    #[tokio::test]
    async fn expired_value_is_refetched() {
        let cred = WarmupCredential::new(Duration::from_millis(0));
        let _ = cred
            .get_or_refresh(|| async { Some("old".to_string()) })
            .await;
        // ttl=0：立刻过期。
        assert!(cred.peek().await.is_none());
        let v = cred
            .get_or_refresh(|| async { Some("new".to_string()) })
            .await;
        assert_eq!(v.as_deref(), Some("new"));
    }
}
