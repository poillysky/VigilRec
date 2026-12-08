//! Telegram Bot API（`18§4.1` / `refs/bililive-go/src/notify/telegram/telegram.go`）。
//!
//! `POST https://api.telegram.org/bot<TOKEN>/sendMessage`，body
//! `{chat_id,text,disable_notification}`。
//!
//! ## token 在 URL path 里
//!
//! 这是 Telegram 的协议设计（`/bot<TOKEN>/method`），不是我们的选择。后果：
//! **任何打印请求 URL 的日志都会泄露 token**。所以本渠道：
//! - 所有错误信息里的 URL 走 [`vigilrec_config::security::safe_url_for_log`]；
//! - `label()` 只给 `telegram#chat_id`，不给 host（host 恒是 api.telegram.org，
//!   没有区分度，反而诱导人去打印完整 URL）。

use serde::{Deserialize, Serialize};

use crate::channel::{Channel, ChannelError, ChannelKind, ChannelSpec};
use crate::event::Event;

/// Telegram API 基址。
pub const API_BASE: &str = "https://api.telegram.org";

/// 单条消息上限（Telegram 限制 4096 字符）。
pub const MAX_TEXT_LEN: usize = 4096;

/// `sendMessage` 请求体。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramMessage {
    /// 目标会话。
    pub chat_id: String,
    /// 正文。
    pub text: String,
    /// 静默发送（不响铃）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_notification: Option<bool>,
}

/// Telegram 渠道。
#[derive(Debug)]
pub struct TelegramChannel {
    token: String,
    chat_id: String,
    client: super::Client,
}

impl TelegramChannel {
    /// 装配。
    ///
    /// `url` 有两种写法：
    /// - 完整端点 `https://api.telegram.org/bot<TOKEN>/sendMessage`（文档样例）；
    /// - 只有 token，即 `url` 里不含 `/bot`，此时按 `token|chat_id` 从 `extra` 取。
    ///
    /// 两种都支持是必要的：旧 `config.yml` 里 `extra` 只放了 `chat_id`，
    /// 而 token 只能落在 `url` 里（没有第三个字段）。若强制只认第二种，
    /// 用户现有的配置会全部失效。
    pub fn new(spec: ChannelSpec, client: impl Into<super::Client>) -> Result<Self, ChannelError> {
        if spec.kind != ChannelKind::Telegram {
            return Err(ChannelError::BadConfig {
                kind: "telegram",
                reason: format!("渠道类型不匹配：{}", spec.kind.as_str()),
            });
        }
        let (token, chat_id) = split_token_and_chat(&spec)?;
        if token.is_empty() {
            return Err(ChannelError::BadConfig {
                kind: "telegram",
                reason: "无法从 url 里解析 bot token（应形如 `https://api.telegram.org/bot<TOKEN>/sendMessage`）"
                    .into(),
            });
        }
        Ok(Self {
            token,
            chat_id,
            client: client.into(),
        })
    }

    /// `sendMessage` 端点。
    pub fn endpoint(&self) -> String {
        format!("{API_BASE}/bot{}/sendMessage", self.token)
    }

    /// 构造请求体。
    ///
    /// `disable_notification`：`Info`/`Warn` 静默、`Error` 响铃。Telegram 的
    /// 静默消息仍会进会话列表，用户翻得到，只是不打断——这正是分级的意义。
    /// 超过 4096 字符时**截断并加省略号**：Telegram 对超长消息直接 400，
    /// 整条告警会丢，截断至少保住前半段。
    pub fn message(&self, ev: &Event) -> TelegramMessage {
        let mut text = format!("*{}*\n{}", super::title(ev), super::body(ev));
        if text.chars().count() > MAX_TEXT_LEN {
            text = text.chars().take(MAX_TEXT_LEN - 1).collect::<String>() + "…";
        }
        TelegramMessage {
            chat_id: self.chat_id.clone(),
            text,
            disable_notification: Some(ev.level != crate::event::Level::Error),
        }
    }
}

/// 从 `spec` 里拆出 token 与 chat_id。
pub fn split_token_and_chat(spec: &ChannelSpec) -> Result<(String, String), ChannelError> {
    let extra = match &spec.extra {
        crate::channel::ExtraParams::One(v) => v.trim().to_string(),
        _ => String::new(),
    };
    // 形如 `token|chat_id` 的 extra：token 优先取 extra 的第一段。
    let (extra_token, extra_chat) = match extra.split_once('|') {
        Some((t, c)) => (t.trim().to_string(), c.trim().to_string()),
        None => (String::new(), extra.clone()),
    };
    let from_url = token_from_url(&spec.url);
    let token = if !extra_token.is_empty() {
        extra_token
    } else {
        from_url.unwrap_or_default()
    };
    let chat_id = if !extra_chat.is_empty() {
        extra_chat
    } else {
        // url 里没写 chat_id（Telegram 的 URL 里本来也没有），空则装配失败。
        String::new()
    };
    if chat_id.is_empty() {
        return Err(ChannelError::BadConfig {
            kind: "telegram",
            reason: "缺 chat_id：extra 填 chat_id（如 -100123456）".into(),
        });
    }
    Ok((token, chat_id))
}

