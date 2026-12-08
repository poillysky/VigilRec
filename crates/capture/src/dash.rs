//! DASH（MPD）清单源：把 MPD 拉下来、展开成与 HLS 同形的清单，喂现有分片引擎。
//!
//! # 边界（对齐 21-收流协议规范总表 §7「预留」）
//!
//! §7 把 DASH 定成「仅协议层顺带支持（MPD 解析 → 分片），首版不投产能」。
//! 所以这里**只做清单转换**：`MPD → MediaPlaylist`，下载/重排/落盘全交给
//! `crate::session`。`crates/media/src/dash.rs` 负责纯解析（零 IO、可离线单测），
//! 本模块只负责 HTTP 与选轨。
//!
//! # 单轨限制
//!
//! 一个 MPD 里音视频是**两条独立的 Representation**，各自一套分片列表。
//! 而 `PlaylistSource` 一轮只返一条清单，写线程也只有一个——要同时录两条轨
//! 得让 session 支持多源合流，那是另一个量级的改动。首版按「有视频选视频、
//! 否则选音频」单轨录，视频轨的音频由平台侧混在 `mimeType="video/mp4"` 的
//! 分片里（多数直播 DASH 就是 muxed）。纯分离音轨的 DASH 会录出无声视频，
//! 这是已知限制，日志里会明说。
//!
//! # 加密
//!
//! DASH 的 `ContentProtection`（`cenc`/`mp4protection`）走 DRM 许可证交换，
//! 与 HLS 的 `EXT-X-KEY`（一个 URL 直接给 16 字节密钥）不是同一套机制。
//! 遇到 `ContentProtection` 时明确报「加密 DASH 暂不支持」，而不是拿空 key
//! 去解出一堆垃圾字节——后者会在收尾时才暴露，前面几十分钟的下载全白费。

use std::sync::Arc;

use async_trait::async_trait;
use vigilrec_media::dash::{parse_mpd, select_best, DashStream};
use vigilrec_media::m3u8::VariantPolicy;
use vigilrec_net::HttpClient;

use crate::hls::short_url;
use vigilrec_media::IngestError;

use crate::session::{FetchedPlaylist, PlaylistSource};

/// MPD 文本大小上限。
///
/// 直播 MPD 通常几 KB，VOD 长片带 `SegmentTimeline` 也就几百 KB。给 8MB 是
/// 防止某个源返回一整个 HTML 视频页（几百 MB）把内存吃光——那种情况多半是
/// URL 被重定向到了网页。
pub const MAX_MPD_BYTES: usize = 8 * 1024 * 1024;

/// MPD 清单请求默认 `Accept`。
pub const MPD_ACCEPT: &str = "application/dash+xml,application/xml,*/*";

/// 一个 DASH 清单源。
pub struct HttpDashSource {
    client: Arc<dyn HttpClient>,
    url: String,
    headers: Vec<(String, String)>,
    variant: VariantPolicy,
}

impl HttpDashSource {
    /// 新建。
    pub fn new(
        client: Arc<dyn HttpClient>,
        url: impl Into<String>,
        headers: Vec<(String, String)>,
        variant: VariantPolicy,
    ) -> Self {
        Self {
            client,
            url: url.into(),
            headers,
            variant,
        }
    }

    /// 清单地址。
    pub fn url(&self) -> &str {
        &self.url
    }

    /// 拉一次 MPD 文本。
    async fn fetch_text(&self) -> Result<String, IngestError> {
        let mut headers = self.headers.clone();
        headers.push(("Accept".into(), MPD_ACCEPT.into()));
        let resp = self
            .client
            .get(&self.url, &headers)
            .await
            .map_err(|e| IngestError::Transport(e.to_string()))?;
        if !resp.is_success() {
            return Err(IngestError::Transport(format!(
                "MPD {} 返回 {}",
                short_url(&self.url),
                resp.status
            )));
        }
        if resp.body.len() > MAX_MPD_BYTES {
            return Err(IngestError::Playlist(format!(
                "MPD 超过 {MAX_MPD_BYTES} 字节上限"
            )));
        }
        resp.text()
            .map_err(|e| IngestError::Transport(format!("MPD 解码失败: {e}")))
    }
}

