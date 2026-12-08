//! 账号登录态管理器：**单属主 + 单飞 + 磁盘持久化**。
//!
//! 这是"反复登录会把前一个 token 顶掉"这类平台风控的通用解法，不是 baoyu
//! 专用代码：任何"登录一次、之后复用"的会员站都走同一套。
//!
//! ## 三条铁律（缺一条就会踩坑）
//!
//! 1. **单属主**：一个账号全局只有一个 `TokenManager` 槽位，所有调用方共享
//!    同一份内存态。多份副本 = 各自登录 = 互相顶号。
//! 2. **单飞（singleflight）**：刷新时持 `tokio::Mutex` 跨越登录 `await`。
//!    并发 10 个请求同时发现过期，只有第一个真去登录，其余等它写完直接读。
//! 3. **落盘 + 最小刷新间隔**：进程重启先读盘，未过期直接复用；即便 token
//!    刚被判过期，`min_refresh_interval` 内的重复刷新请求也直接返回上一个
//!    刚签发的 token——避免"连点两下就登两次"。
//!
//! ## 为什么刷新失败要退避
//!
//! 平台侧 1035（登录已失效）与 1003（频控）会交替出现。刷新失败后立刻重试
//! 只会加深风控，所以失败记 `retry_after`，退避期内直接返回旧 token 让上层
//! 走降级，而不是继续砸登录接口。
//!
//! 参考实现：
//! - `refs/bililive-go/src/live/internal/cookie.go`（cookie jar 持久化）
//! - `refs/streamget/streamget/platforms/base.py`（`new_cookies`/`new_token`
//!   随 `StreamData` 回传，由调用方回填）
//! - `refs/StripchatRecorder/backend/src/server/auth.rs`（session 单属主）

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// 默认最小刷新间隔：60s 内不重复登录。
///
/// 取值依据：多数会员站的风控窗口在 30s~2min，60s 既避开连点又不会让真实
/// 过期（通常 6h）被挡住。
pub const DEFAULT_MIN_REFRESH_MS: i64 = 60_000;

/// 默认刷新失败退避：120s。
pub const DEFAULT_FAIL_BACKOFF_MS: i64 = 120_000;

/// 当前 Unix 毫秒。
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 一份登录态。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenRecord {
    /// token 本体（含 `bearer ` 前缀时由平台自己规范，本模块不改写）。
    pub token: String,
    /// 过期时刻（Unix 毫秒）。0 = 不过期（由服务端决定寿命）。
    pub expires_at_ms: i64,
    /// 平台私有附加字段（会员标志、uid、cookie 串等）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<serde_json::Value>,
}

impl TokenRecord {
    pub fn new(token: impl Into<String>, expires_at_ms: i64) -> Self {
        Self {
            token: token.into(),
            expires_at_ms,
            extra: None,
        }
    }

    pub fn with_extra(mut self, extra: serde_json::Value) -> Self {
        self.extra = Some(extra);
        self
    }

    /// 是否可用：token 非空且（无过期时刻 或 未到期）。
    pub fn is_usable(&self, now: i64) -> bool {
        !self.token.is_empty() && (self.expires_at_ms <= 0 || now < self.expires_at_ms)
    }
}

/// 登录态错误。
#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    #[error("刷新失败: {0}")]
    Refresh(String),
    #[error("磁盘读写失败: {0}")]
    Io(String),
}

/// 刷新回调：由平台适配器提供真实登录动作。
pub type RefreshFn = Arc<
    dyn Fn() -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<TokenRecord, TokenError>> + Send>,
        > + Send
        + Sync,
>;

/// 一个账号的槽位（单属主实体）。
struct Slot {
    /// 跨登录 await 持锁 → 单飞。
    state: tokio::sync::Mutex<SlotState>,
}

struct SlotState {
    record: Option<TokenRecord>,
    /// 最近一次**尝试**刷新（成功或失败）的时刻。
    last_attempt_ms: i64,
    /// 退避截止时刻（失败后设置）。
    retry_after_ms: i64,
    /// 是否已从磁盘加载过（懒加载，避免每个槽位启动都碰盘）。
    loaded: bool,
}

/// 账号登录态管理器。
///
/// 一个进程一个实例（放 `OnceLock` 或 `Arc` 共享），按 `account` 键分槽。
pub struct TokenManager {
    dir: PathBuf,
    min_refresh_ms: i64,
    fail_backoff_ms: i64,
    slots: Mutex<HashMap<String, Arc<Slot>>>,
}