/// 从 `https://api.telegram.org/bot<TOKEN>/sendMessage` 里取 token。
///
/// **剥 `bot` 前缀**：文档样例里用户可能写成 `bot123:ABC`，而拼 URL 时
/// 已经加了 `bot`，不剥会变成 `/botbot123:ABC/`（`refs/bililive-go/src/notify/telegram/telegram.go:26`
/// 的 `strings.TrimPrefix(token, "bot")` 就是干这个的）。
pub fn token_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let segs: Vec<&str> = parsed.path_segments()?.collect();
    let first = segs.first()?;
    let token = first.strip_prefix("bot").unwrap_or(first);
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

#[async_trait::async_trait]
impl Channel for TelegramChannel {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Telegram
    }

    async fn send(&self, ev: &Event) -> Result<(), ChannelError> {
        let msg = self.message(ev);
        let body = serde_json::to_vec(&msg).map_err(|e| ChannelError::Rejected {
            kind: "telegram",
            detail: format!("序列化失败：{e}"),
        })?;
        let headers = vec![(
            "Content-Type".to_string(),
            "application/json; charset=utf-8".to_string(),
        )];
        let resp = self
            .client
            .post(&self.endpoint(), &headers, body)
            .await
            .map_err(|e| {
                // 错误里不能带出完整 URL（含 token）。
                match super::map_net_error(ChannelKind::Telegram, e) {
                    ChannelError::Network { kind, detail } => ChannelError::Network {
                        kind,
                        detail: scrub(&detail),
                    },
                    other => other,
                }
            })?;
        super::require_success(ChannelKind::Telegram, resp.status, &resp.body)
    }

    fn id_suffix(&self) -> String {
        // chat_id 不是凭据（它是会话标识，不是登录凭据），可以用来区分实例。
        self.chat_id.clone()
    }
}

