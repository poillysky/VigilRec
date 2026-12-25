//! 多彩自签 Agora token —— 用多彩自己的游客身份，不借鲍鱼 identity。
//!
//! 身份登录走 9875；房间列表与 token 签发走多彩 9648 `/go/ws/chat`
//! （对齐参考项目 `go_ws_client.py`）。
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
use crate::kiwi::{duocai_guest_login, Cred, DuocaiIdentity};
use crate::types::{ProxyLeg, WebRtcPlan};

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

/// 把身份写入磁盘并更新内存缓存（命令行登录工具落盘用，后续 `identity()` 直接复用）。
pub fn persist_identity(id: &DuocaiIdentity) -> Result<(), SourceError> {
    save_disk(id)?;
    *MEM.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
    Ok(())
}

/// 取当前多彩身份：内存 → 磁盘 → （都没有才）新登录一次并落盘。
///
/// **不按时间失效**：只要磁盘里有 jwt 就直接用。
/// 公开给 `bins/duocai-biz` 等调试工具复用同一份持久身份。
pub fn identity() -> Result<DuocaiIdentity, SourceError> {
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

/// 两次「强制重登」的最小间隔。
///
/// 实测：短时间连续打游客登录会被服务端节流，随后**所有业务接口一律
/// `500 internal error`**（约 45s 后才恢复）。列表/搜索失败重试恰好是
/// 「一失败就重登」的形态，没有闸门时一次抖动就会连打多次登录、把 403 放大成
/// 全链路 500。成功重登后的 60s 内再有重登请求，直接复用当前内存身份。
const RELOGIN_MIN_INTERVAL: Duration = Duration::from_secs(60);

static LAST_RELOGIN: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// 串行化 `relogin`：冷却判断与真登录之间若放锁，并发的调用方会同时看到
/// 「不在冷却」→ 一起打游客登录（惊群）→ 服务端节流 45s 全链路 500。
static RELOGIN_GATE: Mutex<()> = Mutex::new(());

/// 强制重登一次并覆写磁盘（仅在被服务器拒绝后调用；60s 内复用当前身份）。
pub fn relogin() -> Result<DuocaiIdentity, SourceError> {
    let _gate = RELOGIN_GATE.lock().unwrap_or_else(|e| e.into_inner());
    {
        let at = LAST_RELOGIN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = *at {
            if at.elapsed() < RELOGIN_MIN_INTERVAL {
                let g = MEM.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(id) = g.as_ref() {
                    return Ok(id.clone());
                }
            }
        }
    }
    let id = duocai_guest_login(SIGN_TIMEOUT)
        .map_err(|e| SourceError::Auth(format!("多彩游客登录失败: {e}")))?;
    save_disk(&id)?;
    {
        let mut g = MEM.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(id.clone());
    }
    let mut at = LAST_RELOGIN.lock().unwrap_or_else(|e| e.into_inner());
    *at = Some(vigilrec_config::clock::mono());
    Ok(id)
}

/// 为某 channel 签一张多彩自己的 007e Agora token。
///
/// **与半糖共用同一套签发实现**：`kiwi::sign_cached`（统一缓存 `agora_token.json`、
/// 9648 kiwi_go 节点池候选优先 → 9875 兜底，TTL 24h）。多彩多一层「持久身份被拒 →
/// 重登一次（覆写磁盘）再签」（`relogin`）。
pub fn sign_duocai_agora(channel: &str, uid: &str) -> Result<Cred, SourceError> {
    if channel.is_empty() {
        return Err(SourceError::Upstream("多彩 Agora channel 为空".into()));
    }
    let id_file = identity_file().to_string_lossy().into_owned();
    // 统一缓存命中直接返回（`sign_cached` 内部先查缓存）。
    match crate::kiwi::sign_cached(&id_file, SIGN_TIMEOUT, channel, uid) {
        Ok(c) => Ok(c),
        Err(first) => {
            // 只有服务端明确拒绝身份（401/403/Forbidden/LoginInit）才重登换身份；
            // 网络/超时等瞬时失败直接返回，不把抖动放大成换新游客身份。
            if !first.is_identity_rejected() {
                return Err(SourceError::Upstream(format!(
                    "多彩 Agora 签发失败: {first}"
                )));
            }
            // 持久身份被拒：重登一次（覆写磁盘）再签（sign_cached 内部 9648→9875）。
            let _fresh = relogin()?;
            // 先清掉已失效缓存：否则 sign_cached 命中 24h TTL 的旧 entry，重登白做。
            crate::kiwi::invalidate_cached(&id_file, channel, uid);
            crate::kiwi::sign_cached(&id_file, SIGN_TIMEOUT, channel, uid).map_err(|second| {
                SourceError::Upstream(format!(
                    "多彩 Agora 签发失败（重登后仍失败）: first={first}; second={second}"
                ))
            })
        }
    }
}

/// 签一个 channel 并组装 `WebRtcPlan`——半糖(449) 与多彩 `resolve` 的唯一实现。
///
/// 两个平台的 Agora 凭据走同一套 kiwi 签发，`WebRtcPlan` 的组装规则也只留这一份：
/// - 永远现场签（`uid` 传空，由 kiwi 身份 `user_id` 顶）：不再有 `config.agora`
///   的 app_id/token/uid 覆盖（适配器读 `cfg.agora.*` 违反红线 R8）；
/// - `uid` 非纯数字（UUID 等）走字符串身份（`uid=0`、原文进 `uid_str`），与
///   通用 Agora URL 解析同一判据；
/// - 信令一律直连：实测直连 AP 四域名可达，走 api 腿代理反而受代理出口抖动连累。
pub async fn sign_web_rtc_plan(channel: &str) -> Result<WebRtcPlan, SourceError> {
    let ch = channel.to_string();
    let cred = tokio::task::spawn_blocking(move || sign_duocai_agora(&ch, ""))
        .await
        .map_err(|e| SourceError::Upstream(format!("Agora 签发任务失败: {e}")))??;
    web_rtc_plan(cred)
}

/// `Cred` → `WebRtcPlan`（`sign_web_rtc_plan` 的纯函数部分）。
pub fn web_rtc_plan(cred: Cred) -> Result<WebRtcPlan, SourceError> {
    if cred.app_id.trim().is_empty() {
        return Err(SourceError::Upstream("Agora 签发未返回 appid".into()));
    }
    let uid_str = cred.uid.trim().to_string();
    let parsed_uid = uid_str.parse::<u64>().ok();
    let string_uid = !uid_str.is_empty() && parsed_uid.is_none();
    if string_uid {
        tracing::warn!(channel = %cred.channel, "Agora uid 非数字，按字符串身份进房");
    }
    Ok(WebRtcPlan {
        app_id: cred.app_id,
        channel: cred.channel,
        token: cred.token,
        uid: parsed_uid.unwrap_or(0),
        uid_str,
        string_uid,
        proxy: ProxyLeg::Direct,
    })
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

    #[test]
    fn web_rtc_plan_derives_string_uid_and_direct_leg() {
        let numeric = Cred {
            app_id: "app".into(),
            channel: "ch".into(),
            uid: "42".into(),
            token: "007e".into(),
        };
        let p = web_rtc_plan(numeric).unwrap();
        assert_eq!(p.app_id, "app");
        assert_eq!(p.channel, "ch");
        assert_eq!(p.token, "007e");
        assert_eq!(p.uid, 42);
        assert_eq!(p.uid_str, "42");
        assert!(!p.string_uid);
        assert_eq!(p.proxy, ProxyLeg::Direct);

        let uuid = Cred {
            app_id: "app".into(),
            channel: "ch".into(),
            uid: "0a1b-uuid".into(),
            token: "007e".into(),
        };
        let q = web_rtc_plan(uuid).unwrap();
        assert_eq!(q.uid, 0);
        assert_eq!(q.uid_str, "0a1b-uuid");
        assert!(q.string_uid);

        let empty_app = Cred {
            app_id: " ".into(),
            channel: "ch".into(),
            uid: "42".into(),
            token: "007e".into(),
        };
        assert!(web_rtc_plan(empty_app).is_err());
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