impl TokenManager {
    /// 以 `dir` 为持久化目录（通常 `data/tokens`）。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            min_refresh_ms: DEFAULT_MIN_REFRESH_MS,
            fail_backoff_ms: DEFAULT_FAIL_BACKOFF_MS,
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// 调整时间参数（测试与运维用）。
    pub fn with_timing(mut self, min_refresh_ms: i64, fail_backoff_ms: i64) -> Self {
        self.min_refresh_ms = min_refresh_ms.max(0);
        self.fail_backoff_ms = fail_backoff_ms.max(0);
        self
    }

    /// 持久化目录。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 文件名：账号名做安全化处理（只留字母数字与 `-_`），避免路径穿越。
    ///
    /// **连 `.` 一起替换**：保留 `.` 会让 `..` 序列存活（`../../etc/passwd`
    /// → `.._.._etc_passwd`），虽然 `join` 之后不再是路径分隔但文件名以 `..`
    /// 开头仍可被某些工具误读，且会生成隐藏文件。账号名是内部标识，替换成
    /// `_` 无信息损失（邮箱 `a@b.com` → `a_b_com`，仍唯一）。
    fn file_for(&self, account: &str) -> PathBuf {
        // ① 非 [A-Za-z0-9_-] 一律变 `_`；② 连续 `_` 折叠成一个；③ 掐掉首尾 `_`。
        // 折叠是为了可读性：`../../etc/passwd` → `etc_passwd`，而不是一串下划线。
        let mut safe = String::with_capacity(account.len());
        for c in account.chars() {
            let ok = c.is_ascii_alphanumeric() || c == '-' || c == '_';
            let ch = if ok { c } else { '_' };
            if ch == '_' && safe.ends_with('_') {
                continue;
            }
            safe.push(ch);
        }
        let safe = safe.trim_matches('_').to_string();
        let safe = if safe.is_empty() {
            "default".to_string()
        } else {
            safe
        };
        self.dir.join(format!("{safe}.json"))
    }

    fn slot(&self, account: &str) -> Arc<Slot> {
        let mut g = self.slots.lock();
        g.entry(account.to_string())
            .or_insert_with(|| {
                Arc::new(Slot {
                    state: tokio::sync::Mutex::new(SlotState {
                        record: None,
                        last_attempt_ms: 0,
                        retry_after_ms: 0,
                        loaded: false,
                    }),
                })
            })
            .clone()
    }

    /// 读盘（懒加载，只做一次）。
    async fn ensure_loaded(&self, account: &str, st: &mut SlotState) {
        if st.loaded {
            return;
        }
        st.loaded = true;
        if let Some(rec) = read_record(&self.file_for(account)) {
            st.record = Some(rec);
        }
    }

    /// 取可用 token；无可用则调用 `refresh` 登录。
    ///
    /// - `force=true`：即使本地未过期也刷新（但受 `min_refresh_ms` 约束，
    ///   刚刷新过就直接返回新的，不重复登录）。
    /// - 刷新失败：若本地还有未过期 token 就继续用它（fail-open），否则返回
    ///   `Err`。退避期内不再尝试。
    pub async fn get_or_refresh(
        &self,
        account: &str,
        force: bool,
        refresh: RefreshFn,
    ) -> Result<TokenRecord, TokenError> {
        let slot = self.slot(account);
        let mut st = slot.state.lock().await;
        self.ensure_loaded(account, &mut st).await;

        let now = now_ms();
        let recent = st.last_attempt_ms > 0 && now - st.last_attempt_ms < self.min_refresh_ms;

        if let Some(rec) = st.record.as_ref() {
            if !force && rec.is_usable(now) {
                return Ok(rec.clone());
            }
            // 刚登录过：不重复登录，直接用上一份（顶号风险 > 过期风险）
            if recent {
                return Ok(rec.clone());
            }
        }

        // 失败退避中：不再砸登录接口
        if now < st.retry_after_ms {
            return match st.record.as_ref() {
                Some(rec) if rec.is_usable(now) => Ok(rec.clone()),
                _ => Err(TokenError::Refresh(format!(
                    "退避中，{}ms 后重试",
                    st.retry_after_ms - now
                ))),
            };
        }

        st.last_attempt_ms = now;
        let result = refresh().await;
        match result {
            Ok(rec) => {
                st.retry_after_ms = 0;
                st.record = Some(rec.clone());
                // 落盘失败不阻断：内存态仍然有效，只是重启要重登
                let _ = write_record(&self.file_for(account), &rec);
                Ok(rec)
            }
            Err(e) => {
                st.retry_after_ms = now + self.fail_backoff_ms;
                match st.record.as_ref() {
                    Some(rec) if rec.is_usable(now) => Ok(rec.clone()),
                    _ => Err(e),
                }
            }
        }
    }

