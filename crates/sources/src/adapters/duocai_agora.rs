//! 多彩自签 Agora token —— 用多彩自己的游客身份（9875），不借鲍鱼 identity。
//!
//! **身份完全持久化**：登录一次后把身份落地 `data/secrets/duocai_identity.json`，
//! 重启/跨小时都优先复用磁盘身份，**不因时间惰性重登、不主动替换**；唯有真正
//! 用该身份签 Agora token 被服务器拒绝时才重登一次并覆写磁盘（被拒才换，自救）。
//!
//! 这样「游客登录」长期有效：进程重启、隔天、隔周都读同一份磁盘身份，避免反复
//! 登录把多彩服务端的会话顶掉。

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use crate::error::SourceError;
use crate::kiwi::{duocai_guest_login, Cred, DuocaiIdentity, Signer};

const SIGN_TIMEOUT: Duration = Duration::from_secs(12);

/// 磁盘持久化身份文件（相对项目 data/secrets，与鲍鱼 identity 分开，互不覆盖）。
fn identity_file() -> PathBuf {
    let base = std::env::var("VIGILREC_DUOCAI_IDENTITY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "data/secrets/duocai_identity.json".to_string());
    PathBuf::from(base)
}

fn now_ms() -> i64 {
    vigilrec_config::clock::wall_ms().max(0)
}

/// 落盘结构。
#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedIdentity {
    jwt: String,
    apns: String,
    user_id: String,
    fetched_ms: i64,
}

impl PersistedIdentity {
    fn into_identity(self) -> DuocaiIdentity {
        DuocaiIdentity {
            jwt: self.jwt,
            apns: self.apns,
            user_id: self.user_id,
        }
    }
}

fn load_disk() -> Option<DuocaiIdentity> {
    let path = identity_file();
    let raw = std::fs::read_to_string(&path).ok()?;
    let p: PersistedIdentity = serde_json::from_str(&raw).ok()?;
    if p.jwt.trim().is_empty() {
        return None;
    }
    Some(p.into_identity())
}

fn save_disk(id: &DuocaiIdentity) -> Result<(), SourceError> {
    let path = identity_file();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let p = PersistedIdentity {
        jwt: id.jwt.clone(),
        apns: id.apns.clone(),
        user_id: id.user_id.clone(),
        fetched_ms: now_ms(),
    };
    let json = serde_json::to_string_pretty(&p)
        .map_err(|e| SourceError::Upstream(format!("多彩身份序列化失败: {e}")))?;
    std::fs::write(&path, json)
        .map_err(|e| SourceError::Upstream(format!("多彩身份落盘失败 {path:?}: {e}")))?;
    // 权限收紧（尽力而为）。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 进程内缓存（避免每次签名都读盘/加锁重登）。
static MEM: Mutex<Option<DuocaiIdentity>> = Mutex::new(None);

/// 取当前多彩身份：内存 → 磁盘 → （都没有才）新登录一次并落盘。
///
/// **不按时间失效**：只要磁盘里有 jwt 就直接用。
fn identity() -> Result<DuocaiIdentity, SourceError> {
    {
        let g = MEM.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = g.as_ref() {
            return Ok(id.clone());
        }
    }
    // 磁盘持久身份优先。
    if let Some(id) = load_disk() {
        let mut g = MEM.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(id.clone());
        return Ok(id);
    }
    // 首次：真登录并落盘。
    let id = duocai_guest_login(SIGN_TIMEOUT)
        .map_err(|e| SourceError::Auth(format!("多彩游客登录失败: {e}")))?;
    save_disk(&id)?;
    let mut g = MEM.lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(id.clone());
    Ok(id)
}

/// 强制重登一次并覆写磁盘（仅在被服务器拒绝后调用）。
fn relogin() -> Result<DuocaiIdentity, SourceError> {
    let id = duocai_guest_login(SIGN_TIMEOUT)
        .map_err(|e| SourceError::Auth(format!("多彩游客登录失败: {e}")))?;
    save_disk(&id)?;
    let mut g = MEM.lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(id.clone());
    Ok(id)
}

fn do_sign(id: &DuocaiIdentity, channel: &str, uid: &str) -> Result<Cred, SourceError> {
    let use_uid = if uid.trim().is_empty() {
        if id.user_id.trim().is_empty() {
            crate::kiwi::DUOCAI_DEFAULT_UID.to_string()
        } else {
            id.user_id.clone()
        }
    } else {
        uid.to_string()
    };
    let identity = crate::kiwi::Identity {
        jwt: id.jwt.clone(),
        apns: id.apns.clone(),
        user_id: id.user_id.clone(),
    };
    let signer = Signer::new(identity, SIGN_TIMEOUT);
    signer
        .sign(channel, &use_uid)
        .map_err(|e| SourceError::Upstream(format!("多彩 Agora 签发失败: {e}")))
}

// ==================== Agora token 缓存（进房提速） ====================
//
// 多彩签 token 每次都要走 9875 WS 全握手（bootstrap→login/init→generate），
// 比鲍鱼的 `sign_cached` 慢很多。这里加一层「channel|uid → Cred」缓存：
// 命中直接返回，跳过整个握手；TTL 保守取 5 小时（Agora 官方 007e 默认 24h，
// 留余量防服务端更短）。同时落盘，进程重启后仍命中。

const TOKEN_TTL_MS: i64 = 5 * 60 * 60 * 1000;

/// token 落盘文件：与身份同目录（data/secrets/duocai_agora_tokens.json）。
fn token_cache_file() -> PathBuf {
    let mut p = identity_file();
    p.pop();
    p.push("duocai_agora_tokens.json");
    p
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct CachedToken {
    cred: Cred,
    expire_ms: i64,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct TokenDisk {
    #[serde(default)]
    entries: std::collections::HashMap<String, CachedToken>,
}

#[derive(Default)]
struct TokenCacheState {
    loaded: bool,
    entries: std::collections::HashMap<String, CachedToken>,
}

fn token_cache() -> &'static Mutex<TokenCacheState> {
    static C: std::sync::OnceLock<Mutex<TokenCacheState>> = std::sync::OnceLock::new();
    C.get_or_init(|| Mutex::new(TokenCacheState::default()))
}

fn token_key(channel: &str, uid: &str) -> String {
    format!("{channel}|{uid}")
}

fn token_cache_load(g: &mut TokenCacheState) {
    if g.loaded {
        return;
    }
    g.loaded = true;
    let Ok(raw) = std::fs::read_to_string(token_cache_file()) else {
        return;
    };
    let Ok(disk) = serde_json::from_str::<TokenDisk>(&raw) else {
        return;
    };
    g.entries = disk.entries;
}

fn token_cache_get(channel: &str, uid: &str) -> Option<Cred> {
    let key = token_key(channel, uid);
    let mut g = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    token_cache_load(&mut g);
    let now = now_ms();
    match g.entries.get(&key) {
        Some(t) if t.expire_ms > now => Some(t.cred.clone()),
        _ => None,
    }
}

fn token_cache_put(channel: &str, uid: &str, cred: &Cred) {
    let key = token_key(channel, uid);
    let mut g = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    token_cache_load(&mut g);
    g.entries.insert(
        key,
        CachedToken {
            cred: cred.clone(),
            expire_ms: now_ms() + TOKEN_TTL_MS,
        },
    );
    // 落盘（尽力而为）。
    let disk = TokenDisk {
        entries: g.entries.clone(),
    };
    if let Ok(json) = serde_json::to_string(&disk) {
        let path = token_cache_file();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = write_private(&path, json.as_bytes());
    }
}

/// 以 0600 写敏感文件（Unix）；其他平台退回普通写。
///
/// token 缓存含可进房的凭据，必须避免同机其他用户读取（常见 umask 会得到 0644）。
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        // 已存在的文件不会被 mode 改权限，显式收一次。
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        f.write_all(data)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)
    }
}

