//! 通用 Webhook（`18§4.1`）。
//!
//! `POST <url>`，JSON body `{kind,level,room,detail,ts}`。这是唯一一个
//! **body 形状被文档写死**的渠道：用户的钉钉/飞书/Slack 机器人若按
//! `msgtype=text` 收，需要自己加一层转换（18§4.1 表里写的就是这个结构）。

use crate::channel::{Channel, ChannelError, ChannelKind, ChannelSpec};
use crate::event::{push_i18n, Event};

/// 通用 Webhook 渠道。
#[derive(Debug)]
pub struct GenericChannel {
    spec: ChannelSpec,
    client: super::Client,
}

impl GenericChannel {
    /// 装配。
    pub fn new(spec: ChannelSpec, client: impl Into<super::Client>) -> Result<Self, ChannelError> {
        if spec.kind != ChannelKind::Generic {
            return Err(ChannelError::BadConfig {
                kind: "generic",
                reason: format!("渠道类型不匹配：{}", spec.kind.as_str()),
            });
        }
        Ok(Self {
            spec,
            client: client.into(),
        })
    }

    /// 请求体（测试与文档样例共用）。
    ///
    /// 除文档写死的 `{kind,level,room,detail,ts}` 外附带 18§7 的
    /// `message_key` + `push_i18n`：前者是前端查表键，后者让接收方
    /// 无需自行维护文案表也能拿到兜底中文与插值参数。字段是**追加**
    /// 而非替换，旧的钉钉/飞书转换层仍按原 5 字段工作。
    pub fn payload(ev: &Event) -> serde_json::Value {
        // `room` 是插值参数里唯一的动态值；它与 `detail` 一样已在事件
        // 构造期脱敏，不含凭据（18§1 / 18§5.2）。
        let params = ev
            .room
            .as_deref()
            .map(|room| vec![("room", room.to_string())])
            .unwrap_or_default();
        let localized = push_i18n(ev.i18n_key.clone(), params);
        serde_json::json!({
            "kind": ev.kind.as_str(),
            "level": ev.level.as_str(),
            "room": ev.room,
            "detail": ev.detail,
            "ts": ev.ts,
            "message_key": localized.message_key,
            "push_i18n": localized,
        })
    }
}

#[async_trait::async_trait]
impl Channel for GenericChannel {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Generic
    }

    async fn send(&self, ev: &Event) -> Result<(), ChannelError> {
        let body = serde_json::to_vec(&Self::payload(ev)).map_err(|e| ChannelError::Rejected {
            kind: "generic",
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
            .map_err(|e| super::map_net_error(ChannelKind::Generic, e))?;
        super::require_success(ChannelKind::Generic, resp.status, &resp.body)
    }

    fn id_suffix(&self) -> String {
        // 只取 host，不取整条 URL：webhook 的**路径本身就是凭据**
        // （Discord 是 `/api/webhooks/<id>/<token>`，Slack 是 `/services/T/B/xxx`）。
        // 把完整 URL 放进 `label()` 会让它出现在日志、`/api/info` 诊断
        // 与告警渠道列表里。
        super::bark::host_of(&self.spec.url)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::event::{AlertKind, Level};
    use vigilrec_net::ChunkSink;
    use vigilrec_net::HttpClient;
    use vigilrec_net::{Headers, HttpResponse, NetError, StreamHead};

    struct MockClient {
        status: u16,
        body: Vec<u8>,
        seen: parking_lot::Mutex<Option<(String, Vec<u8>)>>,
    }

    impl MockClient {
        fn new(status: u16, body: &[u8]) -> Arc<Self> {
            Arc::new(Self {
                status,
                body: body.to_vec(),
                seen: parking_lot::Mutex::new(None),
            })
        }
    }

    #[async_trait::async_trait]
    impl HttpClient for MockClient {
        async fn get(&self, _url: &str, _h: &Headers) -> Result<HttpResponse, NetError> {
            unreachable!()
        }
        async fn post(
            &self,
            url: &str,
            _h: &Headers,
            body: Vec<u8>,
        ) -> Result<HttpResponse, NetError> {
            *self.seen.lock() = Some((url.to_string(), body));
            Ok(HttpResponse {
                status: self.status,
                body: self.body.clone(),
                headers: Vec::new(),
            })
        }
        async fn head(&self, _url: &str, _h: &Headers) -> Result<u16, NetError> {
            unreachable!()
        }
        async fn get_stream(
            &self,
            _url: &str,
            _h: &Headers,
            _s: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            unreachable!()
        }
    }

    fn spec(url: &str) -> ChannelSpec {
        ChannelSpec::build("generic", url, "").unwrap()
    }

    #[tokio::test]
    async fn posts_documented_json_shape() {
        let client = MockClient::new(200, b"ok");
        let ch = GenericChannel::new(spec("https://example.com/hook"), client.clone()).unwrap();
        let ev = Event::new(AlertKind::DiskLow, "剩余 3GB", 1234)
            .with_room("alice")
            .with_level(Level::Warn);
        ch.send(&ev).await.unwrap();
        let (url, body) = client.seen.lock().clone().unwrap();
        assert_eq!(url, "https://example.com/hook");
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["kind"], "disk_low");
        assert_eq!(v["level"], "warn");
        assert_eq!(v["room"], "alice");
        assert_eq!(v["detail"], "剩余 3GB");
        assert_eq!(v["ts"], 1234);
    }

    #[tokio::test]
    async fn non_2xx_is_rejected_with_body_snippet() {
        let client = MockClient::new(400, b"bad request: missing field");
        let ch = GenericChannel::new(spec("https://example.com/hook"), client).unwrap();
        let ev = Event::new(AlertKind::DiskLow, "x", 1);
        let err = ch.send(&ev).await.unwrap_err();
        assert_eq!(err.code(), "notify.rejected");
        assert!(err.to_string().contains("missing field"), "{err}");
        // 400 不重试。
        assert!(!err.is_retryable());
    }

    #[test]
    fn global_event_serialises_room_as_null() {
        let ev = Event::new(AlertKind::DiskOk, "恢复", 9);
        let v = GenericChannel::payload(&ev);
        assert!(v["room"].is_null());
    }

    #[test]
    fn payload_carries_i18n_message_key_and_push_i18n() {
        let ev = Event::new(AlertKind::DiskLow, "剩余 3GB", 1).with_room("alice");
        let v = GenericChannel::payload(&ev);
        // 文档写死的 5 字段仍在（向后兼容旧转换层）。
        assert_eq!(v["kind"], "disk_low");
        assert_eq!(v["detail"], "剩余 3GB");
        // 18§7 的两个 i18n 字段。
        assert_eq!(v["message_key"], "notify.disk_low");
        assert_eq!(v["push_i18n"]["message_key"], "notify.disk_low");
        assert_eq!(v["push_i18n"]["params"]["room"], "alice");
        assert_eq!(
            v["push_i18n"]["text"].as_str().unwrap(),
            crate::channels::kind_label(AlertKind::DiskLow)
        );
    }

    #[test]
    fn wrong_kind_is_rejected_at_assembly() {
        let s = ChannelSpec::build("bark", "https://api.day.app", "key").unwrap();
        let client = MockClient::new(200, b"");
        assert!(GenericChannel::new(s, client).is_err());
    }
}
