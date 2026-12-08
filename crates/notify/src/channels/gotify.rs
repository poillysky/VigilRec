//! Gotify（自托管，`18§4.1` / `refs/bililive-go/src/notify/gotify/gotify.go`）。
//!
//! `POST <server>/message`，token 走 **header `X-Gotify-Key`**（不是 body），
//! body `{title,message,priority}`。`priority` 取值 0..10。

use serde::{Deserialize, Serialize};

use crate::channel::{Channel, ChannelError, ChannelKind, ChannelSpec};
use crate::event::{Event, Level};

/// 优先级下限。
pub const MIN_PRIORITY: i64 = 0;
/// 优先级上限（Gotify 只接受 0..=10）。
pub const MAX_PRIORITY: i64 = 10;

/// Gotify 消息体。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GotifyMessage {
    /// 标题。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// 正文。
    pub message: String,
    /// 优先级。
    pub priority: i64,
}

/// Gotify 渠道。
#[derive(Debug)]
pub struct GotifyChannel {
    spec: ChannelSpec,
    token: String,
    client: super::Client,
}

impl GotifyChannel {
    /// 装配。
    pub fn new(spec: ChannelSpec, client: impl Into<super::Client>) -> Result<Self, ChannelError> {
        if spec.kind != ChannelKind::Gotify {
            return Err(ChannelError::BadConfig {
                kind: "gotify",
                reason: format!("渠道类型不匹配：{}", spec.kind.as_str()),
            });
        }
        let token = super::require_one(&spec, "应用 token")?;
        Ok(Self {
            spec,
            token,
            client: client.into(),
        })
    }

    /// `/message` 端点。
    ///
    /// 对齐 `refs/bililive-go/src/notify/gotify/gotify.go:41` 的
    /// `Path = TrimRight(Path,"/") + "/message"`，且**丢掉 query/fragment**——
    /// 用户常把 `https://gotify.example.com/?token=x` 整段粘进来，
    /// 保留 query 会让 `/message` 拼在 query 后面变成非法路径。
    pub fn message_url(&self) -> String {
        match url::Url::parse(&self.spec.url) {
            Ok(mut u) => {
                let path = u.path().trim_end_matches('/');
                u.set_path(&format!("{path}/message"));
                u.set_query(None);
                u.set_fragment(None);
                u.to_string()
            }
            // 解析失败时退回朴素拼接（装配期已校验过 URL，这里只是兜底）。
            Err(_) => format!("{}/message", self.spec.url.trim_end_matches('/')),
        }
    }

    /// 构造消息体。
    ///
    /// 优先级映射：`error` → 8（Gotify 客户端会响铃）、`warn` → 5（默认）、
    /// `info` → 2（静默进列表）。10 留给「用户自定义」——那会强制全设备响铃，
    /// 让程序自动选 10 等于把用户的夜间免打扰踩掉。
    pub fn message(&self, ev: &Event) -> GotifyMessage {
        GotifyMessage {
            title: super::title(ev),
            message: super::body(ev),
            priority: priority_for(ev.level),
        }
    }
}

/// 级别 → 优先级。
pub fn priority_for(level: Level) -> i64 {
    match level {
        Level::Error => 8,
        Level::Warn => 5,
        Level::Info => 2,
    }
}

#[async_trait::async_trait]
impl Channel for GotifyChannel {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Gotify
    }

    async fn send(&self, ev: &Event) -> Result<(), ChannelError> {
        let msg = self.message(ev);
        let body = serde_json::to_vec(&msg).map_err(|e| ChannelError::Rejected {
            kind: "gotify",
            detail: format!("序列化失败：{e}"),
        })?;
        let headers = vec![
            (
                "Content-Type".to_string(),
                "application/json; charset=utf-8".to_string(),
            ),
            ("X-Gotify-Key".to_string(), self.token.clone()),
        ];
        let resp = self
            .client
            .post(&self.message_url(), &headers, body)
            .await
            .map_err(|e| super::map_net_error(ChannelKind::Gotify, e))?;
        super::require_success(ChannelKind::Gotify, resp.status, &resp.body)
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

    /// `(url, headers, body)`
    type Seen = (String, Vec<(String, String)>, Vec<u8>);

    struct Mock {
        status: u16,
        seen: parking_lot::Mutex<Option<Seen>>,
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
            url: &str,
            h: &Headers,
            body: Vec<u8>,
        ) -> Result<HttpResponse, NetError> {
            *self.seen.lock() = Some((url.to_string(), h.clone(), body));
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

    fn channel(url: &str, status: u16) -> (GotifyChannel, Arc<Mock>) {
        let mock = Mock::new(status);
        let spec = ChannelSpec::build("gotify", url, "APPTOKEN").unwrap();
        (GotifyChannel::new(spec, mock.clone()).unwrap(), mock)
    }

    #[tokio::test]
    async fn token_goes_in_header_not_body() {
        let (ch, mock) = channel("https://gotify.example.com", 200);
        ch.send(&Event::new(AlertKind::DiskLow, "x", 1))
            .await
            .unwrap();
        let (url, headers, body) = mock.seen.lock().clone().unwrap();
        assert_eq!(url, "https://gotify.example.com/message");
        let key = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("X-Gotify-Key"))
            .map(|(_, v)| v.as_str());
        assert_eq!(key, Some("APPTOKEN"));
        let text = String::from_utf8(body).unwrap();
        assert!(!text.contains("APPTOKEN"), "token 不该进 body：{text}");
    }

    #[test]
    fn message_url_drops_query_and_keeps_prefix_path() {
        let (ch, _) = channel("https://gotify.example.com/gotify/?x=1#f", 200);
        assert_eq!(
            ch.message_url(),
            "https://gotify.example.com/gotify/message"
        );
        let (ch, _) = channel("https://gotify.example.com/", 200);
        assert_eq!(ch.message_url(), "https://gotify.example.com/message");
    }

    #[test]
    fn priority_mapping_matches_level() {
        assert_eq!(priority_for(Level::Error), 8);
        assert_eq!(priority_for(Level::Warn), 5);
        assert_eq!(priority_for(Level::Info), 2);
        for l in Level::all() {
            let p = priority_for(l);
            assert!((MIN_PRIORITY..=MAX_PRIORITY).contains(&p), "{l} → {p} 越界");
            // 程序绝不自动选 10（会踩掉夜间免打扰）。
            assert!(p < MAX_PRIORITY, "{l} → {p} 不该用满优先级");
        }
    }

    #[tokio::test]
    async fn non_2xx_is_rejected() {
        let (ch, _) = channel("https://gotify.example.com", 401);
        let err = ch
            .send(&Event::new(AlertKind::DiskLow, "x", 1))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "notify.rejected");
        assert!(!err.is_retryable());
    }

    #[test]
    fn missing_token_is_rejected_at_config_parse() {
        let err = ChannelSpec::build("gotify", "https://gotify.example.com", "").unwrap_err();
        assert_eq!(err.code(), "notify.bad_config");
        assert!(err.to_string().contains("token"), "{err}");
    }
}
