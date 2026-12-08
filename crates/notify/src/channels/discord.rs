//! Discord Webhook（`18§4.1` / `refs/bililive-go/src/notify/discord/discord.go`）。
//!
//! `POST <webhook_url>`，body `{username,embeds:[{title,description,color,footer}]}`。
//!
//! ## 为什么用 embed 而不是纯文本
//!
//! Discord 的纯文本消息在手机端会被折叠成两行，`room`/`level` 挤在一起没法扫读。
//! embed 有左侧色条（按级别上色）和分栏标题，一眼能分清「磁盘告警」和「录制开始」。
//!
//! ## 封面图
//!
//! `18§4.2` 要求带封面（成品消息的场景）。但**本渠道不发图片**：
//! 封面要 `multipart/form-data` 上传，而 `HttpClient` 只有 `post(url,headers,body)`；
//! 为一条通知改协议接口不值当。封面由后处理 DAG 的 `notify_discord` 节点
//! （走 14§10.1 模块协议，可自由实现 multipart）负责，本渠道只发文字。
//! 这个边界写在这里，避免以后有人以为「漏了封面」而重复实现一遍。

use serde::{Deserialize, Serialize};

use crate::channel::{Channel, ChannelError, ChannelKind, ChannelSpec, ExtraParams};
use crate::event::{Event, Level};

/// embed 色条颜色（十进制 RGB）。
///
/// `error` 用 `#E74C3C`、`warn` 用 `#F39C12`、`info` 用 `#3498DB`——
/// 与前端 `--err/--warn/--accent` 同色，用户在两端看到的是同一套配色。
pub fn color_for(level: Level) -> u32 {
    match level {
        Level::Error => 0xE7_4C_3C,
        Level::Warn => 0xF3_9C_12,
        Level::Info => 0x34_98_DB,
    }
}

/// embed 结构（只用到 Discord 允许的子集）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Embed {
    /// 标题。
    pub title: String,
    /// 正文。
    pub description: String,
    /// 左侧色条。
    pub color: u32,
    /// 页脚。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub footer: Option<EmbedFooter>,
}

/// embed 页脚。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbedFooter {
    /// 文本。
    pub text: String,
}

/// Webhook 请求体。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordPayload {
    /// 覆盖显示名（可空）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// 卡片列表。
    pub embeds: Vec<Embed>,
}

/// Discord 渠道。
#[derive(Debug)]
pub struct DiscordChannel {
    spec: ChannelSpec,
    username: Option<String>,
    client: super::Client,
}

impl DiscordChannel {
    /// 装配。
    pub fn new(spec: ChannelSpec, client: impl Into<super::Client>) -> Result<Self, ChannelError> {
        if spec.kind != ChannelKind::Discord {
            return Err(ChannelError::BadConfig {
                kind: "discord",
                reason: format!("渠道类型不匹配：{}", spec.kind.as_str()),
            });
        }
        // `extra` 是显示名，可空。
        let username = match &spec.extra {
            ExtraParams::One(v) if !v.is_empty() => Some(v.clone()),
            _ => None,
        };
        Ok(Self {
            spec,
            username,
            client: client.into(),
        })
    }

    /// 构造请求体。
    ///
    /// embed 的 `description` 上限 4096 字符，超出 Discord 直接 400。
    /// 截断而不是拆多条：拆多条会刷屏，而告警的正文本来就该短。
    pub fn payload(&self, ev: &Event) -> DiscordPayload {
        let mut desc = super::body(ev);
        if desc.chars().count() > 4000 {
            desc = desc.chars().take(3999).collect::<String>() + "…";
        }
        DiscordPayload {
            username: self.username.clone(),
            embeds: vec![Embed {
                title: super::title(ev),
                description: desc,
                color: color_for(ev.level),
                footer: Some(EmbedFooter {
                    text: format!("VigilRec · {}", ev.kind.as_str()),
                }),
            }],
        }
    }
}

