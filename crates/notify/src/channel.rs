//! 渠道抽象（`docs/2-分层设计/18-通知与告警分发.md` §4）。
//!
//! ## 为什么 `extra` 是单字段
//!
//! 配置里每条渠道只有 `kind`/`url`/`extra`（红线 4：与 `refs/girlcams/app/config.yml`
//! 1:1）。每个 kind 对 `extra` 的解释不同（telegram 是 `chat_id`、bark 是
//! `device_key`、wxpusher 是 `appToken|uids`…），解释逻辑集中在各渠道的
//! [`ChannelSpec::parse_extra`]。
//!
//! ## 为什么解析失败要在装配期报错
//!
//! 用户把 `chat_id` 写成 `-100123456 ` （尾随空格）或忘了填 `device_key` 时，
//! 若拖到发送那一刻才发现，第一条真实告警就丢了——而告警恰恰是「出事时才有用」
//! 的东西。所以 [`ChannelSpec::build`] 在装配阶段就把配置解析成
//! [`ReadyChannel`]，解析不过直接进 [`ChannelError`]，`Dispatcher` 会在启动日志里
//! 列出全部「配了但用不了」的渠道。

use std::fmt;

use serde::{Deserialize, Serialize};
use vigilrec_config::security;

use crate::event::Event;

/// 渠道类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelKind {
    /// 通用 Webhook（JSON body）。
    Generic,
    /// Telegram Bot API。
    Telegram,
    /// Discord Webhook。
    Discord,
    /// Bark（iOS）。
    Bark,
    /// Gotify（自托管）。
    Gotify,
    /// Ntfy。
    Ntfy,
    /// SMTP 邮件。
    Email,
    /// WxPusher（微信）。
    Wxpusher,
}

impl ChannelKind {
    /// 线上字面量（`channels[].kind` 的取值）。
    pub fn as_str(self) -> &'static str {
        match self {
            ChannelKind::Generic => "generic",
            ChannelKind::Telegram => "telegram",
            ChannelKind::Discord => "discord",
            ChannelKind::Bark => "bark",
            ChannelKind::Gotify => "gotify",
            ChannelKind::Ntfy => "ntfy",
            ChannelKind::Email => "email",
            ChannelKind::Wxpusher => "wxpusher",
        }
    }

    /// 解析 `channels[].kind`。
    ///
    /// **空串按 `generic`**（18§5.2「`channels[].kind` 为空按 `generic`」）；
    /// 大小写不敏感（这是用户手写配置，`Telegram` 与 `telegram` 都该认——
    /// 与 `notify_on` 的大小写敏感不同：那个是**事件键**，拼错等于静默关掉一类告警，
    /// 这个是**渠道类型**，拼错只会让渠道降级成 generic，看得见）。
    pub fn parse(raw: &str) -> Option<Self> {
        let t = raw.trim();
        if t.is_empty() {
            return Some(ChannelKind::Generic);
        }
        let lower = t.to_ascii_lowercase();
        Self::all().into_iter().find(|k| k.as_str() == lower)
    }

    /// 全部类型。
    pub fn all() -> [ChannelKind; 8] {
        [
            ChannelKind::Generic,
            ChannelKind::Telegram,
            ChannelKind::Discord,
            ChannelKind::Bark,
            ChannelKind::Gotify,
            ChannelKind::Ntfy,
            ChannelKind::Email,
            ChannelKind::Wxpusher,
        ]
    }

    /// 该渠道是否需要 `url`。
    ///
    /// 只有 `email` 例外：它的 `url` 是 `smtp://user@host:port`，仍然需要，
    /// 所以全部为 true。留这个方法是为了让装配期校验能按 kind 分派。
    pub fn needs_url(self) -> bool {
        true
    }

    /// `extra` 是否必填。
    ///
    /// `telegram`（chat_id）、`bark`（device_key）、`gotify`（token）、
    /// `email`（`授权码|收件人`）、`wxpusher`（`appToken|uids`）必填；
    /// `generic`/`discord`/`ntfy` 的 `extra` 可空（discord 的 username 可空、
    /// ntfy 的 token 可空）。
    pub fn extra_required(self) -> bool {
        matches!(
            self,
            ChannelKind::Telegram
                | ChannelKind::Bark
                | ChannelKind::Gotify
                | ChannelKind::Email
                | ChannelKind::Wxpusher
        )
    }

    /// `extra` 的字段说明（装配期报错时给出「该怎么填」）。
    pub fn extra_hint(self) -> &'static str {
        match self {
            ChannelKind::Generic => "extra 可留空",
            ChannelKind::Telegram => "extra 填 chat_id（如 -100123456）",
            ChannelKind::Discord => "extra 填 username（可留空）",
            ChannelKind::Bark => "extra 填 device_key",
            ChannelKind::Gotify => "extra 填应用 token",
            ChannelKind::Ntfy => "extra 填可选 Bearer token",
            ChannelKind::Email => "extra 填「授权码|收件人」",
            ChannelKind::Wxpusher => "extra 填「appToken|uids」，uids 逗号分隔",
        }
    }
}

