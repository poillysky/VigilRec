//! 可选鉴权（`docs/2-分层设计/16-L7接入层.md` §12.1，台账 L7-5）。
//!
//! # 默认不开
//!
//! 默认监听 `127.0.0.1`，只有本机能访问；开 `--auth` 才启用。不开时所有请求放行——
//! 这是刻意的：单机录制工具强迫用户设密码只会让人把密码写在便签上贴屏幕。
//!
//! # 但一旦开了，四个数字都要认真
//!
//! - `TOKEN_TTL=30d` / `TOKEN_RENEW=7d`：滑动续期。**续期阈值必须远小于 TTL**
//!   （30d 对 7d），否则一次使用就会续期写盘；30 天 + 7 天窗口保证
//!   手机 PWA/浏览器隔几天打开一次不会莫名其妙掉登录。
//! - `MAX_FAIL=5` / `LOCKOUT=15min`：按 **IP** 计数而不是按用户名。按用户名计数时
//!   攻击者换用户名就能重置计数，而对真实用户来说「别人在爆破我的账号」反而把
//!   自己锁在外面。
//! - `MAX_SESSIONS=16`：多端上限，**挤掉最旧**。不挤掉的话一个泄漏的 token 永久有效，
//!   用户改了密码也不知道该踢谁。
//! - **不再按来源 IP 踢登录**：NAS 常经多级路由/反代/手机 Wi-Fi 与蜂窝切换，
//!   来源 IP 变化是常态而非攻击；携带有效 bearer token 即可，IP 只作诊断留存。
//!
//! # 首次 setup 免登录
//!
//! 还没设密码时放行所有请求，让用户能进前端设密码。**只在「密码为空」时成立**，
//! 一旦设了密码，空密码登录立即失效。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// 密码哈希格式分隔符：落盘串形如 `<salt_hex>$<hash_hex>`。
///
/// 用 `$` 而不是 `:` 是因为它不属于十六进制字符，解析时不会被盐或哈希的
/// 内容混淆；`$` 也是 passwd/crypt 系的传统分隔符，读文件时一眼能认出来。
const HASH_SEP: char = '$';
/// 盐长度（字节）。16 字节 = 128 位，足以让彩虹表失效。
const SALT_LEN: usize = 16;

/// 生成 `len` 字节密码学随机数（getrandom 走 OS 熵源）。
///
/// 失败时返回 `None`——调用方据此决定降级策略，而不是 panic 或吞成可预测值。
fn random_bytes(len: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; len];
    getrandom::getrandom(&mut buf).ok()?;
    Some(buf)
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// 用给定盐计算 `sha256(salt || password)` 的十六进制串。
fn hash_with_salt(salt: &[u8], password: &str) -> String {
    let mut h = Sha256::new();
    h.update(salt);
    h.update(password.as_bytes());
    to_hex(&h.finalize())
}

/// 把明文密码加工成落盘串 `salt_hex$hash_hex`。
///
/// 加随机盐后哈希：即便两个用户用同一密码，落盘串也不同；泄漏文件也无法
/// 反推明文（只能被暴力破解单个口令）。生成随机盐失败时返回 `None` 由调用
/// 方报错，绝不退回「无盐哈希」。
fn hash_password(password: &str) -> Option<String> {
    let salt = random_bytes(SALT_LEN)?;
    let hash = hash_with_salt(&salt, password);
    Some(format!("{salt}{HASH_SEP}{hash}", salt = to_hex(&salt)))
}

/// 常量时间比较两个字符串：长度不同立即返回 false，否则逐字节累积异或。
///
/// 不用 `==` 是因为 `==` 会在首个不同字节处短路，攻击者可据响应时间逐字节
/// 爆破哈希值。这里把耗时与差异位置解耦。
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 校验明文密码是否匹配落盘串 `salt_hex$hash_hex`（常量时间）。
///
/// 落盘串格式非法（缺分隔符、盐/哈希非 hex）时返回 false，不 panic。
fn verify_password(stored: &str, password: &str) -> bool {
    let Some((salt_hex, hash_hex)) = stored.split_once(HASH_SEP) else {
        return false;
    };
    let Ok(salt) = hex_to_bytes(salt_hex) else {
        return false;
    };
    let candidate = hash_with_salt(&salt, password);
    constant_time_eq(candidate.as_bytes(), hash_hex.as_bytes())
}

/// 读取 `auth_pass` 旁边的 `auth_user` 作为登录用户名。
///
/// 文件缺失/为空视为旧版单口令实例 → 迁移出 [`DEFAULT_USERNAME`]，保证升级后
/// 仍能用默认用户名登录（前端登录页会从 `/api/auth/status` 预填该用户名）。
fn load_username_for(auth_pass_path: &std::path::Path) -> String {
    let user_path = auth_pass_path.with_file_name("auth_user");
    match std::fs::read_to_string(&user_path) {
        Ok(raw) => {
            let name = raw.trim();
            if name.is_empty() {
                DEFAULT_USERNAME.to_string()
            } else {
                name.to_string()
            }
        }
        Err(_) => DEFAULT_USERNAME.to_string(),
    }
}

/// 以 0600 权限写一个密钥文件（父目录不存在先建）。
fn write_secret_file(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(content.as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, content)
    }
}

