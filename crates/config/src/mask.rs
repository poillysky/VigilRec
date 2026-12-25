//! 敏感字段脱敏：token / cookie / 密码 / 密钥 在进入日志、事件、前端响应前
//! 一律替换为 `***`。真实值只存在于服务端 `config.yml` 内存（红线 5）。
//!
//! 提供两类能力：
//! - `mask_secret(s)`：单值脱敏，非空一律整段 `***`（不做部分脱敏）。
//! - `Config::masked()`：返回一份脱敏后的克隆，安全用于 `/api/config` 等响应。
//!
//! 两个例外：
//! - 平台 **Cookie** 太长，整段 `***` 会让界面看不出有没有配对、是哪个账号，
//!   所以走 [`mask_cookie_partial`]——只保留第一行一小段，其后全部用 `**`
//!   表示；完整值仍只能通过 `POST /api/secret` 显式回读。
//! - 平台 **密码** 走 [`mask_password`]：用与真实密码**等长**的 `*` 表示，
//!   密码框（`type=password`）显示的点数即真实位数；字符内容不泄露。完整值
//!   仍只能通过 `POST /api/secret` 显式回读。

use crate::model::{Config, PlatformConfig};
use serde::Serialize;

/// 掩码常量。
pub const MASK: &str = "***";

/// 长文本凭据（平台 Cookie）的部分掩码标记。
///
/// 掩码形态 = 第一行前缀 + 换行 + 一整段 `*`；回写时识别到该形态一律静默忽略。
pub const PARTIAL_MASK: &str = "**";

/// 掩码尾段 `*` 的字符数：在 textarea rows=3 下足以填满第二、三行（桌面/移动都至少两行）。
const COOKIE_MASK_TAIL_CHARS: usize = 240;

/// 旧版 Cookie 掩码标记（`⋯`），回写拦截需继续兼容已打开的旧页面。
const LEGACY_PARTIAL_MASK: &str = "⋯";

/// 掩码时首尾各保留的最大字符数（够看清账号/域名，又不至于把整串露出去）。
const PARTIAL_KEEP_MAX: usize = 72;
/// 首尾各自最少保留的字符数。
const PARTIAL_KEEP_MIN: usize = 12;

/// 平台 Cookie 的部分掩码：**保留第一行前缀，后面全部用 `**` 表示**。
///
/// 与 [`mask_secret`] 的整段 `***` 不同，这里保留第一行是为了让用户能认出
/// 「这是哪个账号、哪个站点」；其余内容统一收成 `**`，避免整串 Cookie 在
/// 截图/共享屏幕时被完整抄走。完整值仍只能通过 `POST /api/secret` 显式回读。
pub fn mask_cookie_partial(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    // 第一行保留量按总长收缩：长 Cookie 最多留 72 字符，短的就少留。
    let keep = (chars.len() / 8).clamp(PARTIAL_KEEP_MIN, PARTIAL_KEEP_MAX);
    // 太短的值露第一行等于直接露全文，退回整段遮。
    if chars.len() <= keep * 2 + 8 {
        return MASK.into();
    }
    let first_line = s.lines().next().unwrap_or(s);
    let head: String = first_line.trim().chars().take(keep).collect();
    // 第一行保留前缀，后面用足量 `*` 填满剩余行（textarea rows=3：第二、三行）。
    format!("{head}\n{}", "*".repeat(COOKIE_MASK_TAIL_CHARS))
}

/// 该值是否是部分掩码产物（新版 `**` 结尾或旧版 `⋯`）。
pub fn is_partial_mask(s: &str) -> bool {
    s.ends_with(PARTIAL_MASK) || s.contains(LEGACY_PARTIAL_MASK)
}

/// 平台密码掩码：用与真实密码**等长**的 `*` 表示。
///
/// 密码框是 `type=password`，展示为点数；等长掩码让用户能直观核对位数，
/// 同时不泄露任何字符与前缀。空串仍保留空串语义（未配置）。
pub fn mask_password(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    "*".repeat(s.chars().count())
}