impl fmt::Display for ChannelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 渠道错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChannelError {
    /// 配置非法（装配期）。
    #[error("{kind} 渠道配置非法：{reason}")]
    BadConfig {
        /// 渠道类型字面量。
        kind: &'static str,
        /// 具体原因。
        reason: String,
    },
    /// 网络错误（可重试）。
    #[error("{kind} 网络错误：{detail}")]
    Network {
        /// 渠道类型字面量。
        kind: &'static str,
        /// 细节。
        detail: String,
    },
    /// 远端返回非 2xx（按状态码决定是否重试）。
    #[error("{kind} 返回 HTTP {status}")]
    Status {
        /// 渠道类型字面量。
        kind: &'static str,
        /// 状态码。
        status: u16,
    },
    /// 远端返回 2xx 但语义失败（Bark `code != 200`、WxPusher `code != 1000`）。
    #[error("{kind} 语义失败：{detail}")]
    Rejected {
        /// 渠道类型字面量。
        kind: &'static str,
        /// 细节。
        detail: String,
    },
}

impl ChannelError {
    /// 稳定错误码（日志与测试断言用）。
    pub fn code(&self) -> &'static str {
        match self {
            ChannelError::BadConfig { .. } => "notify.bad_config",
            ChannelError::Network { .. } => "notify.network",
            ChannelError::Status { .. } => "notify.status",
            ChannelError::Rejected { .. } => "notify.rejected",
        }
    }

    /// 是否值得重试。
    ///
    /// 18§8：网络错误 / 408 / 429 / 5xx 重试 2 次；其它 4xx 不重试。
    /// `BadConfig` 恒不重试——配置错了，重试 100 次还是错。
    pub fn is_retryable(&self) -> bool {
        match self {
            ChannelError::BadConfig { .. } => false,
            ChannelError::Network { .. } => true,
            ChannelError::Status { status, .. } => {
                matches!(*status, 408 | 429 | 500..=599)
            }
            ChannelError::Rejected { .. } => false,
        }
    }
}

/// 装配后的渠道：kind + 已解析的 `extra` + 已校验的 `url`。
///
/// 与 [`vigilrec_config::model::AlertChannel`] 的区别：那个是**原始配置**，
/// 这个是**已验证可用**的形态。`Dispatcher` 只持有后者。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelSpec {
    /// 渠道类型。
    pub kind: ChannelKind,
    /// 已规范化的端点 URL（`email` 是 `smtp://user@host:port`）。
    pub url: String,
    /// `extra` 的解析结果（按 kind 解释）。
    pub extra: ExtraParams,
}

/// 按 kind 解析后的 `extra`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtraParams {
    /// 无额外参数。
    None,
    /// 单个值（telegram chat_id / bark device_key / gotify token / ntfy token /
    /// discord username）。
    One(String),
    /// 邮件：授权码 + 收件人。
    Email {
        /// SMTP 授权码（QQ/163 用授权码而非登录密码）。
        auth_code: String,
        /// 收件人（支持多个，逗号分隔已在解析期拆开）。
        recipients: Vec<String>,
    },
    /// WxPusher：appToken + uids。
    Wxpusher {
        /// 应用令牌（`AT_xxx`）。
        app_token: String,
        /// 接收者 UID 列表（`UID_xxx`）。
        uids: Vec<String>,
    },
}