/// 原子写密钥文件：同目录临时文件（0600）写完 `sync_all` 再 `rename` 覆盖。
///
/// 直接 `truncate` 原地写会在断电/容器被 kill 的瞬间留下半截 JSON，重启后
/// 只能当损坏丢弃、全部会话失效；rename 是目录项原子替换，旧文件要么完整保留
/// 要么被完整替换。非 Unix 平台退回 [`write_secret_file`]。
fn write_secret_file_atomic(path: &std::path::Path, content: &[u8]) -> std::io::Result<()> {
    #[cfg(not(unix))]
    {
        let _ = path;
        return write_secret_file(path, &String::from_utf8_lossy(content));
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("auth_sessions");
        let tmp = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
        let result = (|| -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(content)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

fn hex_to_bytes(hex: &str) -> Result<Vec<u8>, ()> {
    if !hex.len().is_multiple_of(2) {
        return Err(());
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16).ok_or(())? as u8;
        let lo = (bytes[i + 1] as char).to_digit(16).ok_or(())? as u8;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Ok(out)
}

/// 会话有效期（秒，30 天）。
pub const TOKEN_TTL_SECS: i64 = 30 * 24 * 3600;

/// 滑动续期阈值（秒，7 天）。
///
/// 剩余寿命低于它才续期；**必须远小于 `TOKEN_TTL_SECS`**，否则每次请求都续期。
pub const TOKEN_RENEW_SECS: i64 = 7 * 24 * 3600;

/// 连续失败上限。
pub const MAX_FAIL: u32 = 5;

/// 锁定时长（秒，15 分钟）。
pub const LOCKOUT_SECS: i64 = 15 * 60;

/// 多端会话上限。
pub const MAX_SESSIONS: usize = 16;

/// 密码最短长度。
pub const MIN_PASSWORD_LEN: usize = 6;

/// 默认登录用户名。
///
/// 单口令实例没有用户名概念；升级到「用户名+密码」时，旧 `data/secrets/auth_pass`
/// 会自动迁移出这个默认用户名（`data/secrets/auth_user`），用户可在「用户管理」
/// 里改成自己的用户名。
pub const DEFAULT_USERNAME: &str = "admin";

/// 鉴权错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// 未提供凭据。
    Missing,
    /// 密码错误。
    BadPassword,
    /// token 无效/过期。
    BadToken,
    /// token 与来源 IP 不符。
    IpMismatch,
    /// 已被锁定。
    Locked {
        /// 剩余秒数。
        retry_after_secs: i64,
    },
    /// 密码强度不足。
    WeakPassword {
        /// 原因。
        reason: String,
    },
    /// 尚未设置密码（需要先 setup）。
    SetupRequired,
}

impl AuthError {
    /// 稳定错误码（前端 i18n 用）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing => "auth.missing",
            Self::BadPassword => "auth.bad_password",
            Self::BadToken => "auth.bad_token",
            Self::IpMismatch => "auth.ip_mismatch",
            Self::Locked { .. } => "auth.locked",
            Self::WeakPassword { .. } => "auth.weak_password",
            Self::SetupRequired => "auth.setup_required",
        }
    }

    /// HTTP 状态码。
    ///
    /// `Locked` 用 429 而不是 401：401 会被浏览器当成「凭据错」直接弹原生登录框，
    /// 而这里是「等一会儿再来」，429 + `Retry-After` 才是正确语义。
    pub fn status(&self) -> u16 {
        match self {
            Self::Locked { .. } => 429,
            Self::SetupRequired => 409,
            Self::WeakPassword { .. } => 400,
            _ => 401,
        }
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("缺少凭据"),
            Self::BadPassword => f.write_str("密码错误"),
            Self::BadToken => f.write_str("登录已失效"),
            Self::IpMismatch => f.write_str("登录来源变化，请重新登录"),
            Self::Locked { retry_after_secs } => {
                write!(f, "尝试过于频繁，请 {retry_after_secs} 秒后重试")
            }
            Self::WeakPassword { reason } => write!(f, "密码强度不足：{reason}"),
            Self::SetupRequired => f.write_str("尚未设置密码"),
        }
    }
}

impl std::error::Error for AuthError {}

/// 密码强度校验：≥6 位且同时含字母与数字。
///
/// 特殊字符不强制——强制特殊字符的实际效果是所有人都加同一个 `!` 在末尾，
/// 熵几乎没增加，却让移动端输入法频繁切换。**要求字母+数字两类**才是真正
/// 把「纯数字」和「纯小写单词」这两类最差密码排除掉。
pub fn check_password_strength(password: &str) -> Result<(), AuthError> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(AuthError::WeakPassword {
            reason: format!("至少 {MIN_PASSWORD_LEN} 位"),
        });
    }
    let has_alpha = password.chars().any(|c| c.is_alphabetic());
    let has_digit = password.chars().any(|c| c.is_ascii_digit());
    if !has_alpha || !has_digit {
        return Err(AuthError::WeakPassword {
            reason: "需同时包含字母与数字".to_string(),
        });
    }
    Ok(())
}

/// 一个会话。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Session {
    /// token（调用方用 CSPRNG 生成后传入；本模块只管会话登记）。
    pub token: String,
    /// 绑定的来源 IP（回环地址不绑，见模块文档）。
    pub ip: Option<String>,
    /// 创建时刻（墙钟毫秒）。
    pub created_ms: i64,
    /// 到期时刻（墙钟毫秒）。
    pub expires_ms: i64,
    /// 最近一次使用时刻。
    pub last_used_ms: i64,
}

impl Session {
    /// 是否已过期。
    pub fn expired(&self, now_ms: i64) -> bool {
        now_ms >= self.expires_ms
    }

