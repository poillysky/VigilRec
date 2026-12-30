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

use rand::rngs::OsRng;
use rand::RngCore;

use crate::error::SourceError;
use crate::kiwi::{
    device_by_apns, duocai_account_login, duocai_guest_login_with_uuid, env_device_uuid,
    normalize_mobile, parse_login_reply, sms_vcode_send, Cred, DuocaiIdentity,
};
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

/// 本机持久设备号文件（与身份文件同目录）：系统初始化时生成一次随机 UUID，
/// 之后永久复用，避免不同实例共用设备池身份或每次登录变新身份。
fn device_uuid_file() -> PathBuf {
    identity_file().with_file_name("duocai_device_uuid.txt")
}

fn read_persisted_device_uuid() -> Option<String> {
    let s = std::fs::read_to_string(device_uuid_file()).ok()?;
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn save_persisted_device_uuid(uuid: &str) {
    let path = device_uuid_file();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::write(&path, format!("{uuid}\n")) {
        tracing::warn!(path = %path.display(), error = %e, "多彩持久设备号写入失败（重启后可能重新生成）");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
}

/// 生成 RFC4122 v4 UUID（小写带横线，对齐 App `flutter.deviceUUID` 形态）。
fn gen_uuid_v4() -> String {
    let mut b = [0u8; 16];
    OsRng.fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// 本机固定设备号：首次初始化生成随机 UUID 并落盘；已存在则永久复用。
///
/// 旧版本升级迁移：若尚无设备号文件但已有 `duocai_identity.json`，沿用其 `device_uuid`
/// （或按 apns 反查设备池补齐）并固化到设备号文件，保证现有登录身份不断档。
pub fn persisted_device_uuid() -> String {
    if let Some(u) = read_persisted_device_uuid() {
        return u;
    }
    let migrated = load_disk().and_then(|id| {
        if !id.device_uuid.trim().is_empty() {
            Some(id.device_uuid)
        } else {
            device_by_apns(&id.apns).map(|d| d.uuid.to_string())
        }
    });
    let uuid = migrated.unwrap_or_else(gen_uuid_v4);
    save_persisted_device_uuid(&uuid);
    uuid
}

/// 当前有效设备 UUID：先确保本机持久设备号已初始化（首次随机生成/旧身份迁移固化），
/// 再由 `DUOCAI_DEVICE_UUID` 显式覆盖优先。
fn effective_device_uuid() -> String {
    let base = persisted_device_uuid();
    env_device_uuid().unwrap_or(base)
}

/// 落盘结构。
#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedIdentity {
    jwt: String,
    apns: String,
    user_id: String,
    #[serde(default)]
    biz_token: String,
    /// `guest` / `member`；旧文件缺省按游客身份处理。
    #[serde(default = "default_kind")]
    kind: String,
    /// 登录所用 deviceUUID（旧文件缺省空，加载时按 apns 反查设备池补齐）。
    #[serde(default)]
    device_uuid: String,
    /// 账号手机号（11 位；游客/旧文件为空）。
    #[serde(default)]
    mobile: String,
    fetched_ms: i64,
}

fn default_kind() -> String {
    "guest".to_string()
}

impl PersistedIdentity {
    fn into_identity(self) -> DuocaiIdentity {
        DuocaiIdentity {
            jwt: self.jwt,
            apns: self.apns,
            user_id: self.user_id,
            biz_token: self.biz_token,
            kind: self.kind,
            device_uuid: self.device_uuid,
            mobile: self.mobile,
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
    let mut id = p.into_identity();
    if id.device_uuid.trim().is_empty() {
        if let Some(dev) = device_by_apns(&id.apns) {
            id.device_uuid = dev.uuid.to_string();
        }
    }
    Some(id)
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
        biz_token: id.biz_token.clone(),
        kind: id.kind.clone(),
        device_uuid: id.device_uuid.clone(),
        mobile: id.mobile.clone(),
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
    persist_in_mem(id);
    Ok(())
}

fn persist_in_mem(id: &DuocaiIdentity) {
    *MEM.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
}

/// 用指定 deviceUUID 做一次游客登录并落盘（apns 由 `apns_for(uuid)` 动态计算，内存同步）。
fn guest_login_on(uuid: &str) -> Result<DuocaiIdentity, SourceError> {
    let id = duocai_guest_login_with_uuid(uuid, SIGN_TIMEOUT)
        .map_err(|e| SourceError::Auth(format!("多彩游客登录失败: {e}")))?;
    save_disk(&id)?;
    persist_in_mem(&id);
    Ok(id)
}

/// 重登/续登用的 deviceUUID：`DUOCAI_DEVICE_UUID` 显式覆盖优先，否则用本机固定设备号
/// （首次初始化随机生成并持久化，后续不再变化；同 uuid 绑定同一 uid）。
fn current_device_uuid() -> String {
    effective_device_uuid()
}

/// 取当前多彩身份：内存 → 磁盘 → （都没有才）新登录一次并落盘。
///
/// **不按时间失效**：只要磁盘里有 jwt 就直接用。
/// 有效设备号 = `DUOCAI_DEVICE_UUID` 显式覆盖或本机持久设备号；若与持久身份的
/// `device_uuid` 不一致，自动按有效设备号重新游客登录并覆盖身份。
/// 公开给 `bins/duocai-biz` 等调试工具复用同一份持久身份。
pub fn identity() -> Result<DuocaiIdentity, SourceError> {
    let target_uuid = effective_device_uuid();
    let cached = {
        let g = MEM.lock().unwrap_or_else(|e| e.into_inner());
        g.clone()
    };
    if let Some(id) = cached {
        if id.device_uuid != target_uuid {
            return guest_login_on(&target_uuid);
        }
        return Ok(id);
    }
    // 磁盘持久身份优先。
    if let Some(id) = load_disk() {
        if id.device_uuid != target_uuid {
            return guest_login_on(&target_uuid);
        }
        let mut g = MEM.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(id.clone());
        return Ok(id);
    }
    // 首次：真登录并落盘（本机固定设备号 / DUOCAI_DEVICE_UUID 覆盖）。
    guest_login_on(&target_uuid)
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

/// 手动「换新机」：生成全新随机设备号，用新设备号做一次游客登录，成功后固化新设备号
/// 并覆写持久身份；失败则保持原设备号与身份不变。
pub fn rotate_device() -> Result<DuocaiIdentity, SourceError> {
    let mut uuid = gen_uuid_v4();
    let cur = read_persisted_device_uuid();
    while cur.as_deref() == Some(uuid.as_str()) {
        uuid = gen_uuid_v4();
    }
    let id = duocai_guest_login_with_uuid(&uuid, SIGN_TIMEOUT)
        .map_err(|e| SourceError::Auth(format!("多彩换新机登录失败: {e}")))?;
    save_persisted_device_uuid(&uuid);
    save_disk(&id)?;
    persist_in_mem(&id);
    Ok(id)
}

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
    // 保持与原身份同一设备 uuid（动态设备也能续登）。
    let uuid = current_device_uuid();
    let id = guest_login_on(&uuid)?;
    let mut at = LAST_RELOGIN.lock().unwrap_or_else(|e| e.into_inner());
    *at = Some(vigilrec_config::clock::mono());
    Ok(id)
}

/// 当前持久身份的账号手机号（无身份/游客/旧文件为空）。不发网络请求。
pub fn identity_mobile() -> Option<String> {
    let cur = {
        let g = MEM.lock().unwrap_or_else(|e| e.into_inner());
        g.clone()
    }
    .or_else(load_disk)?;
    if cur.mobile.trim().is_empty() {
        None
    } else {
        Some(cur.mobile)
    }
}

/// 当前持久身份类型（`member` / `guest`）；无身份返回 None。不发网络请求。
pub fn identity_kind() -> Option<String> {
    let cur = {
        let g = MEM.lock().unwrap_or_else(|e| e.into_inner());
        g.clone()
    }
    .or_else(load_disk)?;
    if cur.kind.is_empty() {
        Some("guest".to_string())
    } else {
        Some(cur.kind)
    }
}

/// 发短信验证码：用当前持久身份（同设备对）的 jwt/apns 打 `/login/sms_vcode_create`。
pub fn send_sms_code(mobile: &str) -> Result<(), SourceError> {
    let id = identity()?;
    let raw = sms_vcode_send(mobile, &id.jwt, &id.apns, SIGN_TIMEOUT)
        .map_err(|e| SourceError::Auth(format!("多彩发码失败: {e}")))?;
    if raw.is_empty() {
        return Err(SourceError::Auth("多彩发码无响应（解密失败）".into()));
    }
    if let Some(r) = parse_login_reply(&raw) {
        if let Some(code) = r.error {
            if code != 0 {
                return Err(SourceError::Auth(format!("多彩发码被拒 error={code}")));
            }
        }
    }
    Ok(())
}

/// 账号验证码登录：同设备对（当前身份的 jwt/apns/biz_token）打 `/login/mobile`，
/// 成功后把账号身份（kind=member、新 jwt/biz_token/uid）覆写落盘并更新内存缓存。
pub fn login_account(mobile: &str, code: &str) -> Result<DuocaiIdentity, SourceError> {
    let mut cur = identity()?;
    // `/login/mobile` 的 f16 必须回传「本次游客会话」的业务 token；若当前是账号身份
    // 或旧身份缺 biz_token，先在同一设备强制游客登录一次，避免切换账号时携带旧
    // member 的 biz_token 导致服务端拒绝/串号。
    if cur.kind != "guest" || cur.biz_token.is_empty() {
        let uuid = if cur.device_uuid.trim().is_empty() {
            current_device_uuid()
        } else {
            cur.device_uuid.clone()
        };
        cur = guest_login_on(&uuid)?;
    }
    let (mut id, _reply) = duocai_account_login(
        mobile,
        code,
        &cur.jwt,
        &cur.apns,
        &cur.biz_token,
        SIGN_TIMEOUT,
    )
    .map_err(|e| SourceError::Auth(format!("多彩账号登录失败: {e}")))?;
    if id.device_uuid.trim().is_empty() {
        id.device_uuid = cur.device_uuid.clone();
    }
    if id.mobile.trim().is_empty() {
        id.mobile = normalize_mobile(mobile);
    }
    save_disk(&id)?;
    persist_in_mem(&id);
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
    // 首次触达多彩状态时完成设备号初始化（旧身份迁移或随机生成并固化）。
    let _ = persisted_device_uuid();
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
            biz_token: "biz".into(),
            kind: "member".into(),
            device_uuid: "uuid-1".into(),
            mobile: "19205268671".into(),
        };
        save_disk(&id).unwrap();
        let loaded = load_disk().expect("should load");
        assert_eq!(loaded.jwt, id.jwt);
        assert_eq!(loaded.apns, APNS_TEST);
        assert_eq!(loaded.biz_token, "biz");
        assert_eq!(loaded.kind, "member");
        assert_eq!(loaded.device_uuid, "uuid-1");
        assert_eq!(loaded.mobile, "19205268671");
        let (ok, exp) = identity_state();
        assert!(ok);
        assert_eq!(exp, 0);
        let _ = std::fs::remove_file(&path);
        std::env::remove_var("VIGILREC_DUOCAI_IDENTITY");
    }
}