impl ExtraParams {
    /// 取单值（非 `One` 变体返回 `None`）。
    pub fn one(&self) -> Option<&str> {
        match self {
            ExtraParams::One(v) => Some(v.as_str()),
            _ => None,
        }
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        match self {
            ExtraParams::None => true,
            ExtraParams::One(v) => v.is_empty(),
            ExtraParams::Email {
                auth_code,
                recipients,
            } => auth_code.is_empty() || recipients.is_empty(),
            ExtraParams::Wxpusher { app_token, uids } => app_token.is_empty() || uids.is_empty(),
        }
    }
}

impl ChannelSpec {
    /// 从原始配置装配。
    ///
    /// 顺序：①`kind` 解析（未知即错）②`url` 校验（scheme 白名单 + 非空 host）
    /// ③`extra` 按 kind 解析 ④必填项校验。任何一步失败都返回
    /// `BadConfig`，`reason` 里带「该怎么填」的提示。
    pub fn build(kind_raw: &str, url_raw: &str, extra_raw: &str) -> Result<Self, ChannelError> {
        let kind = ChannelKind::parse(kind_raw).ok_or_else(|| ChannelError::BadConfig {
            kind: "unknown",
            reason: format!(
                "未知渠道类型 `{kind_raw}`，可选：{}",
                ChannelKind::all()
                    .iter()
                    .map(|k| k.as_str())
                    .collect::<Vec<_>>()
                    .join("/")
            ),
        })?;
        let url = url_raw.trim();
        if url.is_empty() {
            return Err(ChannelError::BadConfig {
                kind: kind.as_str(),
                reason: "url 不能为空".into(),
            });
        }
        let extra = parse_extra(kind, extra_raw)?;
        if kind.extra_required() && extra.is_empty() {
            return Err(ChannelError::BadConfig {
                kind: kind.as_str(),
                reason: kind.extra_hint().to_string(),
            });
        }
        Ok(Self {
            kind,
            url: normalize_url(kind, url)?,
            extra,
        })
    }

    /// 日志安全的端点描述（不含凭据）。
    pub fn safe_endpoint(&self) -> String {
        security::safe_url_for_log(&self.url)
    }
}

/// 按 kind 解析 `extra`。
pub fn parse_extra(kind: ChannelKind, raw: &str) -> Result<ExtraParams, ChannelError> {
    let t = raw.trim();
    let bad = |reason: String| ChannelError::BadConfig {
        kind: kind.as_str(),
        reason,
    };
    match kind {
        ChannelKind::Generic => Ok(if t.is_empty() {
            ExtraParams::None
        } else {
            ExtraParams::One(t.to_string())
        }),
        ChannelKind::Discord | ChannelKind::Ntfy => Ok(if t.is_empty() {
            ExtraParams::None
        } else {
            ExtraParams::One(t.to_string())
        }),
        ChannelKind::Telegram | ChannelKind::Bark | ChannelKind::Gotify => {
            Ok(ExtraParams::One(t.to_string()))
        }
        ChannelKind::Email => {
            // `授权码|收件人`：竖线分隔。用 `|` 而不是 `,` 是因为邮箱地址本身
            // 可能出现在「显示名 <addr@host>」里，逗号做分隔符会切坏。
            let Some((code, recv)) = t.split_once('|') else {
                return Err(bad(
                    "extra 必须是「授权码|收件人」，例如 `abcd1234|me@example.com`".into(),
                ));
            };
            let code = code.trim();
            let recipients: Vec<String> = recv
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            if code.is_empty() {
                return Err(bad("extra 里授权码为空".into()));
            }
            if recipients.is_empty() {
                return Err(bad("extra 里没有收件人".into()));
            }
            for r in &recipients {
                if !r.contains('@') || r.starts_with('@') || r.ends_with('@') {
                    return Err(bad(format!("收件人 `{r}` 不是合法邮箱地址")));
                }
            }
            Ok(ExtraParams::Email {
                auth_code: code.to_string(),
                recipients,
            })
        }
        ChannelKind::Wxpusher => {
            let Some((token, uids)) = t.split_once('|') else {
                return Err(bad(
                    "extra 必须是「appToken|uids」，例如 `AT_xxx|UID_a,UID_b`".into(),
                ));
            };
            let token = token.trim();
            let list: Vec<String> = uids
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            if token.is_empty() {
                return Err(bad("extra 里 appToken 为空".into()));
            }
            if list.is_empty() {
                return Err(bad("extra 里没有 uids".into()));
            }
            Ok(ExtraParams::Wxpusher {
                app_token: token.to_string(),
                uids: list,
            })
        }
    }
}