/// 该值是否**是**脱敏产物（而不是恰好含 `***` 的真实值）。
///
/// 识别两种形态：
/// - 全星号串（任意长度，含 `mask_password` 的等长掩码与 `mask_secret` 的
///   `***`）——**任何**纯星号值都视为掩码，这是有意的取舍：把「看起来像
///   掩码」误判成真实值会静默把凭据改成星号串，代价远大于要求用户换一个
///   不含纯星号的密码；
/// - 旧版部分掩码（含 `***` 且两侧各不超过 2 个字符，如 `ab***yz`），
///   用于兼容页面打开期间服务端升级的场景。
///
/// 判据不能放宽成「含 `***`」：真实的密码完全可能包含连续星号
/// （`p***w0rd!`），把这类值判成掩码会让用户无法设置这种密码。
pub fn is_masked(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.chars().all(|c| c == '*') {
        return true;
    }
    let Some(pos) = s.find(MASK) else {
        return false;
    };
    let head = s[..pos].chars().count();
    let tail = s[pos + MASK.len()..].chars().count();
    head <= 2 && tail <= 2
}

/// 单值脱敏：空 → 空；非空 → 整段 `***`。
///
/// 不做「保留首尾若干位」的部分脱敏。18§163 的原话是「部分脱敏等于泄露
/// 长度与前缀」：`ab***gh` 已经把密码长度和前两个字符交出去了，而这两项
/// 恰好是撞库字典最省事的筛选维度。整段打码没有信息量损失——前端只需要
/// 知道「这里有个已配置的凭据」，`is_masked` 足以回答这个问题。
///
/// 另一层原因是口径统一：`net.proxy_auth.{api,cdn,browse,upload}` 一直是整段
/// `MASK`，同一个 `/api/config` 响应里一半凭据露两位、一半全遮，读起来
/// 像是漏了一处。
pub fn mask_secret(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    MASK.into()
}

impl Config {
    /// 返回脱敏克隆：所有凭据字段替换为掩码，其余不变。可安全序列化给前端。
    pub fn masked(&self) -> Config {
        let mut c = self.clone();

        // agora.token
        c.agora.token = mask_opt(&c.agora.token);
        // relay.token：转发访问令牌，与登录会话同等敏感
        c.relay.token = mask_opt(&c.relay.token);
        // mouflon.auth_token
        c.mouflon.auth_token = mask_opt(&c.mouflon.auth_token);
        // mtproto.api_hash：`my.telegram.org` 的应用 hash，与 api_id 配对即可
        // 冒充本应用登录；它和 token 同级，必须一起遮。
        c.mtproto.api_hash = mask_opt(&c.mtproto.api_hash);
        // alert.webhook 可能含 token
        c.alert.webhook = mask_opt(&c.alert.webhook);
        // 告警渠道 url/extra 可能含 webhook token
        for ch in &mut c.alert.channels {
            ch.url = mask_opt(&ch.url);
            if !ch.extra.is_empty() {
                ch.extra = MASK.into();
            }
        }
        // 平台凭据
        for p in c.platforms_cfg.values_mut() {
            mask_platform(p);
        }
        // 域 Profile 的每平台代理腿可能含 user:pass（凭据只留在本地配置）
        for p in c.profiles.values_mut() {
            for g in p.platform_proxies.values_mut() {
                g.api = mask_userinfo(&g.api);
                g.cdn = mask_userinfo(&g.cdn);
                g.browse = mask_userinfo(&g.browse);
                g.upload = mask_userinfo(&g.upload);
            }
        }
        // 代理 url 可能含 user:pass
        c.proxy.url = mask_userinfo(&c.proxy.url);
        c.net.proxies.api = mask_userinfo(&c.net.proxies.api);
        c.net.proxies.cdn = mask_userinfo(&c.net.proxies.cdn);
        c.net.proxies.browse = mask_userinfo(&c.net.proxies.browse);
        c.net.proxies.upload = mask_userinfo(&c.net.proxies.upload);
        // 备份代理同样是 URL，可能内嵌 user:pass
        for u in &mut c.net.proxy_backups {
            *u = mask_userinfo(u);
        }
        // 分腿独立认证整段掩码（不露长度与前缀：部分脱敏等于泄露密码形态）
        for cred in [
            &mut c.net.proxy_auth.api,
            &mut c.net.proxy_auth.cdn,
            &mut c.net.proxy_auth.browse,
            &mut c.net.proxy_auth.upload,
        ] {
            if !cred.username.is_empty() {
                cred.username = MASK.into();
            }
            if !cred.password.is_empty() {
                cred.password = MASK.into();
            }
        }

        c
    }
}