#[async_trait::async_trait]
impl Channel for DiscordChannel {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Discord
    }

    async fn send(&self, ev: &Event) -> Result<(), ChannelError> {
        let body = serde_json::to_vec(&self.payload(ev)).map_err(|e| ChannelError::Rejected {
            kind: "discord",
            detail: format!("序列化失败：{e}"),
        })?;
        let headers = vec![(
            "Content-Type".to_string(),
            "application/json; charset=utf-8".to_string(),
        )];
        let resp = self
            .client
            .post(&self.spec.url, &headers, body)
            .await
            .map_err(|e| super::map_net_error(ChannelKind::Discord, e))?;
        super::require_success(ChannelKind::Discord, resp.status, &resp.body)
    }

    fn id_suffix(&self) -> String {
        super::bark::host_of(&self.spec.url)
    }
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
        seen: parking_lot::Mutex<Option<Vec<u8>>>,
    }

    impl Mock {
        fn new(status: u16) -> Arc<Self> {
            Arc::new(Self {
                status,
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
            _: &str,
            _: &Headers,
            body: Vec<u8>,
        ) -> Result<HttpResponse, NetError> {
            *self.seen.lock() = Some(body);
            Ok(HttpResponse {
                status: self.status,
                body: Vec::new(),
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

    fn channel(username: &str, status: u16) -> (DiscordChannel, Arc<Mock>) {
        let mock = Mock::new(status);
        let spec = ChannelSpec::build(
            "discord",
            "https://discord.com/api/webhooks/123/abc",
            username,
        )
        .unwrap();
        (DiscordChannel::new(spec, mock.clone()).unwrap(), mock)
    }

    #[tokio::test]
    async fn posts_embed_with_level_colour() {
        let (ch, mock) = channel("Recorder", 204);
        let ev = Event::new(AlertKind::CookieInvalid, "cookie 已失效", 1)
            .with_room("alice")
            .with_level(Level::Error);
        ch.send(&ev).await.unwrap();
        let body = mock.seen.lock().clone().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["username"], "Recorder");
        assert_eq!(v["embeds"][0]["title"], "alice · 平台鉴权失效");
        assert_eq!(v["embeds"][0]["color"], color_for(Level::Error));
        assert!(v["embeds"][0]["description"]
            .as_str()
            .unwrap()
            .contains("cookie 已失效"));
        assert!(v["embeds"][0]["footer"]["text"]
            .as_str()
            .unwrap()
            .contains("cookie_invalid"));
    }

    #[test]
    fn empty_username_is_omitted() {
        let (ch, _) = channel("", 204);
        let p = ch.payload(&Event::new(AlertKind::DiskLow, "x", 1));
        assert!(p.username.is_none());
        let v = serde_json::to_value(&p).unwrap();
        assert!(v.get("username").is_none(), "空 username 不该出现：{v}");
    }

    #[test]
    fn long_description_is_truncated() {
        let (ch, _) = channel("", 204);
        let long = "y".repeat(5000);
        let p = ch.payload(&Event::new(AlertKind::PermanentError, long, 1));
        let desc = &p.embeds[0].description;
        assert!(desc.chars().count() <= 4000, "{}", desc.chars().count());
        assert!(desc.ends_with('…'));
    }

    #[test]
    fn colours_are_distinct_per_level() {
        let mut seen = std::collections::BTreeSet::new();
        for l in Level::all() {
            assert!(seen.insert(color_for(l)), "{l} 颜色重复");
        }
        assert_eq!(seen.len(), Level::all().len());
    }

    #[tokio::test]
    async fn non_2xx_is_rejected() {
        let (ch, _) = channel("", 429);
        let err = ch
            .send(&Event::new(AlertKind::DiskLow, "x", 1))
            .await
            .unwrap_err();
        // 429 是限流：走 Status 分支，`Dispatcher` 会按 18§8 重试 2 次。
        assert_eq!(err.code(), "notify.status");
        assert!(err.is_retryable());
    }
}