    /// 剩余寿命（秒，可为负）。
    pub fn remaining_secs(&self, now_ms: i64) -> i64 {
        (self.expires_ms - now_ms) / 1000
    }
}

/// 失败计数（按 IP）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FailCounter {
    /// 连续失败次数。
    pub count: u32,
    /// 锁定到（墙钟毫秒）；`None` 表示未锁定。
    pub locked_until_ms: Option<i64>,
}

impl FailCounter {
    /// 此刻是否锁定。
    pub fn locked(&self, now_ms: i64) -> bool {
        matches!(self.locked_until_ms, Some(at) if now_ms < at)
    }

    /// 剩余锁定秒数。
    pub fn retry_after_secs(&self, now_ms: i64) -> i64 {
        match self.locked_until_ms {
            Some(at) if now_ms < at => (at - now_ms + 999) / 1000,
            _ => 0,
        }
    }
}

/// 鉴权器。
#[derive(Debug, Default)]
pub struct Authenticator {
    enabled: bool,
    /// 登录用户名（单账号）。`None` = 尚未设置（`needs_setup` 或旧数据）。
    username: Option<String>,
    password: Option<String>,
    sessions: BTreeMap<String, Session>,
    /// 会话落盘文件（`data/secrets/auth_sessions`）。`None` = 只在内存（测试/纯 API）。
    sessions_path: Option<PathBuf>,
    fails: BTreeMap<String, FailCounter>,
    total_logins: u64,
    total_rejections: u64,
}

impl Authenticator {
    /// 关闭鉴权（默认）。
    pub fn disabled() -> Self {
        Self::default()
    }

    /// 启用鉴权并给定初始密码。
    ///
    /// 密码强度不合法时**返回错误而不是静默降级为不启用**——静默降级会让
    /// 用户以为开了鉴权，实际上端口对局域网敞开。
    pub fn enabled_with_password(password: &str) -> Result<Self, AuthError> {
        check_password_strength(password)?;
        let hash = hash_password(password).ok_or(AuthError::SetupRequired)?;
        Ok(Self {
            enabled: true,
            username: Some(DEFAULT_USERNAME.to_string()),
            password: Some(hash),
            ..Self::default()
        })
    }

    /// 是否启用。
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 是否已设密码。
    pub fn has_password(&self) -> bool {
        self.password.is_some()
    }

    /// 是否处于「首次 setup」状态（启用但没密码）。
    pub fn needs_setup(&self) -> bool {
        self.enabled && self.password.is_none()
    }

    /// 累计成功登录次数。
    pub fn total_logins(&self) -> u64 {
        self.total_logins
    }

    /// 累计拒绝次数。
    pub fn total_rejections(&self) -> u64 {
        self.total_rejections
    }

    /// 当前会话数。
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// 设置密码（首次 setup 或改密），用户名沿用默认值。
    ///
    /// 内部保留此入口给单测/旧调用；真正的「用户名+密码」维护走
    /// [`Self::set_credentials`]。
    pub fn set_password(&mut self, password: &str) -> Result<(), AuthError> {
        self.set_credentials(DEFAULT_USERNAME, password)
    }

    /// 设置用户名+密码（首次 setup 或改凭据）。
    ///
    /// 改凭据会**清空全部会话**：改了密码却留着旧 token 等于没改。
    ///
    /// **设凭据即启用**：`disabled()` 起步的实例在用户第一次设置后必须真正
    /// `enabled=true`。否则 `check_password` 的 `if !self.enabled { return Ok(()) }`
    /// 会继续放行一切，界面 `is_enabled()` 永远 false——用户设了密码却"未启用"。
    pub fn set_credentials(&mut self, username: &str, password: &str) -> Result<(), AuthError> {
        let user = username.trim();
        if user.is_empty() {
            return Err(AuthError::WeakPassword {
                reason: "用户名不能为空".to_string(),
            });
        }
        if user.chars().count() > 64 {
            return Err(AuthError::WeakPassword {
                reason: "用户名不能超过 64 个字符".to_string(),
            });
        }
        check_password_strength(password)?;
        let hash = hash_password(password).ok_or(AuthError::SetupRequired)?;
        self.enabled = true;
        self.username = Some(user.to_string());
        self.password = Some(hash);
        self.sessions.clear();
        self.save_sessions();
        self.fails.clear();
        Ok(())
    }

    /// 当前登录用户名（`None` 表示尚未设置）。
    pub fn username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    /// 校验用户名是否匹配。`None`（旧数据无用户名）时恒为真，交给密码那一关兜底。
    pub fn username_matches(&self, username: &str) -> bool {
        match self.username.as_deref() {
            Some(expected) => constant_time_eq(expected.as_bytes(), username.trim().as_bytes()),
            None => true,
        }
    }

