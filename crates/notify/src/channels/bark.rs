//! Bark（iOS，`18§4.1` / `refs/bililive-go/src/notify/bark/bark.go`）。
//!
//! `POST <server>/push`，JSON `{device_key,title,body,sound,group,url,level,isArchive}`。
//! 响应是 `{code,message,timestamp}`，**HTTP 200 但 `code != 200` 也算失败**——
//! Bark 服务端在 device_key 无效时就返回 200 + `code:400`。

use serde::{Deserialize, Serialize};

use crate::channel::{Channel, ChannelError, ChannelKind, ChannelSpec};
use crate::event::Event;

/// Bark 成功码。
pub const BARK_OK_CODE: i64 = 200;

/// Bark 消息体（字段与 `refs/bililive-go/src/notify/bark/bark.go:16` 对齐）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarkMessage {
    /// 设备 key。
    pub device_key: String,
    /// 标题。
    pub title: String,
    /// 正文。
    pub body: String,
    /// 提示音（可空）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sound: String,
    /// 分组（可空）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// 点击跳转 URL（可空）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// 级别（`active`/`timeSensitive`/`passive`…）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub level: String,
    /// 是否归档（Bark 要求显式给 1 才会进历史列表）。
    #[serde(rename = "isArchive")]
    pub is_archive: i64,
}

/// Bark 响应体。
#[derive(Debug, Clone, Deserialize)]
pub struct BarkResponse {
    /// 业务码（200 才算成功）。
    pub code: i64,
    /// 消息。
    #[serde(default)]
    pub message: String,
}

/// Bark 渠道。
#[derive(Debug)]
pub struct BarkChannel {
    spec: ChannelSpec,
    device_key: String,
    client: super::Client,
}

impl BarkChannel {
    /// 装配。
    pub fn new(spec: ChannelSpec, client: impl Into<super::Client>) -> Result<Self, ChannelError> {
        if spec.kind != ChannelKind::Bark {
            return Err(ChannelError::BadConfig {
                kind: "bark",
                reason: format!("渠道类型不匹配：{}", spec.kind.as_str()),
            });
        }
        let device_key = super::require_one(&spec, "device_key")?;
        Ok(Self {
            spec,
            device_key,
            client: client.into(),
        })
    }

    /// `/push` 端点（`refs/bililive-go/src/notify/bark/bark.go:118` 的
    /// `strings.TrimRight(serverURL,"/") + "/push"`）。
    pub fn push_url(&self) -> String {
        format!("{}/push", self.spec.url.trim_end_matches('/'))
    }

    /// 构造消息体。
    ///
    /// `level` 按事件级别映射：`error` → `timeSensitive`（穿透专注模式），
    /// 其余用 `active`。Bark 的 `passive` 完全不亮屏，用在告警上等于没发。
    pub fn message(&self, ev: &Event) -> BarkMessage {
        BarkMessage {
            device_key: self.device_key.clone(),
            title: super::title(ev),
            body: super::body(ev),
            sound: String::new(),
            group: "VigilRec".to_string(),
            url: String::new(),
            level: match ev.level {
                crate::event::Level::Error => "timeSensitive".to_string(),
                _ => "active".to_string(),
            },
            is_archive: 1,
        }
    }
}

#[async_trait::async_trait]
impl Channel for BarkChannel {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Bark
    }

    async fn send(&self, ev: &Event) -> Result<(), ChannelError> {
        let msg = self.message(ev);
        let body = serde_json::to_vec(&msg).map_err(|e| ChannelError::Rejected {
            kind: "bark",
            detail: format!("序列化失败：{e}"),
        })?;
        let headers = vec![(
            "Content-Type".to_string(),
            "application/json; charset=utf-8".to_string(),
        )];
        let resp = self
            .client
            .post(&self.push_url(), &headers, body)
            .await
            .map_err(|e| super::map_net_error(ChannelKind::Bark, e))?;
        super::require_success(ChannelKind::Bark, resp.status, &resp.body)?;
        // HTTP 200 但 code != 200：device_key 无效时 Bark 就这么回。
        let parsed: BarkResponse =
            serde_json::from_slice(&resp.body).map_err(|e| ChannelError::Rejected {
                kind: "bark",
                detail: format!("响应解析失败：{e}"),
            })?;
        if parsed.code != BARK_OK_CODE {
            return Err(ChannelError::Rejected {
                kind: "bark",
                detail: format!("code={}，message={}", parsed.code, parsed.message),
            });
        }
        Ok(())
    }

    fn id_suffix(&self) -> String {
        // device_key 是凭据，不能出现在日志里；用端点 host 区分实例。
        host_of(&self.spec.url)
    }
}

/// 取 URL 的 host（日志用）。
pub(crate) fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "-".to_string())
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

    fn channel(status: u16, body: &str) -> (BarkChannel, Arc<Mock>) {
        let mock = Mock::new(status, body);
        let spec = ChannelSpec::build("bark", "https://api.day.app/", "DEVKEY").unwrap();
        (BarkChannel::new(spec, mock.clone()).unwrap(), mock)
    }

    #[tokio::test]
    async fn posts_to_push_endpoint_with_documented_fields() {
        let (ch, mock) = channel(200, r#"{"code":200,"message":"ok","timestamp":1}"#);
        let ev = Event::new(AlertKind::DiskLow, "剩余 3GB", 1).with_room("alice");
        ch.send(&ev).await.unwrap();
        let (url, body) = mock.seen.lock().clone().unwrap();
        assert_eq!(url, "https://api.day.app/push");
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["device_key"], "DEVKEY");
        assert_eq!(v["title"], "alice · 磁盘空间不足");
        assert!(v["body"].as_str().unwrap().contains("剩余 3GB"));
        assert_eq!(v["isArchive"], 1);
    }

    #[tokio::test]
    async fn http_200_with_error_code_is_rejected() {
        let (ch, _) = channel(200, r#"{"code":400,"message":"invalid device key"}"#);
        let ev = Event::new(AlertKind::DiskLow, "x", 1);
        let err = ch.send(&ev).await.unwrap_err();
        assert_eq!(err.code(), "notify.rejected");
        assert!(err.to_string().contains("invalid device key"), "{err}");
        // 业务码错误不可重试。
        assert!(!err.is_retryable());
    }

    #[test]
    fn error_level_uses_time_sensitive() {
        let (ch, _) = channel(200, "{}");
        let ev = Event::new(AlertKind::CookieInvalid, "x", 1);
        assert_eq!(ch.message(&ev).level, "timeSensitive");
        let warn = Event::new(AlertKind::DiskLow, "x", 1).with_level(Level::Warn);
        assert_eq!(ch.message(&warn).level, "active");
    }

    #[test]
    fn missing_device_key_is_rejected_at_config_parse() {
        // 必填项缺失在 `ChannelSpec::build` 就报错，早于任何网络动作。
        let err = ChannelSpec::build("bark", "https://api.day.app", "").unwrap_err();
        assert_eq!(err.code(), "notify.bad_config");
        assert!(err.to_string().contains("device_key"), "{err}");
    }

    #[test]
    fn id_suffix_is_host_not_credential() {
        let (ch, _) = channel(200, "{}");
        assert_eq!(ch.id_suffix(), "api.day.app");
        assert!(!ch.label().contains("DEVKEY"));
    }
}
