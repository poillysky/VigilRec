//! Agora token 签发器：本地 kiwi 游客身份走 9648（kiwi_go 节点池）签发 007e token。
//!
//! 对齐 `refs/girlcams/app/internal/kiwi/signer.go` 与 manager 侧的 token 缓存
//! （`data/secrets/agora_token.json`，24h TTL）。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::bootstrap::bootstrap_session;
use super::pb::{pb_int, pb_string, PbValue};
use super::ws::{endpoint_9648, KiwiEndpoint, WsClient};
use super::KiwiError;

/// Agora 真实 App ID。所有鲍鱼系 Agora 子平台共用。
pub const APP_ID: &str = "84437b2ceb75422ab1f7df9c2689241d";

const DEFAULT_TIMEOUT_SECS: u64 = 12;
const TOKEN_TTL_SECS: i64 = 24 * 3600;

/// kiwi 游客身份。三个字段缺一不可。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Identity {
    #[serde(default)]
    pub jwt: String,
    #[serde(default)]
    pub apns: String,
    #[serde(default)]
    pub user_id: String,
}

/// 签出的 Agora 频道凭据。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cred {
    #[serde(rename = "appid")]
    pub app_id: String,
    pub channel: String,
    pub uid: String,
    pub token: String,
}

/// 用本地 kiwi 游客身份签 Agora token（9648 主网关，节点池 kiwi_go 候选）。
pub struct Signer {
    identity: Identity,
    timeout: Duration,
}

impl Signer {
    pub fn new(identity: Identity, timeout: Duration) -> Self {
        let timeout = if timeout.is_zero() {
            Duration::from_secs(DEFAULT_TIMEOUT_SECS)
        } else {
            timeout
        };
        Self { identity, timeout }
    }

    /// 为 channel 签发 007e token；uid 为空时用身份里的 user_id。
    ///
    /// 只走 9648 主网关（节点池 kiwi_go gid==67 候选逐个试握手）。
    /// 2026-12-18 v38：9875 旧网关已删（长期超时）。
    pub fn sign(&self, channel: &str, uid: &str) -> Result<Cred, KiwiError> {
        self.sign_on(endpoint_9648(), channel, uid)
    }