/// 规范化端点 URL。
///
/// `email` 走 `smtp://` / `smtps://`（TLS 由端口决定：465 隐式 TLS、
/// 587 STARTTLS），其余走 `http(s)`。**白名单而不是黑名单**：出站 scheme
/// 交给 HTTP 客户端就是任意协议访问，`file://` 一类的代价太大。
fn normalize_url(kind: ChannelKind, raw: &str) -> Result<String, ChannelError> {
    let bad = |reason: String| ChannelError::BadConfig {
        kind: kind.as_str(),
        reason,
    };
    if kind == ChannelKind::Email {
        let lower = raw.to_ascii_lowercase();
        if !lower.starts_with("smtp://") && !lower.starts_with("smtps://") {
            return Err(bad(
                "email 的 url 必须是 `smtp://user@host:port`（账号在 userinfo，密码在 extra）"
                    .into(),
            ));
        }
        let rest = raw.split_once("://").map(|(_, r)| r).unwrap_or("");
        let host_part = rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest);
        if host_part.is_empty() || host_part.starts_with(':') {
            return Err(bad("email 的 url 缺 host".into()));
        }
        return Ok(raw.to_string());
    }
    // telegram 的 token 就在 URL path 里，这里不做 userinfo 检查
    // （`https://api.telegram.org/bot<TOKEN>/sendMessage` 没有 userinfo）。
    match security::validate_outbound_url(raw) {
        Ok(u) => Ok(u),
        Err(e) => Err(bad(format!("url 非法：{}", e.message()))),
    }
}

/// 渠道实现。
#[async_trait::async_trait]
pub trait Channel: Send + Sync {
    /// 渠道类型。
    fn kind(&self) -> ChannelKind;

    /// 发送一条事件。
    async fn send(&self, ev: &Event) -> Result<(), ChannelError>;

    /// 渠道的日志安全标识（不含凭据，用于 `tracing` 与装配报告）。
    fn label(&self) -> String {
        format!("{}#{}", self.kind().as_str(), self.id_suffix())
    }