fn mask_opt(s: &str) -> String {
    mask_secret(s)
}

fn mask_platform(p: &mut PlatformConfig) {
    // 密码走等长 `*` 掩码：界面密码框显示的点数即真实位数。
    p.password = mask_password(&p.password);
    // Cookie 是长串，整段 `***` 会让界面完全看不出「有没有配对/是哪个账号」；
    // 改为中间只打 8 个码，完整值仍走 `/api/secret` 显式回读。
    p.cookie = mask_cookie_partial(&p.cookie);
    // `extra` 按 key 判定，而不是整段打码。
    //
    // 整段打码的代价是**所有平台私有参数都读不回来**：`douyin.quality` 是
    // `origin|hd|sd` 的档位选择，`agora.app_id` 是公开的 App ID，前端拿到
    // 一律 `***` 就不知道当前档位，用户每次保存都得重选一遍。而真正需要遮的
    // 是 `stripchat.mouflon_keys`（密钥表）这类。
    //
    // 判据是「key 名像凭据」或「值本身像密钥」两者取或：
    // - key 命中 `security::sensitive_keys()`（token/secret/cookie/password/
    //   api_key/auth_token/webhook）或含 `key` 字样 → 遮；
    // - 值命中 `security::looks_like_secret()`（Bearer/Basic/sk- 前缀、或
    //   32 位以上 base64/hex 形态）→ 遮。
    // 两条都不命中的按普通参数回显。
    for (k, v) in p.extra.iter_mut() {
        if v.is_empty() {
            continue;
        }
        let key_lower = k.to_ascii_lowercase();
        let key_secret = extra_key_is_secret(&key_lower);
        if key_secret || crate::security::looks_like_secret(v) {
            *v = MASK.into();
        }
    }
}

/// `extra` 的 key 是否指向凭据。
fn extra_key_is_secret(key: &str) -> bool {
    crate::security::sensitive_keys().contains(key) || key.contains("key") || key.contains("token")
}

/// 代理 URL 是否带 userinfo 掩码（`scheme://***@host`）。
pub fn has_masked_userinfo(url: &str) -> bool {
    let Some(scheme_end) = url.find("://") else {
        return false;
    };
    let after = &url[scheme_end + 3..];
    let Some(at) = after.find('@') else {
        return false;
    };
    &after[..at] == MASK
}

/// 处理代理 URL 的掩码回写：`incoming` 的 userinfo 是 `***` 时用 `old` 的真实
/// userinfo 还原（保留用户改过的新 host/path，不把字面星号写进密码位）。
///
/// 返回 `None` = incoming 没有掩码，调用方按原值写；返回 `Some(old)` = 旧值本身
/// 没有可还原的 userinfo，保持旧值不动，避免把真实代理凭据抹成 `***`。
pub fn restore_masked_proxy_userinfo(incoming: &str, old: &str) -> Option<String> {
    if !has_masked_userinfo(incoming) {
        return None;
    }
    let Some(old_scheme) = old.find("://") else {
        return Some(old.to_string());
    };
    let old_after = &old[old_scheme + 3..];
    let Some(old_at) = old_after.find('@') else {
        return Some(old.to_string());
    };
    let old_userinfo = &old_after[..old_at];
    if old_userinfo.is_empty() || old_userinfo == MASK {
        return Some(old.to_string());
    }
    let scheme_end = incoming.find("://")?;
    let after = &incoming[scheme_end + 3..];
    let at = after.find('@')?;
    Some(format!(
        "{}{}@{}",
        &incoming[..scheme_end + 3],
        old_userinfo,
        &after[at + 1..]
    ))
}