    /// 在指定入口签发 token（9648 多彩 kiwi_go）。
    pub(crate) fn sign_on(
        &self,
        endpoint: KiwiEndpoint,
        channel: &str,
        uid: &str,
    ) -> Result<Cred, KiwiError> {
        if self.identity.jwt.is_empty()
            || self.identity.apns.is_empty()
            || self.identity.user_id.is_empty()
        {
            return Err(KiwiError::msg("kiwi 身份缺少 jwt/apns/user_id"));
        }
        if channel.is_empty() {
            return Err(KiwiError::msg("channel 为空"));
        }
        let uid = if uid.is_empty() {
            self.identity.user_id.as_str()
        } else {
            uid
        };

        let mut last: Option<KiwiError> = None;
        for _ in 0..2 {
            match self.generate(endpoint.clone(), channel, uid) {
                Ok(token) if token.starts_with("007e") => {
                    return Ok(Cred {
                        app_id: super::env_param("DUOCAI_AGORA_APP_ID", APP_ID),
                        channel: channel.to_string(),
                        uid: uid.to_string(),
                        token,
                    });
                }
                Ok(token) => {
                    last = Some(KiwiError::msg(format!(
                        "返回的 token 不是 007e 前缀: {}",
                        truncate(&token, 24)
                    )));
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| KiwiError::msg("签发失败")))
    }

    fn generate(
        &self,
        endpoint: KiwiEndpoint,
        channel: &str,
        uid: &str,
    ) -> Result<String, KiwiError> {
        let timeout = self.timeout;
        let t0 = vigilrec_config::clock::mono();
        let session = bootstrap_session(timeout)?;
        let t_boot = t0.elapsed();
        // 9648 走节点池动态节点（dns 名 kiwi_go）：候选逐个试握手（节点池轮换、
        // 常有个别节点不通）。
        let mut client = WsClient::connect_any(
            &self.identity.jwt,
            &session,
            endpoint.clone(),
            (timeout / 3).max(Duration::from_millis(800)),
        )?;
        let t_connect = t0.elapsed();

        // login/init 的 field1 是 apns 设备指纹；空值会让服务端进入未登录状态。
        let mut login_data = pb_string(1, &self.identity.apns);
        login_data.extend_from_slice(&pb_string(2, &self.identity.jwt));
        login_data.extend_from_slice(&pb_string(
            3,
            &super::env_param("DUOCAI_LOGIN_VER", endpoint.login_ver),
        ));
        client
            .request("/login/init", &login_data, 1, 3, timeout)
            .map_err(|e| KiwiError::msg(format!("login/init 失败: {e}")))?;
        let t_login = t0.elapsed();

        let uid_num: i64 = uid
            .parse()
            .map_err(|_| KiwiError::msg(format!("uid 必须是数字: {uid}")))?;
        let mut agora_data = pb_string(2, channel);
        agora_data.extend_from_slice(&pb_int(3, uid_num));
        let resp = client
            .request("/stream/generate_agora_token", &agora_data, 2, 3, timeout)
            .map_err(|e| KiwiError::msg(format!("generate_agora_token 失败: {e}")))?;
        tracing::info!(
            channel,
            bootstrap_ms = t_boot.as_millis(),
            connect_ms = t_connect.saturating_sub(t_boot).as_millis(),
            login_ms = t_login.saturating_sub(t_connect).as_millis(),
            generate_ms = t0.elapsed().saturating_sub(t_login).as_millis(),
            total_ms = t0.elapsed().as_millis(),
            "kiwi 签发 Agora token 完成"
        );

        let body = resp.get(&2).and_then(PbValue::as_bytes).unwrap_or_default();
        // 网关拒绝（401/403 等）回的是 JSON 文本而不是 protobuf：直接带出原文，
        // 让上层能识别「身份被拒」并触发重登（否则解析出 code=0 的假错误）。
        if body.first() == Some(&b'{') {
            return Err(KiwiError::msg(format!(
                "generate 接口错误 {}",
                String::from_utf8_lossy(&body[..body.len().min(200)])
            )));
        }
        let inner = super::pb::parse_proto(body);
        if let Some(token) = inner.get(&2).and_then(PbValue::as_bytes) {
            if !token.is_empty() {
                return String::from_utf8(token.to_vec())
                    .map_err(|e| KiwiError::msg(format!("token 不是合法 UTF-8: {e}")));
            }
        }
        // 失败时 body = {1: {1: business_code, 2: message}}
        let wrapper = super::pb::parse_proto(
            inner
                .get(&1)
                .and_then(PbValue::as_bytes)
                .unwrap_or_default(),
        );
        let code = wrapper.get(&1).and_then(PbValue::as_u64).unwrap_or(0);
        let msg = wrapper
            .get(&2)
            .and_then(PbValue::as_bytes)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        Err(KiwiError::msg(format!(
            "generate 返回 code={code} msg={}",
            truncate(&msg, 120)
        )))
    }
}

/// 从 JSON 文件读取身份。
pub fn load_identity(path: &Path) -> Result<Identity, KiwiError> {
    let raw = fs::read(path)?;
    let id: Identity = serde_json::from_slice(&raw)?;
    if id.jwt.is_empty() || id.apns.is_empty() || id.user_id.is_empty() {
        return Err(KiwiError::msg("kiwi 身份缺少 jwt/apns/user_id"));
    }
    Ok(id)
}

/// 解析身份文件路径：配置值 > 环境变量 `KIWI_IDENTITY` > `./data/secrets/kiwi_identity.json`。
pub fn identity_path(configured: &str) -> Result<PathBuf, KiwiError> {
    if !configured.trim().is_empty() {
        return Ok(PathBuf::from(configured.trim()));
    }
    if let Ok(v) = std::env::var("KIWI_IDENTITY") {
        if !v.trim().is_empty() {
            return Ok(PathBuf::from(v.trim()));
        }
    }
    let def = PathBuf::from("./data/secrets/kiwi_identity.json");
    if def.is_file() {
        return Ok(def);
    }
    Err(KiwiError::msg(
        "未配置 agora.identity_file（也可用环境变量 KIWI_IDENTITY 或 ./data/secrets/kiwi_identity.json）",
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    cred: Cred,
    expire: i64,
}

#[derive(Default, Serialize, Deserialize)]
struct DiskCache {
    #[serde(default)]
    entries: HashMap<String, CacheEntry>,
}

#[derive(Default)]
struct CacheState {
    loaded: HashSet<PathBuf>,
    entries: HashMap<(PathBuf, String), CacheEntry>,
}

fn cache() -> &'static Mutex<CacheState> {
    static CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CacheState::default()))
}

fn lock_cache() -> std::sync::MutexGuard<'static, CacheState> {
    cache().lock().unwrap_or_else(|e| e.into_inner())
}