/// 为某 channel 签一张多彩自己的 007e Agora token。
///
/// 持久身份优先；若用持久身份签名失败（服务端拒绝旧 JWT），自动重登一次再签。
pub fn sign_duocai_agora(channel: &str, uid: &str) -> Result<Cred, SourceError> {
    if channel.is_empty() {
        return Err(SourceError::Upstream("多彩 Agora channel 为空".into()));
    }
    // 先用该 channel 的缓存 token（跳过 9875 WS 握手，进房显著提速）。
    if let Some(cred) = token_cache_get(channel, uid) {
        tracing::debug!(channel, "多彩 agora token 命中缓存");
        return Ok(cred);
    }
    let id = identity()?;
    let cred = match do_sign(&id, channel, uid) {
        Ok(c) => c,
        Err(first) => {
            // 持久身份被拒：重登一次（覆写磁盘）再试。仍失败才把错误抛出去。
            let fresh = relogin()?;
            do_sign(&fresh, channel, uid).map_err(|second| {
                SourceError::Upstream(format!(
                    "多彩 Agora 签发失败（重登后仍失败）: first={first}; second={second}"
                ))
            })?
        }
    };
    token_cache_put(channel, uid, &cred);
    Ok(cred)
}

/// 强制用多彩身份登录一次并覆写磁盘（「游客登录」按钮语义：刷新持久身份）。
pub fn ensure_login(_timeout: Duration) -> Result<DuocaiIdentity, SourceError> {
    relogin()
}

/// 当前持久身份状态（不发网络请求）：(是否有身份, 过期时刻毫秒)。
/// 持久身份无主动过期，`expires_at_ms` 返回 0 表示「长期有效」。
pub fn identity_state() -> (bool, i64) {
    {
        let g = MEM.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_some() {
            return (true, 0);
        }
    }
    if load_disk().is_some() {
        return (true, 0);
    }
    (false, 0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn empty_channel_rejected() {
        assert!(sign_duocai_agora("", "").is_err());
    }

    const APNS_TEST: &str = "apns";

    /// env 是进程级全局量，两个用例若并行会互相污染 → 合并成一个顺序用例。
    #[test]
    fn disk_roundtrip_and_state() {
        let path = std::env::temp_dir().join(format!("dc_{}.json", std::process::id()));
        std::env::set_var("VIGILREC_DUOCAI_IDENTITY", &path);
        let id = DuocaiIdentity {
            jwt: "eyJ4.eyJ5.eyJ6.sig".into(),
            apns: APNS_TEST.into(),
            user_id: "123".into(),
        };
        save_disk(&id).unwrap();
        let loaded = load_disk().expect("should load");
        assert_eq!(loaded.jwt, id.jwt);
        assert_eq!(loaded.apns, APNS_TEST);
        let (ok, exp) = identity_state();
        assert!(ok);
        assert_eq!(exp, 0);
        let _ = std::fs::remove_file(&path);
        std::env::remove_var("VIGILREC_DUOCAI_IDENTITY");
    }
}