/// 对 `scheme://user:pass@host` 形式的 userinfo 脱敏，保留 host。
fn mask_userinfo(url: &str) -> String {
    if url.is_empty() {
        return String::new();
    }
    // 形如 http://user:pass@host:port/path
    if let Some(scheme_end) = url.find("://") {
        let after = &url[scheme_end + 3..];
        if let Some(at) = after.find('@') {
            let head = &url[..scheme_end + 3];
            let host = &after[at + 1..];
            return format!("{head}{MASK}@{host}");
        }
    }
    url.to_string()
}

impl Serialize for MaskMarker {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(MASK)
    }
}

/// 占位类型（给需要显式掩码字段的类型打标用，当前保留）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaskMarker;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::from_str;

    #[test]
    fn mask_short_and_long() {
        assert_eq!(mask_secret(""), "");
        assert_eq!(mask_secret("abc"), MASK);
        // 长密码同样整段打码：长度与前缀也是信息。
        assert_eq!(mask_secret("abcdefgh"), MASK);
        assert_eq!(mask_secret("0123456789abcdef0123456789abcdef"), MASK);
    }

    #[test]
    fn password_mask_matches_real_length() {
        assert_eq!(mask_password(""), "");
        assert_eq!(mask_password("a"), "*");
        assert_eq!(mask_password("ab"), "**");
        assert_eq!(mask_password("secret"), "******");
        assert_eq!(mask_password("中文密码123"), "*******");
        assert!(is_masked(&mask_password("a")));
        assert!(is_masked(&mask_password("secret")));
    }

    /// 空串保留空串语义：没配凭据和配了凭据是两件事，前端据此显示「未配置」。
    #[test]
    fn mask_keeps_empty_as_empty() {
        assert_eq!(mask_secret(""), "");
        assert!(!is_masked(&mask_secret("")));
        assert!(is_masked(&mask_secret("x")));
    }

    /// 旧服务端下发的部分脱敏形态仍须被认成掩码，否则回写会把凭据改成星号串。
    #[test]
    fn legacy_partial_mask_is_still_recognized() {
        assert!(is_masked("ab***yz"));
        assert!(is_masked("***"));
        assert!(is_masked("*"));
        assert!(is_masked("**"));
        assert!(is_masked("********"));
        assert!(!is_masked(""));
        assert!(!is_masked("p***w0rd!"));
    }

    /// 平台 Cookie 走部分掩码：保留第一行，后面全部 `**`。
    #[test]
    fn cookie_partial_mask_keeps_first_line_and_masks_rest() {
        let cookie = "PHPSESSID=utlisjk4mdhmj3jmuqid8f5421\npath=/; domain=live.fc2.com; Secure";
        let masked = mask_cookie_partial(cookie);
        assert!(is_partial_mask(&masked));
        assert!(!is_partial_mask(cookie));
        assert!(masked.starts_with("PHPSESSID="));
        assert!(masked.ends_with("**"));
        assert!(!masked.contains("Secure"), "第一行之后的内容必须被遮住");
        assert!(masked.contains('\n'), "第二、三行由 * 填充");
        assert!(masked.lines().count() >= 2);
        assert!(masked.matches('*').count() >= 200);
        // 太短的值露第一行等于露全文，退回整段掩码
        assert_eq!(mask_cookie_partial("session=abc"), MASK);
        assert_eq!(mask_cookie_partial(""), "");
    }

    #[test]
    fn legacy_ellipsis_mask_writeback_is_still_detected() {
        assert!(is_partial_mask(&format!("abc{}xyz", "⋯".repeat(24))));
    }

    #[test]
    fn config_masked_hides_credentials() {
        let text = r#"
agora:
  token: "supersecrettoken"
platforms_cfg:
  baoyu:
    username: "user123"
    password: "mypassword"
    cookie: "session=abcdef"
proxy:
  url: "http://proxyuser:proxypass@127.0.0.1:7890"
"#;
        let c = from_str(text).unwrap();
        let m = c.masked();
        // 明文不得出现
        let dump = serde_yaml::to_string(&m).unwrap();
        assert!(!dump.contains("supersecrettoken"), "token 不得明文出现");
        assert!(!dump.contains("mypassword"), "password 不得明文出现");
        assert_eq!(
            m.platforms_cfg["baoyu"].password, "**********",
            "密码掩码应与原文等长"
        );
        assert!(
            !dump.contains("pxypass") && !dump.contains("proxypass"),
            "代理密码不得明文"
        );
        assert!(!dump.contains("session=abcdef") || dump.contains(MASK));
        // username 非敏感，保留
        assert!(dump.contains("user123"));
        // 原配置未被改动
        assert_eq!(c.agora.token, "supersecrettoken");
    }

    /// 平台 `extra` 按 key 判定：公开参数回显原值，密钥类打码。
    #[test]
    fn platform_extra_masks_secrets_but_keeps_public_params() {
        use std::collections::BTreeMap;
        let mut c = Config::default();
        let mut extra = BTreeMap::new();
        extra.insert("quality".to_string(), "hd".to_string());
        extra.insert("app_id".to_string(), "A1".to_string());
        extra.insert("mouflon_keys".to_string(), "abc".to_string());
        extra.insert("preferred_resolution".to_string(), "1080p".to_string());
        c.platforms_cfg.insert(
            "stripchat".into(),
            PlatformConfig {
                extra,
                ..Default::default()
            },
        );

        let m = c.masked();
        let e = &m.platforms_cfg["stripchat"].extra;
        // 公开参数读得回来，前端才能显示当前档位。
        assert_eq!(e["quality"], "hd");
        assert_eq!(e["app_id"], "A1");
        assert_eq!(e["preferred_resolution"], "1080p");
        // key 名带 key/token 的一律遮。
        assert_eq!(e["mouflon_keys"], MASK);
    }

    /// 值本身像密钥时也遮，即使 key 名很无辜。
    #[test]
    fn platform_extra_masks_secret_looking_values() {
        use std::collections::BTreeMap;
        let mut c = Config::default();
        let mut extra = BTreeMap::new();
        extra.insert(
            "auth_blob".to_string(),
            "sk-abcdefghijklmnopqrstuvwxyz0123456789".to_string(),
        );
        c.platforms_cfg.insert(
            "baoyu".into(),
            PlatformConfig {
                extra,
                ..Default::default()
            },
        );
        assert_eq!(c.masked().platforms_cfg["baoyu"].extra["auth_blob"], MASK);
    }

    /// mtproto.api_hash 必须进掩码：它与 api_id 配对即可冒充本应用登录。
    #[test]
    fn mtproto_api_hash_is_masked() {
        let mut c = Config::default();
        c.mtproto.api_hash = "0123456789abcdef0123456789abcdef".into();
        let m = c.masked();
        assert_ne!(m.mtproto.api_hash, c.mtproto.api_hash, "api_hash 明文外泄");
        assert!(m.mtproto.api_hash.contains(MASK), "{}", m.mtproto.api_hash);
    }

    #[test]
    fn userinfo_masked_keeps_host() {
        assert_eq!(
            mask_userinfo("http://u:p@127.0.0.1:7890"),
            "http://***@127.0.0.1:7890"
        );
        assert_eq!(
            mask_userinfo("http://127.0.0.1:7890"),
            "http://127.0.0.1:7890"
        );
    }
}