/// 把文本里出现的 bot token 形态打码（错误详情兜底）。
fn scrub(text: &str) -> String {
    // token 形态：`<数字>:<35 位 base64-ish>`。
    let mut out = String::with_capacity(text.len());
    let bytes: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            // 数字段 + `:` + >=30 位 token 字符
            if j < bytes.len() && bytes[j] == ':' {
                let mut k = j + 1;
                while k < bytes.len()
                    && (bytes[k].is_ascii_alphanumeric() || bytes[k] == '_' || bytes[k] == '-')
                {
                    k += 1;
                }
                if k - (j + 1) >= 30 {
                    out.push_str(vigilrec_config::security::REDACTED);
                    i = k;
                    continue;
                }
            }
            out.extend(&bytes[start..j]);
            i = j;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::event::AlertKind;
    use vigilrec_net::HttpClient;
    use vigilrec_net::{ChunkSink, Headers, HttpResponse, NetError, StreamHead};

    struct Mock {
        status: u16,
        body: Vec<u8>,
        seen: parking_lot::Mutex<Option<(String, Vec<u8>)>>,
    }

    impl Mock {
        fn new(status: u16, body: &str) -> Arc<Self> {
            Arc::new(Self {
                status,
                body: body.as_bytes().to_vec(),
                seen: parking_lot::Mutex::new(None),
            })
        }
    }

    #[async_trait::async_trait]
    impl HttpClient for Mock {
        async fn get(&self, _: &str, _: &Headers) -> Result<HttpResponse, NetError> {
            unreachable!()
        }
        async fn post(
            &self,
            url: &str,
            _: &Headers,
            body: Vec<u8>,
        ) -> Result<HttpResponse, NetError> {
            *self.seen.lock() = Some((url.to_string(), body));
            Ok(HttpResponse {
                status: self.status,
                body: self.body.clone(),
                headers: Vec::new(),
            })
        }
        async fn head(&self, _: &str, _: &Headers) -> Result<u16, NetError> {
            unreachable!()
        }
        async fn get_stream(
            &self,
            _: &str,
            _: &Headers,
            _: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            unreachable!()
        }
    }

    const TOKEN: &str = "123456:AAHfakeTokenForTestingOnly1234567890abc";

    fn channel(url: &str, extra: &str, status: u16) -> (TelegramChannel, Arc<Mock>) {
        let mock = Mock::new(status, r#"{"ok":true}"#);
        let spec = ChannelSpec::build("telegram", url, extra).unwrap();
        (TelegramChannel::new(spec, mock.clone()).unwrap(), mock)
    }

    #[tokio::test]
    async fn posts_send_message_with_chat_id_and_text() {
        let (ch, mock) = channel(
            &format!("https://api.telegram.org/bot{TOKEN}/sendMessage"),
            "-100123",
            200,
        );
        let ev = Event::new(AlertKind::CookieInvalid, "cookie 已失效", 1).with_room("alice");
        ch.send(&ev).await.unwrap();
        let (url, body) = mock.seen.lock().clone().unwrap();
        assert_eq!(
            url,
            format!("https://api.telegram.org/bot{TOKEN}/sendMessage")
        );
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["chat_id"], "-100123");
        assert!(v["text"].as_str().unwrap().contains("cookie 已失效"));
        // error 级别不静默。
        assert_eq!(v["disable_notification"], false);
    }

    #[test]
    fn token_from_url_strips_bot_prefix() {
        assert_eq!(
            token_from_url(&format!("https://api.telegram.org/bot{TOKEN}/sendMessage")).as_deref(),
            Some(TOKEN)
        );
        // 只剥一次（与 `refs/bililive-go/src/notify/telegram/telegram.go:26` 的
        // `TrimPrefix` 一致）。多写的 `bot` 属于用户笔误，剥两次会把合法 token
        // 的前缀也吃掉，反而更难查。
        assert_eq!(
            token_from_url(&format!(
                "https://api.telegram.org/botbot{TOKEN}/sendMessage"
            ))
            .as_deref(),
            Some(format!("bot{TOKEN}").as_str())
        );
        assert_eq!(token_from_url("https://api.telegram.org/"), None);
    }

    #[test]
    fn extra_can_carry_token_and_chat_id() {
        // `token|chat_id` 形态：url 只给基址。
        let mock = Mock::new(200, "{}");
        let spec = ChannelSpec::build(
            "telegram",
            "https://api.telegram.org",
            &format!("{TOKEN}|-100"),
        )
        .unwrap();
        let ch = TelegramChannel::new(spec, mock).unwrap();
        assert_eq!(ch.chat_id, "-100");
        assert_eq!(
            ch.endpoint(),
            format!("https://api.telegram.org/bot{TOKEN}/sendMessage")
        );
    }

    #[test]
    fn missing_chat_id_is_rejected_at_config_parse() {
        let err = ChannelSpec::build(
            "telegram",
            &format!("https://api.telegram.org/bot{TOKEN}/sendMessage"),
            "",
        )
        .unwrap_err();
        assert_eq!(err.code(), "notify.bad_config");
        assert!(err.to_string().contains("chat_id"), "{err}");
    }

    #[test]
    fn long_text_is_truncated_with_ellipsis() {
        let (ch, _) = channel(
            &format!("https://api.telegram.org/bot{TOKEN}/sendMessage"),
            "-1",
            200,
        );
        let long = "x".repeat(MAX_TEXT_LEN + 500);
        let ev = Event::new(AlertKind::PermanentError, long, 1);
        let msg = ch.message(&ev);
        assert_eq!(msg.text.chars().count(), MAX_TEXT_LEN);
        assert!(msg.text.ends_with('…'));
    }

    #[test]
    fn info_and_warn_are_silent() {
        let (ch, _) = channel(
            &format!("https://api.telegram.org/bot{TOKEN}/sendMessage"),
            "-1",
            200,
        );
        for lvl in [crate::event::Level::Info, crate::event::Level::Warn] {
            let ev = Event::new(AlertKind::DiskLow, "x", 1).with_level(lvl);
            assert_eq!(ch.message(&ev).disable_notification, Some(true));
        }
        let ev = Event::new(AlertKind::DiskLow, "x", 1).with_level(crate::event::Level::Error);
        assert_eq!(ch.message(&ev).disable_notification, Some(false));
    }

    #[test]
    fn label_never_contains_token() {
        let (ch, _) = channel(
            &format!("https://api.telegram.org/bot{TOKEN}/sendMessage"),
            "-100",
            200,
        );
        let label = ch.label();
        assert!(label.contains("-100"), "{label}");
        assert!(!label.contains(TOKEN), "label 泄露 token：{label}");
    }

    #[test]
    fn scrub_masks_token_shaped_strings() {
        let s = format!("请求 https://api.telegram.org/bot{TOKEN}/sendMessage 失败");
        let out = scrub(&s);
        assert!(!out.contains(TOKEN), "{out}");
        assert!(out.contains(vigilrec_config::security::REDACTED));
        // 普通数字不受影响。
        assert_eq!(scrub("剩余 123 秒"), "剩余 123 秒");
    }

    #[tokio::test]
    async fn non_2xx_is_rejected() {
        let (ch, _) = channel(
            &format!("https://api.telegram.org/bot{TOKEN}/sendMessage"),
            "-1",
            400,
        );
        let err = ch
            .send(&Event::new(AlertKind::DiskLow, "x", 1))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "notify.rejected");
    }
}