/// 带落盘缓存的签发入口：命中 `agora_token.json` 直接返回，否则签名并写回。
pub fn sign_cached(
    identity_file: &str,
    timeout: Duration,
    channel: &str,
    uid: &str,
) -> Result<Cred, KiwiError> {
    let identity_path = identity_path(identity_file)?;
    let cache_path = identity_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("agora_token.json");
    // uid 为空时用身份里的 user_id 参与 key：身份迁移/换 uid 后不能命中旧身份的同频道缓存。
    let identity_for_key = if uid.is_empty() {
        Some(load_identity(&identity_path)?)
    } else {
        None
    };
    let effective_uid = identity_for_key
        .as_ref()
        .map(|i| i.user_id.as_str())
        .unwrap_or(uid);
    let key = format!("{channel}|{effective_uid}");
    let now = unix_now();

    {
        let mut state = lock_cache();
        load_disk(&cache_path, &mut state);
        if let Some(entry) = state.entries.get(&(cache_path.clone(), key.clone())) {
            if entry.expire > now {
                tracing::debug!(channel, "agora token 命中本地缓存");
                return Ok(entry.cred.clone());
            }
        }
    }

    let identity = match identity_for_key {
        Some(i) => i,
        None => load_identity(&identity_path)?,
    };
    let cred = Signer::new(identity, timeout).sign(channel, uid)?;
    tracing::info!(channel, "agora token 已签发并落盘缓存");

    {
        let mut state = lock_cache();
        state.entries.insert(
            (cache_path.clone(), key),
            CacheEntry {
                cred: cred.clone(),
                expire: now + TOKEN_TTL_SECS,
            },
        );
        save_disk(&cache_path, &state);
    }
    Ok(cred)
}

/// 删除某 channel 的缓存（身份被拒重登后调用）。
///
/// 没有它的话 `sign_cached` 会一直返回那张已失效的 token 直到 24h TTL 到期，
/// 「重登后再签」等于白做。
pub fn invalidate_cached(identity_file: &str, channel: &str, uid: &str) {
    let Ok(identity_path) = identity_path(identity_file) else {
        return;
    };
    let cache_path = identity_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("agora_token.json");
    // 与 `sign_cached` 一致：uid 为空时用身份里的 user_id 组 key。
    let effective_uid = if uid.is_empty() {
        load_identity(&identity_path)
            .map(|i| i.user_id)
            .unwrap_or_default()
    } else {
        uid.to_string()
    };
    let key = format!("{channel}|{effective_uid}");
    let mut state = lock_cache();
    load_disk(&cache_path, &mut state);
    if state.entries.remove(&(cache_path.clone(), key)).is_some() {
        save_disk(&cache_path, &state);
    }
}

fn load_disk(path: &Path, state: &mut CacheState) {
    if !state.loaded.insert(path.to_path_buf()) {
        return;
    }
    let Ok(raw) = fs::read(path) else {
        return;
    };
    let Ok(disk) = serde_json::from_slice::<DiskCache>(&raw) else {
        return;
    };
    for (key, entry) in disk.entries {
        state.entries.insert((path.to_path_buf(), key), entry);
    }
}

fn save_disk(path: &Path, state: &CacheState) {
    let mut disk = DiskCache::default();
    for ((p, key), entry) in &state.entries {
        if p == path {
            disk.entries.insert(key.clone(), entry.clone());
        }
    }
    let Ok(raw) = serde_json::to_vec(&disk) else {
        return;
    };
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    let tmp = path.with_extension("json.tmp");
    let Ok(mut f) = fs::File::create(&tmp) else {
        return;
    };
    if f.write_all(&raw).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
    }
    drop(f);
    let _ = fs::rename(&tmp, path);
}

fn unix_now() -> i64 {
    vigilrec_config::clock::wall_secs()
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut end = n;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn truncate_respects_utf8_boundaries() {
        assert_eq!("abc...", truncate("abcdef", 3));
        let t = truncate("多彩直播间列表", 5);
        assert!(t.ends_with("..."));
    }

    #[test]
    fn identity_requires_all_fields() {
        let dir = std::env::temp_dir().join(format!("kiwi-id-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("id.json");
        fs::write(&path, br#"{"jwt":"j","apns":"","user_id":"1"}"#).unwrap();
        assert!(load_identity(&path).is_err());
        fs::write(&path, br#"{"jwt":"j","apns":"a","user_id":"1"}"#).unwrap();
        assert_eq!("j", load_identity(&path).unwrap().jwt);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_round_trip() {
        let dir = std::env::temp_dir().join(format!("kiwi-cache-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agora_token.json");
        let mut state = CacheState::default();
        let cred = Cred {
            app_id: APP_ID.to_string(),
            channel: "c1".into(),
            uid: "42".into(),
            token: "007e-test".into(),
        };
        state.entries.insert(
            (path.clone(), "c1|42".into()),
            CacheEntry {
                cred: cred.clone(),
                expire: unix_now() + 60,
            },
        );
        save_disk(&path, &state);

        let mut loaded = CacheState::default();
        load_disk(&path, &mut loaded);
        let got = loaded.entries.get(&(path.clone(), "c1|42".into())).unwrap();
        assert_eq!(cred.token, got.cred.token);
        let _ = fs::remove_dir_all(&dir);
    }
}