/// 按策略从多条 Representation 里挑一条。
///
/// `MaxHeight(h)` 与 HLS 的语义保持一致（最接近该短边、无 `height` 的不参与），
/// 但 DASH 的音轨没有 `height`，所以**先按有无视频分流**再比高度：把音轨和
/// 视频混在一起比会让音轨永远选不中（它的 `height` 是 `None`）。
fn pick_stream(streams: &[DashStream], variant: VariantPolicy) -> Option<&DashStream> {
    let has_video = streams.iter().any(DashStream::is_video);
    if has_video {
        return match variant {
            VariantPolicy::First => streams.iter().find(|s| s.is_video()),
            VariantPolicy::HighestBitrate => select_best(streams, true),
            VariantPolicy::MaxHeight(target) => streams
                .iter()
                .filter(|s| s.is_video())
                .filter_map(|s| s.resolution.map(|(_, h)| (s, h)))
                .min_by_key(|(_, h)| h.abs_diff(target))
                .map(|(s, _)| s)
                // 全都没有 `RESOLUTION` 时退回最高码率，与 HLS 的行为一致。
                .or_else(|| select_best(streams, true)),
        };
    }
    match variant {
        VariantPolicy::First => streams.first(),
        VariantPolicy::HighestBitrate | VariantPolicy::MaxHeight(_) => select_best(streams, false),
    }
}

/// 判断 MPD 是否声明了内容保护。
///
/// 只看 `<ContentProtection>` 元素名：`value="cenc"`/`value="mp4protection"`
/// 两种 scheme 都在它里面，逐个匹配属性容易漏（有的源只写 `schemeIdUri`
/// 不写 `value`）。有它就一定解不了，不必细分。
fn declares_protection(text: &str) -> bool {
    text.contains("<ContentProtection") || text.contains(":ContentProtection")
}

#[async_trait]
impl PlaylistSource for HttpDashSource {
    async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
        let text = self.fetch_text().await?;
        if declares_protection(&text) {
            return Err(IngestError::Playlist(
                "加密 DASH（ContentProtection）暂不支持：DRM 许可证交换与 HLS 的 EXT-X-KEY 不是同一套机制"
                    .to_string(),
            ));
        }
        let streams =
            parse_mpd(&text, &self.url).map_err(|e| IngestError::Playlist(e.to_string()))?;
        let picked = pick_stream(&streams, self.variant).ok_or_else(|| {
            IngestError::Playlist(format!(
                "MPD 里没有可用的音视频轨（共 {} 条 Representation）",
                streams.len()
            ))
        })?;
        if !picked.is_video() {
            tracing::warn!(
                url = %short_url(&self.url),
                mime = %picked.mime_type,
                "DASH 只选到音频轨：首版单轨录制，成品将没有画面"
            );
        }
        // `media_sequence` 用 0 起：DASH 的 `$Number$` 已经由模板展开进 URL，
        // 序号只用于 session 内部保序与缺口记账，与清单里的编号无关。
        let playlist = picked.to_media_playlist(0);
        Ok(FetchedPlaylist::new(self.url.clone(), playlist))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use vigilrec_net::{ChunkSink, Headers, HttpResponse, NetError, StreamHead};

    #[derive(Default)]
    struct FakeClient {
        routes: BTreeMap<String, (u16, Vec<u8>)>,
        calls: AtomicUsize,
    }

    impl FakeClient {
        fn new() -> Self {
            Self::default()
        }

        fn with(mut self, url: &str, status: u16, body: &str) -> Self {
            self.routes
                .insert(url.to_string(), (status, body.as_bytes().to_vec()));
            self
        }
    }

    #[async_trait]
    impl HttpClient for FakeClient {
        async fn get(&self, url: &str, _headers: &Headers) -> Result<HttpResponse, NetError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (status, body) = self
                .routes
                .get(url)
                .cloned()
                .ok_or_else(|| NetError::Request(format!("未配置路由 {url}")))?;
            Ok(HttpResponse {
                status,
                headers: Vec::new(),
                body,
            })
        }

        async fn head(&self, _url: &str, _headers: &Headers) -> Result<u16, NetError> {
            Ok(200)
        }

        async fn get_stream(
            &self,
            _url: &str,
            _headers: &Headers,
            _sink: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            Err(NetError::Request("未实现".to_string()))
        }

