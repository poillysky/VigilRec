//! WxPusher（微信，`18§4.1` / `refs/bililive-go/src/notify/wxpusher/wxpusher.go`）。
//!
//! `POST https://wxpusher.zjiecode.com/api/send/message`，body
//! `{appToken,content,summary,contentType,uids}`。**成功码是 `code == 1000`**，
//! 不是 HTTP 200 也不是 `code == 200`。

use serde::{Deserialize, Serialize};

use crate::channel::{Channel, ChannelError, ChannelKind, ChannelSpec, ExtraParams};
use crate::event::Event;

/// 成功业务码。
pub const WXPUSHER_OK_CODE: i64 = 1000;
/// 默认端点。
pub const DEFAULT_ENDPOINT: &str = "https://wxpusher.zjiecode.com/api/send/message";
/// `contentType=1` 纯文本（`2` 是 HTML、`3` 是 Markdown）。
pub const CONTENT_TYPE_TEXT: i64 = 1;

/// 请求体。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WxPusherMessage {
    /// 应用令牌。
    #[serde(rename = "appToken")]
    pub app_token: String,
    /// 正文。
    pub content: String,
    /// 摘要（微信通知栏显示的短句）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// 内容类型。
    #[serde(rename = "contentType", skip_serializing_if = "Option::is_none")]
    pub content_type: Option<i64>,
    /// 接收者 UID。
    pub uids: Vec<String>,
}

/// 响应体。
#[derive(Debug, Clone, Deserialize)]
pub struct WxPusherResponse {
    /// 业务码（1000 成功）。
    pub code: i64,
    /// 消息。
    #[serde(default)]
    pub msg: String,
}

/// WxPusher 渠道。
#[derive(Debug)]
pub struct WxPusherChannel {
    spec: ChannelSpec,
    app_token: String,
    uids: Vec<String>,
    client: super::Client,
}

impl WxPusherChannel {
    /// 装配。
    pub fn new(spec: ChannelSpec, client: impl Into<super::Client>) -> Result<Self, ChannelError> {
        if spec.kind != ChannelKind::Wxpusher {
            return Err(ChannelError::BadConfig {
                kind: "wxpusher",
                reason: format!("渠道类型不匹配：{}", spec.kind.as_str()),
            });
        }
        // 先把 extra 取成 owned，再移动 spec——否则 `&spec.extra` 的借用
        // 与 `spec` 的移动在同一表达式里冲突（E0505）。
        let parsed = match &spec.extra {
            ExtraParams::Wxpusher { app_token, uids } => Some((app_token.clone(), uids.clone())),
            _ => None,
        };
        let Some((app_token, uids)) = parsed else {
            return Err(ChannelError::BadConfig {
                kind: "wxpusher",
                reason: spec.kind.extra_hint().to_string(),
            });
        };
        Ok(Self {
            spec,
            app_token,
            uids,
            client: client.into(),
        })
    }

    /// 构造请求体。
    ///
    /// `summary` 取标题（微信通知栏只显示一行，把 `room · 分类` 放上去最有用）；
    /// `content` 用完整正文。
    pub fn message(&self, ev: &Event) -> WxPusherMessage {
        WxPusherMessage {
            app_token: self.app_token.clone(),
            content: format!("{}\n{}", super::title(ev), super::body(ev)),
            summary: super::title(ev),
            content_type: Some(CONTENT_TYPE_TEXT),
            uids: self.uids.clone(),
        }
    }
}

#[async_trait::async_trait]
impl Channel for WxPusherChannel {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Wxpusher
    }

    async fn send(&self, ev: &Event) -> Result<(), ChannelError> {
        let body = serde_json::to_vec(&self.message(ev)).map_err(|e| ChannelError::Rejected {
            kind: "wxpusher",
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
            .map_err(|e| super::map_net_error(ChannelKind::Wxpusher, e))?;
        super::require_success(ChannelKind::Wxpusher, resp.status, &resp.body)?;
        // HTTP 2xx 但业务码不是 1000：appToken 无效/UID 不存在都走这里。
        let parsed: WxPusherResponse =
            serde_json::from_slice(&resp.body).map_err(|e| ChannelError::Rejected {
                kind: "wxpusher",
                detail: format!("响应解析失败：{e}"),
            })?;
        if parsed.code != WXPUSHER_OK_CODE {
            return Err(ChannelError::Rejected {
                kind: "wxpusher",
                detail: format!("code={}，msg={}", parsed.code, parsed.msg),
            });
        }
        Ok(())
    }

    fn id_suffix(&self) -> String {
        // UID 是接收者标识，不是凭据；appToken 才是凭据，绝不出现在 label 里。
        format!("{}uids", self.uids.len())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::event::{AlertKind, Level};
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

    fn channel(status: u16, body: &str) -> (WxPusherChannel, Arc<Mock>) {
        let mock = Mock::new(status, body);
        let spec = ChannelSpec::build("wxpusher", DEFAULT_ENDPOINT, "AT_xxx|UID_a,UID_b").unwrap();
        (WxPusherChannel::new(spec, mock.clone()).unwrap(), mock)
    }

    #[tokio::test]
    async fn posts_documented_body() {
        let (ch, mock) = channel(200, r#"{"code":1000,"msg":"ok"}"#);
        let ev = Event::new(AlertKind::DiskLow, "剩余 3GB", 1).with_room("alice");
        ch.send(&ev).await.unwrap();
        let (url, body) = mock.seen.lock().clone().unwrap();
        assert_eq!(url, DEFAULT_ENDPOINT);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["appToken"], "AT_xxx");
        assert_eq!(v["contentType"], 1);
        assert_eq!(v["summary"], "alice · 磁盘空间不足");
        assert_eq!(v["uids"][0], "UID_a");
        assert_eq!(v["uids"][1], "UID_b");
    }

    #[tokio::test]
    async fn http_200_with_wrong_business_code_is_rejected() {
        let (ch, _) = channel(200, r#"{"code":1001,"msg":"appToken invalid"}"#);
        let err = ch
            .send(&Event::new(AlertKind::DiskLow, "x", 1))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "notify.rejected");
        assert!(err.to_string().contains("appToken invalid"), "{err}");
        assert!(!err.is_retryable());
    }

    #[tokio::test]
    async fn http_500_is_retryable() {
        let (ch, _) = channel(500, "oops");
        let err = ch
            .send(&Event::new(AlertKind::DiskLow, "x", 1))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "notify.status");
        assert!(err.is_retryable());
    }

    #[test]
    fn summary_is_title_and_content_has_body() {
        let (ch, _) = channel(200, "{}");
        let ev = Event::new(AlertKind::CookieInvalid, "cookie 已失效", 1)
            .with_room("bob")
            .with_level(Level::Error);
        let m = ch.message(&ev);
        assert_eq!(m.summary, "bob · 平台鉴权失效");
        assert!(m.content.contains("[error] cookie 已失效"));
    }

    #[test]
    fn label_hides_app_token() {
        let (ch, _) = channel(200, "{}");
        let label = ch.label();
        assert!(!label.contains("AT_xxx"), "label 泄露 token：{label}");
        assert_eq!(label, "wxpusher#2uids");
    }

    #[test]
    fn missing_uids_is_rejected_at_config_parse() {
        // 无 `|` 的 extra 在 `ChannelSpec::build` 就报错——比拖到发送时才发现早得多。
        let err = ChannelSpec::build("wxpusher", DEFAULT_ENDPOINT, "AT_xxx").unwrap_err();
        assert_eq!(err.code(), "notify.bad_config");
        assert!(err.to_string().contains("appToken|uids"), "{err}");
    }
}
