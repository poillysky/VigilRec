//! SMTP 邮件（`18§4.1` / `refs/bililive-go/src/notify/email/email.go`）。
//!
//! `url` = `smtp://user@host:port`（账号在 userinfo），`extra` = `授权码|收件人[,收件人]`。
//!
//! ## 为什么密码不放 userinfo
//!
//! `smtp://user:pass@host` 是标准写法，但 `userinfo` 一旦进 `tracing` 的 URL 打印
//! 就泄露；而 `mask.rs` 把整个 `url` 打成 `***` 后，用户看不出「配的是哪个 SMTP」。
//! 放 `extra` 则 `url` 可以整段脱敏、`extra` 也整段脱敏，两边都不泄露。
//!
//! ## 端口决定 TLS
//!
//! - `465`：隐式 TLS（SMTPS），连接即握手；
//! - `587`：STARTTLS，先明文后升级；
//! - 其它端口：按明文（本地 relay）。
//!
//! 不读用户的 `smtps://` 前缀——旧配置里全是 `smtp://`，靠前缀判会让 465 端口的
//! 用户全部失败。

use lettre::message::header::ContentType;
use lettre::message::Mailbox;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use crate::channel::{Channel, ChannelError, ChannelKind, ChannelSpec, ExtraParams};
use crate::event::Event;

/// 隐式 TLS 端口。
pub const IMPLICIT_TLS_PORT: u16 = 465;
/// STARTTLS 端口。
pub const STARTTLS_PORT: u16 = 587;

/// SMTP 连接参数（从 `url` 解析）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpTarget {
    /// 用户名（通常是邮箱地址）。
    pub user: String,
    /// 主机。
    pub host: String,
    /// 端口。
    pub port: u16,
    /// 是否隐式 TLS（465）。
    pub implicit_tls: bool,
    /// 是否 STARTTLS（587）。
    pub starttls: bool,
}

/// 解析 `smtp://user@host:port`。
///
/// 用 `url::Url` 而不是手切：邮箱里可能有 `+`（`a+b@x.com`）和 `.`，
/// 手切会在 `:` 与 `@` 之间出错。`Url` 已经把 userinfo 与 host 分好了。
pub fn parse_smtp_target(raw: &str) -> Result<SmtpTarget, ChannelError> {
    let bad = |reason: String| ChannelError::BadConfig {
        kind: "email",
        reason,
    };
    let parsed = url::Url::parse(raw).map_err(|e| bad(format!("url 解析失败：{e}")))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "smtp" && scheme != "smtps" {
        return Err(bad("url 必须是 smtp:// 或 smtps://".into()));
    }
    let user = percent_encoding::percent_decode_str(parsed.username())
        .decode_utf8_lossy()
        .to_string();
    if user.is_empty() {
        return Err(bad(
            "url 里缺发件邮箱（应形如 smtp://sender%40qq.com@smtp.qq.com:465）".into(),
        ));
    }
    // 发件账号必须是邮箱。少了 `@` 说明用户直接把 `sender@qq.com` 写进了
    // userinfo——按 RFC 3986 那会被拆成「账号 sender + 主机 qq.com」，
    // 邮件会投递到错误主机。这类配置错误必须启动就报，不能悄悄发出去。
    if !user.contains('@') {
        return Err(bad(format!(
            "发件邮箱 `{user}` 里没有 `@`：邮箱中的 `@` 必须写成 `%40`，\
             正确写法是 smtp://sender%40qq.com@smtp.qq.com:465"
        )));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| bad("url 缺 host".into()))?
        .to_string();
    // `smtps://` 默认 465，`smtp://` 默认 25；显式端口优先。
    let default_port = if scheme == "smtps" {
        IMPLICIT_TLS_PORT
    } else {
        25
    };
    let port = parsed.port().unwrap_or(default_port);
    Ok(SmtpTarget {
        user,
        host,
        port,
        implicit_tls: port == IMPLICIT_TLS_PORT || scheme == "smtps",
        starttls: port == STARTTLS_PORT,
    })
}

/// 邮件渠道。
pub struct EmailChannel {
    target: SmtpTarget,
    auth_code: String,
    recipients: Vec<String>,
    /// 允许注入替身（测试用）。
    sender: Box<dyn EmailSender>,
}

impl std::fmt::Debug for EmailChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 手写 Debug：默认 derive 会打印 auth_code。
        f.debug_struct("EmailChannel")
            .field("target", &self.target)
            .field("recipients", &self.recipients)
            .finish_non_exhaustive()
    }
}

/// 邮件发送接缝。
///
/// 抽成 trait 而不是直接调 lettre：SMTP 是外部服务，单测不可能连真实邮箱，
/// 而「拼错收件人 / 漏填主题」这类错误恰恰最需要在单测里覆盖。
#[async_trait::async_trait]
pub trait EmailSender: Send + Sync {
    /// 发送一封纯文本邮件。
    async fn send(
        &self,
        target: &SmtpTarget,
        code: &str,
        msg: &EmailMessage,
    ) -> Result<(), ChannelError>;
}