    /// 只看缓存，不触发刷新。
    pub async fn peek(&self, account: &str) -> Option<TokenRecord> {
        let slot = self.slot(account);
        let mut st = slot.state.lock().await;
        self.ensure_loaded(account, &mut st).await;
        st.record.clone()
    }

    /// 主动写入（例如服务端下发新 token 时回填，避免下次无谓登录）。
    pub async fn store(&self, account: &str, rec: TokenRecord) {
        let slot = self.slot(account);
        let mut st = slot.state.lock().await;
        st.loaded = true;
        st.last_attempt_ms = now_ms();
        st.retry_after_ms = 0;
        st.record = Some(rec.clone());
        let _ = write_record(&self.file_for(account), &rec);
    }

    /// 作废（服务端明确拒绝该 token 时调用，如 1035）。
    pub async fn invalidate(&self, account: &str) {
        let slot = self.slot(account);
        let mut st = slot.state.lock().await;
        st.loaded = true;
        st.record = None;
        // 清掉最小刷新间隔，允许立即重登（作废是明确的"必须换"信号）
        st.last_attempt_ms = 0;
        st.retry_after_ms = 0;
        let _ = std::fs::remove_file(self.file_for(account));
    }
}

fn read_record(path: &Path) -> Option<TokenRecord> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<TokenRecord>(&bytes).ok()
}

fn write_record(path: &Path, rec: &TokenRecord) -> Result<(), TokenError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| TokenError::Io(e.to_string()))?;
    }
    let bytes = serde_json::to_vec(rec).map_err(|e| TokenError::Io(e.to_string()))?;
    // 原子写：tmp → rename，进程被杀不会留下半个文件
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &bytes).map_err(|e| TokenError::Io(e.to_string()))?;
    restrict_permissions(&tmp);
    std::fs::rename(&tmp, path).map_err(|e| TokenError::Io(e.to_string()))?;
    restrict_permissions(path);
    Ok(())
}