    /// 从持久化文件加载（启动期调用）。
    ///
    /// 文件不存在 → 保持默认 `disabled()`（开箱即用、不拦）。文件存在 → 启用并
    /// 载入密码。内容为空或解析失败 → **降级为 enabled + 空密码（= needs_setup）**：
    /// 宁可让用户重新设一次密码，也不能因为文件损坏而静默退回"全放行"把端口裸奔。
    pub fn load_from(path: &std::path::Path) -> Self {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::disabled(),
            Err(_) => {
                return Self {
                    enabled: true,
                    ..Self::default()
                }
            }
        };
        match raw.trim() {
            "" => Self {
                enabled: true,
                ..Self::default()
            },
            stored => {
                // 新格式是 `salt$hash`（含分隔符）；老版本落盘的是明文口令，
                // 无分隔符 → 就地哈希迁移，下次 persist 即写成新格式，避免
                // 继续以明文留存。迁移时若随机数不可用则保留原值（仍可校验，
                // 只是尚未哈希）——宁可暂时不迁移也不能让用户登不进。
                let value = if stored.contains(HASH_SEP) {
                    stored.to_string()
                } else {
                    hash_password(stored).unwrap_or_else(|| stored.to_string())
                };
                Self {
                    enabled: true,
                    username: Some(load_username_for(path)),
                    password: Some(value),
                    ..Self::default()
                }
            }
        }
    }

    /// 把当前用户名+密码落盘（`set_credentials` 成功后由调用方触发；改凭据后覆盖写）。
    ///
    /// 密码写 `path`（`salt$hash`），用户名写同目录下的 `auth_user`（明文，同 0600）。
    /// 父目录不存在会先建。失败返回原 `io::Error` 让调用方决定是否回滚——
    /// 内存已启用但落盘失败时，重启会退回 disabled，属于可接受降级（至少本次运行是安全的）。
    pub fn persist_to(&self, path: &std::path::Path) -> std::io::Result<()> {
        write_secret_file(path, self.password.as_deref().unwrap_or(""))?;
        let user_path = path.with_file_name("auth_user");
        write_secret_file(&user_path, self.username.as_deref().unwrap_or(""))?;
        Ok(())
    }

    /// 从盘上恢复历史会话（启动期调用，同时绑定后续落盘路径）。
    ///
    /// 文件缺失/损坏一律当「没有历史会话」：会话文件是辅助状态，读失败不能
    /// 让进程起不来。恢复前剔除过期与空 token；超过 [`MAX_SESSIONS`] 时按最近
    /// 使用保留，避免早已被挤掉的 token 重启后复活。
    pub fn load_sessions_from(&mut self, path: &Path, now_ms: i64) {
        self.sessions_path = Some(path.to_path_buf());
        let Ok(raw) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(list) = serde_json::from_str::<Vec<Session>>(&raw) else {
            tracing::warn!(path = %path.display(), "会话文件损坏，忽略历史会话");
            return;
        };
        let mut alive: Vec<Session> = list
            .into_iter()
            .filter(|s| !s.token.is_empty() && !s.expired(now_ms))
            .collect();
        alive.sort_by_key(|s| std::cmp::Reverse((s.last_used_ms, s.created_ms)));
        alive.truncate(MAX_SESSIONS);
        self.sessions = alive.into_iter().map(|s| (s.token.clone(), s)).collect();
    }

    /// 会话落盘（`sessions_path` 未绑定或未启用时 no-op）。
    ///
    /// 权限收窄到 0600：文件里是 bearer token，等同登录凭据。写失败只告警
    /// 不中断请求——本次运行内存里仍然有效，最坏情况是重启后要重新登录。
    fn save_sessions(&self) {
        let Some(path) = self.sessions_path.as_deref() else {
            return;
        };
        let list: Vec<&Session> = self.sessions.values().collect();
        let Ok(raw) = serde_json::to_vec(&list) else {
            return;
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    tracing::warn!(error = %e, "创建会话目录失败");
                    return;
                }
            }
        }
        if let Err(e) = write_secret_file_atomic(path, &raw) {
            tracing::warn!(error = %e, path = %path.display(), "会话落盘失败");
        }
    }

    /// 校验密码（不做会话管理）。`ip` 用于失败计数。
    pub fn check_password(
        &mut self,
        password: &str,
        ip: &str,
        now_ms: i64,
    ) -> Result<(), AuthError> {
        if !self.enabled {
            return Ok(());
        }
        if let Some(counter) = self.fails.get(ip) {
            if counter.locked(now_ms) {
                self.total_rejections = self.total_rejections.saturating_add(1);
                return Err(AuthError::Locked {
                    retry_after_secs: counter.retry_after_secs(now_ms),
                });
            }
        }
        let Some(expected) = self.password.as_ref() else {
            return Err(AuthError::SetupRequired);
        };
        // 落盘串是 `salt$hash`；用常量时间比较哈希值，避免按字节泄漏时序。
        if !verify_password(expected, password) {
            self.total_rejections = self.total_rejections.saturating_add(1);
            let counter = self.fails.entry(ip.to_string()).or_default();
            counter.count = counter.count.saturating_add(1);
            if counter.count >= MAX_FAIL {
                counter.locked_until_ms = Some(now_ms + LOCKOUT_SECS * 1000);
                // 锁定后清零：解锁时给满 MAX_FAIL 次机会，而不是一次就再锁
                counter.count = 0;
            }
            return Err(AuthError::BadPassword);
        }
        self.fails.remove(ip);
        Ok(())
    }

    /// 登录：校验密码并登记会话，返回 token。
    ///
    /// `token` 由调用方用 CSPRNG（`getrandom`）生成后传入；同一 token 重复传入视为续期。
    /// 超过 [`MAX_SESSIONS`] 时**挤掉最久未使用**的那个。
    pub fn login(
        &mut self,
        password: &str,
        ip: &str,
        token: &str,
        now_ms: i64,
    ) -> Result<Session, AuthError> {
        self.check_password(password, ip, now_ms)?;
        if !self.enabled {
            // 未启用时也返回一个会话对象，调用方无需分支
            return Ok(Session {
                token: token.to_string(),
                ip: None,
                created_ms: now_ms,
                expires_ms: now_ms + TOKEN_TTL_SECS * 1000,
                last_used_ms: now_ms,
            });
        }
        self.evict_if_needed();
        let session = Session {
            token: token.to_string(),
            ip: bind_ip(ip),
            created_ms: now_ms,
            expires_ms: now_ms + TOKEN_TTL_SECS * 1000,
            last_used_ms: now_ms,
        };
        self.sessions.insert(token.to_string(), session.clone());
        self.total_logins = self.total_logins.saturating_add(1);
        self.save_sessions();
        Ok(session)
    }

    /// 校验 token（滑动续期）。返回续期后的会话。
    pub fn verify(&mut self, token: &str, ip: &str, now_ms: i64) -> Result<Session, AuthError> {
        if !self.enabled {
            return Ok(Session {
                token: token.to_string(),
                ip: None,
                created_ms: now_ms,
                expires_ms: now_ms + TOKEN_TTL_SECS * 1000,
                last_used_ms: now_ms,
            });
        }
        if token.is_empty() {
            self.total_rejections = self.total_rejections.saturating_add(1);
            return Err(AuthError::Missing);
        }
        let Some(session) = self.sessions.get_mut(token) else {
            self.total_rejections = self.total_rejections.saturating_add(1);
            return Err(AuthError::BadToken);
        };
        if session.expired(now_ms) {
            self.sessions.remove(token);
            self.save_sessions();
            self.total_rejections = self.total_rejections.saturating_add(1);
            return Err(AuthError::BadToken);
        }
        // 来源 IP 仅作诊断（登录时记录的 `session.ip`），不因 Wi-Fi/蜂窝/多级路由
        // 切换而判失效——否则手机会频繁被踢回登录页。`ip` 参数保留用于调用方接口稳定。
        let _ = ip;
        session.last_used_ms = now_ms;
        // 只在剩余寿命低于阈值时续期
        let renewed = session.remaining_secs(now_ms) < TOKEN_RENEW_SECS;
        if renewed {
            session.expires_ms = now_ms + TOKEN_TTL_SECS * 1000;
        }
        let out = session.clone();
        if renewed {
            // 续期后立刻落盘：否则重启会按旧到期时间把仍在用的会话丢掉。
            self.save_sessions();
        }
        Ok(out)
    }

    /// 注销单个 token。
    pub fn logout(&mut self, token: &str) -> bool {
        let removed = self.sessions.remove(token).is_some();
        if removed {
            self.save_sessions();
        }
        removed
    }

    /// 注销全部会话（改密/踢人）。
    pub fn logout_all(&mut self) -> usize {
        let n = self.sessions.len();
        self.sessions.clear();
        if n > 0 {
            self.save_sessions();
        }
        n
    }

    /// 清理已过期会话，返回清理数。
    pub fn prune_expired(&mut self, now_ms: i64) -> usize {
        let before = self.sessions.len();
        self.sessions.retain(|_, s| !s.expired(now_ms));
        let removed = before - self.sessions.len();
        if removed > 0 {
            self.save_sessions();
        }
        removed
    }

    /// 清理已过期的锁定记录，返回清理数。
    pub fn prune_fails(&mut self, now_ms: i64) -> usize {
        let before = self.fails.len();
        self.fails
            .retain(|_, c| c.locked_until_ms.is_none() || c.locked(now_ms));
        before - self.fails.len()
    }

    /// 某 IP 是否被锁定。
    pub fn is_locked(&self, ip: &str, now_ms: i64) -> bool {
        self.fails.get(ip).is_some_and(|c| c.locked(now_ms))
    }

    /// 会话快照（诊断用，**不含 token**）。
    pub fn sessions_brief(&self) -> Vec<(Option<String>, i64, i64)> {
        self.sessions
            .values()
            .map(|s| (s.ip.clone(), s.created_ms, s.expires_ms))
            .collect()
    }

    fn evict_if_needed(&mut self) {
        while self.sessions.len() >= MAX_SESSIONS {
            let victim = self
                .sessions
                .iter()
                .min_by_key(|(_, s)| (s.last_used_ms, s.created_ms))
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    self.sessions.remove(&k);
                }
                None => break,
            }
        }
    }
}