/// 邮件内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailMessage {
    /// 发件人。
    pub from: String,
    /// 收件人。
    pub to: Vec<String>,
    /// 主题。
    pub subject: String,
    /// 正文。
    pub body: String,
}

impl EmailChannel {
    /// 装配（使用真实 SMTP 发送器）。
    pub fn new(spec: ChannelSpec) -> Result<Self, ChannelError> {
        Self::with_sender(spec, Box::new(SmtpSender))
    }

    /// 装配（注入发送器，测试用）。
    pub fn with_sender(
        spec: ChannelSpec,
        sender: Box<dyn EmailSender>,
    ) -> Result<Self, ChannelError> {
        if spec.kind != ChannelKind::Email {
            return Err(ChannelError::BadConfig {
                kind: "email",
                reason: format!("渠道类型不匹配：{}", spec.kind.as_str()),
            });
        }
        let target = parse_smtp_target(&spec.url)?;
        let (auth_code, recipients) = match &spec.extra {
            ExtraParams::Email {
                auth_code,
                recipients,
            } => (auth_code.clone(), recipients.clone()),
            _ => {
                return Err(ChannelError::BadConfig {
                    kind: "email",
                    reason: spec.kind.extra_hint().to_string(),
                })
            }
        };
        Ok(Self {
            target,
            auth_code,
            recipients,
            sender,
        })
    }

    /// 构造邮件。
    pub fn message(&self, ev: &Event) -> EmailMessage {
        EmailMessage {
            from: self.target.user.clone(),
            to: self.recipients.clone(),
            subject: format!("[VigilRec] {}", super::title(ev)),
            body: super::body(ev),
        }
    }

    /// 供 `channels::build` 用：真实发送器。
    pub fn plain(spec: ChannelSpec) -> Result<Self, ChannelError> {
        Self::new(spec)
    }
}

#[async_trait::async_trait]
impl Channel for EmailChannel {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Email
    }

    async fn send(&self, ev: &Event) -> Result<(), ChannelError> {
        let msg = self.message(ev);
        self.sender.send(&self.target, &self.auth_code, &msg).await
    }

    fn id_suffix(&self) -> String {
        format!("{}:{}", self.target.host, self.target.port)
    }
}

/// 真实 SMTP 发送器。
#[derive(Debug, Clone, Copy, Default)]
pub struct SmtpSender;