/// 凭据文件必须 0600（`docs/3-专题/22-代理与网络穿透.md` §6）。
#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmpdir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "vigilrec-token-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn counter_refresh(n: Arc<AtomicUsize>, token: &'static str, ttl_ms: i64) -> RefreshFn {
        Arc::new(move || {
            let n = n.clone();
            Box::pin(async move {
                n.fetch_add(1, Ordering::SeqCst);
                // 模拟登录耗时，放大并发窗口
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                Ok(TokenRecord::new(token, now_ms() + ttl_ms))
            })
        })
    }

    /// 并发 8 个请求只允许登录 1 次（单飞）。
    #[tokio::test]
    async fn concurrent_callers_login_once() {
        let dir = tmpdir("single");
        let tm = Arc::new(TokenManager::new(&dir));
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh = counter_refresh(calls.clone(), "tok-A", 6 * 3_600_000);

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let tm = tm.clone();
            let refresh = refresh.clone();
            tasks.push(tokio::spawn(async move {
                tm.get_or_refresh("acc", false, refresh).await
            }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap().unwrap().token, "tok-A");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "并发必须单飞");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 未过期直接复用，不触发登录。
    #[tokio::test]
    async fn valid_token_is_reused() {
        let dir = tmpdir("reuse");
        let tm = TokenManager::new(&dir);
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh = counter_refresh(calls.clone(), "tok-A", 3_600_000);
        tm.get_or_refresh("acc", false, refresh.clone())
            .await
            .unwrap();
        tm.get_or_refresh("acc", false, refresh.clone())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 落盘后新实例（模拟进程重启）直接读盘，不重新登录。
    #[tokio::test]
    async fn persistence_survives_restart() {
        let dir = tmpdir("persist");
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh = counter_refresh(calls.clone(), "tok-A", 3_600_000);
        {
            let tm = TokenManager::new(&dir);
            tm.get_or_refresh("acc", false, refresh.clone())
                .await
                .unwrap();
        }
        // 新进程
        let tm2 = TokenManager::new(&dir);
        let rec = tm2
            .get_or_refresh("acc", false, refresh.clone())
            .await
            .unwrap();
        assert_eq!(rec.token, "tok-A");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "重启后不得重新登录");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 最小刷新间隔内 force 也不重复登录（防"连点两下登两次"顶号）。
    #[tokio::test]
    async fn min_refresh_interval_blocks_force() {
        let dir = tmpdir("minint");
        let tm = TokenManager::new(&dir).with_timing(60_000, 120_000);
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh = counter_refresh(calls.clone(), "tok-A", 3_600_000);
        tm.get_or_refresh("acc", false, refresh.clone())
            .await
            .unwrap();
        tm.get_or_refresh("acc", true, refresh.clone())
            .await
            .unwrap();
        tm.get_or_refresh("acc", true, refresh.clone())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 刷新失败但本地未过期 → fail-open 继续用旧 token，并进入退避。
    #[tokio::test]
    async fn refresh_failure_falls_back_to_valid_token() {
        let dir = tmpdir("failopen");
        let tm = TokenManager::new(&dir).with_timing(0, 120_000);
        let calls = Arc::new(AtomicUsize::new(0));
        let ok = counter_refresh(calls.clone(), "tok-A", 3_600_000);
        tm.get_or_refresh("acc", false, ok).await.unwrap();

        let calls2 = calls.clone();
        let bad: RefreshFn = Arc::new(move || {
            let n = calls2.clone();
            Box::pin(async move {
                n.fetch_add(1, Ordering::SeqCst);
                Err(TokenError::Refresh("1035".into()))
            })
        });
        // force 刷新失败 → 回落到仍有效的旧 token
        let rec = tm.get_or_refresh("acc", true, bad.clone()).await.unwrap();
        assert_eq!(rec.token, "tok-A");
        // 退避期内再调：不再尝试登录
        let before = calls.load(Ordering::SeqCst);
        let _ = tm.get_or_refresh("acc", true, bad).await;
        assert_eq!(calls.load(Ordering::SeqCst), before, "退避期内不得重试");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 无有效 token 且刷新失败 → 报错（不能返回空 token 让上层静默失败）。
    #[tokio::test]
    async fn refresh_failure_without_valid_token_errors() {
        let dir = tmpdir("failerr");
        let tm = TokenManager::new(&dir);
        let bad: RefreshFn =
            Arc::new(|| Box::pin(async { Err(TokenError::Refresh("network".into())) }));
        assert!(tm.get_or_refresh("acc", false, bad).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// invalidate 后立刻可重登（清掉最小刷新间隔）。
    #[tokio::test]
    async fn invalidate_allows_immediate_relogin() {
        let dir = tmpdir("inval");
        let tm = TokenManager::new(&dir);
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh = counter_refresh(calls.clone(), "tok-A", 3_600_000);
        tm.get_or_refresh("acc", false, refresh.clone())
            .await
            .unwrap();
        tm.invalidate("acc").await;
        tm.get_or_refresh("acc", false, refresh.clone())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 凭据文件必须 0600。
    #[cfg(unix)]
    #[tokio::test]
    async fn token_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmpdir("perm");
        let tm = TokenManager::new(&dir);
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh = counter_refresh(calls.clone(), "tok-A", 3_600_000);
        tm.get_or_refresh("acc", false, refresh).await.unwrap();
        let path = dir.join("acc.json");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "凭据文件必须 0600");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 账号名做安全化，不能穿越目录。
    #[test]
    fn account_name_is_sanitized() {
        let tm = TokenManager::new("/tmp/tokens");
        let p = tm.file_for("../../etc/passwd");
        assert_eq!(p.parent().unwrap(), Path::new("/tmp/tokens"));
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        assert!(!name.contains(".."), "文件名不得含 ..：{name}");
        assert!(!name.contains('/'), "文件名不得含 /：{name}");
        assert_eq!(name, "etc_passwd.json");
    }

    /// extra 字段往返保留（会员标志等平台私有信息）。
    #[tokio::test]
    async fn extra_roundtrips_through_disk() {
        let dir = tmpdir("extra");
        let rec = TokenRecord::new("tok", 0).with_extra(serde_json::json!({"member": true}));
        {
            let tm = TokenManager::new(&dir);
            tm.store("acc", rec).await;
        }
        let tm2 = TokenManager::new(&dir);
        let got = tm2.peek("acc").await.unwrap();
        assert_eq!(got.extra, Some(serde_json::json!({"member": true})));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 无过期时刻（0）= 永久可用。
    #[test]
    fn zero_expiry_is_permanent() {
        let r = TokenRecord::new("t", 0);
        assert!(r.is_usable(i64::MAX / 2));
        assert!(!TokenRecord::new("", 0).is_usable(0));
    }
}