/// 回环地址不绑定（手机切换 Wi-Fi 会误伤，而回环上不存在跨机复用）。
fn bind_ip(ip: &str) -> Option<String> {
    if ip.trim().is_empty() {
        return None;
    }
    let loopback = ip == "127.0.0.1" || ip == "::1" || ip == "localhost" || ip.starts_with("127.");
    if loopback {
        None
    } else {
        Some(ip.to_string())
    }
}

/// 从 `Authorization: Bearer xxx` 头里取 token；也接受裸 token（前端 localStorage 场景）。
pub fn extract_token(header: Option<&str>) -> Option<String> {
    let raw = header?.trim();
    if raw.is_empty() {
        return None;
    }
    // 按字节切而不是按 lowercase 的长度算：非 ASCII 的 header 值大小写转换会变长，
    // 用 `raw.len() - rest.len()` 求偏移会切到字符中间 panic
    if raw.len() >= 6 && raw[..6].eq_ignore_ascii_case("bearer") {
        let rest = raw[6..].trim();
        if rest.is_empty() {
            return None;
        }
        return Some(rest.to_string());
    }
    Some(raw.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn auth() -> Authenticator {
        Authenticator::enabled_with_password("abc123").unwrap()
    }

    #[test]
    fn disabled_authenticator_allows_everything() {
        let mut a = Authenticator::disabled();
        assert!(!a.is_enabled());
        assert!(a.check_password("anything", "1.2.3.4", 0).is_ok());
        assert!(a.verify("", "1.2.3.4", 0).is_ok());
    }

    #[test]
    fn password_strength_rules() {
        assert!(check_password_strength("abc123").is_ok());
        assert!(check_password_strength("abc12").is_err());
        assert!(check_password_strength("abcdef").is_err());
        assert!(check_password_strength("123456").is_err());
        assert!(check_password_strength("中文密码123").is_ok());
    }

    #[test]
    fn weak_password_is_refused_at_enable_time() {
        assert!(Authenticator::enabled_with_password("abc").is_err());
    }

    #[test]
    fn password_is_stored_hashed_not_plaintext() {
        // 落盘串必须是 `salt$hash`，不得含明文口令。
        let a = auth();
        let stored = a.password.as_ref().expect("has password");
        assert!(!stored.contains("abc123"), "落盘串泄漏明文: {stored}");
        assert!(stored.contains(HASH_SEP), "落盘串缺盐分隔符: {stored}");
        // 盐是随机的：两个实例用同一密码，落盘串也不同。
        let b = auth();
        assert_ne!(a.password, b.password, "同一密码盐应不同");
        // 校验仍走哈希：正确口令通过、错误口令失败。
        let mut a = a;
        assert!(a.check_password("abc123", "1.2.3.4", 0).is_ok());
        assert!(a.check_password("wrong", "5.6.7.8", 0).is_err());
    }

    #[test]
    fn legacy_plaintext_password_migrates_on_load() {
        // 老版本落盘的是明文（无分隔符）→ load_from 应就地哈希迁移。
        let dir = std::env::temp_dir().join(format!("vigilrec_auth_legacy_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pw");
        std::fs::write(&path, "legacy123").unwrap();
        let mut a = Authenticator::load_from(&path);
        assert!(a.is_enabled());
        // 旧版无 `auth_user` → 迁移出默认用户名。
        assert_eq!(a.username(), Some(DEFAULT_USERNAME));
        let stored = a.password.as_ref().unwrap();
        assert!(!stored.contains("legacy123"), "迁移后不应再含明文");
        assert!(stored.contains(HASH_SEP), "迁移后应为 salt$hash");
        assert!(a.check_password("legacy123", "127.0.0.1", 0).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn constant_time_eq_matches_std() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn login_and_verify_roundtrip() {
        let mut a = auth();
        let s = a.login("abc123", "1.2.3.4", "tok1", 1_000).unwrap();
        assert_eq!(s.expires_ms, 1_000 + TOKEN_TTL_SECS * 1000);
        let v = a.verify("tok1", "1.2.3.4", 2_000).unwrap();
        assert_eq!(v.token, "tok1");
        assert_eq!(a.total_logins(), 1);
    }

    #[test]
    fn wrong_password_locks_after_max_fail() {
        let mut a = auth();
        for _ in 0..MAX_FAIL {
            assert_eq!(
                a.check_password("bad", "9.9.9.9", 0).unwrap_err().code(),
                "auth.bad_password"
            );
        }
        assert!(a.is_locked("9.9.9.9", 0));
        let err = a.check_password("abc123", "9.9.9.9", 0).unwrap_err();
        assert!(matches!(err, AuthError::Locked { .. }));
        // 锁定期间正确密码也进不来
        assert_eq!(err.status(), 429);
    }

    #[test]
    fn lockout_expires() {
        let mut a = auth();
        for _ in 0..MAX_FAIL {
            let _ = a.check_password("bad", "9.9.9.9", 0);
        }
        assert!(a.is_locked("9.9.9.9", 0));
        assert!(!a.is_locked("9.9.9.9", LOCKOUT_SECS * 1000 + 1));
        assert!(a
            .check_password("abc123", "9.9.9.9", LOCKOUT_SECS * 1000 + 1)
            .is_ok());
    }

    #[test]
    fn lockout_is_per_ip_not_per_user() {
        let mut a = auth();
        for _ in 0..MAX_FAIL {
            let _ = a.check_password("bad", "1.1.1.1", 0);
        }
        // 另一个 IP 不受影响
        assert!(!a.is_locked("2.2.2.2", 0));
        assert!(a.check_password("abc123", "2.2.2.2", 0).is_ok());
    }

    #[test]
    fn success_resets_fail_counter() {
        let mut a = auth();
        for _ in 0..3 {
            let _ = a.check_password("bad", "3.3.3.3", 0);
        }
        assert!(a.check_password("abc123", "3.3.3.3", 0).is_ok());
        // 计数已清，再错 4 次也不锁
        for _ in 0..4 {
            let _ = a.check_password("bad", "3.3.3.3", 0);
        }
        assert!(!a.is_locked("3.3.3.3", 0));
    }

    #[test]
    fn token_expires_and_is_removed() {
        let mut a = auth();
        a.login("abc123", "1.2.3.4", "tok", 0).unwrap();
        // 临到期时会续期，所以用「刚过期」的时刻验证而不是 TTL 边界
        assert!(a
            .verify("tok", "1.2.3.4", TOKEN_TTL_SECS * 1000 - 1)
            .is_ok());
        let just_past = TOKEN_TTL_SECS * 1000 + TOKEN_TTL_SECS * 1000 + 1;
        assert_eq!(
            a.verify("tok", "1.2.3.4", just_past).unwrap_err().code(),
            "auth.bad_token"
        );
        assert_eq!(a.session_count(), 0, "过期 token 应被移除");
    }

    #[test]
    fn sliding_renew_only_near_expiry() {
        let mut a = auth();
        a.login("abc123", "1.2.3.4", "tok", 0).unwrap();
        // 刚登录：剩余 8h，不续期
        let early = a.verify("tok", "1.2.3.4", 1_000).unwrap();
        assert_eq!(early.expires_ms, TOKEN_TTL_SECS * 1000);
        // 剩余 30 分钟：续期到 now + 8h
        let late_ms = (TOKEN_TTL_SECS - 1_800) * 1000;
        let renewed = a.verify("tok", "1.2.3.4", late_ms).unwrap();
        assert_eq!(renewed.expires_ms, late_ms + TOKEN_TTL_SECS * 1000);
    }

    #[test]
    fn source_ip_change_does_not_invalidate_session() {
        let mut a = auth();
        let loop_sess = a.login("abc123", "127.0.0.1", "t1", 0).unwrap();
        assert!(loop_sess.ip.is_none(), "回环不记诊断 IP");
        assert!(a.verify("t1", "10.0.0.5", 1_000).is_ok());

        let remote = a.login("abc123", "1.2.3.4", "t2", 0).unwrap();
        assert_eq!(remote.ip.as_deref(), Some("1.2.3.4"));
        // 手机切 Wi-Fi / 蜂窝、多级路由出口变化：来源 IP 变了也不踢登录。
        assert!(a.verify("t2", "1.2.3.5", 1_000).is_ok());
        assert!(a.verify("t2", "192.168.32.1", 2_000).is_ok());
    }

    #[test]
    fn session_cap_evicts_least_recently_used() {
        let mut a = auth();
        for i in 0..MAX_SESSIONS {
            a.login("abc123", "1.2.3.4", &format!("t{i}"), 1_000 + i as i64)
                .unwrap();
        }
        assert_eq!(a.session_count(), MAX_SESSIONS);
        // 用一下 t2，让它不再是「最久未用」
        a.verify("t2", "1.2.3.4", 2_000).unwrap();
        a.login("abc123", "1.2.3.4", "tnew", 3_000).unwrap();
        assert_eq!(a.session_count(), MAX_SESSIONS);
        // 被挤掉的应该是 t0（最久未用且最早创建）
        assert_eq!(
            a.verify("t0", "1.2.3.4", 3_100).unwrap_err().code(),
            "auth.bad_token"
        );
        assert!(a.verify("t2", "1.2.3.4", 3_100).is_ok());
        assert!(a.verify("tnew", "1.2.3.4", 3_100).is_ok());
    }

    #[test]
    fn set_password_clears_sessions() {
        let mut a = auth();
        a.login("abc123", "1.2.3.4", "tok", 0).unwrap();
        assert_eq!(a.session_count(), 1);
        a.set_password("newpass1").unwrap();
        assert_eq!(a.session_count(), 0);
        assert_eq!(
            a.verify("tok", "1.2.3.4", 1_000).unwrap_err().code(),
            "auth.bad_token"
        );
        assert!(a.check_password("newpass1", "1.2.3.4", 1_000).is_ok());
        assert!(a.check_password("abc123", "1.2.3.4", 1_000).is_err());
    }

    #[test]
    fn setup_state_requires_password() {
        let mut a = Authenticator {
            enabled: true,
            ..Default::default()
        };
        assert!(a.needs_setup());
        assert_eq!(
            a.check_password("", "1.2.3.4", 0).unwrap_err().code(),
            "auth.setup_required"
        );
        a.set_password("abc123").unwrap();
        assert!(!a.needs_setup());
    }

    #[test]
    fn set_password_on_disabled_enables_it() {
        // 默认 disabled 起步，设密码后必须真正启用，否则界面永远"未启用"。
        let mut a = Authenticator::disabled();
        assert!(!a.is_enabled());
        a.set_password("abc123").unwrap();
        assert!(a.is_enabled(), "设密码后应 enabled");
        assert!(a.has_password());
        // 启用后错误密码要拒绝（证明 check_password 不再无条件放行）。
        assert_eq!(
            a.check_password("wrong1", "1.2.3.4", 0).unwrap_err().code(),
            "auth.bad_password"
        );
        assert!(a.check_password("abc123", "1.2.3.4", 0).is_ok());
    }

    #[test]
    fn persist_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("vigilrec_auth_{}", std::process::id()));
        let path = dir.join("auth_pass");
        let _ = std::fs::remove_file(&path);
        // 文件不存在 → disabled（开箱即用）
        let none = Authenticator::load_from(&path);
        assert!(!none.is_enabled());
        // 设置用户名+密码并落盘 → 重新加载后 enabled + 用户名可校验
        let mut a = Authenticator::disabled();
        a.set_credentials("alice", "secret9").unwrap();
        a.persist_to(&path).unwrap();
        let mut reloaded = Authenticator::load_from(&path);
        assert!(reloaded.is_enabled());
        assert_eq!(reloaded.username(), Some("alice"));
        assert!(reloaded.username_matches("alice"));
        assert!(!reloaded.username_matches("bob"));
        assert!(reloaded.check_password("secret9", "1.2.3.4", 0).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_credentials_stores_username_and_rejects_empty() {
        let mut a = Authenticator::disabled();
        assert!(matches!(
            a.set_credentials("   ", "secret9"),
            Err(AuthError::WeakPassword { .. })
        ));
        a.set_credentials("  alice  ", "secret9").unwrap();
        assert_eq!(a.username(), Some("alice"), "用户名应去首尾空格");
        assert!(a.username_matches("alice"));
        assert!(a.username_matches("  alice  "));
        assert!(!a.username_matches("bob"));
        assert!(a.is_enabled());
    }

    #[test]
    fn username_none_accepts_any_username() {
        // `enabled_with_password` 会附带默认用户名；这里直接构造无用户名的实例，
        // 模拟旧数据未迁移的兜底：用户名校验放行，交给密码那一关。
        let a = Authenticator {
            enabled: true,
            password: hash_password("abc123"),
            ..Default::default()
        };
        assert_eq!(a.username(), None);
        assert!(a.username_matches("whatever"));
    }

    #[test]
    fn sessions_survive_restart() {
        let dir = std::env::temp_dir().join(format!("vigilrec_sess_{}", std::process::id()));
        let path = dir.join("auth_sessions");
        let _ = std::fs::remove_file(&path);

        let mut a = auth();
        a.load_sessions_from(&path, 0);
        a.login("abc123", "1.2.3.4", "tok-keep", TOKEN_TTL_SECS * 1000)
            .unwrap();

        // 模拟重启：新实例从盘上恢复，未过期 token 直接可用。
        let mut b = auth();
        b.load_sessions_from(&path, TOKEN_TTL_SECS * 1000 + 2_000);
        assert_eq!(b.session_count(), 1);
        assert!(b
            .verify("tok-keep", "1.2.3.4", TOKEN_TTL_SECS * 1000 + 3_000)
            .is_ok());

        // 注销后落盘同步清空，重启不会让 token 复活。
        assert!(b.logout("tok-keep"));
        let mut c = auth();
        c.load_sessions_from(&path, TOKEN_TTL_SECS * 1000 + 4_000);
        assert_eq!(c.session_count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_sessions_skips_expired() {
        let dir = std::env::temp_dir().join(format!("vigilrec_sess_exp_{}", std::process::id()));
        let path = dir.join("auth_sessions");
        let _ = std::fs::remove_file(&path);

        let mut a = auth();
        a.load_sessions_from(&path, 0);
        a.login("abc123", "1.2.3.4", "tok-old", 0).unwrap();

        let mut b = auth();
        b.load_sessions_from(&path, TOKEN_TTL_SECS * 1000 + 1);
        assert_eq!(b.session_count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_cleans_expired() {
        let mut a = auth();
        a.login("abc123", "1.2.3.4", "t1", 0).unwrap();
        a.login("abc123", "1.2.3.4", "t2", TOKEN_TTL_SECS * 1000)
            .unwrap();
        assert_eq!(a.prune_expired(TOKEN_TTL_SECS * 1000 + 1), 1);
        assert_eq!(a.session_count(), 1);
    }

    #[test]
    fn logout_and_logout_all() {
        let mut a = auth();
        a.login("abc123", "1.2.3.4", "t1", 0).unwrap();
        a.login("abc123", "1.2.3.4", "t2", 0).unwrap();
        assert!(a.logout("t1"));
        assert!(!a.logout("t1"));
        assert_eq!(a.logout_all(), 1);
        assert_eq!(a.session_count(), 0);
    }

    #[test]
    fn sessions_brief_never_leaks_tokens() {
        let mut a = auth();
        a.login("abc123", "1.2.3.4", "secret-token", 0).unwrap();
        let brief = a.sessions_brief();
        assert_eq!(brief.len(), 1);
        assert_eq!(brief[0].0.as_deref(), Some("1.2.3.4"));
        // 结构里根本没有 token 字段（编译期保证），这里只做存在性断言
        assert!(!format!("{brief:?}").contains("secret-token"));
    }

    #[test]
    fn extract_token_handles_bearer_and_bare() {
        assert_eq!(extract_token(Some("Bearer abc")).as_deref(), Some("abc"));
        assert_eq!(extract_token(Some("bearer abc")).as_deref(), Some("abc"));
        assert_eq!(extract_token(Some("BEARER  abc ")).as_deref(), Some("abc"));
        assert_eq!(extract_token(Some("abc")).as_deref(), Some("abc"));
        assert_eq!(extract_token(Some("   ")), None);
        assert_eq!(extract_token(Some("Bearer ")), None);
        assert_eq!(extract_token(None), None);
    }

    #[test]
    fn error_codes_and_statuses() {
        assert_eq!(AuthError::Missing.status(), 401);
        assert_eq!(AuthError::BadToken.status(), 401);
        assert_eq!(AuthError::IpMismatch.status(), 401);
        assert_eq!(
            AuthError::Locked {
                retry_after_secs: 9
            }
            .status(),
            429
        );
        assert_eq!(AuthError::SetupRequired.status(), 409);
        assert_eq!(AuthError::WeakPassword { reason: "x".into() }.status(), 400);
    }

    #[test]
    fn constants_match_doc() {
        const {
            assert!(TOKEN_TTL_SECS == 30 * 24 * 3600);
            assert!(TOKEN_RENEW_SECS == 7 * 24 * 3600);
            assert!(MAX_FAIL == 5);
            assert!(LOCKOUT_SECS == 900);
            assert!(MAX_SESSIONS == 16);
            assert!(MIN_PASSWORD_LEN == 6);
            // 续期阈值必须远小于 TTL，否则每次请求都续期
            assert!(TOKEN_RENEW_SECS * 4 <= TOKEN_TTL_SECS);
        }
    }
}
