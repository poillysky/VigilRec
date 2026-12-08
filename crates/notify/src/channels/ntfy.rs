//! Ntfy（`18§4.1` / `refs/bililive-go/src/notify/ntfy/ntfy.go`）。
//!
//! `POST <topic_url>`，**body 是纯文本**，元信息全在 header：
//! `Title` / `Tags` / `Priority` / `Click` / `Actions` / `Authorization`。

use crate::channel::{Channel, ChannelError, ChannelKind, ChannelSpec, ExtraParams};
use crate::event::{Event, Level};

/// Ntfy 渠道。
#[derive(Debug)]
pub struct NtfyChannel {
    spec: ChannelSpec,
    token: String,
    client: super::Client,
}

impl NtfyChannel {
    /// 装配。
    pub fn new(spec: ChannelSpec, client: impl Into<super::Client>) -> Result<Self, ChannelError> {
        if spec.kind != ChannelKind::Ntfy {
            return Err(ChannelError::BadConfig {
                kind: "ntfy",
                reason: format!("渠道类型不匹配：{}", spec.kind.as_str()),
            });
        }
        // ntfy 的 token 可空（公共实例 ntfy.sh 不需要）。
        let token = match &spec.extra {
            ExtraParams::One(v) => v.clone(),
            _ => String::new(),
        };
        Ok(Self {
            spec,
            token,
            client: client.into(),
        })
    }

    /// 请求头。
    ///
    /// `Priority` 用 ntfy 自己的档位（`min`/`low`/`default`/`high`/`urgent`），
    /// 不是数字——数字档位只对 `X-Priority` 有效且已废弃。
    /// `Tags` 用 emoji shortcode，客户端会渲染成图标。
    pub fn headers(&self, ev: &Event) -> Vec<(String, String)> {
        let mut out = vec![
            (
                "Content-Type".to_string(),
                "text/plain; charset=utf-8".to_string(),
            ),
            ("Title".to_string(), super::title(ev)),
            ("Tags".to_string(), tags_for(ev.kind).to_string()),
            ("Priority".to_string(), priority_for(ev.level).to_string()),
        ];
        if !self.token.is_empty() {
            out.push((
                "Authorization".to_string(),
                format!("Bearer {}", self.token),
            ));
        }
        out
    }
}

/// 级别 → ntfy 优先级字面量。
pub fn priority_for(level: Level) -> &'static str {
    match level {
        Level::Error => "urgent",
        Level::Warn => "high",
        Level::Info => "default",
    }
}

/// 分类 → emoji shortcode 标签。
pub fn tags_for(kind: crate::event::AlertKind) -> &'static str {
    use crate::event::AlertKind as K;
    match kind {
        K::RecordStart => "arrow_forward",
        K::RecordStop => "checkered_flag",
        K::DiskLow | K::DiskError => "floppy_disk",
        K::DiskOk => "white_check_mark",
        K::CookieInvalid => "key",
        K::DecryptFailed => "lock",
        K::PermanentError => "x",
        K::RoomBackoff => "hourglass",
        K::RoomPhase => "repeat",
        K::StreamChanged => "arrows_counterclockwise",
        K::ProxyDegraded => "globe_with_meridians",
        K::ProxyExitMismatch => "round_pushpin",
        K::RecordingGapsGrowing => "warning",
        K::FfmpegFallbackSpike => "movie_camera",
    }
}

#[async_trait::async_trait]
impl Channel for NtfyChannel {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Ntfy
    }

    async fn send(&self, ev: &Event) -> Result<(), ChannelError> {
        let headers = self.headers(ev);
        let body = super::body(ev).into_bytes();
        let resp = self
            .client
            .post(&self.spec.url, &headers, body)
            .await
            .map_err(|e| super::map_net_error(ChannelKind::Ntfy, e))?;
        super::require_success(ChannelKind::Ntfy, resp.status, &resp.body)
    }

    fn id_suffix(&self) -> String {
        // topic 名在 path 里，不是凭据（ntfy 的 topic 本就公开可猜）。
        url::Url::parse(&self.spec.url)
            .ok()
            .map(|u| u.path().trim_start_matches('/').to_string())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "-".to_string())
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

    fn channel(token: &str, status: u16) -> (NtfyChannel, Arc<Mock>) {
        let mock = Mock::new(status);
        let spec = ChannelSpec::build("ntfy", "https://ntfy.sh/vigilrec", token).unwrap();
        (NtfyChannel::new(spec, mock.clone()).unwrap(), mock)
    }

    #[tokio::test]
    async fn body_is_plain_text_and_meta_in_headers() {
        let (ch, mock) = channel("", 200);
        let ev = Event::new(AlertKind::DiskLow, "剩余 3GB", 1).with_room("alice");
        ch.send(&ev).await.unwrap();
        let (url, headers, body) = mock.seen.lock().clone().unwrap();
        assert_eq!(url, "https://ntfy.sh/vigilrec");
        let get = |k: &str| {
            headers
                .iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("Title"), Some("alice · 磁盘空间不足"));
        assert_eq!(get("Priority"), Some("high"));
        assert_eq!(get("Tags"), Some("floppy_disk"));
        // 无 token 时不发 Authorization。
        assert_eq!(get("Authorization"), None);
        let text = String::from_utf8(body).unwrap();
        assert!(text.starts_with("[warn] 剩余 3GB"), "{text}");
    }

    #[tokio::test]
    async fn token_becomes_bearer_header() {
        let (ch, mock) = channel("tk_abc", 200);
        ch.send(&Event::new(AlertKind::DiskOk, "x", 1))
            .await
            .unwrap();
        let (_, headers, body) = mock.seen.lock().clone().unwrap();
        let auth = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("Authorization"))
            .map(|(_, v)| v.as_str());
        assert_eq!(auth, Some("Bearer tk_abc"));
        assert!(!String::from_utf8(body).unwrap().contains("tk_abc"));
    }

    #[test]
    fn priority_is_named_not_numeric() {
        assert_eq!(priority_for(Level::Error), "urgent");
        assert_eq!(priority_for(Level::Warn), "high");
        assert_eq!(priority_for(Level::Info), "default");
    }

    #[test]
    fn every_kind_has_a_tag() {
        for k in AlertKind::all() {
            assert!(!tags_for(k).is_empty(), "{k} 缺 tag");
        }
    }

    #[tokio::test]
    async fn non_2xx_is_rejected() {
        let (ch, _) = channel("", 403);
        let err = ch
            .send(&Event::new(AlertKind::DiskLow, "x", 1))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "notify.rejected");
        assert!(!err.is_retryable());
    }

    #[test]
    fn id_suffix_is_topic() {
        let (ch, _) = channel("", 200);
        assert_eq!(ch.id_suffix(), "vigilrec");
    }
}