#[async_trait::async_trait]
impl EmailSender for SmtpSender {
    async fn send(
        &self,
        target: &SmtpTarget,
        code: &str,
        msg: &EmailMessage,
    ) -> Result<(), ChannelError> {
        let bad = |detail: String| ChannelError::Rejected {
            kind: "email",
            detail,
        };
        let from: Mailbox = msg
            .from
            .parse()
            .map_err(|e| bad(format!("发件人非法：{e}")))?;
        let mut builder = Message::builder()
            .from(from.clone())
            .subject(msg.subject.clone());
        for r in &msg.to {
            let mb: Mailbox = r
                .parse()
                .map_err(|e| bad(format!("收件人 `{r}` 非法：{e}")))?;
            builder = builder.to(mb);
        }
        let email = builder
            .header(ContentType::TEXT_PLAIN)
            .body(msg.body.clone())
            .map_err(|e| bad(format!("构造邮件失败：{e}")))?;

        let creds = Credentials::new(target.user.clone(), code.to_string());
        let builder = if target.implicit_tls {
            AsyncSmtpTransport::<Tokio1Executor>::relay(&target.host)
                .map_err(|e| bad(format!("SMTP 配置失败：{e}")))?
                .port(target.port)
        } else if target.starttls {
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&target.host)
                .map_err(|e| bad(format!("SMTP 配置失败：{e}")))?
                .port(target.port)
        } else {
            AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&target.host).port(target.port)
        };
        let transport = builder.credentials(creds).build();
        transport
            .send(email)
            .await
            .map_err(|e| ChannelError::Network {
                kind: "email",
                detail: format!("{e}"),
            })?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::event::{AlertKind, Level};

    struct RecordingSender {
        seen: parking_lot::Mutex<Option<(SmtpTarget, String, EmailMessage)>>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl EmailSender for RecordingSender {
        async fn send(
            &self,
            target: &SmtpTarget,
            code: &str,
            msg: &EmailMessage,
        ) -> Result<(), ChannelError> {
            *self.seen.lock() = Some((target.clone(), code.to_string(), msg.clone()));
            if self.fail {
                return Err(ChannelError::Network {
                    kind: "email",
                    detail: "connection refused".into(),
                });
            }
            Ok(())
        }
    }

    fn channel(url: &str, extra: &str) -> (EmailChannel, Arc<RecordingSender>) {
        let sender = Arc::new(RecordingSender {
            seen: parking_lot::Mutex::new(None),
            fail: false,
        });
        struct Wrap(Arc<RecordingSender>);
        #[async_trait::async_trait]
        impl EmailSender for Wrap {
            async fn send(
                &self,
                target: &SmtpTarget,
                code: &str,
                msg: &EmailMessage,
            ) -> Result<(), ChannelError> {
                self.0.send(target, code, msg).await
            }
        }
        let spec = ChannelSpec::build("email", url, extra).unwrap();
        let ch = EmailChannel::with_sender(spec, Box::new(Wrap(sender.clone()))).unwrap();
        (ch, sender)
    }

    #[test]
    fn port_465_is_implicit_tls() {
        let t = parse_smtp_target("smtp://me%40qq.com@smtp.qq.com:465").unwrap();
        assert!(t.implicit_tls);
        assert!(!t.starttls);
        assert_eq!(t.port, 465);
        assert_eq!(t.user, "me@qq.com");
        assert_eq!(t.host, "smtp.qq.com");
    }

    #[test]
    fn port_587_is_starttls() {
        let t = parse_smtp_target("smtp://me%40qq.com@smtp.qq.com:587").unwrap();
        assert!(!t.implicit_tls);
        assert!(t.starttls);
    }

    #[test]
    fn smtps_scheme_defaults_to_465() {
        let t = parse_smtp_target("smtps://me%40qq.com@smtp.qq.com").unwrap();
        assert_eq!(t.port, 465);
        assert!(t.implicit_tls);
    }

    #[test]
    fn plus_addressed_mailbox_survives_parsing() {
        let t = parse_smtp_target("smtp://a%2Bb%40x.com@mail.x.com:465").unwrap();
        assert_eq!(t.user, "a+b@x.com");
        assert_eq!(t.host, "mail.x.com");
    }

    #[test]
    fn unencoded_at_sign_is_rejected() {
        // `smtp://me@qq.com:465` 会被解析成「账号 me + 主机 qq.com」——
        // 主机不是 SMTP 服务器，必须报错而不是静默发错地方。
        let err = parse_smtp_target("smtp://me@qq.com:465").unwrap_err();
        assert_eq!(err.code(), "notify.bad_config");
        assert!(err.to_string().contains("%40"), "{err}");
    }

    #[test]
    fn bad_urls_are_rejected() {
        assert!(parse_smtp_target("https://qq.com:465").is_err());
        assert!(parse_smtp_target("smtp://qq.com:465").is_err()); // 缺 user
        assert!(parse_smtp_target("smtp://").is_err());
    }

    #[tokio::test]
    async fn send_passes_target_code_and_message() {
        let (ch, rec) = channel("smtp://me%40qq.com@smtp.qq.com:465", "CODE|a@x.com,b@y.com");
        let ev = Event::new(AlertKind::CookieInvalid, "cookie 已失效", 1)
            .with_room("alice")
            .with_level(Level::Error);
        ch.send(&ev).await.unwrap();
        let (target, code, msg) = rec.seen.lock().clone().unwrap();
        assert_eq!(code, "CODE");
        assert_eq!(target.host, "smtp.qq.com");
        assert_eq!(msg.from, "me@qq.com");
        assert_eq!(msg.to, vec!["a@x.com", "b@y.com"]);
        assert_eq!(msg.subject, "[VigilRec] alice · 平台鉴权失效");
        assert!(msg.body.contains("[error] cookie 已失效"));
    }

    #[test]
    fn debug_never_prints_auth_code() {
        let (ch, _) = channel("smtp://me%40qq.com@smtp.qq.com:465", "SECRETCODE|a@x.com");
        let s = format!("{ch:?}");
        assert!(!s.contains("SECRETCODE"), "Debug 泄露授权码：{s}");
        assert!(s.contains("smtp.qq.com"));
    }

    #[test]
    fn id_suffix_is_host_and_port() {
        let (ch, _) = channel("smtp://me%40qq.com@smtp.qq.com:465", "CODE|a@x.com");
        assert_eq!(ch.id_suffix(), "smtp.qq.com:465");
    }

    #[tokio::test]
    async fn transport_failure_is_network_error() {
        let sender = Arc::new(RecordingSender {
            seen: parking_lot::Mutex::new(None),
            fail: true,
        });
        struct Wrap(Arc<RecordingSender>);
        #[async_trait::async_trait]
        impl EmailSender for Wrap {
            async fn send(
                &self,
                target: &SmtpTarget,
                code: &str,
                msg: &EmailMessage,
            ) -> Result<(), ChannelError> {
                self.0.send(target, code, msg).await
            }
        }
        let spec = ChannelSpec::build(
            "email",
            "smtp://me%40qq.com@smtp.qq.com:465",
            "CODE|a@x.com",
        )
        .unwrap();
        let ch = EmailChannel::with_sender(spec, Box::new(Wrap(sender))).unwrap();
        let err = ch
            .send(&Event::new(AlertKind::DiskLow, "x", 1))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "notify.network");
        assert!(err.is_retryable());
    }
}