        async fn post(
            &self,
            _url: &str,
            _headers: &Headers,
            _body: Vec<u8>,
        ) -> Result<HttpResponse, NetError> {
            Err(NetError::Request("未实现".to_string()))
        }
    }

    const MPD: &str = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT6S">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate media="v-$Bandwidth$-$Number$.m4s" initialization="v-init-$Bandwidth$.mp4"
                       startNumber="1" timescale="1000" duration="2000"/>
      <Representation id="low" bandwidth="500000" width="640" height="360"/>
      <Representation id="high" bandwidth="4000000" width="1920" height="1080"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    #[tokio::test]
    async fn fetches_and_expands_into_a_playlist() {
        let client = Arc::new(FakeClient::new().with("https://cdn/x.mpd", 200, MPD));
        let src = HttpDashSource::new(
            client,
            "https://cdn/x.mpd",
            Vec::new(),
            VariantPolicy::HighestBitrate,
        );
        let fetched = src.fetch().await.unwrap();
        assert_eq!(fetched.playlist.segments.len(), 3);
        assert_eq!(
            fetched.playlist.segments[0].url,
            "https://cdn/v-4000000-1.m4s"
        );
        assert_eq!(
            fetched.playlist.segments[0].init.as_deref(),
            Some("https://cdn/v-init-4000000.mp4")
        );
        assert!(fetched.playlist.end_list);
    }

    #[tokio::test]
    async fn variant_policy_picks_the_closest_height() {
        let client = Arc::new(FakeClient::new().with("https://cdn/x.mpd", 200, MPD));
        let src = HttpDashSource::new(
            client,
            "https://cdn/x.mpd",
            Vec::new(),
            VariantPolicy::MaxHeight(360),
        );
        let fetched = src.fetch().await.unwrap();
        assert_eq!(
            fetched.playlist.segments[0].url,
            "https://cdn/v-500000-1.m4s"
        );
    }

    #[tokio::test]
    async fn content_protection_is_reported_early() {
        let mpd = MPD.replace(
            "<Representation id=\"low\"",
            "<ContentProtection schemeIdUri=\"urn:mpeg:dash:mp4protection:2011\"/><Representation id=\"low\"",
        );
        let client = Arc::new(FakeClient::new().with("https://cdn/x.mpd", 200, &mpd));
        let src = HttpDashSource::new(
            client,
            "https://cdn/x.mpd",
            Vec::new(),
            VariantPolicy::HighestBitrate,
        );
        let err = src.fetch().await.unwrap_err();
        // 必须在开始下载前就报：否则会拿空 key 解出几十分钟的垃圾字节，
        // 到收尾才发现全白费。
        assert!(err.to_string().contains("ContentProtection"));
    }

    #[tokio::test]
    async fn http_failure_is_transport_error() {
        let client = Arc::new(FakeClient::new().with("https://cdn/x.mpd", 404, "nope"));
        let src = HttpDashSource::new(
            client,
            "https://cdn/x.mpd",
            Vec::new(),
            VariantPolicy::HighestBitrate,
        );
        let err = src.fetch().await.unwrap_err();
        assert!(matches!(err, IngestError::Transport(_)));
    }

    #[tokio::test]
    async fn oversized_mpd_is_rejected_before_parsing() {
        let big = "x".repeat(MAX_MPD_BYTES + 1);
        let client = Arc::new(FakeClient::new().with("https://cdn/x.mpd", 200, &big));
        let src = HttpDashSource::new(
            client,
            "https://cdn/x.mpd",
            Vec::new(),
            VariantPolicy::HighestBitrate,
        );
        let err = src.fetch().await.unwrap_err();
        assert!(err.to_string().contains("上限"));
    }

    #[tokio::test]
    async fn audio_only_mpd_still_produces_a_playlist() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT4S">
  <Period>
    <AdaptationSet mimeType="audio/mp4">
      <SegmentTemplate media="$Number$.m4s" duration="2000" timescale="1000"/>
      <Representation id="a" bandwidth="128000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let client = Arc::new(FakeClient::new().with("https://cdn/a.mpd", 200, mpd));
        let src = HttpDashSource::new(
            client,
            "https://cdn/a.mpd",
            Vec::new(),
            VariantPolicy::HighestBitrate,
        );
        let fetched = src.fetch().await.unwrap();
        assert_eq!(fetched.playlist.segments.len(), 2);
    }
}