    /// 可区分同一类型多实例的短标识。
    ///
    /// 默认实现返回空串；有凭据的渠道覆写成「凭据前 4 位 + 长度」之外的东西——
    /// **不能露凭据片段**，所以用 `url` 的 host 或 `chat_id` 这类非密字段。
    fn id_suffix(&self) -> String {
        String::new()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn kind_parsing_defaults_to_generic() {
        assert_eq!(ChannelKind::parse(""), Some(ChannelKind::Generic));
        assert_eq!(ChannelKind::parse("  "), Some(ChannelKind::Generic));
        assert_eq!(ChannelKind::parse("Telegram"), Some(ChannelKind::Telegram));
        assert_eq!(ChannelKind::parse(" DISCORD "), Some(ChannelKind::Discord));
        assert_eq!(ChannelKind::parse("slack"), None);
    }

    #[test]
    fn all_kinds_roundtrip() {
        for k in ChannelKind::all() {
            assert_eq!(ChannelKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(ChannelKind::all().len(), 8);
    }

    #[test]
    fn email_extra_splits_code_and_recipients() {
        let e = parse_extra(ChannelKind::Email, "abcd1234|a@x.com,b@y.com").unwrap();
        match e {
            ExtraParams::Email {
                auth_code,
                recipients,
            } => {
                assert_eq!(auth_code, "abcd1234");
                assert_eq!(recipients, vec!["a@x.com", "b@y.com"]);
            }
            other => panic!("期望 Email，实得 {other:?}"),
        }
    }

    #[test]
    fn email_extra_rejects_missing_separator_and_bad_address() {
        assert!(parse_extra(ChannelKind::Email, "abcd1234").is_err());
        assert!(parse_extra(ChannelKind::Email, "|a@x.com").is_err());
        assert!(parse_extra(ChannelKind::Email, "code|").is_err());
        assert!(parse_extra(ChannelKind::Email, "code|notanemail").is_err());
        assert!(parse_extra(ChannelKind::Email, "code|@x.com").is_err());
    }

    #[test]
    fn wxpusher_extra_splits_token_and_uids() {
        let e = parse_extra(ChannelKind::Wxpusher, "AT_xxx|UID_a, UID_b").unwrap();
        match e {
            ExtraParams::Wxpusher { app_token, uids } => {
                assert_eq!(app_token, "AT_xxx");
                assert_eq!(uids, vec!["UID_a", "UID_b"]);
            }
            other => panic!("期望 Wxpusher，实得 {other:?}"),
        }
        assert!(parse_extra(ChannelKind::Wxpusher, "AT_xxx").is_err());
        assert!(parse_extra(ChannelKind::Wxpusher, "AT_xxx|").is_err());
    }

    #[test]
    fn build_rejects_missing_required_extra() {
        let e = ChannelSpec::build("telegram", "https://api.telegram.org/botX/sendMessage", "")
            .unwrap_err();
        assert_eq!(e.code(), "notify.bad_config");
        assert!(e.to_string().contains("chat_id"), "{e}");

        // generic 的 extra 可空。
        assert!(ChannelSpec::build("generic", "https://example.com/hook", "").is_ok());
    }

    #[test]
    fn build_rejects_unknown_kind_and_bad_url() {
        let e = ChannelSpec::build("slack", "https://example.com", "").unwrap_err();
        assert!(e.to_string().contains("未知渠道类型"), "{e}");

        let e = ChannelSpec::build("generic", "file:///etc/passwd", "").unwrap_err();
        assert!(e.to_string().contains("url 非法"), "{e}");

        let e = ChannelSpec::build("generic", "", "").unwrap_err();
        assert!(e.to_string().contains("不能为空"), "{e}");
    }

    #[test]
    fn email_url_requires_smtp_scheme() {
        let ok = ChannelSpec::build(
            "email",
            "smtp://me%40qq.com@smtp.qq.com:465",
            "code|a@x.com",
        )
        .unwrap();
        assert_eq!(ok.kind, ChannelKind::Email);
        let e = ChannelSpec::build("email", "https://qq.com", "code|a@x.com").unwrap_err();
        assert!(e.to_string().contains("smtp://"), "{e}");
        let e = ChannelSpec::build("email", "smtp://", "code|a@x.com").unwrap_err();
        assert!(e.to_string().contains("缺 host"), "{e}");
    }

    #[test]
    fn retry_policy_matches_doc() {
        assert!(!ChannelError::BadConfig {
            kind: "generic",
            reason: "x".into()
        }
        .is_retryable());
        assert!(ChannelError::Network {
            kind: "generic",
            detail: "timeout".into()
        }
        .is_retryable());
        for s in [408u16, 429, 500, 502, 503, 599] {
            assert!(
                ChannelError::Status {
                    kind: "generic",
                    status: s
                }
                .is_retryable(),
                "{s} 应可重试"
            );
        }
        for s in [400u16, 401, 403, 404, 422] {
            assert!(
                !ChannelError::Status {
                    kind: "generic",
                    status: s
                }
                .is_retryable(),
                "{s} 不该重试"
            );
        }
        assert!(!ChannelError::Rejected {
            kind: "bark",
            detail: "code=400".into()
        }
        .is_retryable());
    }

    #[test]
    fn safe_endpoint_hides_userinfo() {
        let spec = ChannelSpec::build(
            "email",
            "smtp://me%40qq.com@smtp.qq.com:465",
            "code|a@x.com",
        )
        .unwrap();
        // smtp:// 不是 http(s)，safe_url_for_log 会整体打成 ***。
        assert_eq!(spec.safe_endpoint(), vigilrec_config::security::REDACTED);
        let spec = ChannelSpec::build("generic", "https://example.com/hook", "").unwrap();
        assert_eq!(spec.safe_endpoint(), "https://example.com/hook");
    }

    #[test]
    fn extra_hints_are_populated_for_required_kinds() {
        for k in ChannelKind::all() {
            if k.extra_required() {
                assert!(!k.extra_hint().is_empty(), "{k} 缺提示");
                assert!(k.extra_hint().contains("extra"), "{k} 提示没提 extra");
            }
        }
    }
}
